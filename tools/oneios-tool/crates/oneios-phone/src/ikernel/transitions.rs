//! Score a fixed window per physical gesture. Never substitute an idle frame rate
//! for missing input or use KMS commits as evidence that an app became visible.
pub(super) mod evidence;

use super::{bench_snapshot, log_position, pace, pack_evdev_octal, Adb, BENCH_LOG};
use anyhow::{ensure, Context, Result};
use std::{
    io::{Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum Scenario {
    Apps,
    ControlCenter,
}

#[derive(clap::Args, Debug, Clone)]
pub struct Options {
    #[arg(value_enum)]
    scenario: Scenario,
    /// Home icon center in raw X,Y (0..4095). Repeat to alternate visible apps.
    #[arg(long,value_parser=icon)]
    icon: Vec<(i32, i32)>,
    /// Number of open and close pairs.
    #[arg(long,default_value_t=6,value_parser=clap::value_parser!(u32).range(1..=30))]
    cycles: u32,
    /// Time from one touch-down to the next. The first 600 ms are scored.
    #[arg(long,default_value_t=850,value_parser=clap::value_parser!(u64).range(650..=3000))]
    period_ms: u64,
    /// Swipe up from the lock screen before beginning.
    #[arg(long)]
    unlock: bool,
    /// Save the complete native session log.
    #[arg(long)]
    save: Option<PathBuf>,
}

fn icon(s: &str) -> Result<(i32, i32), String> {
    let parse = |n: &str| n.parse::<i32>().ok().filter(|x| (0..=4095).contains(x)).ok_or("expected 0..4095");
    let (x, y) = s.split_once(',').ok_or("expected X,Y")?;
    Ok((parse(x)?, parse(y)?))
}

#[derive(Clone, Copy, Debug)]
struct Gesture {
    name: &'static str,
    x: i32,
    y: i32,
    end: i32,
}
const HOME: Gesture = Gesture { name: "Home", x: 2048, y: 4080, end: 1120 };
const OPEN: Gesture = Gesture { name: "CC open", x: 3690, y: 16, end: 2740 };
const CLOSE: Gesture = Gesture { name: "CC close", ..HOME };

fn gestures(opts: &Options) -> Result<Vec<Gesture>> {
    ensure!(
        matches!(opts.scenario, Scenario::Apps) == !opts.icon.is_empty(),
        "apps requires --icon X,Y and control-center takes no icons"
    );
    let mut list = Vec::new();
    for i in 0..opts.cycles as usize {
        match opts.scenario {
            Scenario::Apps => {
                let (x, y) = opts.icon[i % opts.icon.len()];
                list.extend([Gesture { name: "launch", x, y, end: y }, HOME]);
            }
            Scenario::ControlCenter => list.extend([OPEN, CLOSE]),
        }
    }
    Ok(list)
}

fn send(w: &mut impl Write, events: &[(u16, u16, i32)]) -> Result<()> {
    let mut line = String::new();
    for &(kind, code, value) in events {
        line.push_str(&pack_evdev_octal(kind, code, value));
    }
    line.push_str(&pack_evdev_octal(0, 0, 0));
    writeln!(w, "{line}")?;
    w.flush()?;
    Ok(())
}

fn perform(w: &mut impl Write, g: Gesture, id: i32) -> Result<Instant> {
    let start = Instant::now();
    send(w, &[(3, 47, 0), (3, 57, id), (3, 53, g.x), (3, 54, g.y), (3, 48, 8), (1, 330, 1), (1, 325, 1)])?;
    if g.end == g.y {
        pace(start + Duration::from_millis(58));
    } else {
        let mut at = Instant::now();
        for i in 1..=20 {
            at += Duration::from_nanos(8_333_333);
            pace(at);
            send(w, &[(3, 54, g.y + (g.end - g.y) * i / 20)])?;
            if at.elapsed() > Duration::from_millis(4) {
                at = Instant::now();
            }
        }
    }
    send(w, &[(3, 57, -1), (1, 330, 0), (1, 325, 0)])?;
    Ok(start)
}

const WINDOW: u64 = 600_000;
fn trace(line: &str, times: &mut Vec<u64>) -> Result<()> {
    let Some((_, batch)) = line.split_once("the scanout: KMS us ") else { return Ok(()) };
    let (base, deltas) = batch.split_once(" +").unwrap_or((batch, ""));
    let mut t = base.parse::<u64>()?;
    times.push(t);
    if !deltas.is_empty() {
        for delta in deltas.split(',') {
            t = t.checked_add(delta.parse()?).context("KMS time overflow")?;
            times.push(t);
        }
    }
    Ok(())
}

#[derive(Default, Debug)]
struct Score {
    frames: usize,
    late: usize,
    long: usize,
    max: u64,
}
fn score(times: &[u64], start: u64) -> Result<Score> {
    let end = start.checked_add(WINDOW).context("time overflow")?;
    let lo = times.partition_point(|t| *t < start);
    let hi = times.partition_point(|t| *t < end);
    ensure!(lo > 0 && hi < times.len(), "KMS trace does not cover this gesture");
    let mut s = Score { frames: hi - lo, ..Default::default() };
    for pair in times[lo - 1..=hi].windows(2) {
        // Clip gaps at both edges, including a fully stalled transition.
        let gap = pair[1].min(end) - pair[0].max(start);
        s.max = s.max.max(gap);
        s.late += usize::from(gap > 12500);
        s.long += usize::from(gap > 20000);
    }
    Ok(s)
}

fn summarize(log: &str, actions: &[Gesture]) -> Result<()> {
    let mut times = Vec::new();
    let mut starts = Vec::new();
    let mut samples = Vec::new();
    for line in log.lines() {
        trace(line, &mut times)?;
        if let Some((_, s)) = line.split_once("ikernel: transition ") {
            let (n, us) = s.split_once(" down-us ").context("bad gesture marker")?;
            ensure!(n.parse::<usize>()? == starts.len(), "missing or repeated touch marker");
            starts.push(us.parse::<u64>()?);
        }
        if let Some((_, sample)) = line.split_once("thermal: sample-ms ") {
            samples.push(sample);
        }
    }
    ensure!(starts.len() == actions.len(), "received {} of {} gesture markers", starts.len(), actions.len());
    ensure!(starts.windows(2).all(|w| w[1].saturating_sub(w[0]) >= WINDOW), "gestures overlapped");
    times.sort_unstable();
    times.dedup();
    let mut totals = [Score::default(), Score::default()];
    for (i, (&start, g)) in starts.iter().zip(actions).enumerate() {
        let s = score(&times, start).with_context(|| format!("{} {}", i / 2 + 1, g.name))?;
        println!(
            "cycle {} {} ({},{}) {} us: {} commits, {:.2} FPS, {} >12.5ms, {} >20ms, max {:.3} ms",
            i / 2 + 1,
            g.name,
            g.x,
            g.y,
            start,
            s.frames,
            s.frames as f64 / 0.6,
            s.late,
            s.long,
            s.max as f64 / 1000.
        );
        let a = &mut totals[i % 2];
        a.frames += s.frames;
        a.late += s.late;
        a.long += s.long;
        a.max = a.max.max(s.max);
    }
    for (g, s) in actions.iter().zip(totals) {
        println!(
            "{} mean {:.2} FPS, {} >12.5ms, {} >20ms, max {:.3} ms",
            g.name,
            s.frames as f64 / (0.3 * actions.len() as f64),
            s.late,
            s.long,
            s.max as f64 / 1000.
        );
    }
    if samples.is_empty() {
        println!("thermal samples unavailable in this short capture");
    }
    for sample in samples {
        println!("thermal sample-ms {sample}");
    }
    println!("KMS measures display commits. Check guest visibility with transition-evidence before counting successful cycles.");
    Ok(())
}

// Use the supervisor's existing sensor pass. A stale sample or a missing
// channel must not turn into a zero temperature and authorize another cycle.
fn check_sample(text: &str) -> Result<()> {
    let stamp = text
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix('[')?.split_once(']')?.0.trim().parse::<f64>().ok())
        .context("missing session clock")?;
    let sample = text
        .lines()
        .rev()
        .find_map(|line| line.split_once("thermal: sample-ms ").map(|(_, s)| s))
        .context("missing thermal sample")?;
    let (ms, temps) = sample.split_once(" case ").context("missing sample time")?;
    let age = stamp - ms.parse::<u64>()? as f64 / 1000.;
    ensure!((-0.01..=12.).contains(&age), "stale thermal reading ({age:.1} s)");
    let (skin, soc) = temps.split_once(" soc ").context("missing thermal channels")?;
    let temp = |v: &str| -> Result<f64> { Ok(v.strip_suffix(" C").context("missing temperature")?.parse()?) };
    ensure!(temp(skin)? < 42. && temp(soc)? < 95., "thermal stop at {temps}");
    Ok(())
}

fn check_cycle(adb: &Adb) -> Result<()> {
    let text = adb.root_ok(
        &format!("tail -c 262144 {BENCH_LOG} | grep -E 'thermal: sample-ms |the scanout: KMS us ' | tail -n 32\n"),
        "checking thermal headroom",
    )?;
    check_sample(&text)
}

pub(super) fn run(adb: &Adb, opts: Options) -> Result<()> {
    let actions = gestures(&opts)?;
    ensure!(adb.session_open()?, "a running native session is required");
    let position = format!("stat -c \"%i %s\" {BENCH_LOG}");
    let probe=adb.root_ok(&format!(r#"set -e
grep -q 'ikernel: scanout: first flip committed' {BENCH_LOG}
grep -q 'the scanout: KMS us ' {BENCH_LOG}
for n in /sys/class/input/event*; do
 if grep -q 'sec_touchscreen' "$n/device/name" && grep -Fq "/dev/input/${{n##*/}} \"sec_touchscreen\" touch (x 0..4095, y 0..4095)" {BENCH_LOG}; then
   echo "/dev/input/${{n##*/}}"; exit 0
 fi
done
exit 1
"#),"checking live scanout timing and touch axes")?;
    let dev = probe.trim();
    ensure!(
        dev.strip_prefix("/dev/input/event").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
        "invalid touchscreen node"
    );
    let start =
        adb.root_ok(&format!("{position} && date -u +%Y-%m-%dT%H:%M:%S.%NZ\n"), "reading transition log boundary")?;
    let (header, utc) = start.trim().split_once('\n').context("missing phone time")?;
    let boundary = log_position(header)?;
    check_cycle(adb)?;
    println!("capture begins {utc}");
    let remote=format!("su -c 'p=$(cat /data/local/tmp/oneios/session/xnuhost.pid) || exit 1; exec 3>{dev} || exit 2; printf ready; while IFS= read -r f; do [ -d /proc/$p ] || exit 3; print -nu3 \"$f\" || exit 4; done'");
    let mut child = Command::new("adb")
        .args(["-s", &adb.serial, "shell", &remote])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut sent = 0;
    let mut stopped = None;
    let result = (|| -> Result<()> {
        let mut w = child.stdin.take().context("missing injector pipe")?;
        // Exclude adb and su startup from the first gesture's pacing interval.
        let mut ready = [0; 5];
        child.stdout.as_mut().context("missing injector handshake")?.read_exact(&mut ready)?;
        ensure!(&ready == b"ready", "touch injector failed to start");
        if opts.unlock {
            let t = perform(&mut w, HOME, 4241)?;
            pace(t + Duration::from_millis(1550));
        }
        for (i, &g) in actions.iter().enumerate() {
            let t = perform(&mut w, g, 31000 + i as i32)?;
            sent += 1;
            if sent % 2 == 0 && sent < actions.len() {
                pace(t + Duration::from_micros(WINDOW));
                if let Err(e) = check_cycle(adb) {
                    stopped = Some(e);
                    break;
                }
            }
            pace(t + Duration::from_millis(opts.period_ms));
        }
        Ok(())
    })();
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "touch injector exited with {status}");
    // Include the final partial second of RELEASED timestamps in the capture.
    pace(Instant::now() + Duration::from_millis(1300));
    let snap = adb.exec_out(&adb.root_cmd(&format!("{position} && cat {BENCH_LOG}")))?.wait_with_output()?;
    ensure!(snap.status.success(), "transition log read failed");
    let (all, recent) = bench_snapshot(boundary, &snap.stdout)?;
    if let Some(path) = opts.save {
        std::fs::write(path, all)?;
    }
    if let Some(previous) = String::from_utf8_lossy(&all[..boundary.1])
        .lines()
        .rev()
        .find_map(|l| l.split_once("thermal: sample-ms ").map(|(_, v)| v))
    {
        println!("pre-run thermal sample-ms {previous}");
    }
    if let Some(reason) = &stopped {
        eprintln!("Stopped after {} cycles: {reason}", sent / 2);
    }
    summarize(&String::from_utf8_lossy(recent), &actions[..sent])?;
    if let Some(reason) = stopped {
        return Err(reason);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_hot_or_unavailable_channels() {
        let sample="[123.001] xnuhost I thermal: sample-ms 123000 case 39.1 C soc 75.0 C\n[127.992] xnuhost I gpu-host: the scanout: KMS us 127991000";
        assert!(check_sample(sample).is_ok());
        for (old, new) in [("39.1", "42.0"), ("75.0", "95.0"), ("75.0 C", "-"), ("127.992", "141.0")] {
            assert!(check_sample(&sample.replace(old, new)).is_err());
        }
        assert!(check_sample("").is_err());
    }
    #[test]
    fn parse_multiple_icons() {
        use clap::Parser;
        #[derive(Parser)]
        struct Args {
            #[command(flatten)]
            opts: Options,
        }
        let args = Args::try_parse_from(["t", "apps", "--icon", "250,500", "--icon", "750,450"]).unwrap();
        assert_eq!(args.opts.icon, [(250, 500), (750, 450)]);
    }
    #[test]
    fn bounded_windows_count_edge_stalls_and_variable_intervals() {
        let mut t = Vec::new();
        trace("the scanout: KMS us 900000 +120000,8333,8334,589000", &mut t).unwrap();
        let s = score(&t, 1_000_000).unwrap();
        assert_eq!((s.frames, s.late, s.long, s.max), (3, 2, 1, 563333));
        assert!(score(&t, 900000).is_err());
        assert_eq!(score(&[1, 990000], 100).unwrap().max, WINDOW);
        let steady: Vec<_> = (0..80).map(|i| i * 1_000_000 / 120).collect();
        let s = score(&steady, 10000).unwrap();
        assert_eq!((s.frames, s.late, s.max), (72, 0, 8334));
    }
    #[test]
    fn app_rotation_and_markers() {
        let opts = Options {
            scenario: Scenario::Apps,
            icon: vec![(1, 2), (3, 4)],
            cycles: 3,
            period_ms: 850,
            unlock: false,
            save: None,
        };
        let a = gestures(&opts).unwrap();
        assert_eq!((a[0].x, a[2].x, a[4].x), (1, 3, 1));
        assert!(icon("9000,50").is_err());
        assert!(summarize("ikernel: transition 1 down-us 1000", &a).is_err());
        assert!(summarize("", &a).is_err());
    }
}
