//! Passive snapshots. wlan0 counters measure all LAN traffic and need two samples.
//! Linux TCP/UDP totals include loopback. Don't print or save peer names or addresses.

use crate::adb::{Adb, STAGE};
use anyhow::{bail, ensure, Context, Result};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

type Sample = BTreeMap<String, u64>;

// Extract numbers on the phone. Avoid dumping socket endpoints, scan lists or supplicant output.
// Use the boot and session clocks rather than the host's ADB latency for rates.
const COUNTERS: &str = r#"
set -e
cd /proc
awk '$1=="btime"{print "boot", $2}
     $1=="cpu"{print "busy", $2+$3+$4+$7+$8+$9;print "idle", $5+$6}' stat
awk '{printf "ms %.0f\n", $1*1000}' uptime
echo "index $(cat /sys/class/net/wlan0/ifindex)"
if test -r net/if_inet6; then
    awk '$6=="wlan0" && $4=="00" {n++} END {print "wifi_ipv6_unicast",n+0}' net/if_inet6
fi
if test -f @STAGE@/session/xnuhost.pid; then
    echo "session $(stat -c %Y @STAGE@/session/xnuhost.pid)"
else
    echo "session 0"
fi
awk '$1=="wlan0:" && NF>=17 {print "rx", $2; print "tx", $10; print "rx_pkts", $3; print "tx_pkts", $11;
    print "rx_errors", $4; print "tx_errors", $12; print "rx_drop", $5; print "tx_drop", $13}' net/dev
awk '$1=="Tcp:" || $1=="Udp:" || $1=="TcpExt:" {
    if ($2 !~ /^[0-9]+$/) { for(i=2;i<=NF;i++) key[i]=$i; next }
    for(i=2;i<=NF;i++) if (key[i] ~ /^(InSegs|OutSegs|RetransSegs|InErrs|InDatagrams|OutDatagrams|RcvbufErrors|SndbufErrors|TCPRcvQDrop|TCPBacklogDrop|TCPOFOQueue|TCPRcvCollapsed)$/) print key[i],$i
}' net/snmp net/netstat
for setting in ipv4/tcp_rmem ipv4/tcp_wmem ipv4/tcp_moderate_rcvbuf ipv4/tcp_window_scaling core/rmem_max core/wmem_max; do
    if test -r sys/net/$setting; then awk -v name="$(basename "$setting")" '{print name,$1; if(NF==3){print name"_default",$2;print name"_max",$3}}' sys/net/$setting; fi
done
for attr in lrp temp; do
    file="/sys/class/power_supply/battery/$attr"
    if test -r "$file"; then awk -v key="$attr" 'NF==1{print key,$1}' "$file"; fi
done
if test -x @WIFI@; then
    toybox timeout 3 @WIFI@ status 2>/dev/null | awk '/^signal poll:/ && $3 ~ /^-[0-9]+$/ && $5=="tx" && $8=="rx" {
        print "dbm_below_zero",-$3;print "tx_phy",$6;print "rx_phy",$9;print "mhz",$11
    }'
fi
if command -v ss >/dev/null; then
    ss -ntim state established 2>/dev/null | awk '
    $1=="Recv-Q" {head=1;next}
    head && $1 ~ /^[0-9]+$/ && NF>=4 {
        nonlocal=($4 !~ /^(127[.]|\[::1\]:|\[::ffff:127[.]|::1:)/)
        if(nonlocal){count++;q+=$1} else local_count++
        next
    }
    head && nonlocal && /skmem:/ {
        delete values
        for(i=1;i<=NF;i++){
            if ($i ~ /^skmem:/) {
                split($i,t,",")
                sub(/^rb/,"",t[2]);sub(/^tb/,"",t[4])
                values["rcvbuf"]=t[2]+0;values["sndbuf"]=t[4]+0
            } else if ($i ~ /^(rtt|rcv_space|cwnd|snd_wnd|bytes_received|busy|rwnd_limited|sndbuf_limited|lastrcv):/) {
                split($i,t,":");values[t[1]]=t[2]+0
            }
        }
        if (values["bytes_received"] > best) {
            best=values["bytes_received"];delete chosen
            for(k in values) chosen[k]=values[k]
        }
    }
    END {if(head){print "tcp_established",count+0;print "tcp_loopback",local_count+0;print "tcp_recvq",q+0
        for(k in chosen) printf "largest_%s %.0f\n", k,chosen[k]}}
    '
fi
"#;

const DELTAS: &[&str] = &[
    "rx",
    "tx",
    "rx_pkts",
    "tx_pkts",
    "rx_errors",
    "tx_errors",
    "rx_drop",
    "tx_drop",
    "InSegs",
    "OutSegs",
    "RetransSegs",
    "InErrs",
    "InDatagrams",
    "OutDatagrams",
    "RcvbufErrors",
    "SndbufErrors",
    "TCPRcvQDrop",
    "TCPBacklogDrop",
    "TCPOFOQueue",
    "TCPRcvCollapsed",
    "busy",
    "idle",
];

fn parse(src: &str) -> Result<Sample> {
    let mut sample = Sample::new();
    for line in src.lines() {
        let Some((name, value)) = line.split_once(' ') else { continue };
        if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }
        if let Ok(value) = value.trim().parse::<u64>() {
            ensure!(sample.insert(name.into(), value).is_none(), "duplicate Wi-Fi counter");
        }
    }
    for key in ["boot", "index", "session", "ms", "rx", "tx", "rx_pkts", "tx_pkts", "busy", "idle"] {
        ensure!(sample.contains_key(key), "missing phone counter {key}, is wlan0 available?");
    }
    Ok(sample)
}

