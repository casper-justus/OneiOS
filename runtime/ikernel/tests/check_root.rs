// SPDX-License-Identifier: GPL-3.0-or-later

//! Exercise the real CLI in a fresh process per root. The guest resolver caches the root at startup.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

const CACHE: &str = "dyld_shared_cache_arm64e";
const IOS: &str = "System/Cryptexes/OS/System/Library/Caches/com.apple.dyld";
const SYSTEM: &str = "System/Library/Caches/com.apple.dyld";

fn macho(filetype: u32) -> Vec<u8> {
    let mut image = vec![0; 32 + 72];
    image[..4].copy_from_slice(&0xfeedfacfu32.to_le_bytes());
    image[4..8].copy_from_slice(&0x0100000cu32.to_le_bytes());
    image[12..16].copy_from_slice(&filetype.to_le_bytes());
    image[16..20].copy_from_slice(&1u32.to_le_bytes());
    image[20..24].copy_from_slice(&72u32.to_le_bytes());
    image[32..36].copy_from_slice(&0x19u32.to_le_bytes());
    image[36..40].copy_from_slice(&72u32.to_le_bytes());
    image
}

fn cache() -> Vec<u8> {
    let mut bytes = vec![0; 0x4000];
    bytes[..16].copy_from_slice(b"dyld_v1  arm64e\0");
    bytes[0x10..0x14].copy_from_slice(&0x228u32.to_le_bytes());
    bytes[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
    bytes[0x228..0x230].copy_from_slice(&0x180000000u64.to_le_bytes());
    bytes[0x230..0x238].copy_from_slice(&0x4000u64.to_le_bytes());
    bytes[0x240..0x244].copy_from_slice(&5u32.to_le_bytes());
    bytes[0x244..0x248].copy_from_slice(&5u32.to_le_bytes());
    bytes
}

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!("ikernel-check-{}-{id}", std::process::id()));
        fs::create_dir(&tmp).unwrap();
        let root = Self(tmp.join("firmware root"));
        fs::create_dir_all(root.0.join("sbin")).unwrap();
        fs::create_dir_all(root.0.join("usr/lib")).unwrap();
        fs::write(root.0.join("sbin/launchd"), macho(2)).unwrap();
        fs::write(root.0.join("usr/lib/dyld"), macho(7)).unwrap();
        fs::create_dir(tmp.join(".ikernel-shm")).unwrap();
        fs::write(tmp.join(".ikernel-shm/keep"), b"intact").unwrap();
        root
    }

    fn cache_path(&self, dir: &str) -> PathBuf {
        let path = self.0.join(dir);
        fs::create_dir_all(&path).unwrap();
        path.join(CACHE)
    }

    fn check(&self, expected_error: Option<&str>) {
        let out = Command::new(env!("CARGO_BIN_EXE_ikernel"))
            .arg("--root")
            .arg(&self.0)
            .arg("--check-root")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(i32::from(expected_error.is_some())), "{stderr}");
        if let Some(message) = expected_error {
            assert!(stderr.contains(message) && stderr.contains("Prepare"), "{stderr}");
        } else {
            assert!(stderr.is_empty(), "{stderr}");
        }
        assert!(out.stdout.is_empty());
        assert_eq!(fs::read(self.0.parent().unwrap().join(".ikernel-shm/keep")).unwrap(), b"intact");
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.parent().unwrap());
    }
}

#[test]
fn cryptex_and_files_follow_absolute_guest_links_without_touching_the_session() {
    let root = Root::new();
    let links = root.0.join("System/Cryptexes");
    fs::create_dir_all(&links).unwrap();
    symlink("/private/preboot/Cryptexes/OS", links.join("OS")).unwrap();
    root.check(Some("cache directory /System/Cryptexes/OS"));
    let main = root.cache_path("private/preboot/Cryptexes/OS/System/Library/Caches/com.apple.dyld");
    symlink("/private/preboot/main", main).unwrap();
    root.check(Some(CACHE));
    let target = root.0.join("private/preboot/main");
    fs::write(&target, cache()).unwrap();
    fs::rename(root.0.join("usr/lib/dyld"), root.0.join("private/preboot/dyld")).unwrap();
    symlink("/private/preboot/dyld", root.0.join("usr/lib/dyld")).unwrap();
    root.check(None);
    assert_eq!(fs::read(target).unwrap(), cache());
}

