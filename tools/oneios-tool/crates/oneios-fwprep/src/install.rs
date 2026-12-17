// SPDX-License-Identifier: GPL-3.0-or-later

//! Full firmware installation pipeline (`install.go`): unpacks the System volume and optional OS
//! cryptex (from downloaded members, a local IPSW or a verified hosted image set), prepares
//! the dyld shared cache, generates the IOKit registry, and prepares the Data volume.

use std::fs::{self, File};
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cache::{discard_cache_file, host_options, is_cache_file_name, patch_cache, prepare_cache_file};
use crate::data::prepare_data;
use crate::flags::FlagSet;
use crate::image::{
    extract, open_image, open_image_source, AfterWrite, DirEntry, EntryFilter, ExtractOptions, Image, DT_REG,
};
use crate::localfd::receive_firmware_fd;
use crate::localipsw::{open_local_ipsw, IpswMember, LocalIpsw};
use crate::macos::prepare_macos_data;
use crate::registry::install_registry;
use crate::util::{errno_text, errorf, mkdir_all, path_err, remove, remove_all, symlink, write_file, Error, Result};

// The IPSW and the members of it the app downloads, with their sizes unpacked: as in
// FirmwareDownload.java, which changes with them (it has the device tree's packed size).
pub const IPSW_SIZE: u64 = 11_435_790_353;
pub const SYSTEM_IMAGE: &str = "141-10327-223.dmg.aea";
pub const SYSTEM_SIZE: u64 = 8_388_608_000;
pub const CRYPTEX_IMAGE: &str = "141-09773-235.dmg.aea";
pub const CRYPTEX_SIZE: u64 = 2_415_919_104;
pub const DEVICE_TREE: &str = "DeviceTree.d27ap.im4p";
pub const DEVICE_TREE_DIR: &str = "Firmware/all_flash/";
pub const DEVICE_TREE_SIZE: u64 = 51_568;

pub const PHONE_DEVICE: &str = "iPhone14,7";
pub const PHONE_V54_DEVICE: &str = "iPhone18,2";
pub const MAC_DEVICE: &str = "MacBookAir10,1";

/// A device's firmware: its IPSW and the members of it `install` reads. A watch has no OS
/// cryptex: its shared cache is on the System volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareSet {
    pub ipsw_size: u64,
    pub system_image: &'static str,
    pub system_size: u64,
    pub cryptex_image: &'static str,
    pub cryptex_size: u64,
    pub device_tree: &'static str,
    pub device_tree_size: u64,
}

pub fn firmware_for(device: &str) -> Option<FirmwareSet> {
    match device {
        PHONE_DEVICE => Some(FirmwareSet {
            ipsw_size: IPSW_SIZE,
            system_image: SYSTEM_IMAGE,
            system_size: SYSTEM_SIZE,
            cryptex_image: CRYPTEX_IMAGE,
            cryptex_size: CRYPTEX_SIZE,
            device_tree: DEVICE_TREE,
            device_tree_size: DEVICE_TREE_SIZE,
        }),
        // iPhone 17 Pro Max (V54AP): iOS 27.2.1 (24B156), OneiOS's S24 Ultra target.
        PHONE_V54_DEVICE => Some(FirmwareSet {
            ipsw_size: 13_155_803_124,
            system_image: "141-10103-223.dmg.aea",
            system_size: 9_261_023_232,
            cryptex_image: "141-10617-235.dmg.aea",
            cryptex_size: 2_415_919_104,
            device_tree: "DeviceTree.v54ap.im4p",
            device_tree_size: 68_474,
        }),
        "Watch7,1" => Some(FirmwareSet {
            ipsw_size: 5_578_255_034,
            system_image: "141-08453-168.dmg.aea",
            system_size: 5_033_164_800,
            cryptex_image: "",
            cryptex_size: 0,
            device_tree: "DeviceTree.n207sap.im4p",
            device_tree_size: 39_613,
        }),
        // MacBook Air (M1): macOS 27.2.1 (26B131).
        MAC_DEVICE => Some(FirmwareSet {
            ipsw_size: 25_595_954_706,
            system_image: "141-12228-174.dmg.aea",
            system_size: 11_274_289_152,
            cryptex_image: "141-12293-176.dmg.aea",
            cryptex_size: 2_415_919_104,
            device_tree: "DeviceTree.j313ap.im4p",
            device_tree_size: 43_208,
        }),
        // iPad mini (6th generation), Wi-Fi: iPadOS 27.2.1 (24B156), laid out as the phone's.
        "iPad14,1" => Some(FirmwareSet {
            ipsw_size: 11_076_975_641,
            system_image: "141-10472-224.dmg.aea",
            system_size: 8_053_063_680,
            cryptex_image: "141-09336-234.dmg.aea",
            cryptex_size: 2_415_919_104,
            device_tree: "DeviceTree.j310ap.im4p",
            device_tree_size: 40_079,
        }),
        _ => None,
    }
}

