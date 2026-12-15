//! Prepare the takeover root before the switch drops Android services. This is
//! deliberately independent of the standalone developer root (ikernel/root).

mod guest;
mod repair;
use repair::{refuse_live_repair, repair_firmware};

use super::{enrich_identity_file, load_sync_identity_profile, sync_native_cellular, Adb};
use crate::adb::STAGE;
use anyhow::{ensure, Context, Result};
use oneios_fwprep::{install, launchd, registry};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const TREE: &str = "DeviceTree.v54ap.im4p";
const TREE_SHA: &str = "deca7bb0a630db97c48b11bfc52df1c08142ace26780ae91405afb54e6bbe4d6";
const PROFILE: &str = "runtime/lib/profiles/ios-27.2.1-iPhone18-2.toml";
const BUNDLE: &str = "reims-graphics.bundle";
const GIB: u64 = 1 << 30;
// Known plain 24B156 images. Verify the actual inputs, even after a fast
// image ID check. Guest newfs will run from the resulting System volume.
const VOLUMES: [(&str, u64, &str); 2] = [
    ("os.img", 10_580_131_840, "dbd4bad7728c37d0ba727aa2001c9927d83f05aa8783837f63a70a1a6bff9be8"),
    ("systemos.img", 6_322_913_280, "351e055403cbdbc44f8908b8bb98d5104f3297a0054df21a875cdc4b48145bbb"),
];

pub(super) fn remote(adb: &Adb, check: bool, repair: bool) -> Result<()> {
    adb.refuse_in_session()?;
    let option = if check {
        " --check"
    } else if repair {
        " --repair"
    } else {
        ""
    };
    let text = adb.root_ok(
        &format!("{STAGE}/runtime/bin/oneios-tool phone ikernel prepare-v54 --local {STAGE}{option}"),
        "preparing the native iKernel root",
    )?;
    print!("{text}");
    Ok(())
}

fn optional(path: &Path) -> Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| path.display().to_string()),
    }
}

fn regular(path: &Path) -> Result<u64> {
    let m = path.symlink_metadata().with_context(|| path.display().to_string())?;
    ensure!(m.is_file() && path.canonicalize()? == path, "expected an ordinary file at {}", path.display());
    Ok(m.len())
}

fn configured_root(stage: &Path) -> Result<(PathBuf, String)> {
    let mut configured = "";
    let mut config = String::new();
    for name in ["image/xnuhost.conf", "image/overlay/userland/xnuhost.conf", "config/xnuhost.conf"] {
        let path = stage.join(name);
        if optional(&path)?.is_some() {
            regular(&path)?;
            config.push_str(&fs::read_to_string(&path)?);
            config.push('\n');
        }
    }
    for line in config.lines() {
        if let Some(value) = line.trim_ascii().strip_prefix("ikernel-root=") {
            configured = value;
        }
    }
    // oneios_switch.sh binds the stage at /data in the session namespace.
    let path = Path::new(if configured.is_empty() { "/data/ikernel-root" } else { configured });
    ensure!(
        path.is_absolute() && !path.components().any(|part| part == Component::ParentDir),
        "ikernel-root must be an absolute guest path without '..'"
    );
    let root = match path.strip_prefix("/data") {
        Ok(rel) => stage.join(rel),
        Err(_) => path.to_owned(),
    };
    Ok((root, config))
}

fn verify_root(kernel: &Path, root: &Path) -> Result<()> {
    let status = Command::new(kernel)
        .arg("--root")
        .arg(root)
        .arg("--check-root")
        .output()
        .context("running iKernel's native root check")?;
    ensure!(
        status.status.success(),
        "incomplete iKernel root {}: {}. Preserve it and repair the installation or select XNU",
        root.display(),
        String::from_utf8_lossy(&status.stderr).trim()
    );
    Ok(())
}

fn disk_space(dir: &File, gib: u64) -> Result<()> {
    let mut vfs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: dir owns the descriptor and the writable struct is used only on success.
    let stat = unsafe {
        if libc::fstatvfs(dir.as_raw_fd(), vfs.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error()).context("checking free space for iKernel");
        }
        vfs.assume_init()
    };
    let available = u128::from(stat.f_bavail) * u128::from(stat.f_frsize);
    ensure!(
        available >= u128::from(gib * GIB),
        "iKernel needs {gib} GiB free on /data ({} GiB available)",
        available / u128::from(GIB)
    );
    Ok(())
}

