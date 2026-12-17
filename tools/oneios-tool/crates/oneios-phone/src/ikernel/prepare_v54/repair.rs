//! Explicit, non-destructive recovery of the staged V54 firmware.

use super::{disk_space, optional, regular, verify_root, VOLUMES};
use anyhow::{bail, ensure, Context, Result};
use oneios_fwprep::install;
use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(super) fn refuse_live_repair(stage: &Path) -> Result<()> {
    let path = stage.join("session/xnuhost.pid");
    if optional(&path)?.is_none() {
        return Ok(());
    }
    regular(&path)?;
    if let Ok(pid) = fs::read_to_string(path)?.trim().parse::<u32>() {
        match fs::read(format!("/proc/{pid}/cmdline")) {
            Ok(cmd) => ensure!(
                !cmd.split(|&b| b == 0).any(|arg| arg.ends_with(b"xnuhost")),
                "an iOS session is running: return to One UI before repairing iKernel"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e).context("checking whether iOS is running before repair"),
        }
    }
    Ok(())
}

pub(super) fn repair_firmware(
    stage: &Path,
    stage_fd: &File,
    kernel: &Path,
    root: &Path,
    problem: &anyhow::Error,
) -> Result<()> {
    ensure!(root == stage.join("ikernel-root"), "{problem}. Automatic repair does not change a custom iKernel root");
    let launchd = root.join("sbin/launchd");
    let message = problem.to_string();
    if message.contains("/sbin/launchd: No such file or directory") && optional(&launchd)?.is_none() {
        return repair_launchd(stage, stage_fd, kernel, root, &launchd);
    }
    ensure!(
        message.contains("cache directory ") || message.contains("dyld_shared_cache_arm64e"),
        "{problem}. This repair can restore a missing launchd or the dyld cache; other system files were not changed"
    );
    let image = verified_image(stage, root, stage_fd, 1, 10)?;

    let work = stage.join(".ikernel-cryptex-repair");
    fs::DirBuilder::new().mode(0o700).create(&work).context(
        "cannot start iKernel repair; check for a previous .ikernel-cryptex-repair backup (never removed automatically)",
    )?;
    let cleanup = oneios_common::job::temp(&work);
    let candidate = work.join("OS");
    fs::create_dir(&candidate)?;
    println!("iKernel: restoring the 24B156 cryptex and shared cache");
    install::extract_v54_os_cryptex(&image, &candidate)
        .map_err(|e| anyhow::anyhow!("restoring the OS cryptex: {e}"))?;
    disk_space(stage_fd, 2)?;

    // Never follow a redirected directory or go near private/var or the native APFS disk.
    let mut parent = root.to_owned();
    for part in ["private", "preboot", "Cryptexes"] {
        parent.push(part);
        if optional(&parent)?.is_none() {
            fs::create_dir(&parent)?;
        }
        require_direct_dir(&parent)?;
    }
    let live = parent.join("OS");
    let had_old = optional(&live)?.is_some();
    refuse_live_repair(stage)?;
    if had_old {
        require_direct_dir(&live)?;
    }

    // From this point the work folder may hold the old firmware. Never let cleanup remove it,
    // even if the process is interrupted or the rollback fails.
    cleanup.keep();
    publish_cryptex(&candidate, &live, had_old, || verify_root(kernel, root))?;
    if had_old {
        println!("iKernel: original OS cryptex preserved at {}", candidate.display());
    } else {
        fs::remove_dir(&work).ok();
    }
    println!("iKernel: repaired the OS cryptex; iOS data was not changed");
    Ok(())
}

fn verified_image(stage: &Path, root: &Path, stage_fd: &File, index: usize, min_gib: u64) -> Result<PathBuf> {
    regular(&root.join(".system-volume")).context("no standard firmware install marker; existing files kept")?;
    let build = install::root_build(root).map_err(|e| anyhow::anyhow!("checking the installed iKernel build: {e}"))?;
    ensure!(
        build == "24B156",
        "automatic iKernel repair needs an existing 24B156 root; found {build}. Existing files kept"
    );
    let info = stage.join("image.conf");
    regular(&info)?;
    ensure!(
        fs::read_to_string(&info)?.lines().any(|line| line == "build=24B156"),
        "automatic iKernel repair needs the original 24B156 image; existing files kept"
    );
    let (name, len, hash) = VOLUMES[index];
    let image = stage.join("image").join(name);
    ensure!(regular(&image)? == len, "unexpected {name} size; existing files kept");
    disk_space(stage_fd, min_gib)?;
    println!("iKernel: checking the original 24B156 {name}");
    ensure!(oneios_common::sha256_file(&image)?.1 == hash, "unexpected 24B156 {name} SHA-256; existing files kept");

    Ok(image)
}

