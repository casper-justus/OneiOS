// SPDX-License-Identifier: MIT
//! Single-device benchmark orchestration and offline summaries. Raw logs are retained locally.
//!
//! Two host phones: the Galaxy S24 Ultra (SM-S928), whose guest frames reach the panel by native KMS (the
//! `display: 10 s: KMS ...` lines), and the Galaxy S25 Ultra (SM-S938), whose frames go through the display helper
//! (the `frame: 10 s`, `display: 10 s: ... frames copied by the helper` and `gpu: 10 s level` lines). `report` reads
//! both, from a `run` output folder's `xnuhost.log` or a `phone log --save` copy.
use crate::{
    adb::{Adb, STAGE},
    log, phone, session,
};
use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use std::{
    fmt::Write as _,
    fs::{self, DirBuilder, OpenOptions},
    io::{Read as _, Write as _},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const LIMIT: usize = 16 * 1024 * 1024;
const DEFAULT_APP_DWELL_MS: u64 = 4_000;

#[derive(clap::Subcommand)]
pub enum Command {
    /// Summarize a saved host log; optionally label non-overlapping monotonic time windows.
    Report {
        log: PathBuf,
        #[arg(value_name = "LABEL START END")]
        windows: Vec<String>,
    },
    /// Run a bounded, prearranged workload on the S24 Ultra (native 120 Hz KMS) or the S25 Ultra (display helper).
    Run {
        out: PathBuf,
        #[arg(value_enum)]
        phase: Phase,
        #[arg(value_name = "PERCENT")]
        coordinates: Vec<f64>,
        /// Boot the already staged guest (idle or lock-wake, S24 Ultra only); restore One UI on exit.
        #[arg(long)]
        boot: bool,
        /// Time to leave each app open before sending Home (`apps` only); default 4000 ms.
        #[arg(long, value_name = "MILLISECONDS", value_parser = clap::value_parser!(u64).range(1_500..=10_000))]
        app_dwell_ms: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Phase {
    Idle,
    LockWake,
    Safari,
    Apps,
    Audio,
    /// Fast Home page flicks and bursts of one app's open/close (X Y: the app's icon on the Home Screen).
    Stutter,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::LockWake => "lock-wake",
            Self::Safari => "safari",
            Self::Apps => "apps",
            Self::Audio => "audio",
            Self::Stutter => "stutter",
        }
    }

    fn app_dwell_ms(self, requested: Option<u64>) -> Result<u64> {
        if self != Self::Apps && requested.is_some() {
            bail!("--app-dwell-ms is only for the apps workload");
        }
        Ok(requested.unwrap_or(DEFAULT_APP_DWELL_MS))
    }

    fn check(self, xy: &[f64], boot: bool) -> Result<()> {
        let n = match self {
            Self::Idle | Self::LockWake => 0,
            Self::Safari | Self::Audio | Self::Stutter => 2,
            Self::Apps => 4,
        };
        if xy.len() != n || !xy.iter().all(|x| (1.0..=99.0).contains(x)) {
            bail!("{} requires {n} coordinates, each in 1..99 percent", self.name());
        }
        if boot && n != 0 {
            bail!("--boot supports idle and lock-wake only; other phases need a prearranged guest screen");
        }
        Ok(())
    }
}

/// The host phones `run` drives, by `ro.product.model` prefix (`host.rs`'s table rows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Host {
    /// SM-S928: native KMS at 1440x3120@120.
    S24Ultra,
    /// SM-S938: the display helper (shm/ahb); no native modeset to wait for.
    S25Ultra,
}

impl Host {
    fn of(model: &str) -> Option<Self> {
        let model = model.trim();
        if model.starts_with("SM-S928") {
            Some(Self::S24Ultra)
        } else if model.starts_with("SM-S938") {
            Some(Self::S25Ultra)
        } else {
            None
        }
    }
}

#[derive(Debug)]
struct Window {
    label: String,
    range: Option<(f64, f64)>,
}

fn windows(args: &[String]) -> Result<Vec<Window>> {
    if args.is_empty() {
        return Ok(vec![Window { label: "mixed/unannotated".into(), range: None }]);
    }
    if !args.len().is_multiple_of(3) {
        bail!("expected LABEL START END triplets (monotonic log seconds)");
    }
    let mut result: Vec<Window> = Vec::new();
    for a in args.as_chunks::<3>().0 {
        if a[0].is_empty() || !a[0].bytes().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_')) {
            bail!("window label must use ASCII letters, digits, underscores or hyphens");
        }
        let (start, end): (f64, f64) = (a[1].parse()?, a[2].parse()?);
        if !start.is_finite() || !end.is_finite() || start < 0.0 || start >= end {
            bail!("invalid monotonic window");
        }
        if result.iter().any(|w| w.label == a[0] || w.range.is_some_and(|(s, e)| s < end && e > start)) {
            bail!("window labels must be unique and windows cannot overlap");
        }
        result.push(Window { label: a[0].clone(), range: Some((start, end)) });
    }
    Ok(result)
}

fn stamp(line: &str) -> Option<f64> {
    let raw = line.strip_prefix('[')?.split_once(']')?.0.trim();
    let (s, ms) = raw.split_once('.')?;
    if s.is_empty() || ms.len() != 3 || !s.bytes().chain(ms.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<f64>().ok().filter(|s| s.is_finite())
}

#[derive(Default)]
struct Sample {
    completions: u64,
    seconds: f64,
    count: u64,
    p95: f64,
    p99: f64,
    quantiles: u64,
    temps: [(Option<f64>, u64); 3],
    guest: Guest,
    helper: Helper,
    level: Level,
}

/// The `frame: 10 s` lines (runtime/xnuhost/src/frame_path.rs): one per 10 s in which the guest flushed a frame.
#[derive(Default)]
struct Guest {
    lines: u64,
    frames: u64,
    seconds: f64,
    /// (the line's time, interval p50/p95/max ms) of each line with intervals
    intervals: Vec<(f64, [f64; 3])>,
    /// the motion clause (2026-12-09): intervals with both neighbours under 100 ms, those over 20 ms and over 50 ms,
    /// summed over the windows, and the worst window's motion p95
    motion: u64,
    hitches: u64,
    stalls: u64,
    motion_p95: Option<f64>,
    before_gpu: Option<f64>,
    gpu: Option<f64>,
    touch: Option<f64>,
}

/// The display helper's `display: 10 s: ... frames copied by the helper` lines (runtime/xnuhost/src/display.rs).
#[derive(Default)]
struct Helper {
    lines: u64,
    copied: u64,
    answer_ms: f64,
    answer_max: f64,
    late: u64,
    acked: u64,
    confirm_ms: f64,
    confirm_max: f64,
}

/// The `gpu: 10 s level` lines (runtime/xnuhost/src/gpu3d_kgsl.rs): frames counted at each GPU level.
#[derive(Default)]
struct Level {
    lines: u64,
    frames: u64,
    top: u64,
    mid: Option<u64>,
    ups: u64,
    downs: u64,
    missed: u64,
    over: u64,
}

/// Interval p95 above two 120 Hz refreshes is a stutter window; above 50 ms a severe one.
const STUTTER_MS: f64 = 2.0 * 1000.0 / 120.0;
const SEVERE_MS: f64 = 50.0;

/// "p50/p95/max" in ms, or None for "-" or anything else.
fn triple(s: &str) -> Option<[f64; 3]> {
    let mut it = s.split('/').map(|v| v.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0));
    let r = [it.next()??, it.next()??, it.next()??];
    it.next().is_none().then_some(r)
}

