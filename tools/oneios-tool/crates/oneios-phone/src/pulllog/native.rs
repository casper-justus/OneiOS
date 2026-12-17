//! Read only the active native takeover's log. No temporary phone files and no hosted fallback.
use super::{Adb, HAPTICS_FILE, KEYBOARD_FILE, STAGE, TEXT_FILE};
use crate::pull::HEALTH_FILE;
use anyhow::{bail, ensure, Context, Result};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MAX_BYTES: u64 = 512 << 20;
const MAX_FILES: usize = 8192;

// Fixed-depth globs only. The shell's -nt is the file-by-file equivalent of find -newer.
// Only traces contain log entries. Time mappings and UUID string tables can predate the session.
// adb exec-out does not reliably convey the remote exit status, so require a final success marker.
fn script() -> String {
    let hex = "[0-9A-Fa-f]";
    format!(
        r#"
exec 2>/dev/null
export LC_ALL=C
S={STAGE}
marker=$S/session/xnuhost.pid
session() {{
    [ ! -L "$S" ] && [ ! -L "$S/session" ] && [ ! -L "$marker" ] && [ -f "$marker" ] || return 1
    p=$(cat "$marker") || return 1
    case "$p" in ""|*[!0-9]*) return 1 ;; esac
    cmd=$(tr "\000" " " < "/proc/$p/cmdline") || return 1
    case "${{cmd%% *}}" in */xnuhost|xnuhost) ;; *) return 1 ;; esac
    case "$cmd " in *" --mode ikernel "*) echo "$p" ;; *) return 1 ;; esac
}}
pid=$(session) || {{ echo CLOSED; exit 1; }}
cd "$S" || exit 1
for dir in ikernel-root private var db; do
    [ ! -L "$dir" ] && cd -P "$dir" || exit 1
done
set --
[ ! -L diagnostics ] || exit 1
for dir in diagnostics/Persist diagnostics/Special; do
    [ ! -L "$dir" ] || exit 1
    for f in "$dir"/{seq}.tracev3; do
        [ ! -L "$f" ] && [ -f "$f" ] && [ "$f" -nt "$marker" ] && set -- "$@" "$f"
    done
done
[ "$#" -gt 0 ] || {{ echo EMPTY; exit 1; }}
[ ! -L diagnostics/timesync ] && [ ! -L uuidtext ] || exit 1
for f in diagnostics/timesync/{seq}.timesync; do
    [ ! -L "$f" ] && [ -f "$f" ] && set -- "$@" "$f"
done
for dir in uuidtext/{pair} uuidtext/dsc; do
    [ ! -L "$dir" ] && [ -d "$dir" ] || continue
    if [ "$dir" = uuidtext/dsc ]; then pattern="{uuid}"; else pattern="{tail}"; fi
    for f in "$dir"/$pattern; do
        [ ! -L "$f" ] && [ -f "$f" ] && set -- "$@" "$f"
    done
done
[ "$#" -le {MAX_FILES} ] && [ "$(session)" = "$pid" ] || exit 1
echo START
toybox tar -cf - "$@" && [ "$(session)" = "$pid" ] && echo DONE
"#,
        seq = hex.repeat(16),
        pair = hex.repeat(2),
        uuid = hex.repeat(32),
        tail = hex.repeat(30)
    )
}

fn member(name: &str) -> Result<bool> {
    let hex = |s: &str, n| s.len() == n && s.bytes().all(|c| c.is_ascii_hexdigit());
    let mut parts = name.split('/');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("diagnostics"), Some("Persist" | "Special"), Some(f), None)
            if f.strip_suffix(".tracev3").is_some_and(|v| hex(v, 16)) =>
        {
            Ok(true)
        }
        (Some("diagnostics"), Some("timesync"), Some(f), None)
            if f.strip_suffix(".timesync").is_some_and(|v| hex(v, 16)) =>
        {
            Ok(false)
        }
        (Some("uuidtext"), Some(d), Some(f), None) if (hex(d, 2) && hex(f, 30)) || (d == "dsc" && hex(f, 32)) => {
            Ok(false)
        }
        _ => bail!("unexpected native log member"),
    }
}

fn private_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?)
}

fn octal(field: &[u8]) -> Result<u64> {
    let digits = std::str::from_utf8(field)?.trim_matches(['\0', ' ']);
    Ok(u64::from_str_radix(digits, 8)?)
}

