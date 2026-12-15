//! Evidence for phone sim esim. Modem transport and eUICC ownership are independent.

use super::RawSections;
use onecell::{props::SimState, Snapshot};

pub(super) fn slots(snap: &Snapshot) -> &'static str {
    let states = &snap.props.sim;
    let expected = match snap.props.multisim.as_deref() {
        Some("dsds" | "dsda") => 2,
        Some("tsts") => 3,
        _ => 1,
    };
    if states.contains(&SimState::Ready) {
        "ready"
    } else if states.iter().any(|s| matches!(s, SimState::Locked(_))) {
        "locked"
    } else if states.iter().any(|s| matches!(s, SimState::Error(_))) {
        "error"
    } else if states.len() >= expected.max(snap.subs.modems.unwrap_or(0) as usize)
        && snap.registry.slots.iter().all(|slot| (slot.phone_id as usize) < states.len())
        && states.iter().all(|s| *s == SimState::Absent)
    {
        "absent"
    } else {
        "unknown"
    }
}

// Read the PID on both sides of the bounded log extract. No new radio requests.
pub(super) fn session_script(stage: &str) -> String {
    format!(
        r#"read -r p < {stage}/session/xnuhost.pid || exit 0
grep -E 'xnuhost I (xnuhost: session ABI |baseband: native QMUX1 startup NAS |ikernel: baseband: (modem session |CommCenter using |client #|guest QMUX |rx iface=|interface close iface=|host state: link |platform ResetModem|native QMUX/QRTR session closed|all guest clients disconnected|stopped |radio power requested -> low-power))' {stage}/session/xnuhost.log 2>/dev/null | tail -n 256
read -r current < {stage}/session/xnuhost.pid && [ "$p" = "$current" ] && echo "pid=$p"
"#
    )
}

#[derive(Default)]
struct Channel {
    open: bool,
    tx: bool,
    rx: bool,
    delivered: bool,
}

fn positive(n: &str) -> bool {
    n.parse::<u64>().is_ok_and(|v| v > 0)
}

// Worker totals span channels and reconnects. Count only the event direction of each record.
fn guest_qmux(log: &str) -> &'static str {
    let Some((_, session)) = log.rsplit_once(" xnuhost I xnuhost: session ABI ") else { return "unknown" };
    let mut records = session.lines();
    let Some(pid) = records.next_back().and_then(|l| l.strip_prefix("pid=")).filter(|p| positive(p)) else {
        return "unknown";
    };
    if records.next() != Some(format!("1, mode takeover, pid {pid}").as_str()) {
        return "unknown";
    }
    let mut state = "unknown";
    let mut nas = false;
    let mut live = false;
    let mut channels = [Channel::default(), Channel::default()];
    for line in records {
        let Some((_, msg)) = line.split_once(" xnuhost I ") else { continue };
        if msg == "ikernel: baseband: modem session active (QRTR/QMUX)" {
            channels = [Channel::default(), Channel::default()];
            nas = false;
            live = false;
            state = "unverified";
        } else if msg.starts_with("ikernel: baseband: platform ResetModem")
            || msg.starts_with("ikernel: baseband: host state: link 0")
            || msg.starts_with("ikernel: baseband: all guest clients disconnected")
            || msg.starts_with("ikernel: baseband: native QMUX/QRTR session closed")
            || msg.starts_with("ikernel: baseband: stopped ")
            || msg == "ikernel: baseband: radio power requested -> low-power"
        {
            state = "interrupted";
        } else if state == "unverified" {
            nas |= msg
                .strip_prefix("baseband: native QMUX1 startup NAS serving registration=")
                .and_then(|s| s.strip_suffix(" (bridge client released)"))
                .is_some_and(|v| matches!(v, "0" | "1" | "2" | "3" | "4"));
            if msg == "ikernel: baseband: CommCenter using Android-managed firmware (live QMI)" {
                live = true;
            }
            let Some(event) = msg.strip_prefix("ikernel: baseband: ") else { continue };
            let words: Vec<_> = event.split_ascii_whitespace().collect();
            for (channel, (name, iface, device)) in
                channels.iter_mut().zip([("qmux1", "4", "iface=4"), ("qmux2", "5", "iface=5")])
            {
                match words.as_slice() {
                    ["client", client, "opens", n] if *n == name && client.strip_prefix('#').is_some_and(positive) => {
                        *channel = Channel { open: true, ..Default::default() };
                    }
                    ["interface", "close", id] if *id == device => *channel = Channel::default(),
                    ["guest", "QMUX", "iface", id, "tx", count, "rx", _]
                        if channel.open && *id == iface && positive(count) =>
                    {
                        channel.tx = true;
                    }
                    ["guest", "QMUX", "iface", id, "rx", count, "tx", _]
                        if channel.open && *id == iface && positive(count) =>
                    {
                        channel.rx = true;
                    }
                    ["rx", id, frames, bytes] if channel.rx && *id == device => {
                        channel.delivered |= frames.strip_prefix("frames=").is_some_and(positive)
                            && bytes.strip_prefix("bytes=").is_some_and(positive);
                    }
                    _ => {}
                }
            }
        }
    }
    if state == "unverified" && nas && live && channels.iter().any(|c| c.tx && c.rx && c.delivered) {
        "bidirectional"
    } else {
        state
    }
}

