//! Native Bonjour checks. Only aggregate counts leave the phone for the passive check.
//! The optional guest IPC replies are processed in memory and never logged or saved.

use crate::adb::{Adb, STAGE};
use anyhow::{bail, ensure, Context, Result};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

// Each file is independent. In particular, awk may run END even on an input error.
// Discard its output on failure. Validate the table shape before claiming a zero.
const COUNTS: &str = r#"
count() {
    value=$(awk -v table="$1" '
        table == "igmp" {
            if (NR == 1) { if ($1 != "Idx" || $2 != "Device") bad=1; next }
            # Wide interface names consume all kernel padding before the colon.
            if ($1 ~ /^[0-9]+$/ && ($3 == ":" || $2 ~ /:$/)) {
                dev=$2; sub(/:$/, "", dev); next
            }
            if (!dev || length($1)!=8 || $1 !~ /^[[:xdigit:]]+$/ || $2 !~ /^[0-9]+$/) bad=1
            if (dev=="wlan0" && toupper($1)=="FB0000E0" && $2+0>0) n++
            next
        }
        table == "igmp6" {
            if ($1 !~ /^[0-9]+$/ || length($3)!=32 || $3 !~ /^[[:xdigit:]]+$/ || $4 !~ /^[0-9]+$/) bad=1
            if ($2=="wlan0" && tolower($3)=="ff0200000000000000000000000000fb" && $4+0>0) n++
            next
        }
        NR == 1 { if ($1 != "sl" || $2 != "local_address") bad=1; next }
        {
            if ($1 !~ /^[0-9]+:$/ || length($2)!=(table=="udp" ? 13 : 37) ||
                $2 !~ /^[[:xdigit:]]+:[[:xdigit:]]+$/) bad=1
            if (toupper($2) ~ /^0+:14E9$/) n++
        }
        END { if (bad || (!NR && table!="igmp6")) exit 1; print n+0 }
    ' "/proc/net/$1" 2>/dev/null) || value=unavailable
    echo "$1 $value"
}
count igmp
count igmp6
count udp
count udp6
"#;

fn evidence(output: &str) -> (String, bool) {
    let mut available = false;
    let mut count = |key: &str| {
        let number = output.lines().find_map(|line| {
            let (table, value) = line.split_once(' ')?;
            (table == key).then(|| value.parse::<u32>().ok()).flatten()
        });
        available |= number.is_some();
        number.map_or_else(|| "unavailable".to_owned(), |n| n.to_string())
    };
    let report = format!(
        "bonjour wlan0 224.0.0.251={} ff02::fb={}\nbonjour wildcard-udp-5353 ipv4={} ipv6={}",
        count("igmp"),
        count("igmp6"),
        count("udp"),
        count("udp6")
    );
    (report, available)
}

const AIRPLAY: &str = "_airplay._tcp";
const RAOP: &str = "_raop._tcp";
const EN0: u32 = 4; // runtime/ikernel/src/bsd_if.rs IFINDEX_WIFI
const MAX_BYTES: u64 = 128 * 1024;

// mDNSShared/dnssd_ipc.h and dnssd_clientstub.c. A standalone v1 browse on a
// fresh connection has no control path, shared-connection fd or trailing TLVs.
fn request(service: &str) -> Vec<u8> {
    let mut data = Vec::new();
    let len = 8 + service.len() + 1 + b"local.\0".len();
    // version, payload bytes, IPC flags, browse_request, context (64 bits),
    // record index, DNSServiceFlags, interface index. All integers big endian.
    for word in [1, len as u32, 0, 6, 0, 0, 0, 0, EN0] {
        data.extend_from_slice(&word.to_be_bytes());
    }
    data.extend_from_slice(service.as_bytes());
    data.extend_from_slice(b"\0local.\0");
    data
}

fn word(bytes: &mut &[u8]) -> Result<u32> {
    let (value, rest) = bytes.split_first_chunk::<4>().context("truncated DNS-SD word")?;
    *bytes = rest;
    Ok(u32::from_be_bytes(*value))
}

fn status(bytes: &mut &[u8]) -> Result<()> {
    let code = word(bytes)? as i32;
    ensure!(code == 0, "guest DNS-SD error {code}");
    Ok(())
}

fn label<'a>(bytes: &mut &'a [u8]) -> Result<&'a str> {
    let end = bytes.iter().position(|&b| b == 0).context("unterminated DNS-SD field")?;
    let field = std::str::from_utf8(&bytes[..end]).context("invalid DNS-SD field")?;
    *bytes = &bytes[end + 1..];
    Ok(field)
}