impl FirmwareSet {
    /// The ZIP members `install` reads from the firmware's IPSW, device tree first; the
    /// images are read in place, so they must be stored, not compressed.
    pub fn members<'a>(&self, tree_member_name: &'a str) -> Vec<IpswMember<'a>> {
        let mut out = vec![IpswMember { name: tree_member_name, size: self.device_tree_size, stored: false }];
        if !self.cryptex_image.is_empty() {
            out.push(IpswMember { name: self.cryptex_image, size: self.cryptex_size, stored: true });
        }
        out.push(IpswMember { name: self.system_image, size: self.system_size, stored: true });
        out
    }
}

pub(crate) const IOS_CACHE_DIR: &str = "System/Library/Caches/com.apple.dyld";
pub(crate) const MAC_CACHE_DIR: &str = "System/Library/dyld";

/// Only filter the volume that holds the cache. On the phone, writing the symbols
/// just to remove them in `prepare_cache` would cost another 1.25 GB.
pub(crate) fn install_entries(system: bool, cache_dir: &str) -> EntryFilter {
    let cache_dir = cache_dir.to_string();
    Box::new(move |dir: &str, mut entries: Vec<DirEntry>| {
        if system && dir.is_empty() {
            // The APFS driver's placeholder does not belong in the root.
            entries.retain(|e| e.name != ".file");
            return entries;
        }
        if cache_dir.is_empty() || dir != cache_dir {
            return entries;
        }
        entries.retain(|e| !(e.kind == DT_REG && discard_cache_file(&e.name)));
        // The largest subcache sorts last by name. Start it alongside the others.
        if let Some(i) = entries.iter().position(|e| e.name.ends_with(".dyldlinkedit")) {
            entries.swap(0, i);
        }
        entries
    })
}

/// Rebase and rewrite each subcache while its pages are still hot. Waiting for the
/// entire volume to be written can cost a second read of several GB on a phone.
pub(crate) fn install_options(dest: &Path, system: bool, cache_dir: &str) -> ExtractOptions {
    let filter = Some(install_entries(system, cache_dir));
    let after_write = if !cache_dir.is_empty() {
        let prefix_dir = dest.join(cache_dir);
        let host = host_options();
        Some(Box::new(move |path: &Path| -> Result<()> {
            if let Ok(rel) = path.strip_prefix(&prefix_dir) {
                if let Some(name) = rel.to_str() {
                    if !name.contains('/') && is_cache_file_name(name) {
                        return prepare_cache_file(path, host, false);
                    }
                }
            }
            Ok(())
        }) as AfterWrite)
    } else {
        None
    };
    ExtractOptions { filter, after_write }
}

fn format_duration_ms(d: Duration) -> String {
    let ms = (d.as_nanos() + 500_000) / 1_000_000;
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let total_secs = ms / 1_000;
    let rem_ms = ms % 1_000;
    if total_secs < 60 {
        if rem_ms == 0 {
            format!("{total_secs}s")
        } else {
            format!("{total_secs}.{rem_ms:03}s")
        }
    } else {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        if rem_ms == 0 {
            format!("{mins}m{secs}s")
        } else {
            format!("{mins}m{secs}.{rem_ms:03}s")
        }
    }
}