fn interval(old: &Sample, new: &Sample) -> Result<String> {
    for key in ["boot", "index", "session"] {
        ensure!(old.get(key) == new.get(key), "phone, interface or session changed, take a new baseline");
    }
    let ms = new["ms"]
        .checked_sub(*old.get("ms").context("missing baseline time")?)
        .filter(|ms| *ms >= 100)
        .context("need samples at least 100 ms apart from the same boot")?;
    let mut delta = Sample::new();
    for &key in DELTAS {
        if let (Some(before), Some(after)) = (old.get(key), new.get(key)) {
            let Some(value) = after.checked_sub(*before) else { bail!("counter {key} reset, take a new baseline") };
            delta.insert(key.into(), value);
        }
    }
    let rate = |key: &str| -> Result<f64> {
        Ok(*delta.get(key).context("baseline missing wlan0 byte counters")? as f64 * 0.008 / ms as f64)
    };
    let load = match (delta.get("busy"), delta.get("idle")) {
        (Some(&busy), Some(&idle)) if busy > 0 || idle > 0 => {
            format!(" CPU {:.1}% of all cores", busy as f64 * 100.0 / (busy as f64 + idle as f64))
        }
        _ => String::new(),
    };
    Ok(format!(
        "wlan0 {:.2}s RX {:.2} Mbps TX {:.2} Mbps{load}\ninterval (TCP/UDP system-wide): {}",
        ms as f64 / 1000.,
        rate("rx")?,
        rate("tx")?,
        serde_json::to_string(&delta)?
    ))
}

pub(crate) fn run(adb: &Adb, since: Option<&Path>, save: Option<&Path>) -> Result<()> {
    let old: Option<Sample> =
        since.map(|p| -> Result<Sample> { Ok(serde_json::from_slice(&std::fs::read(p)?)?) }).transpose()?;
    adb.need_root()?;
    let script = COUNTERS.replace("@STAGE@", STAGE).replace("@WIFI@", &super::wifictl());
    let result = adb.root(&script)?;
    ensure!(result.status == 0, "network counters unavailable (adb status {})", result.status);
    let now = parse(&result.out)?;
    let summary = old.as_ref().map(|prev| interval(prev, &now)).transpose()?;
    let json = serde_json::to_string(&now)?;
    if let Some(dest) = save {
        std::fs::write(dest, &json)?;
    }
    let mut output = std::io::stdout().lock();
    if let Some(line) = summary {
        writeln!(output, "{line}")?;
    }
    writeln!(
        output,
        "snapshot (PHY in Mbps, temperature in tenths of °C, largest external TCP socket by bytes received): {json}"
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const FIRST:&str="boot 17\nindex 44\nsession 2026\nms 11000\nrx 4294967296\ntx 2\nrx_pkts 7\ntx_pkts 8\nbusy 10\nidle 30\nRetransSegs 2\n";
    #[test]
    fn rates_use_phone_time_and_64_bit_counters() {
        let sample = parse(FIRST).unwrap();
        let mut next = sample.clone();
        *next.get_mut("rx").unwrap() += 100_000_000;
        *next.get_mut("tx").unwrap() += 1_000_000;
        *next.get_mut("ms").unwrap() += 2000;
        next.insert("busy".into(), 30);
        next.insert("idle".into(), 90);
        next.insert("RetransSegs".into(), 9);
        let result = interval(&sample, &next).unwrap();
        assert!(result.contains("RX 400.00 Mbps TX 4.00 Mbps CPU 25.0%"));
        assert!(result.contains(r#""RetransSegs":7"#));
    }
    #[test]
    fn reject_cross_session_broken_or_reset_samples() {
        let sample = parse(FIRST).unwrap();
        assert!(parse("en0 1234").is_err());
        assert!(parse(&format!("{FIRST}rx 32")).is_err());
        assert!(interval(&sample, &sample).is_err());
        for key in ["boot", "index", "session", "rx", "tx", "RetransSegs"] {
            let mut next = sample.clone();
            next.insert("ms".into(), 16000);
            next.insert(key.into(), 1);
            assert!(interval(&sample, &next).is_err(), "{key}");
        }
    }
}
