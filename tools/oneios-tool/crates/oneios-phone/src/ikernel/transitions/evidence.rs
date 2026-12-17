//! Offline guest-side evidence. Frame cadence, taps, process launches and control
//! module loading alone cannot establish that an intended screen was visible.

use anyhow::{Context, Result};
use std::io::{BufRead, BufReader};
use std::path::Path;

#[derive(Debug, Eq, PartialEq)]
enum Surface {
    Home,
    App(String),
}

#[derive(Debug, Eq, PartialEq)]
enum Layout {
    Primary(Surface),
    ControlCenter(Surface),
    Returning(String),
    Animation(&'static str),
    Other,
}

// Require a complete main display layout. An embedded app may just be a
// switcher preview. org.oneios.ControlCenter is itself an app, not the overlay.
fn layout(line: &str) -> Option<Layout> {
    let (_, snapshot) = line.split_once("FigCaptureDisplayLayoutMonitor _parseFBSDisplayLayout:]: ")?;
    let (_, snapshot) = snapshot.split_once("Main Display> <FBSDisplayLayout: ")?;
    let (_, snapshot) = snapshot.split_once("; displayIdentity: Main> {")?;
    if !snapshot.contains("backlightState = 2;") || !snapshot.trim_end().ends_with('}') {
        return Some(Layout::Other);
    }
    let Some((_, elements)) = snapshot.split_once("elements = {") else { return Some(Layout::Other) };
    let Some((elements, _)) = elements.rsplit_once("timestamp = ") else { return Some(Layout::Other) };
    let Some(elements) = elements.trim_end().strip_suffix('}') else { return Some(Layout::Other) };
    let mut home = false;
    let mut app = None;
    let mut home_focus = false;
    let mut app_focus = false;
    let mut overlay = false;
    for field in elements.split("<SBSDisplayLayoutElement: ").skip(1) {
        let Some((element, _)) = field.split_once('>') else { return Some(Layout::Other) };
        if !overlay && element.ends_with("; role: overlay") && element.contains("; com.apple.control-center;") {
            overlay = true;
        } else if element.ends_with("; role: primary") {
            let focused = element.contains("; hasKeyboardFocus;");
            if element.contains("; com.apple.springboard.home-screen;") {
                if home || element.contains("; bundleID: ") {
                    return Some(Layout::Other);
                }
                home = true;
                home_focus = focused;
            } else if let Some((_, tail)) = element.split_once("; bundleID: ") {
                let id = tail.split(';').next()?;
                if app.is_some()
                    || tail.contains("; bundleID: ")
                    || !id.contains('.')
                    || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
                {
                    return Some(Layout::Other);
                }
                app = Some(id.to_string());
                app_focus = focused;
            } else {
                return Some(Layout::Other);
            }
        } else {
            return Some(Layout::Other);
        }
    }
    // During a Home gesture SpringBoard can report two primary surfaces.
    // A focused outgoing app over Home is only an intermediate observation.
    let primary = match (home, app) {
        (true, Some(id)) if app_focus && !home_focus && !overlay => return Some(Layout::Returning(id)),
        (true, None) => Surface::Home,
        (false, Some(id)) => Surface::App(id),
        _ => return Some(Layout::Other),
    };
    Some(if overlay { Layout::ControlCenter(primary) } else { Layout::Primary(primary) })
}

fn observation(buf: &[u8]) -> Option<(String, Layout)> {
    if buf.get(26..28) != Some(b"Z ") {
        return None;
    }
    let line = std::str::from_utf8(buf).ok()?;
    let state = match line
        .trim_end()
        .split_once("[com.apple.ControlCenter:UserInterface] Transitioning presentation state: ")
        .map(|(_, s)| s)
    {
        Some("fromState=presenting, toState=dismissing") => Layout::Animation("opening interrupted"),
        Some("fromState=dismissing, toState=presenting") => Layout::Animation("closing interrupted"),
        Some("fromState=presenting, toState=presented") => Layout::Animation("opening completed"),
        Some("fromState=dismissing, toState=dismissed") => Layout::Animation("closing completed"),
        _ => layout(line)?,
    };
    let stamp = line.get(..26)?;
    let valid =
        stamp
            .bytes()
            .zip(b"0000-00-00 00:00:00.000000")
            .all(|(c, &mask)| if mask == b'0' { c.is_ascii_digit() } else { c == mask });
    valid.then(|| (stamp.to_string(), state))
}

fn timeline(mut log: impl BufRead) -> Result<Vec<(String, Layout)>> {
    let mut rows = Vec::new();
    let mut buf = Vec::new();
    while log.read_until(b'\n', &mut buf)? > 0 {
        // Unified log chunks can be out of timestamp order. Skip unrelated
        // records including binary payloads without retaining the full log.
        if let Some(observation) = observation(&buf) {
            rows.push(observation);
        }
        buf.clear();
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows.dedup_by(|a, b| a.1 == b.1 && (!matches!(a.1, Layout::Animation(_)) || a.0 == b.0));
    Ok(rows)
}

fn cycles(events: &[(String, Layout)]) -> (usize, usize) {
    use Layout::{ControlCenter, Primary, Returning};
    use Surface::{App, Home};
    let mut apps = 0;
    let mut cc = 0;
    for (i, window) in events.windows(3).enumerate() {
        match (&window[0].1, &window[1].1, &window[2].1) {
            (Primary(Home), Primary(App(_)), Primary(Home)) => apps += 1,
            (Primary(Home), Primary(App(id)), Returning(outgoing))
                if id == outgoing && matches!(events.get(i + 3), Some((_, Primary(Home)))) =>
            {
                apps += 1
            }
            (Primary(a), ControlCenter(b), Primary(c)) if a == b && b == c => cc += 1,
            _ => {}
        }
    }
    (apps, cc)
}

pub(in crate::ikernel) fn report(path: &Path) -> Result<()> {
    let file = if path.is_dir() { path.join("ioslog.txt") } else { path.to_path_buf() };
    let log = std::fs::File::open(&file).with_context(|| format!("reading {}", file.display()))?;
    let mut events = timeline(BufReader::new(log))?;
    for (stamp, event) in &events {
        println!("{stamp}Z  {event:?}");
    }
    events.retain(|(_, event)| !matches!(event, Layout::Animation(_)));
    events.dedup_by(|a, b| a.1 == b.1);
    let (apps, cc) = cycles(&events);
    println!(
        "Guest layout evidence across the entire log (UTC) — Home → app → Home {apps}, Control Center open → return {cc}"
    );
    println!("Compare timestamps and bundle IDs to the run. Layout changes cannot prove animation completion or FPS.");
    if apps == 0 && cc == 0 {
        anyhow::bail!("no complete transition cycles verified by guest main-display layouts");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "com.apple.springboard.home-screen; role: primary";
    const APP: &str = "sceneID:example; bundleID: org.oneios.ControlCenter; role: primary";
    const CC: &str = "com.apple.control-center; role: overlay";

    fn row(sec: u8, items: &[&str]) -> String {
        let elements = items.iter().map(|v| format!("<SBSDisplayLayoutElement: 0xa; {v}>; ")).collect::<String>();
        format!(
            "2026-01-02 03:04:{sec:02}.000000Z ?[123] Default -[FigCaptureDisplayLayoutMonitor _parseFBSDisplayLayout:]: <FigCaptureDisplayLayoutMonitor: 0x1 Main Display> <FBSDisplayLayout: 0x2; displayIdentity: Main> {{ backlightState = 2; elements = {{ {elements} }} timestamp = now;}}\n"
        )
    }

    #[test]
    fn reversal_is_not_a_completed_presentation() {
        let line = b"2026-12-15 07:54:07.312483Z ?[28] Default [com.apple.ControlCenter:UserInterface] Transitioning presentation state: fromState=presenting, toState=dismissing\n";
        assert_eq!(observation(line).unwrap().1, Layout::Animation("opening interrupted"));
    }

    #[test]
    fn guest_layouts_sort_dedupe_and_require_round_trips() {
        let data =
            [row(1, &[HOME]), row(3, &[APP]), row(2, &[APP]), row(4, &[HOME]), row(5, &[HOME, CC]), row(6, &[HOME])]
                .concat();
        let rows = timeline(data.as_bytes()).unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(cycles(&rows), (1, 1));
    }

    #[test]
    fn focused_outgoing_app_must_match_and_finish_at_home() {
        let focused = "bundleID: org.oneios.ControlCenter; hasKeyboardFocus; role: primary";
        let begin = [row(1, &[HOME]), row(2, &[APP])].concat();
        let returning = row(3, &[HOME, focused]);
        let end = row(4, &[HOME]);
        let count = |s: String| cycles(&timeline(s.as_bytes()).unwrap());
        assert_eq!(count(format!("{begin}{returning}{end}")), (1, 0));
        assert_eq!(count(format!("{begin}{returning}")), (0, 0));
        assert_eq!(count(format!("{returning}{end}")), (0, 0));
        for invalid in [
            row(3, &[HOME, APP]),
            row(3, &[HOME, "bundleID: org.other; hasKeyboardFocus; role: primary"]),
            row(3, &[HOME, focused, CC]),
            row(3, &[HOME, focused, focused]),
            row(3, &[HOME, HOME, focused]),
        ] {
            assert_eq!(count(format!("{begin}{invalid}{end}")), (0, 0));
        }
    }

    #[test]
    fn guest_layouts_reject_ambiguous_or_interrupted_cycles() {
        let data = [
            row(1, &[HOME]),
            row(2, &[APP]),
            row(3, &["com.apple.lock-screen; role: fullScreenModal"]),
            row(4, &[HOME]),
            row(5, &[HOME, CC]),
            row(6, &[APP]),
            row(7, &[HOME, "bundleID: org.example; role: embedded"]),
            row(8, &[HOME]),
        ]
        .concat();
        assert_eq!(cycles(&timeline(data.as_bytes()).unwrap()), (0, 0));
        assert_eq!(layout(&row(1, &[APP]).replace("Main>", "External>")), None);
        assert_eq!(layout("Control Center Dismissed"), None);
        assert_eq!(layout(&row(1, &[HOME]).replace("State = 2", "State = 0")), Some(Layout::Other));
    }
}