fn dup_stdin() -> Result<File> {
    // SAFETY: duplicating fd 0 with F_DUPFD_CLOEXEC returns a new owned descriptor or -1 on error.
    let raw = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 0) };
    if raw < 0 {
        return Err(errorf!("dup stdin: {}", errno_text(&io::Error::last_os_error())));
    }
    // SAFETY: `raw` is a fresh open descriptor owned exclusively by us.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(raw) }))
}

struct RemoveOnDrop(Option<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// Make a root ikernel boots out of the downloaded members (or a local IPSW), in `root`.
pub fn install(args: &[String]) -> Result<()> {
    let mut flags = FlagSet::new("install");
    flags.string("firmware", "", "directory of the downloaded members");
    flags.string("root", "", "the root to make");
    flags.string("ikernel", "", "ikernel, which runs the firmware's newfs_apfs for the disk");
    flags.bool("local-ipsw", false, "read a seekable IPSW on stdin or a passed descriptor");
    flags.string("local-ipsw-socket", "", "private Unix socket for IPSW descriptor");
    flags.bool("keep", false, "keep the images afterwards");
    flags.string("device", PHONE_DEVICE, "the device the firmware is for");
    flags.parse(args)?;

    let firmware = flags.get_str("firmware");
    let root_str = flags.get_str("root");
    let ikernel = flags.get_str("ikernel");
    let local = flags.get_bool("local-ipsw");
    let socket = flags.get_str("local-ipsw-socket");
    let keep = flags.get_bool("keep");
    let device = flags.get_str("device");

    if firmware.is_empty() || root_str.is_empty() || ikernel.is_empty() {
        return Err(Error::Usage);
    }
    let Some(fw) = firmware_for(&device) else {
        return Err(errorf!("no firmware known for {device}"));
    };

    let firmware_dir = Path::new(&firmware);
    let root = Path::new(&root_str);
    let img_path = |name: &str| firmware_dir.join(name);

    let mut local_archive: Option<LocalIpsw> = None;
    let mut local_tree_cleanup = RemoveOnDrop(None);

    if local {
        mkdir_all(firmware_dir, 0o700)?;
        let source = if !socket.is_empty() { receive_firmware_fd(&socket)? } else { dup_stdin()? };
        let tree_member_name = format!("{DEVICE_TREE_DIR}{}", fw.device_tree);
        let members = fw.members(&tree_member_name);
        let archive = open_local_ipsw(source, fw.ipsw_size, &members)?;
        let tree = archive.tree()?;
        // Keep the tiny device tree separate; large AEA members are never copied.
        let local_tree = PathBuf::from(format!("{}.local", img_path(fw.device_tree).display()));
        write_file(&local_tree, &tree, 0o600)?;
        local_tree_cleanup = RemoveOnDrop(Some(local_tree));
        local_archive = Some(archive);
    }

    let open = |name: &str, plain_fallback: &str| -> Result<Image> {
        let path = img_path(name);
        if let Some(archive) = &local_archive {
            let (reader, size) = archive.section(name)?;
            open_image_source(&path, reader, size)
        } else if path.exists() {
            open_image(&path)
        } else {
            // OneiOS staged image dirs carry decrypted .dmg or os.img / systemos.img directly.
            let stripped = name.strip_suffix(".aea").map(&img_path);
            if let Some(dmg) = stripped.filter(|p| p.exists()) {
                return open_image(&dmg);
            }
            if !plain_fallback.is_empty() {
                let alt = img_path(plain_fallback);
                if alt.exists() {
                    return open_image(&alt);
                }
            }
            open_image(&path)
        }
    };

    remove_all(root)?;
    let tree = img_path(fw.device_tree);
    let cleanup = || {
        if !keep && !local {
            for name in [fw.system_image, fw.cryptex_image] {
                if name.is_empty() {
                    continue;
                }
                let p = img_path(name);
                let _ = remove(&p);
                let _ = remove(format!("{}.key", p.display()));
            }
        }
    };
    install_root(
        root,
        &ikernel,
        &device,
        local_tree_cleanup.0.as_deref().unwrap_or(&tree),
        || open(fw.system_image, "os.img"),
        (!fw.cryptex_image.is_empty()).then_some(|| open(fw.cryptex_image, "systemos.img")),
        cleanup,
    )
}

/// Resolve relative paths before newfs_apfs changes directory. Only accept direct
/// paths, including the parents of each file, in the caller's private staging area.
fn direct_path(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path).map_err(path_err("resolve", path))?;
    if absolute.canonicalize().map_err(path_err("resolve", path))? != absolute {
        return Err(errorf!("{}: refusing symlinks or .. in staging path", path.display()));
    }
    Ok(absolute)
}