fn repair_launchd(stage: &Path, stage_fd: &File, kernel: &Path, root: &Path, live: &Path) -> Result<()> {
    let parent = live.parent().context("no launchd parent")?;
    require_direct_dir(parent)
        .context("cannot restore just launchd: the installed sbin directory is missing or unsafe")?;
    let image = verified_image(stage, root, stage_fd, 0, 1)?;
    let work = stage.join(".ikernel-launchd-repair");
    fs::DirBuilder::new().mode(0o700).create(&work).context("creating a private launchd repair directory")?;
    let _cleanup = oneios_common::job::temp(&work);
    println!("iKernel: restoring /sbin/launchd from the verified 24B156 system image");
    install::extract_v54_launchd(&image, &work).map_err(|e| anyhow::anyhow!("restoring launchd: {e}"))?;
    let candidate = work.join("launchd");
    ensure!(regular(&candidate)? > 0, "refusing to install an empty launchd");
    ensure!(fs::metadata(&candidate)?.permissions().mode() & 0o111 != 0, "launchd is not executable");
    File::open(&candidate)?.sync_all().context("syncing restored launchd")?;
    require_direct_dir(parent)?;
    refuse_live_repair(stage)?;
    publish_launchd(&candidate, live, || verify_root(kernel, root))?;
    println!("iKernel: restored /sbin/launchd; iOS data was not changed");
    Ok(())
}

fn publish_launchd(candidate: &Path, live: &Path, verify: impl FnOnce() -> Result<()>) -> Result<()> {
    let original = fs::symlink_metadata(candidate)?;
    rename_without_replacing(candidate, live)
        .context("could not install launchd without replacing an existing entry")?;
    if let Err(problem) = verify() {
        let current = fs::symlink_metadata(live).context("launchd changed before repair could roll back")?;
        ensure!(
            (current.dev(), current.ino()) == (original.dev(), original.ino()),
            "{problem:#}; refusing to roll back a launchd changed by another process"
        );
        fs::rename(live, candidate).with_context(|| format!("{problem:#}; could not roll back the new launchd"))?;
        bail!("{problem:#}; launchd repair rolled back and iOS data was not changed");
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn rename_without_replacing(a: &Path, b: &Path) -> std::io::Result<()> {
    rename_atomic(a, b, libc::RENAME_NOREPLACE as libc::c_uint)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn rename_without_replacing(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("launchd repair needs atomic no-replace rename on the phone"))
}

fn require_direct_dir(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)?.is_dir() && path.canonicalize()? == path,
        "refusing to change linked or non-directory firmware path {}",
        path.display()
    );
    Ok(())
}

