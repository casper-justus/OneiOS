// SPDX-License-Identifier: MIT
//! Session-only mounts for the owner-staged iOS storefront service. No guest runs during installation.
use crate::config::Config;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use xh_core::{loge, logi};

fn enabled(program: &str, args: &str) -> bool {
    program == super::options::DEFAULT_PROGRAM
        && !["oneios-service-addon", "oneios-sapd-inject", "sheng-gpu-addon"]
            .iter()
            .any(|key| crate::config::boot_arg_is_zero(args, key))
}

pub(super) fn start(config: &Config) -> Option<Session> {
    // Bind mounts belong exclusively to the switch's private /data mount namespace.
    if std::env::var("ONEIOS_MODE").as_deref() != Ok("ikernel")
        || config.runtime != "/data/runtime"
        || config.image != "/data/image"
        || !enabled(&config.ikernel.program, &config.boot_args)
    {
        return None;
    }
    match prepare(config) {
        Ok(session) => session,
        Err(err) => {
            loge!("ikernel: sapd: unavailable: {err}");
            None
        }
    }
}

fn prepare(config: &Config) -> io::Result<Option<Session>> {
    let image = Path::new(&config.image);
    if !image.join("kernel.kc.gpuaddon").is_file() && !image.join("overlay/userland/sapd/oneios/enabled/sapd").is_file()
    {
        return Ok(None);
    }
    let root = Path::new(&config.ikernel.root).canonicalize()?;
    let out = Path::new(&config.ikernel.scratch).join("native-sapd");
    let result = Command::new(Path::new(&config.runtime).join("bin/oneios-tool"))
        .arg("sapd")
        .arg("native")
        .arg("--image")
        .arg(image)
        .arg("--root")
        .arg(&root)
        .arg("--out")
        .arg(&out)
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other(format!("{} {}", result.status, String::from_utf8_lossy(&result.stderr).trim())));
    }
    let reply = String::from_utf8_lossy(&result.stdout);
    if !reply.trim().starts_with("sapd-native: ready (") {
        logi!("ikernel: sapd: {}", reply.trim());
        return Ok(None);
    }
    let cache = root.join("System/Library/xpc/launchd.plist");
    if cache.canonicalize()? != cache || !cache.is_file() {
        return Err(io::Error::other("invalid guest launchd cache path"));
    }
    let payload = mountpoint(&root)?;
    let mut session = Session(Vec::new());
    session.bind(&out.join("payload"), &payload)?;
    session.bind(&out.join("launchd.plist"), &cache)?;
    logi!("ikernel: sapd: {}: org.oneios.sapd and Mescal client mounted read-only", reply.trim());
    Ok(Some(session))
}

fn mountpoint(root: &Path) -> io::Result<PathBuf> {
    let mut dir = root.to_owned();
    for part in ["private", "var", "oneios", "native-sapd"] {
        dir.push(part);
        if !dir.try_exists()? && matches!(part, "oneios" | "native-sapd") {
            fs::create_dir(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
        }
        if !dir.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("guest SAPD mountpoint crosses a link"));
        }
    }
    Ok(dir)
}

pub(super) struct Session(Vec<CString>);

impl Session {
    fn bind(&mut self, source: &Path, target: &Path) -> io::Result<()> {
        let src = CString::new(source.as_os_str().as_encoded_bytes())?;
        let dst = CString::new(target.as_os_str().as_encoded_bytes())?;
        let mount = |flags| {
            // SAFETY: source and destination stay live, no filesystem type or data for bind mounts.
            if unsafe { libc::mount(src.as_ptr(), dst.as_ptr(), std::ptr::null(), flags, std::ptr::null()) } != 0 {
                return Err(io::Error::other(format!("mount {}: {}", target.display(), io::Error::last_os_error())));
            }
            Ok(())
        };
        mount(libc::MS_BIND)?;
        self.0.push(dst.clone());
        mount(libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for dst in self.0.iter().rev() {
            // SAFETY: only mountpoints successfully bound by this session, in reverse order.
            if unsafe { libc::umount2(dst.as_ptr(), libc::MNT_DETACH) } != 0 {
                loge!("ikernel: sapd: unmount {:?}: {}", dst, io::Error::last_os_error());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_sapd_respects_launch_program_and_explicit_switches() {
        assert!(enabled("/sbin/launchd", ""));
        assert!(!enabled("/usr/local/bin/test", ""));
        for arg in ["oneios-service-addon", "oneios-sapd-inject", "sheng-gpu-addon"] {
            assert!(!enabled("/sbin/launchd", &format!("{arg}=1 {arg}=0")));
            assert!(enabled("/sbin/launchd", &format!("{arg}=0 {arg}=1")));
        }
    }

    #[test]
    fn native_sapd_mountpoint_never_follows_guest_symlinks() {
        let base = std::env::temp_dir().join(format!("xh-sapd-{}", std::process::id()));
        let guest = base.join("root");
        fs::create_dir_all(guest.join("private/var")).unwrap();
        std::os::unix::fs::symlink(&base, guest.join("private/var/oneios")).unwrap();
        assert!(mountpoint(&guest).is_err());
        assert!(!base.join("native-sapd").exists());
        fs::remove_file(guest.join("private/var/oneios")).unwrap();
        assert_eq!(mountpoint(&guest).unwrap(), guest.join("private/var/oneios/native-sapd"));
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_sapd_binds_read_only_and_restores_originals() {
        // This must never mount anything in the test runner's namespace.
        const TEST: &str = "ikernel_host::sapd::tests::native_sapd_binds_read_only_and_restores_originals";
        const CHILD: &str = "XH_TEST_SAPD_NAMESPACE";
        let ns = fs::read_link("/proc/self/ns/mnt").unwrap();
        if let Some(parent) = std::env::var_os(CHILD) {
            assert_ne!(ns.as_os_str(), parent);
        } else {
            let mut cmd = Command::new("unshare");
            cmd.args(["--user", "--map-root-user", "--mount"]);
            if !cmd.arg("true").status().is_ok_and(|status| status.success()) {
                eprintln!("skipped: private user and mount namespaces unavailable");
                return;
            }
            let output = Command::new("unshare")
                .args(["--user", "--map-root-user", "--mount"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, ns)
                .output()
                .unwrap();
            assert!(
                output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let dir = std::env::temp_dir().join(format!("xh-sapd-mount-{}", std::process::id()));
        let payload = dir.join("payload");
        let mountpoint = dir.join("target");
        let cache = dir.join("launchd.plist");
        fs::create_dir_all(&payload).unwrap();
        fs::create_dir(&mountpoint).unwrap();
        fs::write(payload.join("service"), b"service").unwrap();
        fs::write(dir.join("new"), b"prepared").unwrap();
        fs::write(&cache, b"original").unwrap();
        {
            let mut session = Session(vec![]);
            session.bind(&payload, &mountpoint).unwrap();
            session.bind(&dir.join("new"), &cache).unwrap();
            assert_eq!(fs::read(&cache).unwrap(), b"prepared");
            assert_eq!(fs::read(mountpoint.join("service")).unwrap(), b"service");
            assert_eq!(fs::write(&cache, b"edit").unwrap_err().raw_os_error(), Some(libc::EROFS));
            assert_eq!(fs::write(mountpoint.join("other"), b"edit").unwrap_err().raw_os_error(), Some(libc::EROFS));
        }
        assert_eq!(fs::read(&cache).unwrap(), b"original");
        assert!(!mountpoint.join("service").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