// Accept only short, regular file records from toybox. Never invoke a general archive
// extractor, restore metadata, follow links, or let a prefix/extension override the path.
fn receive(mut input: impl Read, root: &Path) -> Result<(usize, u64)> {
    let mut start = [0; 6];
    input.read_exact(&mut start)?;
    match &start {
        b"EMPTY\n" => bail!("no native traces newer than session/xnuhost.pid; logd may not have flushed yet"),
        b"CLOSED" => bail!("--native requires a live xnuhost --mode ikernel session"),
        b"START\n" => (),
        _ => bail!("unexpected native log stream"),
    }
    let (mut traces, mut total) = (0, 0);
    let mut block = [0; 512];
    for index in 0..=MAX_FILES {
        input.read_exact(&mut block)?;
        if block == [0; 512] {
            // Two zero blocks, optional zero record padding, then the session confirmation.
            let mut end = Vec::new();
            input.take(10241).read_to_end(&mut end)?;
            ensure!(
                traces > 0
                    && end.len() <= 10240
                    && end
                        .strip_suffix(b"DONE\n")
                        .is_some_and(|pad| pad.len() >= 512 && pad.len() % 512 == 0 && pad.iter().all(|b| *b == 0)),
                "incomplete native archive or session changed"
            );
            return Ok((traces, total));
        }
        ensure!(
            index < MAX_FILES
                && block[156] == b'0'
                && &block[257..262] == b"ustar"
                && block[157..257].iter().chain(&block[345..]).all(|&b| b == 0),
            "unsupported native archive record"
        );
        let checksum = octal(&block[148..156])?;
        block[148..156].fill(b' ');
        ensure!(block.iter().map(|&b| u64::from(b)).sum::<u64>() == checksum, "bad native archive checksum");
        let name = std::str::from_utf8(&block[..100])?.trim_end_matches('\0');
        traces += usize::from(member(name)?);
        let size = octal(&block[124..136])?;
        ensure!(size <= MAX_BYTES - total, "native archive exceeds 512 MiB");
        total += size;
        let path = root.join("db").join(name);
        DirBuilder::new().recursive(true).mode(0o700).create(path.parent().unwrap())?;
        let mut file = private_file(&path)?;
        ensure!(io::copy(&mut input.by_ref().take(size), &mut file)? == size, "short native log member");
        let pad = &mut block[..((512 - size % 512) % 512) as usize];
        input.read_exact(pad)?;
        ensure!(pad.iter().all(|&b| b == 0), "invalid native archive padding");
    }
    unreachable!()
}