fn publish_cryptex(candidate: &Path, live: &Path, had_old: bool, verify: impl FnOnce() -> Result<()>) -> Result<()> {
    if had_old {
        exchange(candidate, live).context("could not swap in the repaired cryptex; original left in place")?;
    } else {
        fs::rename(candidate, live).context("could not install the missing cryptex")?;
    }
    if let Err(problem) = verify() {
        let restored = if had_old { exchange(live, candidate) } else { fs::rename(live, candidate) };
        if let Err(err) = restored {
            bail!(
                "{problem:#}; rollback failed ({err}). Firmware copies kept at {} and {}",
                live.display(),
                candidate.display()
            );
        }
        bail!("{problem:#}; previous firmware restored and the iOS data was not changed");
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    rename_atomic(a, b, libc::RENAME_EXCHANGE as libc::c_uint)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn rename_atomic(a: &Path, b: &Path, flags: libc::c_uint) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let a = CString::new(a.as_os_str().as_bytes())?;
    let b = CString::new(b.as_os_str().as_bytes())?;
    // SAFETY: two live, NUL-terminated path strings. On error the exchange changes neither path.
    let rc =
        unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn exchange(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("repair needs atomic directory exchange on the phone"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn repair_swaps_only_the_firmware_and_rolls_back_a_bad_replacement() {
        let (stage, _cleanup) = super::super::tests::fixture();
        let root = stage.join("ikernel-root");
        let live = root.join("private/preboot/Cryptexes/OS");
        let candidate = stage.join(".ikernel-cryptex-repair/OS");
        fs::create_dir_all(root.join("private/var")).unwrap();
        fs::create_dir_all(&live).unwrap();
        fs::create_dir_all(&candidate).unwrap();
        fs::create_dir(stage.join("disks")).unwrap();
        fs::write(root.join("private/var/keep"), b"user data").unwrap();
        fs::write(stage.join("disks/disk0s1"), b"native disk").unwrap();
        fs::write(live.join("cache"), b"old").unwrap();
        fs::write(candidate.join("cache"), b"new").unwrap();

        let err = publish_cryptex(&candidate, &live, true, || {
            assert_eq!(fs::read(live.join("cache")).unwrap(), b"new");
            bail!("bad replacement")
        })
        .unwrap_err();
        assert!(err.to_string().contains("previous firmware restored"));
        assert_eq!(fs::read(live.join("cache")).unwrap(), b"old");

        publish_cryptex(&candidate, &live, true, || Ok(())).unwrap();
        assert_eq!(fs::read(live.join("cache")).unwrap(), b"new");
        assert_eq!(fs::read(candidate.join("cache")).unwrap(), b"old");
        assert_eq!(fs::read(root.join("private/var/keep")).unwrap(), b"user data");
        assert_eq!(fs::read(stage.join("disks/disk0s1")).unwrap(), b"native disk");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn launchd_repair_is_no_clobber_and_reverts_failed_validation() {
        let (stage, _cleanup) = super::super::tests::fixture();
        let root = stage.join("ikernel-root");
        fs::create_dir_all(root.join("sbin")).unwrap();
        fs::create_dir_all(root.join("private/var")).unwrap();
        fs::create_dir(stage.join("disks")).unwrap();
        fs::write(root.join("private/var/keep"), b"data").unwrap();
        fs::write(stage.join("disks/disk0s1"), b"disk").unwrap();
        let live = root.join("sbin/launchd");
        let candidate = stage.join("staged-launchd");
        fs::write(&candidate, b"stock").unwrap();
        fs::write(&live, b"existing").unwrap();
        assert!(publish_launchd(&candidate, &live, || panic!("must not validate")).is_err());
        assert_eq!(fs::read(&live).unwrap(), b"existing");
        fs::remove_file(&live).unwrap();
        let err = publish_launchd(&candidate, &live, || {
            assert_eq!(fs::read(&live).unwrap(), b"stock");
            bail!("another missing component")
        })
        .unwrap_err();
        assert!(err.to_string().contains("rolled back"));
        assert!(!live.exists());
        assert!(candidate.exists());
        publish_launchd(&candidate, &live, || Ok(())).unwrap();
        assert_eq!(fs::read(&live).unwrap(), b"stock");
        assert_eq!(fs::read(root.join("private/var/keep")).unwrap(), b"data");
        assert_eq!(fs::read(stage.join("disks/disk0s1")).unwrap(), b"disk");
    }

    #[test]
    fn missing_launchd_uses_system_repair_and_refuses_unidentified_roots() {
        let (stage, _cleanup) = super::super::tests::fixture();
        let root = stage.join("ikernel-root");
        fs::create_dir_all(root.join("sbin")).unwrap();
        let kernel = stage.join("runtime/bin/ikernel");
        fs::write(
            &kernel,
            "#!/bin/sh
printf '%s\n' '/sbin/launchd: No such file or directory (os error 2)' >&2
exit 2
",
        )
        .unwrap();
        let err = super::super::local_with_repair(&stage, false, true).unwrap_err();
        assert!(err.to_string().contains("no standard firmware install marker"), "{err:#}");
        assert!(!root.join("sbin/launchd").exists());
        assert!(!stage.join(".ikernel-launchd-repair").exists());
        assert!(!stage.join(".ikernel-cryptex-repair").exists());
    }

    #[test]
    fn missing_firmware_is_installed_and_failed_check_reverts_it() {
        let (stage, _cleanup) = super::super::tests::fixture();
        let live = stage.join("missing");
        let candidate = stage.join("staged");
        fs::create_dir(&candidate).unwrap();
        assert!(publish_cryptex(&candidate, &live, false, || bail!("bad replacement")).is_err());
        assert!(!live.exists());
        assert!(candidate.exists());
        publish_cryptex(&candidate, &live, false, || Ok(())).unwrap();
        assert!(live.is_dir());
        assert!(!candidate.exists());
    }
}