fn tree_source(stage: &Path) -> Result<Option<PathBuf>> {
    // On-phone image builds retain this member. Older IPSWs used the same name.
    let cached = stage.join("make/inputs").join(TREE);
    if optional(&cached)?.is_some() && regular(&cached)? == 68_474 && oneios_common::sha256_file(&cached)?.1 == TREE_SHA
    {
        return Ok(Some(cached));
    }
    let profile = stage.join(PROFILE);
    regular(&profile).context("no cached V54 tree or bundled 24B156 profile. Update the runtime")?;
    ensure!(
        oneios_image::profile_os(profile.to_str().context("profile path")?)
            .is_some_and(|os| os.build == "24B156" && os.device == "iPhone18,2"),
        "wrong V54 firmware profile"
    );
    Ok(None)
}

fn fetch_tree(stage: &Path, work: &Path) -> Result<PathBuf> {
    println!("iKernel: fetching the 24B156 device tree from Apple's IPSW");
    let dest = work.join("inputs");
    oneios_image::fetch(
        stage.join(PROFILE).to_str().context("profile path")?,
        dest.to_str().context("inputs path")?,
        1,
        Some("devicetree"),
        None,
        false,
    )
    .map_err(|e| anyhow::anyhow!("V54 device tree fetch: {e}"))?;
    let path = dest.join(TREE);
    ensure!(regular(&path)? == 68_474 && oneios_common::sha256_file(&path)?.1 == TREE_SHA, "wrong 24B156 device tree");
    Ok(path)
}

fn check_bundle(stage: &Path) -> Result<PathBuf> {
    let bundle = stage.join("runtime/lib/guest").join(BUNDLE);
    for name in ["Info.plist", "reims-graphics", "wire-version-3"] {
        let len = regular(&bundle.join(name)).context("missing native Reims files. Update the runtime")?;
        ensure!(len > 0 || name == "wire-version-3", "empty Reims {name}");
    }
    Ok(bundle)
}

fn configure(root: &Path, config: &str) -> Result<()> {
    let baseband = Command::new("/system/bin/getprop")
        .arg("gsm.version.baseband")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok());
    let profile = load_sync_identity_profile(Some(config), baseband.as_deref());
    let dir = root.join(registry::REGISTRY_DIR);
    let (dt, _) = registry::read_device_tree(&dir.join(registry::REGISTRY_TREE)).map_err(|e| anyhow::anyhow!("{e}"))?;
    let reg = registry::build_registry_with_identity(&dt, true, &profile);
    fs::write(dir.join("registry.bin"), registry::serialize_registry(&registry::node_value(&reg)))?;
    enrich_identity_file(&dir.join("identity"), &profile)?;
    launchd::sync_ikernel_daemons(root, sync_native_cellular(config)?)
        .map_err(|e| anyhow::anyhow!("native daemons: {e}"))?;
    Ok(())
}

fn publish(work: &Path, root: &Path) -> Result<()> {
    // The disk lives beside the guest root. Publish the root last. Directory
    // rename cannot replace a nonempty directory, including an older Data tree.
    let disks = root.parent().context("no stage")?.join("disks");
    fs::rename(work.join("disks"), &disks).context("publishing the native APFS disk")?;
    if let Err(err) = fs::rename(work.join("root"), root) {
        fs::rename(&disks, work.join("disks")).context("rolling back native disk publication")?;
        return Err(err).context("publishing the native root");
    }
    Ok(())
}

// A concurrent fork can inherit the locked file description until its exec.
// Closing our descriptor alone would then leave the next check falsely busy.
struct StageLock(File);