fn peak(slot: &mut Option<f64>, v: f64) {
    *slot = Some(slot.map_or(v, |p| p.max(v)));
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n == 0 {
        f64::NAN
    } else if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// A 10 s line ending at `t` that covered `dt` s lies wholly inside the window (0.25 s for the rounded length).
fn covers(range: Option<(f64, f64)>, t: f64, dt: f64) -> bool {
    range.is_none_or(|(a, b)| t - dt - 0.25 >= a && t <= b)
}

fn report(raw: &str, ranges: &[Window]) -> Result<String> {
    let kms = Regex::new(
        r"display: [0-9]+ s: KMS [0-9]+ queued, [0-9]+ committed, ([0-9]+) completed, .* over ([0-9]+(?:\.[0-9]+)?) s; by (?:atomic|page flip)(?:;|,|$)",
    )?;
    let legacy = Regex::new(r"display: [0-9]+ s: KMS [0-9]+ frames")?;
    let pacing = Regex::new(r"interval p50/p95/p99 [0-9.]+/([0-9.]+)/([0-9.]+) ms")?;
    let thermal = Regex::new(r"thermal: (?:[0-9]+ s: host CPU|.* \(was .*; by.*\): case )")?;
    let temps = ["case", "battery", "SoC"]
        .map(|sensor| Regex::new(&format!(r"\b{sensor} (-?[0-9]+(?:\.[0-9]+)?) C\b")).expect("constant pattern"));
    let t3 = r"[0-9.]+/[0-9.]+/[0-9.]+";
    let frame = Regex::new(&format!(
        r" frame: ([0-9]+) s: ([0-9]+) guest frames \(([0-9.]+)/s\), [0-9]+ of them under 0\.5 s apart; ms p50/p95/max: interval (-|{t3}); flush -> the next frame's first GPU submission \(the render server's CPU and its waits\) (-|{t3}); first submission -> flush (?:-|{t3}), of it GPU \(submission -> retired, [0-9]+ fences\) (-|{t3})"
    ))?;
    let touch = Regex::new(&format!(r"; touch -> next flush ({t3}) \([0-9]+ touches\)"))?;
    let motion = Regex::new(&format!(
        r"; motion \(both neighbours under 100 ms\) ([0-9]+) intervals (-|{t3}), over 20 ms ([0-9]+), over 50 ms ([0-9]+)"
    ))?;
    let copies = Regex::new(
        r"display: ([0-9]+) s: ([0-9]+) frames copied by the helper from guest RAM \(its answer: mean ([0-9.]+) ms, max ([0-9.]+) ms; .*?\), ([0-9]+) not answered within [0-9]+ ms",
    )?;
    let acked = Regex::new(
        r"; ([0-9]+) answered at the send \(display-ack=send\), the helper's copies confirmed after: mean ([0-9.]+) ms, max ([0-9.]+) ms",
    )?;
    let level = Regex::new(
        r"gpu: ([0-9]+) s level: frames ([0-9]+), at the top ([0-9]+)(?:, at mid ([0-9]+) \(mid [0-9]+ us\))?; up \+([0-9]+) down \+([0-9]+); missed at the governor's \+([0-9]+), over budget \+([0-9]+)",
    )?;
    let mut output = String::new();
    let mut rows: Vec<Sample> = (0..ranges.len()).map(|_| Sample::default()).collect();
    let (mut last, mut old) = (0.0f64, 0);
    for line in raw.lines() {
        let Some(t) = stamp(line) else { continue };
        if t + 0.5 < last {
            bail!("monotonic times moved backward; provide a single boot log");
        }
        last = last.max(t);
        if let Some(k) = kms.captures(line) {
            let (n, dt): (u64, f64) = (k[1].parse()?, k[2].parse()?);
            if dt == 0.0 || !dt.is_finite() {
                continue;
            }
            for (r, w) in rows.iter_mut().zip(ranges) {
                // Report durations are rounded to tenths; leave 60 ms at this boundary.
                if w.range.is_some_and(|(a, b)| t - dt - 0.06 < a || t > b) {
                    continue;
                }
                r.completions = r.completions.checked_add(n).context("completion count overflow")?;
                r.seconds += dt;
                r.count += 1;
                if let Some(p) = pacing.captures(line) {
                    r.p95 = r.p95.max(p[1].parse()?);
                    r.p99 = r.p99.max(p[2].parse()?);
                    r.quantiles += 1;
                }
            }
        } else if legacy.is_match(line) {
            old += 1;
        }
        if let Some(f) = frame.captures(line) {
            let (secs, n, rate): (f64, u64, f64) = (f[1].parse()?, f[2].parse()?, f[3].parse()?);
            // The line prints the length rounded to whole seconds and frames per second to tenths: the length is
            // frames / rate, unless the rate rounded to nothing.
            let dt = if rate > 0.0 && (n as f64 / rate - secs).abs() <= 0.5 { n as f64 / rate } else { secs };
            if dt > 0.0 && dt.is_finite() {
                let (interval, before, gpu) = (triple(&f[4]), triple(&f[5]), triple(&f[6]));
                let touched = touch.captures(line).and_then(|c| triple(&c[1]));
                let moved = match motion.captures(line) {
                    Some(c) => Some((c[1].parse::<u64>()?, triple(&c[2]), c[3].parse::<u64>()?, c[4].parse::<u64>()?)),
                    None => None,
                };
                for (r, w) in rows.iter_mut().zip(ranges) {
                    if !covers(w.range, t, dt) {
                        continue;
                    }
                    let g = &mut r.guest;
                    g.lines += 1;
                    g.frames = g.frames.saturating_add(n);
                    g.seconds += dt;
                    if let Some(i) = interval {
                        g.intervals.push((t, i));
                    }
                    if let Some(p) = before {
                        peak(&mut g.before_gpu, p[1]);
                    }
                    if let Some(p) = gpu {
                        peak(&mut g.gpu, p[1]);
                    }
                    if let Some(p) = touched {
                        peak(&mut g.touch, p[1]);
                    }
                    if let Some((m, p, hitch, stall)) = moved {
                        g.motion += m;
                        g.hitches += hitch;
                        g.stalls += stall;
                        if let Some(p) = p {
                            peak(&mut g.motion_p95, p[1]);
                        }
                    }
                }
            }
        }
        if let Some(c) = copies.captures(line) {
            let dt: f64 = c[1].parse()?;
            let (n, mean, max, late): (u64, f64, f64, u64) =
                (c[2].parse()?, c[3].parse()?, c[4].parse()?, c[5].parse()?);
            let ack = acked.captures(line);
            for (r, w) in rows.iter_mut().zip(ranges) {
                if !covers(w.range, t, dt) {
                    continue;
                }
                let h = &mut r.helper;
                h.lines += 1;
                h.copied = h.copied.saturating_add(n);
                h.answer_ms += mean * n as f64;
                h.answer_max = h.answer_max.max(max);
                h.late = h.late.saturating_add(late);
                if let Some(a) = &ack {
                    let (n, mean, max): (u64, f64, f64) = (a[1].parse()?, a[2].parse()?, a[3].parse()?);
                    h.acked = h.acked.saturating_add(n);
                    h.confirm_ms += mean * n as f64;
                    h.confirm_max = h.confirm_max.max(max);
                }
            }
        }
        if let Some(c) = level.captures(line) {
            let dt: f64 = c[1].parse()?;
            let mut v = [0u64; 7];
            for (slot, i) in v.iter_mut().zip([2, 3, 5, 6, 7, 8, 4]) {
                if let Some(m) = c.get(i) {
                    *slot = m.as_str().parse()?;
                }
            }
            let [frames, top, ups, downs, missed, over, mid] = v;
            for (r, w) in rows.iter_mut().zip(ranges) {
                if !covers(w.range, t, dt) {
                    continue;
                }
                let l = &mut r.level;
                l.lines += 1;
                l.frames = l.frames.saturating_add(frames);
                l.top = l.top.saturating_add(top);
                if c.get(4).is_some() {
                    l.mid = Some(l.mid.unwrap_or(0).saturating_add(mid));
                }
                l.ups = l.ups.saturating_add(ups);
                l.downs = l.downs.saturating_add(downs);
                l.missed = l.missed.saturating_add(missed);
                l.over = l.over.saturating_add(over);
            }
        }
        if thermal.is_match(line) {
            for (r, w) in rows.iter_mut().zip(ranges) {
                if w.range.is_some_and(|(a, b)| t < a || t >= b) {
                    continue;
                }
                for (sensor, (peak, count)) in temps.iter().zip(&mut r.temps) {
                    if let Some(c) = sensor.captures(line) {
                        let v: f64 = c[1].parse()?;
                        *peak = Some(peak.map_or(v, |p| p.max(v)));
                        *count += 1;
                    }
                }
            }
        }
    }
    for (r, w) in rows.iter().zip(ranges) {
        write!(output, "{}", w.label)?;
        if let Some((a, b)) = w.range {
            write!(output, " ({a:.3} to {b:.3} monotonic s)")?;
        }
        writeln!(output, ":")?;
        if r.count == 0 {
            if r.guest.lines == 0 {
                writeln!(output, "  Confirmed KMS FPS unavailable (no complete atomic/page-flip windows)")?;
                writeln!(output, "  Guest frame: lines unavailable (no complete 10 s windows)")?;
            }
        } else {
            writeln!(
                output,
                "  KMS {} confirmed completions / {:.1} reported s ({} windows) = {:.2} FPS",
                r.completions,
                r.seconds,
                r.count,
                r.completions as f64 / r.seconds
            )?;
            if let Some((a, b)) = w.range {
                writeln!(
                    output,
                    "  Report coverage {:.1}%; excludes partial/unreported time",
                    100.0 * r.seconds / (b - a)
                )?;
            }
            if r.quantiles == 0 {
                writeln!(output, "  KMS interval p95/p99 unavailable")?;
            } else {
                writeln!(
                    output,
                    "  Worst window interval p95 {:.1} ms / p99 {:.1} ms ({} windows with percentiles; not pooled)",
                    r.p95, r.p99, r.quantiles
                )?;
            }
        }
        guest_lines(&mut output, &r.guest)?;
        helper_lines(&mut output, &r.helper)?;
        level_lines(&mut output, &r.level)?;
        for ((v, count), name) in r.temps.iter().zip(["case", "battery", "SoC"]) {
            if let Some(t) = v {
                writeln!(output, "  {name} peak {t:.1} C ({count} samples)")?;
            } else {
                writeln!(output, "  {name} peak unavailable (no readable samples)")?;
            }
        }
    }
    if old > 0 {
        writeln!(output, "Ignored {old} legacy KMS frame lines without a confirmed completion count.")?;
    }
    if ranges.iter().all(|w| w.range.is_none()) {
        writeln!(output, "No annotated workload windows; this is not sustained-motion FPS.")?;
    }
    Ok(output)
}

fn guest_lines(output: &mut String, g: &Guest) -> Result<()> {
    if g.lines == 0 {
        return Ok(());
    }
    writeln!(
        output,
        "  Guest frames {} / {:.1} s in {} frame: lines = {:.2} FPS mean (only 10 s windows with a frame print a line)",
        g.frames,
        g.seconds,
        g.lines,
        g.frames as f64 / g.seconds
    )?;
    if let Some(&(at, worst)) =
        g.intervals.iter().max_by(|a, b| a.1[1].total_cmp(&b.1[1]).then(a.1[2].total_cmp(&b.1[2])))
    {
        let n = g.intervals.len();
        let mid = [0, 1, 2].map(|k| median(g.intervals.iter().map(|(_, i)| i[k]).collect()));
        writeln!(
        output,
        "  Interval ms p50/p95/max: median window {:.1}/{:.1}/{:.1} (each the median of {n} windows), worst window {:.1}/{:.1}/{:.1} (ending {at:.3} s)",
        mid[0], mid[1], mid[2], worst[0], worst[1], worst[2]
    )?;
        let stutter = g.intervals.iter().filter(|(_, i)| i[1] > STUTTER_MS).count();
        let severe = g.intervals.iter().filter(|(_, i)| i[1] > SEVERE_MS).count();
        writeln!(
        output,
        "  Stutter windows (interval p95 > {STUTTER_MS:.2} ms, two 120 Hz refreshes): {stutter} of {n}; severe (p95 > {SEVERE_MS:.0} ms): {severe}"
    )?;
    } else {
        writeln!(output, "  Interval percentiles unavailable (no window with frames under 0.5 s apart)")?;
    }
    let ms = |v: Option<f64>| v.map_or_else(|| "unavailable".to_owned(), |v| format!("{v:.1} ms"));
    if g.motion > 0 {
        // Pooled over the windows (counts add up): the A/B figure. Idle redraws and animation ends are not motion.
        writeln!(
            output,
            "  Motion (intervals with both neighbours under 100 ms): {} intervals; hitches (over 20 ms) {} = {:.2} per 100; stalls (over 50 ms) {} = {:.2} per 100; worst window motion p95 {}",
            g.motion,
            g.hitches,
            g.hitches as f64 * 100.0 / g.motion as f64,
            g.stalls,
            g.stalls as f64 * 100.0 / g.motion as f64,
            ms(g.motion_p95)
        )?;
    } else {
        writeln!(output, "  Motion figures unavailable (a runtime before 2026-12-09, or no animation)")?;
    }
    writeln!(
        output,
        "  Worst window p95: flush -> next GPU submission {}, GPU {}, touch -> next flush {}",
        ms(g.before_gpu),
        ms(g.gpu),
        ms(g.touch)
    )?;
    Ok(())
}

fn helper_lines(output: &mut String, h: &Helper) -> Result<()> {
    if h.lines == 0 {
        return Ok(());
    }
    let mean = |sum: f64, n: u64| if n == 0 { 0.0 } else { sum / n as f64 };
    write!(
        output,
        "  Display helper ({} display: lines): {} frames copied (answer mean {:.1} ms, max {:.1} ms), {} not answered in time",
        h.lines,
        h.copied,
        mean(h.answer_ms, h.copied),
        h.answer_max,
        h.late
    )?;
    if h.acked != 0 {
        write!(
            output,
            "; {} answered at the send, copies confirmed after: mean {:.1} ms (weighted by answered frames), max {:.1} ms",
            h.acked,
            mean(h.confirm_ms, h.acked),
            h.confirm_max
        )?;
    }
    writeln!(output)?;
    Ok(())
}

fn level_lines(output: &mut String, l: &Level) -> Result<()> {
    if l.lines == 0 {
        return Ok(());
    }
    let pct = |v: u64| if l.frames == 0 { 0.0 } else { 100.0 * v as f64 / l.frames as f64 };
    write!(output, "  GPU level ({} gpu: lines): {} frames, {:.1}% at the top", l.lines, l.frames, pct(l.top))?;
    if let Some(mid) = l.mid {
        write!(output, ", {:.1}% at mid", pct(mid))?;
    }
    let rest = l.frames.saturating_sub(l.top).saturating_sub(l.mid.unwrap_or(0));
    writeln!(
        output,
        ", {:.1}% lower; up {}, down {}; missed at the governor's {}, over budget {}",
        pct(rest),
        l.ups,
        l.downs,
        l.missed,
        l.over
    )?;
    Ok(())
}

fn save(out: &Path, name: &str, data: &str) -> Result<()> {
    OpenOptions::new().mode(0o600).create_new(true).write(true).open(out.join(name))?.write_all(data.as_bytes())?;
    Ok(())
}

fn temperature(raw: &str, limit: u32) -> Result<u32> {
    let sample = raw.trim();
    let t = sample.parse::<u32>().ok().filter(|_| sample.bytes().all(|b| b.is_ascii_digit()));
    t.filter(|t| (150..=limit).contains(t)).ok_or_else(|| {
        anyhow!("invalid or over-{:.0} C case temperature; stop and cool the phone", f64::from(limit) / 10.0)
    })
}

fn read_device(adb: &Adb, cmd: &str, limit: usize) -> Result<String> {
    let mut child = adb.exec_out(&adb.root_cmd(cmd))?;
    let stdout = child.stdout.take().context("reading adb stdout")?;
    let reader = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut data = Vec::new();
        stdout.take(limit as u64 + 1).read_to_end(&mut data)?;
        Ok(data)
    });
    let until = Instant::now() + Duration::from_secs(8);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= until || log::stopped() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            bail!("benchmark device read interrupted or timed out after 8 s");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let data = reader.join().map_err(|_| anyhow!("benchmark reader failed"))??;
    if !status.success() || data.len() > limit {
        bail!("benchmark device read failed or exceeded its size limit");
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn guard(adb: &Adb, out: &Path, limit: u32) -> Result<()> {
    if log::stopped() {
        bail!("benchmark interrupted");
    }
    let raw = read_device(adb, "cat /sys/class/power_supply/battery/lrp", 64)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    // Write a bounded numeric reading only; never copy arbitrary remote output into this file.
    let reading = raw.trim().parse::<i32>().map_or_else(|_| "unreadable".into(), |v| v.to_string());
    let mut samples = OpenOptions::new().mode(0o600).create(true).append(true).open(out.join("case.tsv"))?;
    writeln!(samples, "{now}\t{reading}")?;
    temperature(&raw, limit)?;
    Ok(())
}

fn snap(adb: &Adb) -> Result<String> {
    let path = log::path_of("xnuhost")?;
    read_device(adb, &format!("head -c {} {path}", LIMIT + 1), LIMIT).context("reading the host log")
}

/// The guest drew its first frame with content; on the S24 Ultra also in the native 1440x3120@120 KMS mode (the S25
/// Ultra's frames go through the display helper, with no modeset of ours).
fn ready(raw: &str, host: Host) -> bool {
    raw.contains("guest ready: first frame") && (host != Host::S24Ultra || native(raw))
}

fn native(raw: &str) -> bool {
    raw.lines()
        .filter_map(|l| l.split_once("KMS atomic modeset ")?.1.split_whitespace().next())
        .rfind(|mode| mode.as_bytes().first().is_some_and(u8::is_ascii_digit))
        == Some("1440x3120@120")
}

fn pace(adb: &Adb, out: &Path, ms: u64) -> Result<()> {
    let mut remain = ms;
    while remain > 0 {
        let next = remain.min(3000);
        if log::sleep_or_stop(Duration::from_millis(next)) {
            bail!("benchmark interrupted");
        }
        remain -= next;
        guard(adb, out, 400)?;
    }
    Ok(())
}

fn take(adb: &Adb, out: &Path, name: &str) -> Result<()> {
    save(out, name, &snap(adb)?)
}

fn window_for_phase(phase: Phase, before: &str, after: &str) -> Result<Window> {
    if !after.starts_with(before) {
        bail!("host log restarted or changed during the workload");
    }
    let a = before.lines().filter_map(stamp).reduce(f64::max).context("start log has no timestamp")? + 12.0;
    let b = after.lines().filter_map(stamp).reduce(f64::max).context("end log has no timestamp")? - 12.0;
    if a >= b {
        bail!("not enough new telemetry for {}", phase.name());
    }
    Ok(Window { label: phase.name().into(), range: Some((a, b)) })
}

/// One step of the stutter workload.
#[derive(Debug, PartialEq)]
enum Step {
    Touch(session::Gesture),
    /// A short pause (the gesture before the next one is guarded)
    Nap(u64),
    /// A pause with the thermal guard after it
    Wait(u64),
}

/// The stutter workload: 4 rounds of 6 fast Home page flicks, alternating left and right, then 3 bursts of 4 open/close
/// cycles of the app at `xy` (tap, 250 ms, home swipe, 250 ms) with 3 s after each burst. Each gesture's adb round
/// trips and its thermal guard add to the pauses written here.
fn stutter_plan(x: f64, y: f64) -> Vec<Step> {
    let flick = |x1, x2| Step::Touch(session::Gesture::Swipe { x1, y1: 50.0, x2, y2: 50.0, steps: 12, ms: 150 });
    let mut plan = Vec::new();
    for _ in 0..4 {
        for i in 0..6 {
            plan.push(if i % 2 == 0 { flick(85.0, 15.0) } else { flick(15.0, 85.0) });
            plan.push(Step::Nap(350));
        }
        for _ in 0..3 {
            for _ in 0..4 {
                plan.push(Step::Touch(session::Gesture::Tap { x, y }));
                plan.push(Step::Nap(250));
                plan.push(Step::Touch(session::Gesture::Swipe {
                    x1: 50.0,
                    y1: 99.5,
                    x2: 50.0,
                    y2: 60.0,
                    steps: 12,
                    ms: 200,
                }));
                plan.push(Step::Nap(250));
            }
            plan.push(Step::Wait(3000));
        }
    }
    plan
}

fn workload(adb: &Adb, out: &Path, phase: Phase, xy: &[f64], before: &str, app_dwell_ms: u64) -> Result<()> {
    let wait = |ms| pace(adb, out, ms);
    let gesture = |g| {
        guard(adb, out, 400)?;
        session::inject(adb, &g)
    };
    let power = || {
        guard(adb, out, 400)?;
        session::inject_power(adb)
    };
    let tap = |i| gesture(session::Gesture::Tap { x: xy[i], y: xy[i + 1] });
    let swipe = |y1, y2, ms| gesture(session::Gesture::Swipe { x1: 50.0, y1, x2: 50.0, y2, steps: 12, ms });
    let home = || swipe(99.5, 60.0, 200);
    match phase {
        Phase::Idle => wait(60_000)?,
        Phase::LockWake => {
            for _ in 0..8 {
                power()?;
                wait(2000)?;
                power()?;
                wait(1000)?;
                home()?;
                wait(3000)?;
            }
        }
        Phase::Safari => {
            tap(0)?;
            wait(2000)?;
            for _ in 0..15 {
                swipe(76.0, 22.0, 350)?;
                wait(1000)?;
                swipe(22.0, 76.0, 350)?;
                wait(1000)?;
            }
        }
        Phase::Apps => {
            let note = format!("Apps: {app_dwell_ms} ms between tap and Home (fixed dwell; app readiness and launch latency are not measured).\n");
            save(out, "apps-workload.txt", &note)?;
            print!("{note}");
            for _ in 0..9 {
                for i in [0, 2] {
                    tap(i)?;
                    wait(app_dwell_ms)?;
                    home()?;
                    wait(1000)?;
                }
            }
        }
        Phase::Audio => {
            tap(0)?;
            wait(6000)?;
            take(adb, out, "audio-foreground.log")?;
            home()?;
            wait(10_000)?;
            take(adb, out, "audio-home.log")?;
            power()?;
            wait(30_000)?;
            take(adb, out, "audio-lock.log")?;
            power()?;
            wait(1000)?;
            home()?;
            wait(2000)?;
            take(adb, out, "audio-wake.log")?;
        }
        Phase::Stutter => {
            for step in stutter_plan(xy[0], xy[1]) {
                match step {
                    Step::Touch(g) => gesture(g)?,
                    Step::Nap(ms) => {
                        if log::sleep_or_stop(Duration::from_millis(ms)) {
                            bail!("benchmark interrupted");
                        }
                    }
                    Step::Wait(ms) => wait(ms)?,
                }
            }
        }
    }
    guard(adb, out, 400)?;
    let after = snap(adb)?;
    save(out, "xnuhost.log", &after)?;
    let w = window_for_phase(phase, before, &after)?;
    let (a, b) = w.range.unwrap();
    save(out, "workloads.tsv", &format!("{}\t{a:.3}\t{b:.3}\n", phase.name()))?;
    let summary = report(&after, &[w])?;
    save(out, "report.txt", &summary)?;
    print!("{summary}");
    if phase == Phase::LockWake {
        let mut off = false;
        let mut events = String::new();
        let mut count = 0;
        for line in after[before.len()..].lines() {
            if line.contains("brightness: iOS's display off ") {
                off = true;
                if let Some(t) = stamp(line) {
                    writeln!(events, "{t:.3}\toff")?;
                }
            } else if off && line.contains("brightness: iOS's display on ") {
                count += 1;
                if let Some(t) = stamp(line) {
                    writeln!(events, "{t:.3}\ton")?;
                }
                off = false;
            }
        }
        save(out, "panel-events.tsv", &events)?;
        println!("Guest confirmed {count} complete display-off/on cycles.");
    }
    println!("Raw logs stay local. Verify actual workload and audible output before claiming a pass.");
    Ok(())
}

fn return_mark(adb: &Adb) -> Result<u64> {
    adb.root_ok(&format!("stat -c %s {STAGE}/return.log 2>/dev/null || echo 0\n"), "marking the return log")?
        .trim()
        .parse()
        .context("invalid return-log size")
}

fn restore(adb: &Adb, before: u64) -> Result<Option<String>> {
    match phone::return_to_one_ui(adb, "OneiOS automatic benchmark ended", 180)? {
        phone::Returned::Restored(_, line) => return Ok(Some(line)),
        phone::Returned::Nothing => {}
    }
    // A thermal or interrupt abort can arrive after the switch was armed but before xnuhost
    // exists. In that state the same request file is consumed by the already armed watcher.
    let state = adb.root_ok(&format!("cat {STAGE}/control/state 2>/dev/null || true\n"), "reading switch state")?;
    let in_progress = matches!(state.trim(), "starting" | "running" | "returning");
    if matches!(state.trim(), "starting" | "running") {
        adb.root_ok(
            &format!("echo OneiOS-benchmark-ended > {STAGE}/session/return.request\n"),
            "requesting the active switch to return",
        )?;
    }
    let deadline = Instant::now() + Duration::from_secs(if in_progress { 180 } else { 0 });
    loop {
        let tail = adb.root(&format!("tail -c +{} {STAGE}/return.log 2>/dev/null\n", before.saturating_add(1)))?;
        if let Some(line) = tail.out.lines().rfind(|l| l.contains("One UI restored")) {
            return Ok(Some(line.to_owned()));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn run(
    serial: Option<&str>,
    out: &Path,
    phase: Phase,
    xy: &[f64],
    boot: bool,
    app_dwell_ms: Option<u64>,
) -> Result<()> {
    phase.check(xy, boot)?;
    let app_dwell_ms = phase.app_dwell_ms(app_dwell_ms)?;
    if boot && serial.is_none() && std::env::var("ANDROID_SERIAL").ok().is_none_or(|s| s.is_empty()) {
        bail!("name the phone explicitly with --serial or ANDROID_SERIAL before --boot");
    }
    let adb = Adb::connect(serial)?;
    adb.need_root()?;
    let model = adb.shell("getprop ro.product.model")?;
    let Some(host) = Host::of(&model.out).filter(|_| model.ok()) else {
        bail!("benchmark runner supports only Samsung Galaxy S24 Ultra (SM-S928) and S25 Ultra (SM-S938)");
    };
    if boot && host != Host::S24Ultra {
        // The automatic switch and return of --boot are verified on the S24 Ultra only.
        bail!("--boot is S24 Ultra only; on the S25 Ultra start the guest first (phone switch) and run without --boot");
    }
    if boot == adb.session_open()? {
        bail!(if boot { "another guest is already running" } else { "start the prepared guest first, or use --boot" });
    }
    DirBuilder::new().mode(0o700).create(out).context("create a new private benchmark output directory")?;
    log::catch_stop();
    guard(&adb, out, 380)?;
    let return_from = if boot { Some(return_mark(&adb)?) } else { None };
    let result = (|| -> Result<()> {
        let raw = if boot {
            phone::switch(&adb, None)?;
            let deadline = Instant::now() + Duration::from_secs(130);
            loop {
                pace(&adb, out, 2000)?;
                if adb.session_open()? {
                    if let Ok(s) = snap(&adb) {
                        if ready(&s, host) {
                            break s;
                        }
                    }
                }
                if Instant::now() >= deadline {
                    bail!("guest did not reach ready native 1440x3120@120");
                }
            }
        } else {
            snap(&adb)?
        };
        if !ready(&raw, host) {
            if host == Host::S24Ultra {
                bail!("guest is not ready in the expected native 1440x3120@120 mode");
            }
            bail!("guest is not ready (the host log has no `guest ready: first frame` line yet)");
        }
        save(out, "start.log", &raw)?;
        workload(&adb, out, phase, xy, &raw, app_dwell_ms)
    })();
    if result.is_err() && !out.join("xnuhost.log").exists() {
        let _ = take(&adb, out, "xnuhost.log");
    }
    if let Some(before) = return_from {
        let restored = restore(&adb, before);
        match restored {
            Ok(Some(line)) => {
                save(out, "return.txt", &line)?;
                println!("{line}");
            }
            Ok(None) => {
                save(out, "return.txt", "No open guest; this command did not verify a restore event.\n")?;
                if result.is_ok() {
                    bail!("benchmark ended without verification of One UI restore");
                }
            }
            Err(e) => {
                save(out, "return.txt", "One UI restore not verified. Use the hardware return chord if needed.\n")?;
                if let Err(workload) = result {
                    bail!("{workload:#}; One UI restore not verified: {e:#}");
                }
                return Err(e).context("One UI restore not verified");
            }
        }
    } else if result.is_err() {
        eprintln!("Workload stopped. The pre-existing guest was not started by this command; use phone return or the hardware return chord.");
    }
    result
}

pub fn execute(serial: Option<&str>, cmd: Command) -> Result<()> {
    match cmd {
        Command::Report { log, windows: args } => {
            let raw = fs::read(&log).context("reading the saved host log")?;
            print!("{}", report(&String::from_utf8_lossy(&raw), &windows(&args)?)?);
            Ok(())
        }
        Command::Run { out, phase, coordinates, boot, app_dwell_ms } => {
            run(serial, &out, phase, &coordinates, boot, app_dwell_ms)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(t: f64, count: u32, seconds: f64, path: &str, pacing: &str) -> String {
        format!("[{t:8.3}] xnuhost I display: 10 s: KMS 2100 queued, 2000 committed, {count} completed, 0 replaced before completion, 0 stale, 0 unexpected events, 0 copies waited for a buffer, 0 late (> 25 ms), 0 flipped later over {seconds:.1} s; by {path}{pacing}\n")
    }

    #[test]
    fn report_filters_partial_and_legacy_intervals() {
        let log = row(
            100.0,
            1400,
            10.2,
            "atomic",
            "; flip p50/p95/max 1.0/2.0/3.0 ms (40 events), interval p50/p95/p99 8.0/12.0/16.0 ms",
        ) + "[ 108.000] xnuhost I display: 10 s: KMS 999 frames (99.9/s)\n"
            + "[ 109.000] xnuhost I thermal: 30 s: host CPU 80%, battery 38.9 C; case 43.0 C, SoC 92.0 C (cpu-0)\n"
            + &row(111.6, 600, 11.6, "page flip", "; interval p50/p95/p99 8.0/22.0/29.0 ms")
            + "[ 117.000] xnuhost I thermal: heavy (was light; by case): case 46.0 C, SoC ?, battery 40.0 C\n"
            + &row(122.0, 1100, 10.4, "atomic", "")
            + &row(135.7, 1234, 13.7, "DIRTYFB", "");
        let windows = windows(&["motion", "89", "103", "static", "103", "128"].map(String::from)).unwrap();
        let annotated = report(&log, &windows).unwrap();
        for expected in [
            "1400 confirmed completions / 10.2 reported s (1 windows) = 137.25 FPS",
            "1100 confirmed completions / 10.4 reported s (1 windows) = 105.77 FPS",
            "p95 12.0 ms / p99 16.0 ms",
            "case peak 46.0 C (2 samples)",
            "battery peak 40.0 C (2 samples)",
            "SoC peak 92.0 C (1 samples)",
            "Ignored 1 legacy",
        ] {
            assert!(annotated.contains(expected), "{expected}\n{annotated}");
        }
        let mixed = report(&log, &[Window { label: "mixed".into(), range: None }]).unwrap();
        assert!(mixed.contains("3100 confirmed completions / 32.2 reported s (3 windows) = 96.27 FPS"));
        assert!(mixed.contains("not sustained-motion FPS"));
    }

    #[test]
    fn apps_dwell_defaults_to_four_seconds_and_overrides_are_apps_only() {
        assert_eq!(Phase::Apps.app_dwell_ms(None).unwrap(), 4_000);
        assert_eq!(Phase::Apps.app_dwell_ms(Some(6_000)).unwrap(), 6_000);
        assert!(Phase::Safari.app_dwell_ms(Some(6_000)).is_err());
    }

    #[test]
    fn apps_dwell_bounds_are_enforced_by_the_cli() {
        use clap::Parser as _;

        #[derive(clap::Parser)]
        struct Cli {
            #[command(subcommand)]
            command: Command,
        }

        for (ms, valid) in [("1499", false), ("1500", true), ("10000", true), ("10001", false)] {
            let parsed =
                Cli::try_parse_from(["benchmark", "run", "out", "apps", "10", "20", "30", "40", "--app-dwell-ms", ms]);
            assert_eq!(parsed.is_ok(), valid, "dwell {ms}");
            if let Ok(Cli { command: Command::Run { app_dwell_ms, .. } }) = parsed {
                assert_eq!(app_dwell_ms, Some(ms.parse::<u64>().unwrap()));
            }
        }
    }

    #[test]
    fn workload_is_bounded_and_preserves_the_log_prefix() {
        assert!(Phase::Safari.check(&[99.0, 1.0], false).is_ok());
        assert!(Phase::Safari.check(&[99.0, 1.0], true).is_err());
        assert!(Phase::Safari.check(&[f64::NAN, 1.0], false).is_err());
        assert!(temperature("400\r\n", 400).is_ok());
        assert!(temperature("401", 400).is_err());
        assert!(temperature("400.0", 400).is_err());
        assert!(temperature("381", 380).is_err());
        assert!(windows(&["a", "0", "10", "b", "2", "4"].map(String::from)).is_err());
        let before = "[ 100.000] I ready\n";
        let after = "[ 100.000] I ready\n[ 140.000] I next\n";
        assert_eq!(window_for_phase(Phase::Idle, before, after).unwrap().range, Some((112.0, 128.0)));
        assert!(window_for_phase(Phase::Idle, before, "[ 140.000] I newer\n").is_err());
    }

    /// Lines of an S25 Ultra session (out/session-logs/baseline-20261209/xnuhost.log), in their order there. The
    /// motion clauses of the 2103.280 and 2113.396 lines are made up (that runtime predates them).
    const S25U: &str = "\
[  2036.152] xnuhost I frame: 10 s: 1 guest frames (0.1/s), 0 of them under 0.5 s apart; ms p50/p95/max: interval -; flush -> the next frame's first GPU submission (the render server's CPU and its waits) -; first submission -> flush 6.8/6.8/6.8, of it GPU (submission -> retired, 1 fences) 6.7/6.7/6.7 and retired -> the guest's flush 0.1/0.1/0.1; the helper's answer 0.0/0.0/0.0; touch -> next flush 8589.9/8589.9/34831.3 (1 touches); 0 flushes with no GPU work before them
[  2093.238] xnuhost I frame: 10 s: 248 guest frames (24.7/s), 244 of them under 0.5 s apart; ms p50/p95/max: interval 21.0/167.8/353.9; flush -> the next frame's first GPU submission (the render server's CPU and its waits) 14.7/134.2/404.2; first submission -> flush 3.7/50.3/479.4, of it GPU (submission -> retired, 317 fences) 3.1/12.6/37.3 and retired -> the guest's flush 0.2/4.2/214.4; the helper's answer 0.0/0.0/3.9; touch -> next flush 29.4/206.8/206.8 (16 touches); 19 flushes with no GPU work before them
[  2103.280] xnuhost I frame: 10 s: 354 guest frames (35.3/s), 354 of them under 0.5 s apart; ms p50/p95/max: interval 21.0/117.4/363.8; flush -> the next frame's first GPU submission (the render server's CPU and its waits) 14.7/100.7/291.1; first submission -> flush 3.7/12.6/276.7, of it GPU (submission -> retired, 378 fences) 3.1/7.3/27.8 and retired -> the guest's flush 0.2/3.7/17.0; the helper's answer 0.0/0.0/3.8; touch -> next flush 14.7/67.1/67.6 (30 touches); 19 flushes with no GPU work before them; motion (both neighbours under 100 ms) 330 intervals 16.8/50.3/98.0, over 20 ms 20, over 50 ms 4
[  2104.883] xnuhost I thermal: heavy (was moderate; by case): case 44.4 C, SoC 105.4 C (cpu-1-1-1; 104.2 C the lowest of 3), battery 34.1 C
[  2113.396] xnuhost I frame: 10 s: 345 guest frames (34.5/s), 345 of them under 0.5 s apart; ms p50/p95/max: interval 21.0/100.7/128.2; flush -> the next frame's first GPU submission (the render server's CPU and its waits) 21.0/100.7/126.0; first submission -> flush 2.6/7.3/9.0, of it GPU (submission -> retired, 146 fences) 2.1/6.3/7.9 and retired -> the guest's flush 0.2/1.0/3.0; the helper's answer 0.0/0.0/2.2; 200 flushes with no GPU work before them; motion (both neighbours under 100 ms) 300 intervals 16.8/41.9/128.2, over 20 ms 30, over 50 ms 6
[  2168.631] xnuhost I display: 10 s: 0 frames copied by the helper from guest RAM (its answer: mean 0.0 ms, max 0.0 ms; since 2026-11-23 the helper answers once the frame is in its snapshot, before its post), 0 not answered within 100 ms, 0 flushes of xnuhost's own copy; 274 answered at the send (display-ack=send), the helper's copies confirmed after: mean 4.2 ms, max 13.0 ms
[  2227.961] xnuhost I gpu: 10 s level: frames 458, at the top 201, at mid 195 (mid 1951 us); up +3 down +4; missed at the governor's +2, over budget +3; GPU time at the top 1282 us, the governor's 4986 us (x3.88 of the top's, measured), after a pause 6684 us; frame interval 16464 us; background submissions at the lowest +0 (kept off it: others' work queued, surfaces read, or waited 50 ms +0; ended by others' work +0)
";

    #[test]
    fn report_reads_the_s25_ultra_helper_path() {
        assert_eq!(triple("21.0/167.8/353.9"), Some([21.0, 167.8, 353.9]));
        assert_eq!(triple("-"), None);
        let w = windows(&["idle", "2020", "2040", "motion", "2080", "2114"].map(String::from)).unwrap();
        let r = report(S25U, &w).unwrap();
        let (idle, motion) = r.split_once("motion (").unwrap();
        for expected in [
            "Guest frames 1 / 10.0 s in 1 frame: lines = 0.10 FPS mean",
            "Interval percentiles unavailable",
            "Motion figures unavailable",
            "touch -> next flush",
        ] {
            assert!(idle.contains(expected), "{expected}\n{r}");
        }
        assert!(!idle.contains("Confirmed KMS FPS unavailable"), "{r}");
        for expected in [
            "Guest frames 947 / 30.1 s in 3 frame: lines = 31.49 FPS mean",
            "median window 21.0/117.4/353.9 (each the median of 3 windows), worst window 21.0/167.8/353.9 (ending 2093.238 s)",
            "Stutter windows (interval p95 > 16.67 ms, two 120 Hz refreshes): 3 of 3; severe (p95 > 50 ms): 3",
            "Worst window p95: flush -> next GPU submission 134.2 ms, GPU 12.6 ms, touch -> next flush 206.8 ms",
            "Motion (intervals with both neighbours under 100 ms): 630 intervals; hitches (over 20 ms) 50 = 7.94 per 100; stalls (over 50 ms) 10 = 1.59 per 100; worst window motion p95 50.3 ms",
            "case peak 44.4 C (1 samples)",
            "SoC peak 105.4 C (1 samples)",
        ] {
            assert!(motion.contains(expected), "{expected}\n{r}");
        }
        assert!(!motion.contains("Display helper") && !motion.contains("GPU level"), "{r}");
        let mixed = report(S25U, &windows(&[]).unwrap()).unwrap();
        for expected in [
            "Guest frames 948 / 40.1 s in 4 frame: lines",
            "worst window 21.0/167.8/353.9",
            "touch -> next flush 8589.9 ms",
            "Display helper (1 display: lines): 0 frames copied (answer mean 0.0 ms, max 0.0 ms), 0 not answered in time; 274 answered at the send, copies confirmed after: mean 4.2 ms (weighted by answered frames), max 13.0 ms",
            "GPU level (1 gpu: lines): 458 frames, 43.9% at the top, 42.6% at mid, 13.5% lower; up 3, down 4; missed at the governor's 2, over budget 3",
            "not sustained-motion FPS",
        ] {
            assert!(mixed.contains(expected), "{expected}\n{mixed}");
        }
        assert!(!mixed.contains("KMS"), "{mixed}");
    }

    #[test]
    fn hosts_and_readiness() {
        assert_eq!(Host::of("SM-S928B\n"), Some(Host::S24Ultra));
        assert_eq!(Host::of("SM-S938U1"), Some(Host::S25Ultra));
        assert_eq!(Host::of("SM-S948B"), None);
        let helper = "[ 1981.971] xnuhost I guest ready: first frame with content, 5.8 s and 1 frames after\n";
        assert!(ready(helper, Host::S25Ultra));
        assert!(!ready(helper, Host::S24Ultra));
        let native = format!("[ 10.000] xnuhost I display: KMS atomic modeset 1440x3120@120 ok\n{helper}");
        assert!(ready(&native, Host::S24Ultra));
        assert!(!ready("[ 10.000] xnuhost I display: KMS atomic modeset 1440x3120@120 ok\n", Host::S25Ultra));
    }

    #[test]
    fn stutter_takes_an_icon_and_flicks_then_opens_and_closes() {
        assert!(Phase::Stutter.check(&[84.5, 37.9], false).is_ok());
        assert!(Phase::Stutter.check(&[84.5, 37.9], true).is_err());
        assert!(Phase::Stutter.check(&[84.5], false).is_err());
        assert!(Phase::Stutter.check(&[84.5, 37.9, 50.0, 50.0], false).is_err());
        assert!(Phase::Stutter.check(&[0.5, 37.9], false).is_err());
        let plan = stutter_plan(84.5, 37.9);
        let touches: Vec<&session::Gesture> =
            plan.iter().filter_map(|s| if let Step::Touch(g) = s { Some(g) } else { None }).collect();
        // 4 rounds of 6 flicks and 3 bursts of 4 taps and 4 home swipes
        assert_eq!(touches.len(), 4 * (6 + 3 * 8));
        let taps = touches.iter().filter(|g| **g == &session::Gesture::Tap { x: 84.5, y: 37.9 }).count();
        assert_eq!(taps, 4 * 3 * 4);
        let flick = |x1, x2| session::Gesture::Swipe { x1, y1: 50.0, x2, y2: 50.0, steps: 12, ms: 150 };
        assert_eq!(touches[..6], [&flick(85.0, 15.0), &flick(15.0, 85.0)].repeat(3)[..]);
        assert_eq!(plan.iter().filter(|s| **s == Step::Wait(3000)).count(), 4 * 3);
        assert!(plan.iter().all(|s| match s {
            Step::Nap(ms) => *ms <= 350,
            Step::Wait(ms) => *ms == 3000,
            Step::Touch(_) => true,
        }));
    }
}
