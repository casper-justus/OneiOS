//! Structured session telemetry extracted from a redacted `xnuhost-session.log` for app reports:
//! FPS history (native scanout flips or hosted display flushes), temperature and battery discharge history
//! (`thermal: N s: host CPU ...; battery T C, Discharging -X mA, case C C, SoC S C`), thermal
//! level transitions (`thermal: <level> (was ...)`), and kernel/host fault counts via
//! [`crate::app_summary::summarize_text`]. Output is compact, capped (at most 300 samples per
//! series), and contains no personal or hardware identifiers.

use crate::app_summary;
use crate::parse::{self, boots, Src};
use crate::summary::{part_of, PARTS};
use serde_json::{json, Value};
use std::path::Path;

const MAX_SAMPLES: usize = 300;

#[derive(Clone, Debug, PartialEq)]
pub struct FpsPoint {
    pub t: u64,
    pub fps: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TempPoint {
    pub t: u64,
    pub soc_c: Option<f64>,
    pub case_c: Option<f64>,
    pub bat_c: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BatteryPoint {
    pub t: u64,
    pub ma: Option<i64>,
    pub state: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Telemetry {
    pub runtime_engine: Option<RuntimeEngine>,
    pub duration_s: u64,
    pub fps_samples: Vec<FpsPoint>,
    pub temp_samples: Vec<TempPoint>,
    pub battery_samples: Vec<BatteryPoint>,
    pub peak_level: Option<String>,
    pub panics: usize,
    pub kernel_faults: usize,
    pub host_call_faults: usize,
    pub host_thread_faults: usize,
    pub jetsam: usize,
    pub crashes: usize,
    pub exit_reason: Option<String>,
    pub first_panic: Option<String>,
    /// Subsystems that ran with no detected error lines in the last boot.
    pub worked: Vec<String>,
    /// Subsystems that logged an error/failure line: `(subsystem, first_problem_line)`.
    pub failed: Vec<(String, String)>,
    /// PII-free allow-listed lines from `$STAGE/config/xnuhost.conf`.
    pub config: Vec<String>,
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn native_scanout(line: &str) -> Option<f64> {
    let (frames, tail) = line.strip_prefix("ikernel: scanout: ")?.split_once(" frames flipped (")?;
    let (_, window) = tail.rsplit_once(") in ")?;
    let frames = frames.parse::<u64>().ok()?;
    let secs = window.strip_suffix(" s")?.parse::<f64>().ok()?;
    (secs.is_finite() && secs > 0.0).then(|| round1(frames as f64 / secs))
}

fn downsample<T: Clone>(items: &[T], max: usize) -> Vec<T> {
    if items.len() <= max || max == 0 {
        return items.to_vec();
    }
    let last = items.len() - 1;
    (0..max).map(|i| items[(i * last) / (max - 1)].clone()).collect()
}

fn parse_number_after(text: &str, needle: &str) -> Option<f64> {
    let idx = text.find(needle)?;
    let rest = text[idx + needle.len()..].trim_start();
    let end = rest.bytes().take_while(|b| b.is_ascii_digit() || *b == b'.' || *b == b'-' || *b == b'+').count();
    if end == 0 {
        return None;
    }
    rest[..end].parse::<f64>().ok().filter(|v| v.is_finite())
}

fn thermal_rank(level: &str) -> u8 {
    match level {
        "nominal" => 0,
        "fair" | "moderate" => 1,
        "serious" | "heavy" => 2,
        "critical" | "trapping" | "sleeping" => 3,
        _ => 0,
    }
}

const TRACKED_SUBSYSTEMS: &[&str] = &[
    "thermal",
    "display",
    "gpu",
    "input",
    "brightness",
    "haptics",
    "battery",
    "bluetooth",
    "wifi",
    "audio",
    "camera",
    "encoder",
    "usb",
];

fn looks_like_problem(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    if low.contains("0 failed") || low.contains("0 errors") || low.contains("refused 0") {
        return false;
    }
    ["failed", "error", "timed out", "timeout", "panic", "fault", "crash", "unavailable", "broken", "refused"]
        .iter()
        .any(|w| low.contains(w))
}

fn is_sensitive_config_key(key: &str) -> bool {
    let low = key.trim().to_ascii_lowercase();
    [
        "identity",
        "serial",
        "imei",
        "meid",
        "iccid",
        "imsi",
        "mac",
        "udid",
        "ecid",
        "mlb",
        "token",
        "secret",
        "pass",
        "key",
        "email",
        "phone",
        "account",
        "apple",
        "ssid",
        "psk",
        "wifi-pass",
    ]
    .iter()
    .any(|w| low.contains(w))
}

/// Read `$STAGE/config/xnuhost.conf`, keeping only non-sensitive settings and passing them through `engine`.
pub fn redacted_config_lines(stage: &str, engine: &mut crate::redact::Engine) -> Vec<String> {
    let path = Path::new(stage).join("config/xnuhost.conf");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, _)) = trimmed.split_once('=') else {
            continue;
        };
        if is_sensitive_config_key(k) {
            continue;
        }
        let (clean, _, _) = engine.redact(trimmed);
        let capped: String = clean.chars().take(120).collect();
        out.push(capped);
        if out.len() >= 64 {
            break;
        }
    }
    out
}

/// Extract structured telemetry from the last boot in a redacted `xnuhost-session.log`.
pub fn extract(text: &str) -> Telemetry {
    let log = parse::parse("xnuhost-session.log", text.as_bytes());
    extract_log(text, &log)
}

fn extract_log(text: &str, log: &parse::Log) -> Telemetry {
    let boot_list = boots(log);
    let Some(last_boot) = boot_list.last() else {
        return Telemetry::default();
    };
    let start_t = last_boot.start_time.unwrap_or(0.0);
    let records = &log.recs[last_boot.first..last_boot.end];
    let end_t = records.iter().rev().find_map(|r| r.time).unwrap_or(start_t);
    let duration_s = (end_t - start_t).max(0.0).round() as u64;

    let mut fps_samples = Vec::new();
    let mut scanout_fps = Vec::new();
    let mut temp_samples = Vec::new();
    let mut battery_samples = Vec::new();
    let mut peak_level: Option<String> = None;
    let mut kernel_faults = 0usize;
    let mut host_call_faults = 0;
    let mut host_thread_faults = 0;
    let mut jetsam = 0usize;
    let mut part_seen = vec![false; PARTS.len()];
    let mut part_problem: Vec<Option<String>> = vec![None; PARTS.len()];

    for r in records {
        let rel_t = (r.time.unwrap_or(start_t) - start_t).max(0.0).round() as u64;
        let line = r.text.as_str();
        if let Some(pidx) = part_of(r) {
            part_seen[pidx] = true;
            if part_problem[pidx].is_none() && (matches!(r.src, Src::Host('E')) || looks_like_problem(line)) {
                part_problem[pidx] = Some(line.chars().take(160).collect());
            }
        }
        let fault = match r.src {
            Src::Host(_) => line.strip_prefix("!! ").unwrap_or(line),
            Src::Raw => line.strip_prefix("xnuhost !! ").unwrap_or(""),
            Src::Guest => "",
        };
        if fault.starts_with("kernel fault with no exception upcall") {
            kernel_faults += 1;
        } else if fault.starts_with("fault inside a host call:") {
            host_call_faults += 1;
        } else if fault.starts_with("fault on a host thread:") {
            host_thread_faults += 1;
        }
        match r.src {
            Src::Host(_) => {
                if let Some(fps) = native_scanout(line) {
                    scanout_fps.push(FpsPoint { t: rel_t, fps });
                } else if let Some(rest) = line.strip_prefix("display: ") {
                    if let (Some(secs), Some(flushes)) = (
                        rest.split(" s:").next().and_then(|s| s.trim().parse::<f64>().ok()),
                        parse_number_after(rest, ": flushes "),
                    ) {
                        if secs > 0.0 && flushes >= 0.0 {
                            fps_samples.push(FpsPoint { t: rel_t, fps: round1(flushes / secs) });
                        }
                    }
                } else if let Some(rest) =
                    line.strip_prefix("ikernel: thermal: ").or_else(|| line.strip_prefix("thermal: "))
                {
                    let level = rest.split_once(" (was ").map(|(level, _)| level).or_else(|| {
                        let (_, transition) = rest.strip_prefix("pressure ")?.split_once(" -> ")?;
                        transition.split_once(" (").map(|(level, _)| level)
                    });
                    if let Some(level) = level {
                        if !level.contains(' ')
                            && peak_level.as_deref().map_or(true, |cur| thermal_rank(level) > thermal_rank(cur))
                        {
                            peak_level = Some(level.to_string());
                        }
                        let soc_c = parse_number_after(rest, "SoC ");
                        let case_c = parse_number_after(rest, "case ");
                        let bat_c = parse_number_after(rest, "battery ");
                        if soc_c.is_some() || case_c.is_some() || bat_c.is_some() {
                            temp_samples.push(TempPoint {
                                t: rel_t,
                                soc_c: soc_c.map(round1),
                                case_c: case_c.map(round1),
                                bat_c: bat_c.map(round1),
                            });
                        }
                    } else if rest.contains(": host CPU ") {
                        let bat_c = parse_number_after(rest, "; battery ");
                        let case_c = parse_number_after(rest, " case ");
                        let soc_c = parse_number_after(rest, ", SoC ");
                        if soc_c.is_some() || case_c.is_some() || bat_c.is_some() {
                            temp_samples.push(TempPoint {
                                t: rel_t,
                                soc_c: soc_c.map(round1),
                                case_c: case_c.map(round1),
                                bat_c: bat_c.map(round1),
                            });
                        }
                        if let Some((_, reading)) = rest.split_once("; battery ") {
                            let reading = reading.split(';').next().unwrap_or(reading);
                            if let Some((_, status)) = reading.split_once(", ") {
                                let status = status.split(',').next().unwrap_or(status);
                                let (state, current) = status.rsplit_once(' ').unwrap_or((status, ""));
                                let (state, ma) = if current == "mA" {
                                    let (state, ma) = state.rsplit_once(' ').unwrap_or((state, ""));
                                    (state, ma.parse::<i64>().ok())
                                } else {
                                    (status, None)
                                };
                                battery_samples.push(BatteryPoint { t: rel_t, ma, state: state.to_owned() });
                            }
                        }
                    }
                }
            }
            Src::Guest => {
                if line.starts_with("memorystatus: killing_highwater_process")
                    || line.starts_with("memorystatus: killing_specific_process")
                    || line.contains("jetsam")
                {
                    jetsam += 1;
                }
            }
            Src::Raw => {}
        }
    }

    let app_sum = app_summary::summarize(
        text.lines().skip(last_boot.first_line - 1).take(last_boot.last_line - last_boot.first_line + 1),
        true,
    );
    let crashes = app_sum.deaths.iter().map(|d| d.count).sum();
    let mut worked = Vec::new();
    let mut failed = Vec::new();
    for (i, part) in PARTS.iter().enumerate() {
        if !TRACKED_SUBSYSTEMS.contains(&part.name) || !part_seen[i] {
            continue;
        }
        if let Some(prob) = &part_problem[i] {
            failed.push((part.name.to_string(), prob.clone()));
        } else {
            worked.push(part.name.to_string());
        }
    }

    Telemetry {
        runtime_engine: runtime_engine(records),
        duration_s,
        fps_samples: if scanout_fps.is_empty() { fps_samples } else { scanout_fps },
        temp_samples,
        battery_samples,
        peak_level,
        panics: app_sum.panics,
        kernel_faults,
        host_call_faults,
        host_thread_faults,
        jetsam,
        crashes,
        exit_reason: Some(app_sum.end.text).filter(|s| !s.is_empty()),
        first_panic: app_sum.panic.map(|p| p.chars().take(240).collect()),
        worked,
        failed,
        config: Vec::new(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeEngine {
    Xnu,
    Gunyah,
    Ikernel,
}

impl RuntimeEngine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Xnu => "xnu",
            Self::Gunyah => "gunyah",
            Self::Ikernel => "ikernel",
        }
    }
}

/// Only runtime-owned boot records identify an engine. Mode and platform-switch settings
/// can select a different value from the engine that really ran this boot.
fn runtime_engine(records: &[parse::Rec]) -> Option<RuntimeEngine> {
    let mut engine = None;
    for r in records.iter().filter(|r| r.src == Src::Host('I')) {
        let line = r.text.as_str();
        let observed = if let Some((_, engine)) =
            line.strip_prefix("versions: runtime ").and_then(|s| s.rsplit_once(", engine "))
        {
            match engine {
                "xnu" => Some(RuntimeEngine::Xnu),
                "gunyah" => Some(RuntimeEngine::Gunyah),
                "ikernel" => Some(RuntimeEngine::Ikernel),
                _ => return None,
            }
        } else if line
            .strip_prefix("cpu0: entering the kernel at 0x")
            .is_some_and(|s| u64::from_str_radix(s, 16).is_ok())
        {
            Some(RuntimeEngine::Xnu)
        } else if line
            .strip_prefix("ikernel: cpus=")
            .and_then(|s| s.split_once(" ram="))
            .is_some_and(|(cpus, _)| cpus.parse::<u32>().is_ok())
            || line.strip_prefix("ikernel: started, pid ").is_some_and(|pid| pid.parse::<u32>().is_ok())
            || native_scanout(line).is_some()
        {
            Some(RuntimeEngine::Ikernel)
        } else {
            None
        };
        if let Some(observed) = observed {
            if engine.is_some_and(|engine| engine != observed) {
                return None;
            }
            engine = Some(observed);
        }
    }
    engine
}

/// Match only the runtime version from the host's versions record, never the rest of the line.
/// Versions are short numeric triples with an optional `v` prefix and one bounded alphanumeric suffix.
fn runtime_version(records: &[parse::Rec]) -> Option<&str> {
    let record = records
        .iter()
        .rev()
        .find_map(|r| matches!(r.src, Src::Host(_)).then(|| r.text.strip_prefix("versions: runtime ")).flatten())?;
    let version = record.split_whitespace().next()?;
    let numeric = version.strip_prefix('v').unwrap_or(version);
    let numeric = if let Some((numeric, tag)) = numeric.split_once('-') {
        if tag.is_empty() || tag.len() > 24 || !tag.bytes().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        numeric
    } else {
        numeric
    };
    let fields: Vec<_> = numeric.split('.').collect();
    (fields.len() == 3 && fields.iter().all(|s| !s.is_empty() && s.len() <= 4 && s.bytes().all(|b| b.is_ascii_digit())))
        .then_some(version)
}

/// Read the version and engine seen in the last boot of a bounded snapshot for the picker.
pub fn session_metadata(text: &str) -> (Option<String>, Option<RuntimeEngine>) {
    let log = parse::parse("xnuhost-session.log", text.as_bytes());
    let Some(boot) = boots(&log).pop() else { return (None, None) };
    let records = &log.recs[boot.first..boot.end];
    (runtime_version(records).map(str::to_owned), runtime_engine(records))
}

/// Serialize only explicit numeric fields, the version and the engine from the same boot. No free text,
/// configuration, failure detail, or hardware identifiers are allowed in performance submissions.
pub fn performance_only(text: &str) -> Option<Value> {
    let log = parse::parse("xnuhost-session.log", text.as_bytes());
    let boot = boots(&log).pop()?;
    let version = runtime_version(&log.recs[boot.first..boot.end])?;
    let mut t = extract_log(text, &log);
    t.fps_samples.retain(|p| (0.0..=1000.0).contains(&p.fps));
    let valid_temp = |val: Option<f64>| val.filter(|v| (-50.0..=180.0).contains(v));
    for point in &mut t.temp_samples {
        point.soc_c = valid_temp(point.soc_c);
        point.case_c = valid_temp(point.case_c);
        point.bat_c = valid_temp(point.bat_c);
    }
    t.temp_samples.retain(|p| p.soc_c.is_some() || p.case_c.is_some() || p.bat_c.is_some());
    t.battery_samples.retain(|p| p.ma.is_some_and(|ma| (-100_000..=100_000).contains(&ma)));
    if t.fps_samples.is_empty() && t.temp_samples.is_empty() && t.battery_samples.is_empty() {
        return None;
    }
    Some(t.metrics_json(Some(version)))
}

impl Telemetry {
    pub fn to_json(&self) -> Value {
        self.metrics_json(None)
    }

