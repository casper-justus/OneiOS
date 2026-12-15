//! Run identical fixed loopback transfers against Android and the installed native runtime.
//! No launchd, session switch, data preparation, Wi-Fi traffic or persistent guest files.
use super::{cgroup_lines, in_cgroup, refuse_running, validate_oneios_app_header, CGROUP};
use crate::adb::{Adb, STAGE};
use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

const UPLOAD: &str = "/data/local/tmp/oneios-netbench.";
const SIZES: [usize; 2] = [16_384, 65_536];

fn check_upload(path: &str) -> Result<()> {
    ensure!(
        path.strip_prefix(UPLOAD).is_some_and(|s| s.len() == 8 && s.bytes().all(|c| c.is_ascii_alphanumeric())),
        "unexpected upload path"
    );
    Ok(())
}

fn check_pair(android: &[u8], guest: &[u8]) -> Result<()> {
    ensure!(
        android.len() >= 64
            && android.starts_with(b"\x7fELF\x02\x01\x01")
            && matches!(u16::from_le_bytes([android[16], android[17]]), 2 | 3)
            && android[18..20] == [183, 0]
            && android[24..32] != [0; 8],
        "expected Android arm64 executable"
    );
    validate_oneios_app_header(guest).context("expected iOS arm64e netbench")?;
    let slices = oneios_tweaks::macho::describe(guest).map_err(|e| anyhow::anyhow!("netbench signature: {e}"))?;
    ensure!(matches!(slices.as_slice(), [s] if s.identifier=="org.oneios.netbench"), "wrong iOS benchmark");
    Ok(())
}