pub(super) fn report(snap: &Snapshot, sec: &RawSections, session_open: bool, manager: &str) -> String {
    let (host_slots, hardware, qmux) = if session_open {
        ("unknown", "unknown", guest_qmux(&sec.qmux))
    } else {
        let feature = match sec.euicc_feature.trim() {
            "true" => "advertised",
            "false" => "undeclared",
            _ => "unknown",
        };
        (slots(snap), feature, "unknown")
    };
    let subscriptions = if !snap.subs.known() {
        "unknown"
    } else if snap.subs.active.is_empty() {
        "none"
    } else {
        "active"
    };
    // No isolated provisioning backend exists. A successful diagnostic is never a Settings pass.
    format!(
        "esim-check: host_slots={host_slots} host_subscriptions={subscriptions} host_euicc_feature={hardware} \
         host_euicc_manager={manager} guest_qmux={qmux} ios_endpoint=unavailable settings_add_esim=unverified add_esim=blocked"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{collect_script, format_esim_report, parse_sections, SEC_FEATURE, SEC_QMUX};

    // Reduced Boot 38 sequence. Registration 2 means searching. TX/RX totals cover both interfaces.
    const SESSION: &str = "\
[1] xnuhost I xnuhost: session ABI 1, mode takeover, pid 42
[2] xnuhost I ikernel: baseband: modem session active (QRTR/QMUX)
[3] xnuhost I baseband: native QMUX1 startup NAS serving registration=2 (bridge client released)
[4] xnuhost I ikernel: baseband: CommCenter using Android-managed firmware (live QMI)
[5] xnuhost I ikernel: baseband: client #1 opens qmux1
[6] xnuhost I ikernel: baseband: client #1 opens qmux2
[7] xnuhost I ikernel: baseband: guest QMUX iface 5 tx 1 rx 0
[8] xnuhost I ikernel: baseband: guest QMUX iface 4 tx 2 rx 0
[9] xnuhost I ikernel: baseband: guest QMUX iface 4 rx 1 tx 2
[10] xnuhost I ikernel: baseband: rx iface=4 frames=1 bytes=19
";

    #[test]
    fn only_current_same_channel_delivery_counts() {
        let log = format!("{SESSION}pid=42\n");
        assert_eq!(guest_qmux(&log), "bidirectional");
        assert_eq!(guest_qmux(&log.replace("pid=42", "pid=43")), "unknown");
        assert_eq!(guest_qmux(&log.replace("takeover", "hosted")), "unknown");
        assert_eq!(guest_qmux(SESSION), "unknown");
        for missing in ["opens qmux1", "live QMI", "registration=2", "tx 2 rx 0", "rx 1 tx 2", "frames=1"] {
            assert_eq!(guest_qmux(&log.replace(missing, "")), "unverified", "{missing}");
        }
        assert_eq!(guest_qmux(&log.replace("iface 4 tx", "iface 5 tx")), "unverified");
        assert_eq!(guest_qmux(&log.replace("iface=4", "iface=5")), "unverified");
        assert_eq!(guest_qmux(&log.replace("frames=1", "frames=0")), "unverified");
        assert_eq!(
            guest_qmux(&format!("{SESSION}[11] xnuhost I ikernel: baseband: interface close iface=4\npid=42\n")),
            "unverified"
        );
        for event in
            ["platform ResetModem unsupported", "host state: link 0, stage 0", "all guest clients disconnected"]
        {
            assert_eq!(
                guest_qmux(&format!("{SESSION}[11] xnuhost I ikernel: baseband: {event}\npid=42\n")),
                "interrupted"
            );
        }
        let reopened = format!("{SESSION}[11] xnuhost I ikernel: baseband: modem session active (QRTR/QMUX)\npid=42\n");
        assert_eq!(guest_qmux(&reopened), "unverified");
    }

    #[test]
    fn unknown_slots_and_conflicting_managers_are_not_absence() {
        let mut sec = parse_sections(&format!("{SEC_FEATURE}\ntrue\n"));
        sec.isub = "Euicc enabled=true\nActive subscriptions:\nAll subscriptions:\n".into();
        sec.econtroller = "isEnabled=false\n".into();
        for states in ["ABSENT", "ABSENT,UNKNOWN", "NOT_READY,ABSENT", "", "ABSENT,"] {
            sec.getprop = format!("[persist.radio.multisim.config]: [dsds]\n[gsm.sim.state]: [{states}]\n");
            let report = format_esim_report(&sec, false);
            assert!(report.contains("host_slots=unknown host_subscriptions=none"));
            assert!(report.contains("host_euicc_feature=advertised host_euicc_manager=unknown"));
            assert!(!report.contains("One UI reports no active line"));
        }
        sec.getprop = "[gsm.sim.state]: [ABSENT,ABSENT]\n".into();
        sec.isub.clear();
        let report = format_esim_report(&sec, false);
        assert!(report.contains("host_slots=absent host_subscriptions=unknown"));
        assert!(report.contains("host_euicc_feature=advertised host_euicc_manager=disabled"));
    }

    #[test]
    fn guest_transport_never_passes_settings_or_reuses_host_inventory() {
        let script = collect_script(true, true);
        for operation in ["pm has-feature", "dumpsys", "bridgectl", "cellctl"] {
            assert!(!script.contains(operation));
        }
        assert!(!collect_script(false, true).contains("xnuhost.log"));
        let mut sec = parse_sections(&format!("{SEC_FEATURE}\ntrue\n{SEC_QMUX}\n{SESSION}pid=42\n"));
        sec.getprop = "[gsm.sim.state]: [ABSENT,ABSENT]\n".into();
        sec.econtroller = "isEnabled=true\n".into();
        sec.isub = "Euicc enabled=true\nActive subscriptions:\nAll subscriptions:\n".into();
        let report = format_esim_report(&sec, true);
        assert_eq!(
            report.lines().last().unwrap(),
            "esim-check: host_slots=unknown host_subscriptions=unknown host_euicc_feature=unknown \
             host_euicc_manager=unknown guest_qmux=bidirectional ios_endpoint=unavailable \
             settings_add_esim=unverified add_esim=blocked"
        );
        assert!(!report.contains("pid=42"));
        assert!(!report.contains("guest QMUX"));
    }
}
