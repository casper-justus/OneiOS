//! A small, private rollback set for an in-place native update.
//! Never traverse the guest Data tree or access app containers.
use super::{refuse_running, sha256_file_local};
use crate::adb::{Adb, STAGE};
use anyhow::{ensure, Context, Result};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

const VGPU: &str = "runtime/lib/libreims_vgpu.so";
const PARTS: &[&str] = &[
    "runtime/bin/ikernel",
    "runtime/bin/ikernel-gpuhost",
    VGPU,
    "runtime/bin/xnuhost",
    "runtime/bin/oneios-audio",
    "runtime/bin/oneios-camera",
    "runtime/bin/camctl",
    "ikernel-root/Library/Audio/Plug-Ins/HAL/iDroidAudio.driver/iDroidAudio",
    "ikernel-root/Library/Audio/Plug-Ins/HAL/iDroidAudio.driver/Info.plist",
    "runtime/lib/guest/reims-graphics.bundle/reims-graphics",
    "runtime/lib/guest/reims-graphics.build.json",
    "ikernel-root/System/Library/Extensions/reims-graphics.bundle/reims-graphics",
    "ikernel-root/System/Library/PrivateFrameworks/CMCapture.framework/V54/AVCaptureSession.plist",
    "ikernel-root/System/Library/MediaCapture/ISP.mediacapture",
    "ikernel-root/System/Library/xpc/launchd.plist",
    "ikernel-root/private/var/db/com.apple.xpc.launchd/disabled.plist",
    "ikernel-root/usr/libexec/idroid-dns",
    "ikernel-root/usr/local/lib/liboneios-ultra-island.dylib",
    "ikernel-root/Applications/OneiOS.app/OneiOS",
    "ikernel-root/Applications/OneiOS.app/Info.plist",
    "ikernel-root/Applications/OneiOS.app/AppIcon60x60@2x.png",
    "ikernel-root/Applications/OneiOS.app/AppIcon60x60@3x.png",
];
const MAX: u64 = 64 << 20;

fn manifest() -> String {
    format!(
        r#"set -e
cd {STAGE}
if pidof xnuhost ikernel >/dev/null 2>&1; then echo 'stop iOS before backup'; exit 3; fi
for f in {}; do
    [ -e "$f" ] || continue
    [ -f "$f" ] && [ ! -L "$f" ] && [ "$(realpath "$f")" = "{STAGE}/$f" ] || exit 2
    sha256sum "$f"
done
"#,
        PARTS.join(" ")
    )
}

pub(super) fn run(adb: &Adb, out: &Path) -> Result<()> {
    adb.refuse_in_session()?;
    refuse_running(adb)?;
    let script = manifest();
    let files = adb.root_ok(&script, "reading rollback manifest")?;
    ensure!(files.lines().any(|line| line.ends_with("  runtime/bin/ikernel")), "missing native runtime");
    fs::DirBuilder::new().mode(0o700).create(out).context("select a new private output directory")?;
    let mut count = 0;
    for line in files.lines() {
        let (sha, rel) = line.split_once("  ").context("unexpected manifest format")?;
        ensure!(
            PARTS.contains(&rel) && sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid rollback entry"
        );
        let file = out.join(rel);
        fs::create_dir_all(file.parent().unwrap())?;
        let mut dest = fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&file)?;
        let mut child = adb.exec_out(&adb.root_cmd(&format!("cat {STAGE}/{rel}")))?;
        let limit = if rel == VGPU { 256 << 20 } else { MAX };
        let n = io::copy(&mut child.stdout.take().context("missing adb output")?.take(limit + 1), &mut dest);
        let status = child.wait()?;
        ensure!(n? <= limit && status.success() && sha256_file_local(&file)? == sha, "backup failed for {rel}");
        count += 1;
    }
    adb.refuse_in_session()?;
    ensure!(adb.root_ok(&script, "verifying rollback manifest")? == files, "staged files changed during backup");
    // A failed or interrupted backup never gets a completion manifest.
    fs::write(out.join("SHA256SUMS"), files)?;
    println!("Verified {count} native files in {}", out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_fixed_components_and_never_user_content() {
        let script = manifest();
        assert!(script.contains("iDroidAudio.driver/iDroidAudio"));
        assert!(script.contains("iDroidAudio.driver/Info.plist"));
        assert!(script.contains("runtime/bin/oneios-camera"));
        assert!(script.contains("runtime/bin/camctl"));
        assert!(script.contains("runtime/bin/ikernel-gpuhost"));
        assert!(script.contains(VGPU));
        assert!(script.find("pidof").unwrap() < script.find("sha256sum").unwrap());
        for p in PARTS {
            assert!(p.starts_with("runtime/") || p.starts_with("ikernel-root/"));
            assert!(!p.contains("..") && !p.contains("/mobile/"));
            assert!(p.bytes().all(|b| b.is_ascii_alphanumeric() || b"@._/-".contains(&b)));
        }
    }
}