fn staged_file(path: &Path) -> Result<PathBuf> {
    let path = direct_path(path)?;
    if !fs::symlink_metadata(&path).map_err(path_err("lstat", &path))?.is_file() {
        return Err(errorf!("{}: expected a regular file", path.display()));
    }
    Ok(path)
}

/// Install the caller's verified iPhone18,2 24B156 image set offline. The caller
/// pins the hashes of both volumes and the device tree, supplies an empty root in
/// a private work directory, and publishes or discards the root and its sibling
/// disks directory together. This path never runs the CLI's input or root cleanup.
pub fn install_v54_image(image: &Path, device_tree: &Path, root: &Path, ikernel: &Path) -> Result<()> {
    let root = direct_path(root)?;
    if fs::read_dir(&root).map_err(path_err("open", &root))?.next().is_some() {
        return Err(errorf!("{}: expected an empty staging root", root.display()));
    }
    // prepare_data's newfs_apfs uses ../disks/disk0s1 and clears ../fwprep-scratch.
    // Reject even dangling links here, before writing anything into the root.
    let work = root.parent().ok_or_else(|| errorf!("missing staging directory"))?;
    for name in ["disks", "fwprep-scratch"] {
        let path = work.join(name);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(path_err("lstat", &path)(e)),
            Ok(_) => return Err(errorf!("{}: staging path already exists", path.display())),
        }
    }
    let tree = staged_file(device_tree)?;
    let ikernel = staged_file(ikernel)?;
    let ikernel = ikernel.to_str().ok_or_else(|| errorf!("non-UTF-8 ikernel path"))?;
    let system = Image::open_plain(&staged_file(&image.join("os.img"))?)?;
    let cryptex = Image::open_plain(&staged_file(&image.join("systemos.img"))?)?;
    install_root(&root, ikernel, PHONE_V54_DEVICE, &tree, || Ok(system), Some(|| Ok(cryptex)), || {})
}

/// Restore only the stock iPhone OS cryptex into an empty private staging directory.
/// The caller verifies the image pin and publishes it without touching the Data tree.
pub fn extract_v54_os_cryptex(image: &Path, dest: &Path) -> Result<()> {
    let dest = direct_path(dest)?;
    if fs::read_dir(&dest).map_err(path_err("open", &dest))?.next().is_some() {
        return Err(errorf!("{}: expected an empty cryptex directory", dest.display()));
    }
    let im = Image::open_plain(&staged_file(image)?)?;
    extract(&im, "", &dest, install_options(&dest, false, IOS_CACHE_DIR), Some(&progress_bytes))
        .map_err(|e| e.wrap("extracting the OS cryptex"))?;
    patch_cache(&dest.join(IOS_CACHE_DIR)).map_err(|e| e.wrap("preparing the shared cache"))?;
    Ok(())
}

/// Extract only the stock System-volume launchd to a private staging directory.
/// The caller verifies the 24B156 image hash and never extracts into the live root.
pub fn extract_v54_launchd(image: &Path, dest: &Path) -> Result<()> {
    let dest = direct_path(dest)?;
    if fs::read_dir(&dest).map_err(path_err("open", &dest))?.next().is_some() {
        return Err(errorf!("{}: expected an empty launchd staging directory", dest.display()));
    }
    let image = Image::open_plain(&staged_file(image)?)?;
    let opts = ExtractOptions {
        filter: Some(Box::new(|_, entries| {
            entries.into_iter().filter(|entry| entry.name == "launchd" && entry.kind == DT_REG).collect()
        })),
        after_write: None,
    };
    extract(&image, "/sbin", &dest, opts, None).map_err(|e| e.wrap("extracting launchd"))?;
    staged_file(&dest.join("launchd"))?;
    Ok(())
}