#[test]
fn all_loader_candidates_work_and_the_first_readable_file_wins() {
    for dir in [
        IOS,
        "System/Cryptexes/OS/System/Library/dyld",
        "System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld",
        SYSTEM,
    ] {
        let root = Root::new();
        fs::write(root.cache_path(dir), cache()).unwrap();
        root.check(None);
        fs::write(root.cache_path(IOS), []).unwrap();
        root.check(Some("nonempty regular file"));
    }
}

#[test]
fn rejects_missing_or_incomplete_boot_files() {
    let root = Root::new();
    root.check(Some("cache directory"));
    let main = root.cache_path(IOS);
    root.check(Some(CACHE));
    fs::write(&main, b"dyld_v1  arm64e\0").unwrap();
    root.check(Some(CACHE));
    let mut bad = cache();
    bad[14] = b'x';
    fs::write(&main, bad).unwrap();
    root.check(Some("arm64e dyld cache header"));
    let mut bad = cache();
    bad[0x14] = 0;
    fs::write(&main, bad).unwrap();
    root.check(Some("mapping table"));
    fs::write(&main, &cache()[..0x300]).unwrap();
    root.check(Some("truncated dyld cache mapping"));
    fs::write(&main, cache()).unwrap();
    fs::remove_file(root.0.join("usr/lib/dyld")).unwrap();
    root.check(Some("/usr/lib/dyld"));
    fs::write(root.0.join("sbin/launchd"), macho(7)).unwrap();
    root.check(Some("/sbin/launchd: invalid arm64 Mach-O"));
    fs::remove_file(root.0.join("sbin/launchd")).unwrap();
    root.check(Some("/sbin/launchd"));
}

#[test]
fn requires_declared_subcaches_with_matching_uuids() {
    let root = Root::new();
    let main = root.cache_path(IOS);
    let mut split = cache();
    split[0x188..0x18c].copy_from_slice(&0x300u32.to_le_bytes());
    split[0x18c..0x190].copy_from_slice(&1u32.to_le_bytes());
    split[0x300..0x310].fill(9);
    split[0x318..0x324].copy_from_slice(b".01.dylddata");
    fs::write(&main, split).unwrap();
    root.check(Some("dyld_shared_cache_arm64e.01.dylddata"));
    let path = main.with_extension("01.dylddata");
    let mut sub = cache();
    sub[0x228..0x230].copy_from_slice(&0x180004000u64.to_le_bytes());
    fs::write(&path, &sub).unwrap();
    root.check(Some("mismatched subcache UUID"));
    sub[0x58..0x68].fill(9);
    fs::write(path, sub).unwrap();
    root.check(None);
}

#[test]
fn supports_universal_macho_and_older_numbered_subcaches() {
    let root = Root::new();
    let slice = macho(2);
    let mut fat = vec![0; 0x100];
    fat[..4].copy_from_slice(&0xcafebabeu32.to_be_bytes());
    fat[4..8].copy_from_slice(&1u32.to_be_bytes());
    fat[8..12].copy_from_slice(&0x0100000cu32.to_be_bytes());
    fat[16..20].copy_from_slice(&0x100u32.to_be_bytes());
    fat[20..24].copy_from_slice(&(slice.len() as u32).to_be_bytes());
    fat.extend_from_slice(&slice);
    fs::write(root.0.join("sbin/launchd"), fat).unwrap();

    let path = root.cache_path(SYSTEM);
    let mut main = cache();
    main.copy_within(0x228..0x248, 0x1c8);
    main[0x10..0x14].copy_from_slice(&0x1c8u32.to_le_bytes());
    main[0x188..0x18c].copy_from_slice(&0x300u32.to_le_bytes());
    main[0x18c..0x190].copy_from_slice(&1u32.to_le_bytes());
    fs::write(&path, main).unwrap();
    root.check(Some("dyld_shared_cache_arm64e.1"));
    let mut sub = cache();
    sub[0x228..0x230].copy_from_slice(&0x180004000u64.to_le_bytes());
    fs::write(path.with_extension("1"), sub).unwrap();
    root.check(None);
}

#[test]
fn missing_root_and_mixed_invocations_do_not_boot() {
    let root = Root::new();
    let run = |dir: &Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ikernel"))
            .arg("--root")
            .arg(dir)
            .arg("--check-root")
            .args(args)
            .output()
            .unwrap()
    };
    let missing = root.0.join("not prepared");
    assert_eq!(run(&missing, &[]).status.code(), Some(1));
    assert!(!missing.exists());
    assert_eq!(run(&root.0, &["/sbin/launchd"]).status.code(), Some(2));
}
