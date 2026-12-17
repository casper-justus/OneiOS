//! Exercise the signed clock and asynchronous media I/O guests in a stopped takeover root without staging standalone iOS.
use super::{cgroup_lines, in_cgroup, refuse_running, validate_oneios_app_header, CGROUP};
use crate::adb::{Adb, STAGE};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

#[derive(Debug, Clone, Copy)]
pub(super) enum Check {
    Clock,
    Aio,
}

impl Check {
    fn name(self) -> &'static str {
        match self {
            Self::Clock => "clockcheck",
            Self::Aio => "aiocheck",
        }
    }

    fn prefix(self) -> String {
        format!("/data/local/tmp/oneios-{}.", self.name())
    }
}

fn script(check: Check, upload: &str, sha256: &str) -> Result<String> {
    let name = check.name();
    ensure!(
        upload
            .strip_prefix(&check.prefix())
            .is_some_and(|v| v.len() == 8 && v.bytes().all(|b| b.is_ascii_alphanumeric()))
            && sha256.len() == 64
            && sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid guest test upload"
    );
    let cgroup = cgroup_lines();
    let run = in_cgroup(r#""$IK" --root "$R" --panel-port 0 "$PROGRAM""#);
    Ok(format!(
        r#"set -eu
umask 077
R={STAGE}/ikernel-root
IK={STAGE}/runtime/bin/ikernel
if pidof xnuhost ikernel >/dev/null 2>&1; then echo '@@REFUSED stop iOS first'; exit 3; fi
if [ -r {CGROUP}/cgroup.procs ] && grep -q . {CGROUP}/cgroup.procs; then echo '@@REFUSED standalone session open'; exit 3; fi
[ -x "$IK" ] && [ -f "$R/sbin/launchd" ] || {{ echo '@@REFUSED missing native runtime or root'; exit 3; }}
cd "$R/private/var/tmp"
[ "$(pwd -P)" = "$R/private/var/tmp" ] || exit 3
G=$(mktemp -d "$PWD/{name}.XXXXXXXX")
trap 'rm -f "$G/{name}"; rmdir "$G"' EXIT
trap 'exit 1' HUP INT TERM
cp "{upload}/{name}" "$G/{name}"
echo "{sha256}  $G/{name}" | sha256sum -c - >/dev/null
chmod 755 "$G" "$G/{name}"
PROGRAM=/private/var/tmp/$(basename "$G")/{name}
export R IK PROGRAM
{cgroup}
timeout -s KILL 30 {run} </dev/null
"#
    ))
}

fn report(check: Check, text: &str) -> Result<&str> {
    let name = check.name();
    let prefix = format!("{name} ");
    let mut found = text.lines().filter(|l| l.starts_with(&prefix));
    let line = found.next().with_context(|| format!("no {name} result"))?;
    ensure!(found.next().is_none(), "ambiguous {name} result");
    if matches!(check, Check::Aio) {
        ensure!(line == "aiocheck ok writes=2 reads=2 wait_ms=10 reuse=2", "incomplete asynchronous I/O check");
        return Ok(line);
    }
    let mut parts = line.split_ascii_whitespace();
    for literal in ["clockcheck", "ok", "tb=125/3"] {
        ensure!(parts.next() == Some(literal), "unexpected clock result");
    }
    for key in ["wait_us=", "system_span_ns=", "wall_span_us=", "boot_gap_us="] {
        let n: u64 = parts.next().and_then(|v| v.strip_prefix(key)).context("missing timing field")?.parse()?;
        ensure!(key != "wait_us=" || n >= 10_000, "Mach wait returned before its deadline");
    }
    ensure!(parts.eq(["uuid_stable=1", "local_clocks=2"]), "clock metadata missing");
    Ok(line)
}

pub(super) fn run(adb: &Adb, from: &Path, check: Check) -> Result<()> {
    let name = check.name();
    let prefix = check.prefix();
    let binary = from.join("guest/usr/local/bin").join(name);
    let bytes = fs::read(&binary).context("build ikernel guest --guest-parts tests first")?;
    validate_oneios_app_header(&bytes)?;
    let slices = oneios_tweaks::macho::describe(&bytes).map_err(|e| anyhow::anyhow!("{name} signature: {e}"))?;
    ensure!(matches!(slices.as_slice(), [s] if s.identifier==name), "wrong {name} binary");
    let hash = format!("{:x}", Sha256::digest(&bytes));
    adb.refuse_in_session()?;
    refuse_running(adb)?;
    let temp = adb.shell(&format!("mktemp -d {prefix}XXXXXXXX"))?;
    ensure!(temp.ok(), "cannot create temporary upload folder");
    let upload = temp.out.trim();
    let checked = script(check, upload, &hash)?;
    let process = (|| -> Result<_> {
        adb.push(binary.to_str().context("invalid guest test path")?, &format!("{upload}/{name}"))?;
        adb.refuse_in_session()?;
        adb.root(&checked)
    })();
    let cleanup = adb.shell(&format!("rm -f {upload}/{name} && rmdir {upload}"));
    ensure!(cleanup?.ok(), "{name} upload cleanup failed");
    let result = process?;
    let failure = format!("{name} fail ");
    let reason = result
        .err
        .lines()
        .chain(result.out.lines())
        .find(|s| s.starts_with(&failure) || s.starts_with("@@REFUSED "))
        .unwrap_or("no final result");
    ensure!(result.ok(), "{name} exited {} ({reason})", result.status);
    println!("{}", report(check, &result.out)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stopped_root_only_and_upload_cannot_inject() {
        let hash = "f".repeat(64);
        let cmd = script(Check::Clock, &format!("{}aB345678", Check::Clock.prefix()), &hash).unwrap();
        assert!(cmd.find("pidof").unwrap() < cmd.find("cp ").unwrap());
        assert!(cmd.find("sha256sum").unwrap() < cmd.find("timeout").unwrap());
        assert!(cmd.contains("trap 'rm -f") && !cmd.contains("fwprep") && !cmd.contains("switch"));
        assert!(script(Check::Clock, &format!("{}aB34;678", Check::Clock.prefix()), &hash).is_err());
    }
    #[test]
    fn aio_requires_the_expected_signature_name_and_complete_result() {
        let line = "aiocheck ok writes=2 reads=2 wait_ms=10 reuse=2";
        assert_eq!(report(Check::Aio, line).unwrap(), line);
        assert!(report(Check::Aio, &line.replace("reads=2", "reads=1")).is_err());
        assert!(report(Check::Clock, line).is_err());
        assert!(report(Check::Aio, &format!("{line}\n{line}")).is_err());
        let hash = "a".repeat(64);
        let upload = format!("{}aB345678", Check::Aio.prefix());
        let s = script(Check::Aio, &upload, &hash).unwrap();
        assert!(s.contains("$G/aiocheck") && !s.contains("clockcheck"));
        assert!(script(Check::Clock, &upload, &hash).is_err());
    }

    #[test]
    fn only_accept_complete_on_time_guest_results() {
        let line="clockcheck ok tb=125/3 wait_us=10007 system_span_ns=543 wall_span_us=5 boot_gap_us=1 uuid_stable=1 local_clocks=2";
        assert_eq!(report(Check::Clock, &format!("noise\n{line}\n")).unwrap(), line);
        assert!(report(Check::Clock, &line.replace("10007", "9999")).is_err());
        assert!(report(Check::Clock, &line.replace("local_clocks=2", "local_clocks=0")).is_err());
        assert!(report(Check::Clock, &format!("{line}\n{line}")).is_err());
    }
}