impl Drop for StageLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(super) fn local_with_repair(stage: &Path, check: bool, repair: bool) -> Result<()> {
    let stage = &stage.canonicalize().context("opening OneiOS stage")?;
    if repair {
        refuse_live_repair(stage)?;
    }
    let kernel = stage.join("runtime/bin/ikernel");
    regular(&kernel)?;
    let stage_fd = File::open(stage)?;
    stage_fd.try_lock().context("another iKernel preparation is running")?;
    let lock = StageLock(stage_fd);
    let (root, config) = configured_root(stage)?;
    if repair {
        ensure!(root == stage.join("ikernel-root"), "automatic repair does not change a custom iKernel root");
    }
    if let Some(m) = optional(&root)? {
        ensure!(
            m.is_dir() && root.canonicalize()? == root,
            "refusing linked or non-directory iKernel root {}",
            root.display()
        );
        if fs::read_dir(&root)?.next().is_some() {
            if let Err(problem) = verify_root(&kernel, &root) {
                if !repair {
                    return Err(problem);
                }
                repair_firmware(stage, &lock.0, &kernel, &root, &problem)?;
            }
            if root == stage.join("ikernel-root") && guest::v54(&root)? {
                let payload = guest::Payload::load(stage)?;
                if !payload.current(&root)? {
                    if check {
                        println!("iKernel root needs preparation before takeover (V54 guest update)");
                        return Ok(());
                    }
                    payload.install(stage, &root, &config)?;
                    println!("iKernel guest updated");
                }
            }
            println!("iKernel root ready");
            return Ok(());
        }
    }
    ensure!(!repair, "iKernel root is missing or empty; use normal first-time preparation instead of repair");
    ensure!(
        root == stage.join("ikernel-root"),
        "custom ikernel-root {} is missing or empty. Prepare it or clear the override",
        root.display()
    );
    ensure!(
        optional(&stage.join("disks"))?.is_none(),
        "a previous native disks directory exists. Preserve it and repair the original iKernel root"
    );
    let work = stage.join(".ikernel-prepare");
    ensure!(
        optional(&work)?.is_none(),
        "an interrupted .ikernel-prepare directory exists. Inspect and move it aside before retrying"
    );
    let image = stage.join("image");
    let info = fs::read_to_string(stage.join("image.conf"))?;
    ensure!(
        info.lines().any(|l| l == "build=24B156"),
        "automatic iKernel preparation needs iPhone18,2 build 24B156. Select XNU for other images"
    );
    for (name, size, _) in VOLUMES {
        ensure!(
            regular(&image.join(name))? == size,
            "unexpected {name} size. Install the original iPhone18,2 24B156 image"
        );
    }
    let payload = guest::Payload::load(stage)?;
    let tree = tree_source(stage)?;
    disk_space(&lock.0, 24)?;
    if check {
        println!(
            "iKernel root needs preparation before takeover ({})",
            if tree.is_some() { "local image" } else { "Apple device tree download required" }
        );
        return Ok(());
    }
    println!("iKernel: verifying the 24B156 system and OS cryptex");
    for (name, _, hash) in VOLUMES {
        ensure!(
            oneios_common::sha256_file(image.join(name))?.1 == hash,
            "unexpected 24B156 {name} SHA-256. Restore the original image"
        );
    }

