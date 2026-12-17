//! Apply the matching guest side of an installed runtime once, before takeover.
//! Keep signed files and launchd's DNS-SD ownership together. Only touch the
//! known V54 default root. Other firmware and custom roots remain user-managed.

use super::super::{airplay_clock_default, camera_lens_map, CameraLenses, AIRPLAY_PREFS, CAMERA_PREFS};
use super::{check_bundle, optional, regular, sync_native_cellular, TREE_SHA};
use anyhow::{ensure, Context, Result};
use oneios_fwprep::{camera, launchd};
use oneios_package::pack;
use std::fs::{self, DirBuilder, Permissions};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const STAMP: &str = "System/Library/Caches/idroid/oneios-guest.sha256";
const TREE: &str = "System/Library/Caches/idroid/DeviceTree";
const LAUNCHD: &str = "System/Library/xpc/launchd.plist";
const STOCK: &str = "System/Library/xpc/launchd.plist.orig";
const DISABLED: &str = "private/var/db/com.apple.xpc.launchd/disabled.plist";
const CAM: &str = "System/Library/PrivateFrameworks/CMCapture.framework/V54/AVCaptureSession.plist";
const CAM_ORIG: &str =
    "System/Library/PrivateFrameworks/CMCapture.framework/V54/AVCaptureSession.plist.idroid-original";
const REGISTRY: &str = "System/Library/Caches/idroid/registry.bin";

pub(super) fn v54(root: &Path) -> Result<bool> {
    let dt = root.join(TREE);
    Ok(optional(&dt)?.is_some() && regular(&dt)? == 68_474 && oneios_common::sha256_file(dt)?.1 == TREE_SHA)
}

pub(super) struct Payload {
    files: Vec<(PathBuf, String, u32)>,
    stamp: String,
}

impl Payload {
    pub(super) fn load(stage: &Path) -> Result<Self> {
        let runtime = stage.join("runtime");
        let bundle = check_bundle(stage)?;
        let mut files = Vec::new();
        for (rel, mode) in pack::ikernel_guest_files() {
            files.push((runtime.join(pack::IKERNEL_GUEST).join(rel), rel.to_owned(), mode));
        }
        for name in ["Info.plist", "reims-graphics", "wire-version-3"] {
            let mode = if name == "reims-graphics" { 0o755 } else { 0o644 };
            files.push((bundle.join(name), format!("System/Library/Extensions/reims-graphics.bundle/{name}"), mode));
        }
        let sums = stage.join("runtime.sha256");
        regular(&sums)?;
        let stamp = oneios_common::sha256_file(sums)?.1;
        for (src, _, _) in &files {
            let size = regular(src).context("incomplete iKernel guest kit. Update the runtime")?;
            ensure!(size > 0 || src.ends_with("wire-version-3"), "empty guest file {}", src.display());
        }
        Ok(Self { files, stamp })
    }

    pub(super) fn current(&self, root: &Path) -> Result<bool> {
        let stamp = root.join(STAMP);
        if optional(&stamp)?.is_none() {
            return Ok(false);
        }
        regular(&stamp)?;
        Ok(fs::read_to_string(stamp)? == self.stamp)
    }