fn transfer(adb: &Adb, dir: &Path) -> Result<(usize, u64)> {
    let mut child = adb
        .adb()
        .arg("exec-out")
        .arg(adb.root_cmd(&script()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = receive(BufReader::new(child.stdout.take().unwrap()), dir);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let counts = result.context("reading native diagnostics from adb")?;
    ensure!(status.success(), "adb failed during native log transfer");
    Ok(counts)
}

struct Archive {
    dir: PathBuf,
    keep: bool,
}
impl Drop for Archive {
    fn drop(&mut self) {
        if !self.keep && fs::remove_dir_all(&self.dir).is_err() {
            eprintln!("pull-log: could not remove the private native archive from the output directory");
        }
    }
}

pub fn pull(serial: Option<&str>, out: &Path, keep: bool, cache: Option<&Path>) -> Result<()> {
    // adb diagnostics can include wireless serials (addresses) or arbitrary device output.
    let adb = Adb::connect(serial).map_err(|_| anyhow::anyhow!("select one ready adb device with --serial"))?;
    adb.need_root().map_err(|_| anyhow::anyhow!("native log pull requires root"))?;
    if let Some(path) = cache {
        ensure!(path.is_file(), "--dyld-cache requires a readable local main cache");
    }
    DirBuilder::new().recursive(true).mode(0o700).create(out)?;
    ensure!(!out.is_symlink(), "refusing a symlink output directory");
    for name in [TEXT_FILE, HEALTH_FILE, KEYBOARD_FILE, HAPTICS_FILE] {
        ensure!(
            !out.join(name).try_exists()? && !out.join(name).is_symlink(),
            "use a fresh output directory for each native pull"
        );
    }
    let dir = out.join("native");
    DirBuilder::new().mode(0o700).create(&dir).context("use a fresh output directory for each native pull")?;
    let mut archive = Archive { dir: dir.clone(), keep: false };
    let (traces, bytes) = transfer(&adb, &dir)?;
    archive.keep = keep;
    println!("pull-log: {traces} current native traces, {bytes} bytes including metadata");
    // Keep decoder warnings, example lines and process names off the console. Run the same
    // host CLI so the cache path never reaches a root shell or the device.
    let mut show = Command::new(std::env::current_exe()?);
    show.args(["ioslog", "show"]).arg(&dir).args(["--boot", "last"]);
    if let Some(main) = cache {
        show.arg("--dyld-cache").arg(main);
    }
    let text = out.join(TEXT_FILE);
    let file = private_file(&text).context("use a fresh output directory for each native pull")?;
    let status = show.stdin(Stdio::null()).stdout(file).stderr(Stdio::null()).status()?;
    if !status.success() || text.metadata()?.len() == 0 {
        fs::remove_file(&text)?;
        bail!("native ioslog decode failed or produced no entries; check the cache and retry with --keep");
    }
    drop(archive);
    let source = text.to_str().context("non-UTF8 output path")?;
    for (table, name) in [
        (oneios_ioslog::health::KINDS, HEALTH_FILE),
        (oneios_ioslog::keyboard::KEYBOARD, KEYBOARD_FILE),
        (oneios_ioslog::haptics::HAPTICS, HAPTICS_FILE),
    ] {
        let report = oneios_ioslog::health::read_with(table, source, &Default::default(), "last", 3)
            .map_err(|_| anyhow::anyhow!("could not read native log for {name}"))?;
        private_file(&out.join(name))?.write_all(report.text(oneios_ioslog::health::TOP, true).as_bytes())?;
    }
    println!("pull-log: private ioslog.txt and health, keyboard and haptics reports written");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const TRACE: &str = "diagnostics/Persist/0000000000000059.tracev3";
    const META: &str = "uuidtext/AB/012345678901234567890123456789";

    fn scratch(tag: &str) -> Archive {
        let dir = std::env::temp_dir().join(format!("oneios-native-{tag}-{}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Archive { dir, keep: false }
    }

    #[test]
    fn only_named_regular_files_in_the_same_live_takeover() {
        let fake = scratch("session");
        let root = &fake.dir;
        let db = root.join("ikernel-root/private/var/db");
        let cmd = root.join("proc/42/cmdline");
        let marker = root.join("session/xnuhost.pid");
        let old = db.join("diagnostics/Special/0000000000000011.tracev3");
        for p in [&cmd, &marker, &old, &db.join(TRACE), &db.join(META)] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        fs::write(&marker, "42\n").unwrap();
        fs::write(&old, "private").unwrap();
        fs::write(db.join(META), "table").unwrap();
        fs::write(db.join("diagnostics/Persist/123.tracev3"), "private").unwrap();
        symlink(&old, db.join("diagnostics/Persist/0000000000000022.tracev3")).unwrap();
        let past = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000);
        for p in [&old, &marker, &db.join(META)] {
            File::options().write(true).open(p).unwrap().set_modified(past).unwrap();
        }
        let script = script();
        assert!(!script.contains(['\'', '\0']) && !script.contains("data.img") && !script.contains("ioslog.log"));
        let shell = script
            .replace(STAGE, "\"$FAKE\"")
            .replace("/proc/", "$FAKE/proc/")
            .replace("toybox tar", "tar --format=ustar");
        let run = |s: &str| Command::new("sh").env("FAKE", root).args(["-c", s]).output().unwrap().stdout;
        fs::write(&cmd, b"/bin/xnuhost\0--mode\0takeover\0").unwrap();
        assert_eq!(run(&shell), b"CLOSED\n");
        fs::write(&cmd, b"/bin/xnuhost\0--mode\0ikernel\0").unwrap();
        assert_eq!(run(&shell), b"EMPTY\n");
        fs::write(db.join(TRACE), "trace").unwrap();
        let bytes = run(&shell);
        let dest = scratch("output");
        assert_eq!(receive(bytes.as_slice(), &dest.dir).unwrap(), (1, 10));
        assert_eq!(fs::read(dest.dir.join("db").join(META)).unwrap(), b"table");
        assert_eq!(dest.dir.join("db").join(TRACE).metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let changed = run(&shell.replace("&& echo DONE", "&& :"));
        assert!(receive(changed.as_slice(), &scratch("changed").dir).is_err());
        fs::rename(db.join("diagnostics"), db.join("elsewhere")).unwrap();
        symlink("elsewhere", db.join("diagnostics")).unwrap();
        assert!(run(&shell).is_empty());
    }

    #[test]
    fn reject_unsafe_names_links_duplicates_truncation_and_metadata_only() {
        fn entry(name: &str, kind: u8, size: u64) -> Vec<u8> {
            let mut h = vec![0; 512];
            h[..name.len()].copy_from_slice(name.as_bytes());
            h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
            h[148..156].fill(b' ');
            h[156] = kind;
            h[257..262].copy_from_slice(b"ustar");
            let sum = h.iter().map(|&b| u64::from(b)).sum::<u64>();
            h[148..154].copy_from_slice(format!("{sum:06o}").as_bytes());
            h
        }
        let dest = scratch("reject");
        let reject = |records: &[u8]| {
            let stream = [b"START\n".as_slice(), records, &[0; 1024], b"DONE\n"].concat();
            let error = receive(stream.as_slice(), &dest.dir).unwrap_err();
            assert!(!format!("{error:#}").contains("PRIVATE"));
        };
        for name in [
            "../PRIVATE",
            "/PRIVATE",
            "diagnostics/Persist/../PRIVATE",
            "diagnostics/Signpost/0000000000000011.tracev3",
            "uuidtext/ab/PRIVATE",
            "uuidtext/ab/123",
            "diagnostics/Persist/000000000000000g.tracev3",
        ] {
            reject(&entry(name, b'0', 0));
        }
        for kind in b"12xLK5" {
            reject(&entry(TRACE, *kind, 0));
        }
        let mut bad = entry(TRACE, b'0', 0);
        bad[150] ^= 1;
        reject(&bad);
        reject(&entry(TRACE, b'0', MAX_BYTES + 1));
        reject(&entry(META, b'0', 0));
        reject(&entry(TRACE, b'0', 0).repeat(2));
        assert!(receive(&b"START\nPRIVATE"[..], &dest.dir).is_err());
    }
}