    fs::DirBuilder::new()
        .mode(0o700)
        .create(&work)
        .context("creating .ikernel-prepare (check for an interrupted preparation)")?;
    let _cleanup = oneios_common::job::temp(&work);
    let tree = match tree {
        Some(path) => path,
        None => fetch_tree(stage, &work)?,
    };
    let tmp = work.join("root");
    fs::create_dir(&tmp)?;
    install::install_v54_image(&image, &tree, &tmp, &kernel).map_err(|e| anyhow::anyhow!("preparing V54: {e}"))?;
    configure(&tmp, &config)?;
    payload.install(stage, &tmp, &config)?;
    verify_root(&kernel, &tmp)?;
    disk_space(&lock.0, 2)?;
    publish(&work, &root)?;
    println!("iKernel root prepared");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(super) fn fixture() -> (PathBuf, oneios_common::job::Temp) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "oneios-v54-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let cleanup = oneios_common::job::temp(&path);
        fs::create_dir_all(path.join("runtime/bin")).unwrap();
        let kernel = path.join("runtime/bin/ikernel");
        fs::write(
            &kernel,
            r#"#!/bin/sh
[ "$#" = 3 ] && [ "$1" = --root ] && [ "$3" = --check-root ] && [ -s "$2/fixture.cache" ] || exit 2
"#,
        )
        .unwrap();
        fs::set_permissions(&kernel, fs::Permissions::from_mode(0o700)).unwrap();
        (path, cleanup)
    }

    fn local(stage: &Path, check: bool) -> Result<()> {
        local_with_repair(stage, check, false)
    }

    #[test]
    fn stage_unlocks_even_when_a_child_keeps_a_duplicate_descriptor() {
        let (stage, _cleanup) = fixture();
        let file = File::open(&stage).unwrap();
        file.try_lock().unwrap();
        let lock = StageLock(file);
        let inherited = lock.0.try_clone().unwrap();
        let next = File::open(&stage).unwrap();
        assert!(matches!(next.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(lock);
        next.try_lock().unwrap();
        drop(inherited);
    }

    #[test]
    fn prepared_guest_needs_no_inputs_and_partial_data_is_preserved() {
        let (stage, _cleanup) = fixture();
        let root = stage.join("ikernel-root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("user-data"), b"keep").unwrap();
        for check in [true, false] {
            assert!(local(&stage, check).unwrap_err().to_string().contains("incomplete iKernel root"));
            assert_eq!(fs::read(root.join("user-data")).unwrap(), b"keep");
        }
        fs::write(root.join("fixture.cache"), b"valid").unwrap();
        local(&stage, true).unwrap();
        local(&stage, false).unwrap();
        assert_eq!(fs::read(root.join("user-data")).unwrap(), b"keep");
        assert!(!stage.join(".ikernel-prepare").exists());
    }

    #[test]
    fn checks_effective_session_root_and_never_installs_to_overrides_or_links() {
        let (stage, _cleanup) = fixture();
        fs::create_dir_all(stage.join("image/overlay/userland")).unwrap();
        fs::create_dir(stage.join("config")).unwrap();
        fs::write(stage.join("image/xnuhost.conf"), "ikernel-root=/data/old").unwrap();
        fs::write(stage.join("image/overlay/userland/xnuhost.conf"), "ikernel-root=/data/other").unwrap();
        let config = stage.join("config/xnuhost.conf");
        fs::write(&config, "ikernel-root=/data/custom\n").unwrap();
        assert!(local(&stage, false).unwrap_err().to_string().contains("custom ikernel-root"));
        assert!(!stage.join("custom").exists());
        fs::create_dir(stage.join("custom")).unwrap();
        fs::write(stage.join("custom/fixture.cache"), b"valid").unwrap();
        local(&stage, true).unwrap();
        fs::write(&config, "ikernel-root=/data/../custom").unwrap();
        assert!(local(&stage, false).is_err());
        fs::write(&config, "ikernel-root=/data/ikernel-root").unwrap();
        symlink("custom", stage.join("ikernel-root")).unwrap();
        assert!(local(&stage, false).unwrap_err().to_string().contains("linked"));
    }

    #[test]
    fn first_install_refuses_interrupted_work_existing_disks_or_wrong_image() {
        let (stage, _cleanup) = fixture();
        fs::create_dir(stage.join("ikernel-root")).unwrap();
        for dir in [".ikernel-prepare", "disks"] {
            fs::create_dir(stage.join(dir)).unwrap();
            assert!(local(&stage, true).unwrap_err().to_string().contains(dir));
            fs::remove_dir(stage.join(dir)).unwrap();
        }
        fs::write(stage.join("image.conf"), "build=24A446\n").unwrap();
        assert!(local(&stage, false).unwrap_err().to_string().contains("24B156"));
        assert!(!stage.join(".ikernel-prepare").exists());
    }

    #[test]
    fn publication_rolls_back_if_someone_created_guest_data() {
        let (stage, _cleanup) = fixture();
        let work = stage.join(".ikernel-prepare");
        let root = stage.join("ikernel-root");
        fs::create_dir_all(work.join("disks")).unwrap();
        fs::write(work.join("disks/disk0s1"), b"new").unwrap();
        fs::create_dir(work.join("root")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("user-data"), b"keep").unwrap();
        assert!(publish(&work, &root).is_err());
        assert_eq!(fs::read(root.join("user-data")).unwrap(), b"keep");
        assert_eq!(fs::read(work.join("disks/disk0s1")).unwrap(), b"new");
        assert!(!stage.join("disks").exists());
    }
}