    pub(super) fn install(&self, stage: &Path, root: &Path, config: &str) -> Result<()> {
        ensure!(v54(root)?, "unexpected iKernel DeviceTree");
        let base = stage.join(".ikernel-guest-update");
        DirBuilder::new().mode(0o700).create(&base).context("check for an interrupted .ikernel-guest-update")?;
        let cleanup = oneios_common::job::temp(&base);
        let tmp = base.join("new");
        fs::create_dir(&tmp)?;
        let sums = fs::read_to_string(stage.join("runtime.sha256"))?;
        let mut updates = Vec::new();
        for (source, rel, mode) in &self.files {
            let file = source.strip_prefix(stage.join("runtime"))?.to_str().context("guest file name")?;
            let target = tmp.join(rel);
            fs::create_dir_all(target.parent().unwrap())?;
            fs::copy(source, &target)?;
            let hash = oneios_common::sha256_file(&target)?.1;
            ensure!(
                sums.lines().any(|line| {
                    let mut fields = line.split_ascii_whitespace();
                    fields.next() == Some(&hash) && fields.next() == Some(file) && fields.next().is_none()
                }),
                "unverified runtime file {file}"
            );
            updates.push((rel.as_str(), *mode));
        }
        pack::check_ikernel_guest(&tmp).map_err(|e| match e {
            pack::Stop::Failed(s) | pack::Stop::Refused(s) => anyhow::anyhow!(s),
        })?;
        // Prepare the same stock job migration as sync-v54, without rewriting
        // system-wide preferences or resetting user launchctl overrides.
        for rel in [LAUNCHD, STOCK, DISABLED, CAMERA_PREFS, AIRPLAY_PREFS, REGISTRY] {
            let path = tmp.join(rel);
            fs::create_dir_all(path.parent().unwrap())?;
            if optional(&root.join(rel))?.is_some() {
                regular(&root.join(rel))?;
                fs::copy(root.join(rel), path)?;
            }
        }
        ensure!(tmp.join(LAUNCHD).is_file(), "missing native launchd cache");
        launchd::restore_pruned_jobs(&tmp, sync_native_cellular(config)?).map_err(|e| anyhow::anyhow!("{e}"))?;
        launchd::ensure_own_jobs(&tmp).map_err(|e| anyhow::anyhow!("{e}"))?;
        launchd::validate_native_dns(&tmp.join(LAUNCHD)).map_err(|e| anyhow::anyhow!("{e}"))?;
        if tmp.join(DISABLED).is_file() {
            updates.push((DISABLED, 0o644));
        }
        let airplay = tmp.join(AIRPLAY_PREFS);
        let prior = if airplay.exists() { Some(fs::read(&airplay)?) } else { None };
        if let Some(bytes) = airplay_clock_default(prior.as_deref()).map_err(|e| anyhow::anyhow!("{e}"))? {
            fs::write(airplay, bytes)?;
            updates.push((AIRPLAY_PREFS, 0o600));
        }
        camera::default_camera_encoding(&tmp).map_err(|e| anyhow::anyhow!("{e}"))?;
        updates.push((CAMERA_PREFS, 0o600));
        camera::publish_camera_services(&tmp.join(REGISTRY)).map_err(|e| anyhow::anyhow!("{e}"))?;
        updates.push((REGISTRY, 0o644));
        // A busy or unavailable camera HAL must not block startup or
        // substitute another phone's lenses. Leave its saved profile alone.
        match prepare_camera(stage, root, &tmp) {
            Ok(()) => {
                if tmp.join(CAM_ORIG).is_file() {
                    updates.push((CAM_ORIG, 0o644));
                }
                updates.push((CAM, 0o644));
            }
            Err(e) => eprintln!("iKernel: retaining current camera profile ({e})"),
        }
        updates.push((LAUNCHD, 0o644));
        fs::create_dir_all(tmp.join(STAMP).parent().unwrap())?;
        fs::write(tmp.join(STAMP), &self.stamp)?;
        updates.push((STAMP, 0o600));

        publish(cleanup, root, &updates)
    }
}

fn publish(cleanup: oneios_common::job::Temp, root: &Path, updates: &[(&str, u32)]) -> Result<()> {
    let base = cleanup.path();
    let mut applied = Vec::new();
    if let Err(error) = publish_files(base, root, updates, &mut applied) {
        for (dst, old) in applied.into_iter().rev() {
            let rollback = if let Some(src) = old { fs::rename(src, dst) } else { fs::remove_file(dst) };
            if let Err(e) = rollback {
                let base = base.to_owned();
                cleanup.keep();
                return Err(error.context(format!("rollback failed ({e}). Saved prior files in {}", base.display())));
            }
        }
        return Err(error);
    }
    Ok(())
}

fn prepare_camera(stage: &Path, root: &Path, tmp: &Path) -> Result<()> {
    let prop = Command::new("/system/bin/getprop").arg("ro.product.model").output()?;
    ensure!(prop.status.success(), "model unavailable");
    let model = std::str::from_utf8(&prop.stdout)?.trim();
    let camctl = stage.join("runtime/bin/camctl");
    regular(&camctl)?;
    let inventory = Command::new("/system/bin/toybox")
        .args(["timeout", "-k", "1", "12"])
        .arg(camctl)
        .args(["--backend", "hal", "inventory"])
        .output()?;
    ensure!(inventory.status.success(), "camera HAL inventory unavailable");
    let lenses = camera_lens_map(model, CameraLenses::Auto, Some(std::str::from_utf8(&inventory.stdout)?))?;
    let saved = optional(&root.join(CAM_ORIG))?.is_some();
    let source = root.join(if saved { CAM_ORIG } else { CAM });
    regular(&source)?;
    let original = fs::read(source)?;
    let patched = camera::configure_camera_profile(&original, &lenses).map_err(|e| anyhow::anyhow!("{e}"))?;
    fs::create_dir_all(tmp.join(CAM).parent().unwrap())?;
    if !saved {
        fs::write(tmp.join(CAM_ORIG), original)?;
    }
    fs::write(tmp.join(CAM), patched)?;
    Ok(())
}