/// Identify the firmware already installed in an ordinary root, independently of the input image.
pub fn root_build(root: &Path) -> Result<String> {
    let path = staged_file(&root.join("System/Library/CoreServices/SystemVersion.plist"))?;
    let value = plist::Value::from_file(&path).map_err(|e| errorf!("{}: {e}", path.display()))?;
    value
        .as_dictionary()
        .and_then(|d| d.get("ProductBuildVersion"))
        .and_then(plist::Value::as_string)
        .map(str::to_owned)
        .ok_or_else(|| errorf!("{}: missing ProductBuildVersion", path.display()))
}

/// Open one volume at a time for the standalone installer, which may need an
/// AEA decryption cache. The hosted set supplies already opened APFS images.
fn install_root(
    root: &Path,
    ikernel: &str,
    device: &str,
    tree_path: &Path,
    open_system: impl FnOnce() -> Result<Image>,
    open_cryptex: Option<impl FnOnce() -> Result<Image>>,
    cleanup: impl FnOnce(),
) -> Result<()> {
    // CI and the app's fwprep.log both capture stderr. Keep the progress
    // protocol on stdout independent of the timings.
    let mut current = "";
    let mut started = Instant::now();
    let mut step = |name: &'static str| {
        if !current.is_empty() {
            eprintln!("fwprep: {current} took {}", format_duration_ms(started.elapsed()));
        }
        current = name;
        started = Instant::now();
        println!("step {name}");
    };

    // The System volume, with what restore leaves of the Data volume under private/var.
    step("system");
    let system_cache = if open_cryptex.is_none() { IOS_CACHE_DIR } else { "" };
    {
        let im = open_system()?;
        extract(&im, "", root, install_options(root, true, system_cache), Some(&progress_bytes))
            .map_err(|err| err.wrap("system volume"))?;
    }

    // The OS cryptex, where the System volume's System/Cryptexes/OS points, and the shared
    // cache in it; without one the cache is on the System volume.
    let mut cache_dir = root.join(system_cache);
    if let Some(open_cryptex) = open_cryptex {
        step("cryptex");
        let im = open_cryptex()?;
        let (cryptex_root, cryptex_cache) = if device == MAC_DEVICE {
            (root.join("System/Volumes/Preboot/Cryptexes/OS"), MAC_CACHE_DIR)
        } else {
            (root.join("private/preboot/Cryptexes/OS"), IOS_CACHE_DIR)
        };
        extract(&im, "", &cryptex_root, install_options(&cryptex_root, false, cryptex_cache), Some(&progress_bytes))
            .map_err(|err| err.wrap("OS cryptex"))?;
        drop(im);
        cache_dir = cryptex_root.join(cryptex_cache);
        if device == MAC_DEVICE {
            let link_dir = root.join("System/Cryptexes");
            mkdir_all(&link_dir, 0o755)?;
            let link = link_dir.join("OS");
            if fs::symlink_metadata(&link).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                symlink("../Volumes/Preboot/Cryptexes/OS", &link)?;
            }
        }
    }

    step("cache");
    patch_cache(&cache_dir).map_err(|err| err.wrap("shared cache"))?;

    step("registry");
    install_registry(root, tree_path).map_err(|err| err.wrap("registry"))?;

    step("data");
    if device == MAC_DEVICE {
        prepare_macos_data(root).map_err(|err| err.wrap("macOS data volume"))?;
    } else {
        prepare_data(root, ikernel, false).map_err(|err| err.wrap("data volume"))?;
    }

    // What scripts/demo.sh marks a root it installed with.
    for marker in [".system-volume", "private/var/.data-volume"] {
        write_file(root.join(marker), &[], 0o644)?;
    }
    cleanup();
    step("done");
    Ok(())
}