    fn metrics_json(&self, performance_version: Option<&str>) -> Value {
        let fps_vals: Vec<f64> = self.fps_samples.iter().map(|p| p.fps).collect();
        let fps_avg =
            if fps_vals.is_empty() { None } else { Some(round1(fps_vals.iter().sum::<f64>() / fps_vals.len() as f64)) };
        let fps_min = fps_vals.iter().copied().reduce(f64::min).map(round1);
        let fps_max = fps_vals.iter().copied().reduce(f64::max).map(round1);
        let fps_ds: Vec<Value> =
            downsample(&self.fps_samples, MAX_SAMPLES).into_iter().map(|p| json!({"t": p.t, "v": p.fps})).collect();

        let soc_vals: Vec<f64> = self.temp_samples.iter().filter_map(|p| p.soc_c).collect();
        let case_vals: Vec<f64> = self.temp_samples.iter().filter_map(|p| p.case_c).collect();
        let bat_vals: Vec<f64> = self.temp_samples.iter().filter_map(|p| p.bat_c).collect();
        let soc_avg =
            if soc_vals.is_empty() { None } else { Some(round1(soc_vals.iter().sum::<f64>() / soc_vals.len() as f64)) };
        let soc_max = soc_vals.iter().copied().reduce(f64::max).map(round1);
        let case_max = case_vals.iter().copied().reduce(f64::max).map(round1);
        let bat_max = bat_vals.iter().copied().reduce(f64::max).map(round1);
        let temp_ds: Vec<Value> = downsample(&self.temp_samples, MAX_SAMPLES)
            .into_iter()
            .map(|p| {
                let mut m = serde_json::Map::new();
                m.insert("t".into(), json!(p.t));
                if let Some(v) = p.soc_c {
                    m.insert("soc".into(), json!(v));
                }
                if let Some(v) = p.case_c {
                    m.insert("case".into(), json!(v));
                }
                if let Some(v) = p.bat_c {
                    m.insert("bat".into(), json!(v));
                }
                Value::Object(m)
            })
            .collect();

        // Discharge current magnitude in mA (positive for discharging).
        let discharge_ma: Vec<i64> = self
            .battery_samples
            .iter()
            .filter_map(|p| {
                let ma = p.ma?;
                if p.state.eq_ignore_ascii_case("Discharging") || ma < 0 {
                    Some(ma.saturating_abs())
                } else {
                    None
                }
            })
            .collect();
        let discharge_avg = if discharge_ma.is_empty() {
            None
        } else {
            Some((discharge_ma.iter().map(|&ma| i128::from(ma)).sum::<i128>() / discharge_ma.len() as i128) as i64)
        };
        let discharge_peak = discharge_ma.iter().copied().max();
        let bat_ds: Vec<Value> = downsample(&self.battery_samples, MAX_SAMPLES)
            .into_iter()
            .map(|p| {
                if performance_version.is_some() {
                    json!({"t": p.t, "ma": p.ma})
                } else {
                    json!({"t": p.t, "ma": p.ma, "state": p.state})
                }
            })
            .collect();

        let mut metrics = json!({
            "duration_s": self.duration_s,
            "fps": {
                "avg": fps_avg,
                "min": fps_min,
                "max": fps_max,
                "samples": fps_ds,
            },
            "temp": {
                "soc_avg_c": soc_avg,
                "soc_max_c": soc_max,
                "case_max_c": case_max,
                "battery_max_c": bat_max,
                "samples": temp_ds,
            },
            "battery": {
                "discharge_avg_ma": discharge_avg,
                "discharge_peak_ma": discharge_peak,
                "samples": bat_ds,
            },
            "faults": {
                "panics": self.panics,
                "kernel_faults": self.kernel_faults,
                "host_faults": self.host_call_faults + self.host_thread_faults,
                "host_call_faults": self.host_call_faults,
                "host_thread_faults": self.host_thread_faults,
                "jetsam": self.jetsam,
                "crashes": self.crashes,
            },
        });
        if let Some(engine) = self.runtime_engine {
            metrics["runtime_engine"] = json!(engine.as_str());
        }
        if let Some(version) = performance_version {
            metrics["runtime_version"] = json!(version);
        } else {
            metrics["temp"]["peak_level"] = json!(self.peak_level);
            metrics["faults"]["exit_reason"] = json!(self.exit_reason);
            metrics["faults"]["first_panic"] = json!(self.first_panic);
            metrics["worked"] = json!(self.worked);
            metrics["failed"] =
                json!(self.failed.iter().map(|(p, msg)| json!({"part": p, "detail": msg})).collect::<Vec<_>>());
            metrics["config"] = json!(self.config);
        }
        metrics
    }