fn display_name<'a>(service: &str, name: &'a str) -> &'a str {
    if service == RAOP {
        if let Some((id, suffix)) = name.split_once('@') {
            if id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
                return suffix;
            }
        }
    }
    name
}

fn summarize(mut bytes: &[u8], service: &str, filters: &[String]) -> Result<(String, bool)> {
    ensure!(!bytes.is_empty(), "no DNS-SD status received before the deadline");
    status(&mut bytes)?; // synchronous status precedes all asynchronous replies
    let mut active = HashSet::new();
    while !bytes.is_empty() {
        ensure!(word(&mut bytes)? == 1, "invalid DNS-SD version");
        let len = word(&mut bytes)? as usize;
        ensure!(word(&mut bytes)? == 0 && word(&mut bytes)? == 66, "expected a DNS-SD browse reply");
        ensure!(bytes.starts_with(&[0; 12]), "invalid DNS-SD context or record index");
        let (mut body, rest) = bytes[12..].split_at_checked(len).context("truncated DNS-SD frame")?;
        bytes = rest;
        let flags = word(&mut body)?;
        let interface = word(&mut body)?;
        status(&mut body)?;
        let name = label(&mut body)?;
        let kind = label(&mut body)?;
        let domain = label(&mut body)?;
        ensure!(
            (1..=63).contains(&name.len())
                && body.is_empty()
                && kind.strip_suffix('.').unwrap_or(kind).eq_ignore_ascii_case(service)
                && domain.strip_suffix('.').unwrap_or(domain).eq_ignore_ascii_case("local"),
            "unexpected DNS-SD service reply"
        );
        if interface != EN0 {
            continue;
        }
        if flags & 2 != 0 {
            // kDNSServiceFlagsAdd
            active.insert(name);
        } else {
            active.remove(name);
        }
    }
    let mut line = format!("bonjour guest=mDNSResponder interface=en0 service={service}.local.");
    if filters.is_empty() {
        return Ok((format!("{line} active={}", active.len()), !active.is_empty()));
    }
    let mut found = false;
    for (index, filter) in filters.iter().enumerate() {
        let matched = active.iter().any(|name| display_name(service, name).eq_ignore_ascii_case(filter));
        found |= matched;
        line.push_str(&format!(" receiver[{}]={}", index + 1, if matched { "yes" } else { "no" }));
    }
    Ok((line, found))
}