pub fn progress_bytes(files: i64, bytes: i64) {
    println!("progress {bytes} {files}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testutil::TempDir;

    #[test]
    fn v54_preserves_existing_root_disk_and_scratch() {
        let tmp = TempDir::new();
        let stage = tmp.path().canonicalize().unwrap();
        let root = stage.join("root");
        fs::create_dir(&root).unwrap();
        let install = || install_v54_image(&stage, &stage, &root, &stage).unwrap_err().to_string();
        let saved = root.join(".system-volume");
        fs::write(&saved, b"keep").unwrap();
        assert!(install().contains("empty staging root"));
        assert_eq!(fs::read(&saved).unwrap(), b"keep");
        fs::remove_file(saved).unwrap();
        for name in ["disks", "fwprep-scratch"] {
            let sibling = stage.join(name);
            symlink("missing", &sibling).unwrap();
            assert!(install().contains("already exists"));
            assert_eq!(fs::read_link(&sibling).unwrap(), Path::new("missing"));
            fs::remove_file(sibling).unwrap();
        }
    }

    #[test]
    fn v54_rejects_staging_symlinks_and_non_files() {
        let tmp = TempDir::new();
        let stage = tmp.path().canonicalize().unwrap();
        let root = stage.join("root");
        let tree = stage.join("DeviceTree");
        let ikernel = stage.join("ikernel");
        let image = stage.join("image");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&image).unwrap();
        fs::write(&tree, []).unwrap();
        fs::write(&ikernel, []).unwrap();
        let os = image.join("os.img");
        fs::write(&os, []).unwrap();
        let install = || install_v54_image(&image, &tree, &root, &ikernel).unwrap_err().to_string();
        let original = stage.join("original");
        for path in [&root, &tree, &ikernel, &image, &os] {
            fs::rename(path, &original).unwrap();
            symlink(&original, path).unwrap();
            assert!(install().contains("symlink"));
            fs::remove_file(path).unwrap();
            fs::rename(&original, path).unwrap();
        }
        fs::remove_file(&os).unwrap();
        fs::create_dir(&os).unwrap();
        assert!(install().contains("regular file"));
        assert!(fs::read_dir(root).unwrap().next().is_none());
    }

    #[test]
    fn test_firmware_table_and_members() {
        let phone = firmware_for(PHONE_DEVICE).unwrap();
        let tree_name = format!("{DEVICE_TREE_DIR}{}", phone.device_tree);
        let members = phone.members(&tree_name);
        assert_eq!(members.len(), 3);
        assert_eq!(members[0].name, "Firmware/all_flash/DeviceTree.d27ap.im4p");
        assert!(!members[0].stored);
        assert_eq!(members[1].name, CRYPTEX_IMAGE);
        assert!(members[1].stored);
        assert_eq!(members[2].name, SYSTEM_IMAGE);
        assert!(members[2].stored);

        let watch = firmware_for("Watch7,1").unwrap();
        let watch_tree = format!("{DEVICE_TREE_DIR}{}", watch.device_tree);
        let watch_members = watch.members(&watch_tree);
        assert_eq!(watch_members.len(), 2);
        assert_eq!(watch_members[0].name, "Firmware/all_flash/DeviceTree.n207sap.im4p");
        assert_eq!(watch_members[1].name, "141-08453-168.dmg.aea");

        let v54 = firmware_for(PHONE_V54_DEVICE).unwrap();
        let v54_tree = format!("{DEVICE_TREE_DIR}{}", v54.device_tree);
        let v54_members = v54.members(&v54_tree);
        assert_eq!(v54_members.len(), 3);
        assert_eq!(v54_members[0].name, "Firmware/all_flash/DeviceTree.v54ap.im4p");
        assert_eq!(v54_members[1].name, "141-10617-235.dmg.aea");
        assert_eq!(v54_members[2].name, "141-10103-223.dmg.aea");

        assert!(firmware_for(MAC_DEVICE).is_some());
        assert!(firmware_for("iPad14,1").is_some());
        assert!(firmware_for("Unknown1,1").is_none());
    }

    #[test]
    fn test_install_usage_and_unknown_device() {
        assert!(matches!(install(&[]), Err(Error::Usage)));
        let err = install(&[
            "-firmware".into(),
            "/tmp/fw".into(),
            "-root".into(),
            "/tmp/root".into(),
            "-ikernel".into(),
            "/tmp/ikernel".into(),
            "-device".into(),
            "NoSuch1,1".into(),
        ])
        .unwrap_err();
        assert_eq!(err.to_string(), "no firmware known for NoSuch1,1");
    }
}