    /// Plain-text summary block appended to `summary.txt` inside the redacted bug-report ZIP.
    pub fn summary_block(&self) -> String {
        let mut s = String::new();
        if !self.worked.is_empty() {
            s.push_str(&format!("worked: {}\n", self.worked.join(", ")));
        }
        if !self.failed.is_empty() {
            s.push_str("failed:\n");
            for (part, detail) in &self.failed {
                s.push_str(&format!("  - {part}: {detail}\n"));
            }
        }
        if !self.config.is_empty() {
            s.push_str("config (redacted, non-identity):\n");
            for line in &self.config {
                s.push_str(&format!("  {line}\n"));
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_report_uses_panel_flips_and_keeps_thermal_pressure_peaks() {
        let log = "\
[0.000] xnuhost I versions: runtime 0.1.83
[10.000] xnuhost I ikernel: scanout: 1102 frames flipped (0 skipped, 0 dropped, 0 ebusy) in 10 s
[10.000] xnuhost I display: 10 s: flushes 1200
[11.000] xnuhost I ikernel: thermal: pressure nominal -> heavy (case 39.5 C, SoC 95.3 C)
[30.000] xnuhost I thermal: 30 s: host CPU 516% of 800 (sys 233%, user 239%, irq 45%), swap in 2 out 0 KiB/s, xnuhost 6%; battery 36.2 C, Full -592 mA; case 45.4 C, SoC 86.5 C (cpu-2-1-1)
[31.000] xnuhost I ikernel: thermal: pressure heavy -> moderate (case 45.1 C, SoC 84.0 C)
";
        let report = performance_only(log).unwrap();
        assert_eq!(report["runtime_engine"], "ikernel");
        assert_eq!(report["fps"]["avg"], 110.2);
        assert_eq!(report["fps"]["samples"].as_array().unwrap().len(), 1);
        assert!(report["temp"].get("peak_level").is_none());
        assert_eq!(extract(log).to_json()["temp"]["peak_level"], "heavy");
        assert_eq!(report["temp"]["soc_max_c"], 95.3);
        assert_eq!(report["temp"]["samples"].as_array().unwrap().len(), 3);
        assert_eq!(report["battery"]["samples"][0]["ma"], -592);
    }

    #[test]
    fn engine_is_taken_from_runtime_evidence_of_the_last_boot() {
        let earlier = "[0] xnuhost I xnuhost: session ABI 1, mode takeover, pid 1\n\
                       [1] xnuhost I cpu0: entering the kernel at 0xfffffe0007004000\n";
        assert_eq!(session_metadata(earlier).1, Some(RuntimeEngine::Xnu));
        let later = "[2] xnuhost I oneios-gunyah: session ABI 1, mode gunyah, pid 2\n\
                     [3] xnuhost I versions: runtime 1.2.4 (git unknown), engine gunyah\n\
                     [4] xnuhost I display: 1 s: flushes 60\n";
        let log = format!("{earlier}{later}");
        assert_eq!(session_metadata(&log), (Some("1.2.4".into()), Some(RuntimeEngine::Gunyah)));
        assert_eq!(performance_only(&log).unwrap()["runtime_engine"], "gunyah");
        for unknown in [
            later.replace(", engine gunyah", ""),
            later.replace("engine gunyah", "engine kvm"),
            later.replace("[3] xnuhost I", "[3] guest"),
            format!("{later}[5] xnuhost I ikernel: started, pid 37\n"),
        ] {
            assert_eq!(session_metadata(&format!("{earlier}{unknown}")).1, None);
        }
        let fake = "engine=ikernel\n[0] guest ikernel: started, pid 42\n[1] xnuhost I gpu-host: ikernel is active\n";
        assert_eq!(session_metadata(fake).1, None);
    }

    #[test]
    fn extracts_fps_temp_battery_and_faults() {
        let log = "\
[   0.000] xnuhost I xnuhost: starting iOS 27
[  30.000] xnuhost I display: 30 s: flushes 1800, copy mean 420 us, max 900 us
[  30.000] xnuhost I thermal: 30 s: host CPU 45% of 800% (sys 10%, user 30%, irq 5%), swap in 0 out 0 KiB/s, xnuhost 200%; battery 38.5 C, Discharging -1200 mA; case 39.2 C, SoC 72.4 C (cpu-0)
[  60.000] xnuhost I display: 30 s: flushes 3600, copy mean 380 us, max 700 us
[  60.000] xnuhost I thermal: fair (was nominal; by SoC): case 41.0 C, SoC 81.5 C (cpu-0), battery 40.1 C
[  65.000] xnuhost I kernel fault with no exception upcall
[  70.000] xnuhost I return: clean return to One UI
xnuhost !! fault inside a host call: signal, address 0x0
xnuhost !! fault on a host thread: signal, address 0x0
";
        let t = extract(log);
        assert_eq!(t.duration_s, 70);
        assert_eq!(t.fps_samples.len(), 2);
        assert_eq!(t.fps_samples[0].fps, 60.0);
        assert_eq!(t.fps_samples[1].fps, 120.0);
        assert_eq!(t.peak_level.as_deref(), Some("fair"));
        assert_eq!(t.kernel_faults, 1);
        let j = t.to_json();
        assert_eq!(j["fps"]["avg"], 90.0);
        assert_eq!(j["temp"]["soc_max_c"], 81.5);
        assert_eq!(j["temp"]["samples"][0]["case"], 39.2);
        assert_eq!(j["battery"]["discharge_avg_ma"], 1200);
        assert_eq!(j["faults"]["kernel_faults"], 1);
        assert_eq!(j["faults"]["host_faults"], 2);
        assert_eq!(j["faults"]["host_call_faults"], 1);
        assert_eq!(j["faults"]["host_thread_faults"], 1);
    }

    #[test]
    fn performance_series_keep_endpoints_and_summarize_all_readings() {
        use std::fmt::Write as _;

        let mut log = String::from("[0] xnuhost I versions: runtime 0.1.81\n");
        for t in 1..=400 {
            let flushes = if t == 100 { 120 } else { 60 };
            writeln!(log, "[{t}] xnuhost I display: 1 s: flushes {flushes}").unwrap();
            writeln!(
                log,
                "[{t}] xnuhost I thermal: 1 s: host CPU 20%; battery -, Not charging -20 mA; case 30 C, SoC 50 C"
            )
            .unwrap();
        }
        let j = performance_only(&log).unwrap();
        for key in ["fps", "temp", "battery"] {
            let samples = j[key]["samples"].as_array().unwrap();
            assert_eq!(samples.len(), 300);
            assert_eq!(samples[0]["t"], 1);
            assert_eq!(samples[299]["t"], 400);
        }
        assert_eq!(j["fps"]["max"], 120.0);
        assert_eq!(j["battery"]["samples"][0]["ma"], -20);
        assert!(j["battery"]["samples"][0].get("state").is_none());
    }

    #[test]
    fn performance_output_uses_last_boot_and_cannot_emit_log_text() {
        let log = "\
[ 0.000] xnuhost I xnuhost: session ABI 1
[ 0.001] guest Darwin Kernel Version old
[ 0.010] xnuhost I versions: runtime 1.2.3 (git old)
[30.000] xnuhost I display: 30 s: flushes 900
[31.000] xnuhost I xnuhost: session ABI 1
[31.001] guest Darwin Kernel Version new
[31.010] xnuhost I versions: runtime 1.2.4-dev (git private-device-name)
[61.000] xnuhost I display: 30 s: flushes 3600
[61.010] xnuhost I thermal: 30 s: host CPU 45%; battery 38.5 C, Discharging -1200 mA, case 39.2 C, SoC 72.4 C
[62.000] xnuhost E display: failed at user@example.net
";
        let metrics = performance_only(log).unwrap();
        assert_eq!(metrics["runtime_version"], "1.2.4-dev");
        assert_eq!(metrics["fps"]["avg"], 120.0);
        assert_eq!(metrics["temp"]["soc_max_c"], 72.4);
        assert_eq!(metrics["battery"]["samples"][0]["ma"], -1200);
        assert!(metrics["battery"]["samples"][0].get("state").is_none());
        for forbidden in
            ["detail", "exit_reason", "first_panic", "failed", "config", "private-device-name", "example.net"]
        {
            assert!(!metrics.to_string().contains(forbidden), "{metrics}");
        }
        assert!(performance_only(&log.replace("1.2.4-dev", "unknown")).is_none());
    }

    #[test]
    fn performance_versions_allow_one_bounded_build_suffix() {
        let log = |version| {
            format!("[0] xnuhost I versions: runtime {version} (git unknown)\n[1] xnuhost I display: 1 s: flushes 60\n")
        };
        for v in ["0.1.83", "0.1.83-dev", "0.1.83-boot24fixes", "v0.1.83-RC1"] {
            assert_eq!(performance_only(&log(v)).unwrap()["runtime_version"], v);
        }
        for v in [
            "unknown",
            "0.1.83-",
            "0.1.83-boot24-fixes",
            "0.1.83-user@example",
            "0.1.83-abcdefghijklmnopqrstuvwxyz",
            "0.1.83/boot24",
            "0.1.83123",
        ] {
            assert!(performance_only(&log(v)).is_none(), "{v}");
        }
    }
}