// Only constant relative names enter here. Never create through a guest link.
fn parent_dirs(root: &Path, rel: &str) -> Result<()> {
    let mut path = root.to_path_buf();
    for name in Path::new(rel).parent().unwrap().components() {
        path.push(name);
        if let Some(meta) = optional(&path)? {
            ensure!(meta.is_dir(), "expected a directory at {}", path.display());
        } else {
            fs::create_dir(&path)?;
            fs::set_permissions(&path, Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

fn publish_files(
    base: &Path,
    root: &Path,
    updates: &[(&str, u32)],
    applied: &mut Vec<(PathBuf, Option<PathBuf>)>,
) -> Result<()> {
    for &(rel, mode) in updates {
        parent_dirs(root, rel)?;
        let src = base.join("new").join(rel);
        let dst = root.join(rel);
        let old = if optional(&dst)?.is_some() {
            regular(&dst)?;
            let bytes = fs::read(&src)?;
            if fs::read(&dst)? == bytes
                && (matches!(rel, CAMERA_PREFS | AIRPLAY_PREFS)
                    || fs::metadata(&dst)?.permissions().mode() & 0o777 == mode)
            {
                continue;
            }
            if matches!(rel, CAMERA_PREFS | AIRPLAY_PREFS) {
                // Preserve mobile ownership and Darwin uid/mode xattrs as in sync-v54.
                let status = Command::new("cp").args(["-p", "--preserve=xattr"]).arg(&dst).arg(&src).status()?;
                ensure!(status.success(), "could not preserve the original {rel} metadata");
                fs::write(&src, bytes)?;
            } else {
                fs::set_permissions(&src, Permissions::from_mode(mode))?;
            }
            let backup = base.join("old").join(rel);
            fs::create_dir_all(backup.parent().unwrap())?;
            fs::hard_link(&dst, &backup)?;
            Some(backup)
        } else {
            fs::set_permissions(&src, Permissions::from_mode(mode))?;
            None
        };
        fs::rename(&src, &dst)?;
        applied.push((dst, old));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn setup_work(stage: &Path) -> oneios_common::job::Temp {
        let base = stage.join("work");
        fs::create_dir_all(base.join("new")).unwrap();
        oneios_common::job::temp(base)
    }

    #[test]
    fn late_failure_restores_prior_files_and_does_not_publish_version() {
        let (stage, _guard) = super::super::tests::fixture();
        let work = setup_work(&stage);
        let tmp = work.path().join("new");
        let root = stage.join("ikernel-root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("existing"), b"old").unwrap();
        fs::write(tmp.join("existing"), b"new").unwrap();
        fs::write(tmp.join("helper"), b"new").unwrap();
        symlink(&stage, root.join("escape")).unwrap();
        assert!(publish(
            work,
            &root,
            &[("existing", 0o755), ("helper", 0o755), ("escape/file", 0o644), (STAMP, 0o600)]
        )
        .is_err());
        assert_eq!(fs::read(root.join("existing")).unwrap(), b"old");
        assert!(!root.join("helper").exists());
        assert!(!root.join(STAMP).exists());
        assert!(!stage.join("file").exists());
    }

    #[test]
    fn release_marker_is_written_last_and_explicit_preferences_survive_updates() {
        let (stage, _guard) = super::super::tests::fixture();
        let work = setup_work(&stage);
        let tmp = work.path().join("new");
        let root = stage.join("ikernel-root");
        fs::create_dir(&root).unwrap();
        parent_dirs(&root, AIRPLAY_PREFS).unwrap();
        fs::write(root.join(AIRPLAY_PREFS), b"old").unwrap();
        fs::set_permissions(root.join(AIRPLAY_PREFS), Permissions::from_mode(0o640)).unwrap();
        parent_dirs(&tmp, AIRPLAY_PREFS).unwrap();
        parent_dirs(&tmp, STAMP).unwrap();
        fs::write(tmp.join(AIRPLAY_PREFS), b"merged").unwrap();
        fs::write(tmp.join(STAMP), b"installed").unwrap();
        let mut payload = Payload { files: Vec::new(), stamp: "installed".into() };
        assert!(!payload.current(&root).unwrap());
        publish(work, &root, &[(AIRPLAY_PREFS, 0o600), (STAMP, 0o600)]).unwrap();
        assert_eq!(fs::read(root.join(AIRPLAY_PREFS)).unwrap(), b"merged");
        assert_eq!(fs::metadata(root.join(AIRPLAY_PREFS)).unwrap().permissions().mode() & 0o777, 0o640);
        assert!(payload.current(&root).unwrap());
        payload.stamp = "upgrade".into();
        assert!(!payload.current(&root).unwrap());
    }
}