// One root shell owns both temporary directories and its exit trap. Copy out of the adb
// upload directory before checking hashes. Never execute a shell-writable file as root.
fn script(upload: &str, android_hash: &str, ios_hash: &str) -> String {
    let mut s = format!(
        r#"
set -eu
umask 077
S={STAGE}
R=$S/ikernel-root
IK=$S/runtime/bin/ikernel
if pidof xnuhost ikernel >/dev/null 2>&1; then echo '@@REFUSED stop iOS first'; exit 3; fi
[ -x "$IK" ] && [ -f "$R/sbin/launchd" ] || {{ echo '@@REFUSED no installed native runtime or prepared root'; exit 3; }}
cd "$R/private/var/tmp"
[ "$(pwd -P)" = "$R/private/var/tmp" ] || exit 3
if [ -r {CGROUP}/cgroup.procs ] && grep -q . {CGROUP}/cgroup.procs; then echo '@@REFUSED standalone session open'; exit 3; fi
A=$(mktemp -d "$S/netbench.XXXXXXXX")
G=
cleanup() {{
    rm -f "$A/netbench"
    rmdir "$A"
    if [ -n "$G" ]; then rm -f "$G/netbench"; rmdir "$G"; fi
}}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
G=$(mktemp -d "$PWD/netbench.XXXXXXXX")
cp "{upload}/android" "$A/netbench"
cp "{upload}/ios" "$G/netbench"
echo "{android_hash}  $A/netbench" | sha256sum -c - >/dev/null
echo "{ios_hash}  $G/netbench" | sha256sum -c - >/dev/null
chmod 755 "$A/netbench" "$G/netbench" "$G"
B=/private/var/tmp/$(basename "$G")/netbench
export A R IK B
"#
    );
    s += &cgroup_lines();
    for size in SIZES {
        for (backend, cmd) in [("android", r#""$A/netbench""#), ("ikernel", r#""$IK" --root "$R" --panel-port 0 "$B""#)]
        {
            let command = in_cgroup(&format!("{cmd} {size}"));
            s += &format!("echo '@@RUN {backend} {size}'\ntimeout -s KILL 30 {command} </dev/null\n");
        }
    }
    s
}

fn parse(out: &str) -> Result<Vec<String>> {
    let mut lines = out.lines().filter(|s| s.starts_with("@@RUN ") || s.starts_with("netbench "));
    let mut results = Vec::new();
    for size in SIZES {
        for backend in ["android", "ikernel"] {
            ensure!(
                lines.next() == Some(format!("@@RUN {backend} {size}").as_str()),
                "missing {backend} run at {size}"
            );
            let line = lines.next().context("benchmark produced no result")?;
            let mut fields = line.split_ascii_whitespace();
            let mut value = |key: &str| -> Result<&str> {
                fields.next().and_then(|s| s.strip_prefix(key)).with_context(|| format!("missing {key}"))
            };
            ensure!(value("netbench")?.is_empty() && value("bytes=")? == "67108864", "incomplete transfer");
            let ns = value("elapsed_ns=")?.parse::<u64>()?;
            let mbps = value("mbps=")?.parse::<f64>()?;
            ensure!(
                ns > 0 && ns < 15_000_000_000 && (mbps - 67_108_864.0 * 8000.0 / ns as f64).abs() < 0.001,
                "invalid duration or rate"
            );
            ensure!(
                value("recv_size=")?.parse::<usize>()? == size
                    && value("recv_calls=")?.parse::<usize>()? >= 67_108_864 / size
                    && value("send_calls=")?.parse::<usize>()? >= 1024
                    && fields.next().is_none(),
                "unexpected benchmark counters"
            );
            results.push(format!("{backend} {line}"));
        }
    }
    ensure!(lines.next().is_none(), "duplicate benchmark output");
    Ok(results)
}

pub(super) fn run(adb: &Adb, dir: &Path) -> Result<()> {
    let paths = [dir.join("bench/netbench-android"), dir.join("bench/netbench-ios")];
    let read = |p: &Path| {
        fs::read(p).with_context(|| format!("read {} (build ikernel guest --guest-parts netbench first)", p.display()))
    };
    let android = read(&paths[0])?;
    let guest = read(&paths[1])?;
    check_pair(&android, &guest)?;
    adb.refuse_in_session()?;
    refuse_running(adb)?;
    let tmp = adb.shell(&format!("mktemp -d {UPLOAD}XXXXXXXX"))?;
    ensure!(tmp.ok(), "cannot create adb upload directory");
    let upload = tmp.out.trim();
    check_upload(upload)?;
    let operation = (|| -> Result<Vec<String>> {
        for (path, dest) in paths.iter().zip(["android", "ios"]) {
            adb.push(path.to_str().context("non-UTF8 netbench path")?, &format!("{upload}/{dest}"))?;
        }
        adb.refuse_in_session()?;
        let result = adb.root(&script(
            upload,
            &format!("{:x}", Sha256::digest(&android)),
            &format!("{:x}", Sha256::digest(&guest)),
        ))?;
        if !result.ok() {
            let last = result
                .out
                .lines()
                .rev()
                .find(|l| l.starts_with("@@RUN ") || l.starts_with("@@REFUSED "))
                .unwrap_or("setup");
            let reason = result
                .err
                .lines()
                .chain(result.out.lines())
                .find(|l| l.starts_with("netbench failed op="))
                .unwrap_or("no completed pair");
            bail!("netbench {last} exited {} ({reason})", result.status);
        }
        parse(&result.out)
    })();
    let cleanup = adb.shell(&format!("rm -f {upload}/android {upload}/ios && rmdir {upload}"));
    let results = operation?;
    ensure!(cleanup?.ok(), "benchmark upload cleanup failed");
    println!("64 MiB per loopback transfer, excludes Wi-Fi and Internet latency");
    for line in results {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handles_only_complete_matched_pairs() {
        let mut sample = String::new();
        for size in SIZES {
            for backend in ["android", "ikernel"] {
                sample += &format!("@@RUN {backend} {size}\nother diagnostic\nnetbench bytes=67108864 elapsed_ns=1000000000 mbps=536.871 recv_size={size} recv_calls=4096 send_calls=1024\n");
            }
        }
        assert_eq!(parse(&sample).unwrap().len(), 4);
        for bad in [
            sample.replacen("67108864", "0", 1),
            sample.replacen("536.871", "NaN", 1),
            sample.replacen("16384", "65536", 1),
            sample.replacen("recv_calls=4096", "recv_calls=1", 1),
            sample.repeat(2),
        ] {
            assert!(parse(&bad).is_err());
        }
        assert!(parse("").is_err());
    }

    #[test]
    fn isolated_staging_and_cleanup() {
        for bad in ["", "..", "1234567/", "12;false", "12345678\n", "123456789"] {
            assert!(check_upload(&format!("{UPLOAD}{bad}")).is_err());
        }
        let upload = format!("{UPLOAD}xy27Xa6P");
        check_upload(&upload).unwrap();
        assert!(check_pair(&[], &[]).is_err());
        let s = script(&upload, "a", "b");
        assert_eq!(s.matches("timeout -s KILL 30").count(), 4);
        assert_eq!(s.matches("--panel-port 0").count(), 2);
        assert!(s.contains("trap cleanup EXIT") && s.contains("pidof xnuhost ikernel"));
        assert!(s.find("sha256sum -c").unwrap() < s.find("@@RUN").unwrap());
        assert!(!s.contains("cgroup.kill") && !s.contains("fwprep"));
    }
}