// Keep stdin open: netcat half-closes on EOF, which cancels the browse. Android's
// timeout closes the Unix stream at the deadline. Also bound a stalled adb transport.
fn exchange(command: &mut Command, data: &[u8], seconds: u64) -> Result<Vec<u8>> {
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut output = child.stdout.take().expect("piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = (&mut output).take(MAX_BYTES + 1).read_to_end(&mut bytes).map(|_| bytes);
        let _ = tx.send(result);
    });
    let result = (|| -> Result<Vec<u8>> {
        child.stdin.as_mut().expect("piped").write_all(data)?;
        let bytes = rx.recv_timeout(Duration::from_secs(seconds + 5)).context("adb browse timeout")??;
        ensure!(bytes.len() as u64 <= MAX_BYTES, "DNS-SD reply limit exceeded");
        Ok(bytes)
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let exit = child.wait()?;
    let bytes = result?;
    if exit.code() != Some(124) {
        // On a rejected request the daemon may send a status and close immediately.
        if bytes.len() >= 4 {
            status(&mut bytes.as_slice())?;
        }
        bail!("guest socket unavailable or browse ended early ({exit})");
    }
    Ok(bytes)
}

fn browse(adb: &Adb, seconds: u64, service: &str, filters: &[String]) -> Result<(String, bool)> {
    let path = format!("{STAGE}/ikernel-root/private/var/run/mDNSResponder");
    let command = adb.root_cmd(&format!(
        "[ -S {path} ] && [ ! -L {path} ] && exec /system/bin/toybox timeout -k 1 {seconds} /system/bin/toybox nc -w 2 -U {path}"
    ));
    let mut shell = adb.adb();
    shell.args(["shell", "-T", &command]);
    summarize(&exchange(&mut shell, &request(service), seconds)?, service, filters)
}

pub(crate) fn run(adb: &Adb, browse_guest: bool, seconds: u64, filters: &[String]) -> Result<()> {
    adb.need_root()?;
    let passive = adb.root(COUNTS)?;
    let (report, available) = evidence(if passive.ok() { &passive.out } else { "" });
    println!("{report}");
    if !browse_guest {
        ensure!(available, "no multicast or UDP evidence available");
        return Ok(());
    }
    ensure!(adb.session_open()?, "guest browse unavailable without an active session");
    let results = std::thread::scope(|scope| {
        let airplay = scope.spawn(|| browse(adb, seconds, AIRPLAY, filters));
        let raop = browse(adb, seconds, RAOP, filters);
        [(AIRPLAY, airplay.join().expect("AirPlay worker")), (RAOP, raop)]
    });
    let mut found = false;
    let mut complete = true;
    for (service, result) in results {
        match result {
            Ok((line, matched)) => {
                println!("{line}");
                found |= matched;
            }
            Err(e) => {
                eprintln!("bonjour guest=mDNSResponder service={service}.local. unavailable ({e})");
                complete = false;
            }
        }
    }
    ensure!(complete, "guest browse incomplete");
    if !filters.is_empty() && !found {
        bail!("no requested receiver matched");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn proc_counts_scope_groups_and_binds_and_distinguish_unavailable_from_zero() {
        use std::fs;
        let root = std::env::temp_dir().join(format!("oneios-bonjour-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let run = || {
            let out = Command::new("sh")
                .current_dir(&root)
                .args(["-c", &COUNTS.replace("/proc/net/", "./")])
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap()
        };
        fs::write(
            root.join("igmp"),
            "Idx Device : Count Querier Group Users Timer Reporter
1 lo : 1 V3
    FB0000E0 1 0:00000000 0
8 wlan0 : 2 V3
    fb0000e0 2 0:00000000 0
    010000E0 1 0:00000000 0
9 rmnet_data12: 1 V3
    FB0000E0 1 0:00000000 0
10 wlan1 : 1 V3
    FB0000E0 1 0:00000000 0\n",
        )
        .unwrap();
        fs::write(
            root.join("igmp6"),
            "1 lo ff0200000000000000000000000000fb 1 00000004 0
8 wlan0 FF0200000000000000000000000000FB 2 00000004 0\n",
        )
        .unwrap();
        fs::write(
            root.join("udp"),
            " sl local_address rem_address st
   1: 0100007F:14E9 00000000:0000 07
   2: 00000000:14E9 00000000:0000 07
   3: 00000000:14e9 00000000:0000 07
   4: 00000000:2222 00000000:14E9 07\n",
        )
        .unwrap();
        fs::write(
            root.join("udp6"),
            " sl local_address remote_address st
  23: 00000000000000000000000000000000:14E9 00000000000000000000000000000000:0000 07\n",
        )
        .unwrap();
        assert_eq!(run(), "igmp 1\nigmp6 1\nudp 2\nudp6 1\n");
        fs::write(root.join("igmp"), "Idx Device : Count Querier\n44  wlan0     :     1      V3\n010000E0 1 0:00 0\n45 rmnet_data11: 1 V3\nFB0000E0 1 0:00 0\n").unwrap();
        fs::remove_file(root.join("igmp6")).unwrap();
        fs::write(root.join("udp"), "sl local_address rem_address st\n").unwrap();
        fs::write(root.join("udp6"), "invalid or restricted\n").unwrap();
        let (report, available) = evidence(&run());
        assert!(available);
        assert_eq!(
            report,
            "bonjour wlan0 224.0.0.251=0 ff02::fb=unavailable\nbonjour wildcard-udp-5353 ipv4=0 ipv6=unavailable"
        );
        assert!(!evidence("igmp invalid\nudp6 unavailable").1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn browse_requests_use_dedicated_v1_connections_on_en0() {
        let airplay = request(AIRPLAY);
        assert_eq!(&airplay[..16], &[0, 0, 0, 1, 0, 0, 0, 29, 0, 0, 0, 0, 0, 0, 0, 6]);
        assert_eq!(&airplay[16..35], &[0; 19]);
        assert_eq!(&airplay[35..], b"\x04_airplay._tcp\0local.\0");
        let raop = request(RAOP);
        assert_eq!(raop[7], 26);
        assert_eq!(&raop[35..], b"\x04_raop._tcp\0local.\0");
    }

    fn reply(name: &str, service: &str, flags: u32, interface: u32) -> Vec<u8> {
        let fields = format!("{name}\0{service}.\0local.\0");
        let mut bytes = Vec::new();
        for n in [1, 12 + fields.len() as u32, 0, 66, 0, 0, 0, flags, interface, 0] {
            bytes.extend_from_slice(&n.to_be_bytes());
        }
        bytes.extend_from_slice(fields.as_bytes());
        bytes
    }

    #[test]
    fn guest_results_are_scoped_redacted_and_account_for_removals() {
        let mut bytes = vec![0; 4];
        let filters = ["speaker".into(), "TV".into()];
        let (empty, found) = summarize(&bytes, RAOP, &filters).unwrap();
        assert!(!found && empty.ends_with("receiver[1]=no receiver[2]=no"));
        bytes.extend(reply("001122aabbcc@Speaker", RAOP, 3, 4));
        bytes.extend(reply("001122aabbcc@Speaker", RAOP, 2, 4));
        bytes.extend(reply("TV", RAOP, 2, 1));
        bytes.extend(reply("private", RAOP, 2, 4));
        bytes.extend(reply("private", RAOP, 0, 4));
        let (line, found) = summarize(&bytes, RAOP, &filters).unwrap();
        assert!(found);
        assert_eq!(
            line,
            "bonjour guest=mDNSResponder interface=en0 service=_raop._tcp.local. receiver[1]=yes receiver[2]=no"
        );
        assert_eq!(
            summarize(&bytes, RAOP, &[]).unwrap().0,
            "bonjour guest=mDNSResponder interface=en0 service=_raop._tcp.local. active=1"
        );
        assert_eq!(display_name(AIRPLAY, "001122aabbcc@Speaker"), "001122aabbcc@Speaker");
        assert_eq!(display_name(RAOP, "other@Speaker"), "other@Speaker");
        bytes.extend(reply("001122aabbcc@Speaker", RAOP, 0, 4));
        assert!(!summarize(&bytes, RAOP, &filters).unwrap().1);
    }

    #[test]
    fn silent_socket_is_unavailable_but_an_acknowledged_empty_browse_is_zero() {
        let err = summarize(&[], AIRPLAY, &[]).unwrap_err();
        assert!(err.to_string().contains("no DNS-SD status"));
        assert!(summarize(&[0; 3], AIRPLAY, &[]).is_err());
        let (line, found) = summarize(&[0; 4], AIRPLAY, &[]).unwrap();
        assert!(!found);
        assert!(line.ends_with(" active=0"));
        let rejected = (-65540i32).to_be_bytes();
        assert!(summarize(&rejected, AIRPLAY, &[]).unwrap_err().to_string().contains("-65540"));
    }

    #[test]
    fn malformed_or_rejected_browse_never_counts_as_an_empty_browse() {
        let mut bytes = vec![0; 4];
        bytes.extend(reply("fixture", AIRPLAY, 2, 4));
        assert!(summarize(&bytes, AIRPLAY, &["Fixture".into()]).unwrap().1);
        assert!(summarize(&bytes, RAOP, &[]).is_err());
        for n in (0..bytes.len()).filter(|&n| n != 4) {
            assert!(summarize(&bytes[..n], AIRPLAY, &[]).is_err(), "accepted {n} bytes");
        }
        for index in [0, 7, 8, 15, 19, 20, 31, 43, bytes.len() - 2, bytes.len() - 1] {
            let mut bad = bytes.clone();
            bad[index] ^= 1;
            let err = summarize(&bad, AIRPLAY, &[]).unwrap_err();
            assert!(!err.to_string().contains("fixture"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn binary_exchange_preserves_nuls_and_rejects_early_eof_and_excess_data() {
        let data = request(AIRPLAY);
        let mut echo = Command::new("sh");
        echo.args(["-c", "dd bs=1 count=57 2>/dev/null; exit 124"]);
        assert_eq!(exchange(&mut echo, &data, 1).unwrap(), data);
        let mut early = Command::new("sh");
        early.args(["-c", "printf '\\000\\000\\000\\000'"]);
        assert!(exchange(&mut early, &data, 1).is_err());
        let mut large = Command::new("sh");
        large.args(["-c", "dd if=/dev/zero bs=1024 count=129 2>/dev/null; exit 124"]);
        assert!(exchange(&mut large, &data, 1).is_err());
    }

    #[test]
    fn cli_never_implicitly_browses_and_bounds_the_window() {
        use clap::Parser;
        #[derive(Parser)]
        struct Args {
            #[command(subcommand)]
            wifi: crate::WifiCommand,
        }
        assert!(matches!(
            Args::try_parse_from(["wifi", "bonjour"]).unwrap().wifi,
            crate::WifiCommand::Bonjour { browse: false, .. }
        ));
        assert!(Args::try_parse_from(["wifi", "bonjour", "--receiver", "TV"]).is_err());
        assert!(Args::try_parse_from(["wifi", "bonjour", "--seconds", "5"]).is_err());
        assert!(Args::try_parse_from(["wifi", "bonjour", "--browse", "--seconds", "0"]).is_err());
        assert!(Args::try_parse_from(["wifi", "bonjour", "--browse", "--seconds", "31"]).is_err());
        assert!(Args::try_parse_from([
            "wifi",
            "bonjour",
            "--browse",
            "--receiver",
            "TV",
            "--receiver",
            "Speaker",
            "--seconds",
            "5"
        ])
        .is_ok());
    }
}
