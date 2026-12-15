// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/bsd_fs.cpp (G2): file system calls beyond open/read/write.

use core::ffi::{c_char, c_int, c_void, CStr};
use core::mem::{size_of, size_of_val, zeroed};
use core::ptr::{null, null_mut, read_unaligned, write_unaligned};
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering::*};

use crate::darwin as d;
use crate::gen::*;
use crate::global::{cbuf, copy_cstr};
use crate::log::is_log_file;
use crate::path;
use crate::proc;
use crate::shm;
use crate::sys::errno;
use crate::trap::{bsd_name, copy_in, Ctx, Sys};

pub(crate) mod revision;

#[derive(Clone, Copy)]
struct Mount {
    on: &'static CStr,
    kind: &'static CStr,
    from: &'static CStr,
    flags: u32,
    fsid: i32,
}

const ROOT: Mount = Mount {
    on: c"/",
    kind: c"apfs",
    from: c"com.apple.os.update-0000000000000000@/dev/disk0s1s1",
    flags: 0x1 | 0x1000 | 0x4000 | 0x8000 | 0x800000 | 0x40000000,
    fsid: 0x1000001,
};
const DEV: Mount = Mount { on: c"/dev", kind: c"devfs", from: c"devfs", flags: 0x1000 | 0x100000, fsid: 0x2000002 };
const DATA: Mount = Mount {
    on: c"/private/var",
    kind: c"apfs",
    from: c"/dev/disk0s1s2",
    flags: 0x8 | 0x10 | 0x1000 | 0x8000 | 0x800000,
    fsid: 0x1000002,
};
const PREBOOT: Mount = Mount { on: c"/private/preboot", from: c"/dev/disk0s1s3", fsid: 0x1000003, ..DATA };
const CRYPTEX: Mount = Mount {
    on: c"/System/Cryptexes/OS",
    kind: c"apfs",
    from: c"/dev/disk2s1",
    flags: 0x1 | 0x8 | 0x10 | 0x1000 | 0x8000 | 0x100000,
    fsid: 0x1000004,
};
const MOUNTS: [Mount; 5] = [ROOT, DEV, DATA, PREBOOT, CRYPTEX];
const MAC_MOUNTS: [Mount; 5] = [
    Mount { from: c"/dev/disk0s1s1", flags: 0x1000 | 0x4000 | 0x8000 | 0x800000, ..ROOT },
    DEV,
    Mount { on: c"/System/Volumes/Data", flags: DATA.flags | 0x100000, ..DATA },
    Mount { on: c"/System/Volumes/Preboot", flags: PREBOOT.flags | 0x100000, ..PREBOOT },
    CRYPTEX,
];

fn active_mounts() -> &'static [Mount] {
    if d::g_macos_ssv.load(Relaxed) {
        &MAC_MOUNTS
    } else {
        &MOUNTS
    }
}

fn mount_of(guest: &[u8]) -> Mount {
    let mounts = active_mounts();
    let mut best = mounts[0];
    for &mount in &mounts[1..] {
        let prefix = mount.on.to_bytes();
        if prefix.len() > best.on.to_bytes().len()
            && guest.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
        {
            best = mount;
        }
    }
    best
}

#[repr(C)]
struct Statfs64 {
    bsize: u32,
    iosize: i32,
    blocks: u64,
    bfree: u64,
    bavail: u64,
    files: u64,
    ffree: u64,
    fsid: [i32; 2],
    owner: u32,
    kind: u32,
    flags: u32,
    subtype: u32,
    fstypename: [u8; 16],
    mntonname: [u8; 1024],
    mntfromname: [u8; 1024],
    reserved: [u32; 8],
}

fn statfs64(mount: Mount, hs: &libc::statfs) -> Statfs64 {
    let mut out: Statfs64 = unsafe { zeroed() };
    out.bsize = 4096;
    out.iosize = 1 << 20;
    let scale = |blocks: u64| blocks.wrapping_mul(hs.f_bsize as u64) / u64::from(out.bsize);
    out.blocks = scale(hs.f_blocks as u64);
    out.bfree = scale(hs.f_bfree as u64);
    out.bavail = scale(hs.f_bavail as u64);
    out.files = hs.f_files as u64;
    out.ffree = hs.f_ffree as u64;
    out.kind = if mount.kind == c"apfs" { 0x1a } else { 0x13 };
    out.fsid = [mount.fsid, out.kind as i32];
    out.flags = mount.flags;
    copy_cstr(&mut out.fstypename, mount.kind.to_bytes());
    copy_cstr(&mut out.mntonname, mount.on.to_bytes());
    copy_cstr(&mut out.mntfromname, mount.from.to_bytes());
    out
}

unsafe fn fill_statfs(mount: Mount, host_path: &CStr, out: u64) {
    let mut hs = zeroed();
    libc::statfs(host_path.as_ptr(), &mut hs);
    write_unaligned(out as *mut Statfs64, statfs64(mount, &hs));
}

type PathBuf = [u8; path::kMax];

fn fd_host_path(fd: c_int, out: &mut PathBuf) -> bool {
    let mut proc = [0u8; 64];
    unsafe {
        libc::snprintf(proc.as_mut_ptr().cast(), proc.len(), c"/proc/self/fd/%d".as_ptr(), fd);
        let len = libc::readlink(proc.as_ptr().cast(), out.as_mut_ptr().cast(), out.len() - 1);
        if len <= 0 {
            return false;
        }
        out[len as usize] = 0;
    }
    true
}

fn fd_guest_path(fd: c_int, out: &mut PathBuf) -> c_int {
    let mut host = [0; path::kMax];
    if !fd_host_path(fd, &mut host) {
        return d::EBADF_;
    }
    let host = cbuf(&host).to_bytes();
    let guest = host.strip_prefix(path::root().to_bytes()).unwrap_or(host);
    copy_cstr(out, if guest.is_empty() { b"/" } else { guest });
    0
}

fn pthread_fchdir(fd: c_int) -> c_int {
    if fd == -1 {
        return path::clear_thread_cwd();
    }
    // MetadataUtilities uses a real directory fd. Reject non-directories and
    // descriptors outside the guest root before interpreting a host path.
    let mut st = unsafe { zeroed::<libc::stat>() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return d::err(errno());
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return d::ENOTDIR_;
    }
    let mut host = [0; path::kMax];
    if !fd_host_path(fd, &mut host) {
        return d::EBADF_;
    }
    let host = cbuf(&host);
    let root = path::root().to_bytes();
    let guest = if root == b"/" {
        host
    } else {
        match host.to_bytes().strip_prefix(root) {
            Some([]) => c"/",
            Some(rest) if rest.starts_with(b"/") => cbuf(&host.to_bytes_with_nul()[root.len()..]),
            _ => return d::EACCES_,
        }
    };
    path::thread_chdir(guest, Some(&st))
}

fn at_path(dirfd: c_int, guest: &CStr, follow: bool, host: &mut PathBuf, resolved: Option<&mut PathBuf>) -> c_int {
    if guest.to_bytes().first() == Some(&b'/') || dirfd == d::AT_FDCWD_ {
        return path::resolve(guest, follow, host, resolved, None);
    }
    let mut base = [0; path::kMax];
    let error = fd_guest_path(dirfd, &mut base);
    if error != 0 {
        return error;
    }
    path::resolve(guest, follow, host, resolved, Some(cbuf(&base)))
}

unsafe fn at(dirfd: c_int, addr: u64, follow: bool, host: &mut PathBuf, resolved: Option<&mut PathBuf>) -> c_int {
    if addr == 0 {
        return d::EFAULT_;
    }
    at_path(dirfd, CStr::from_ptr(addr as *const c_char), follow, host, resolved)
}

const INO_CACHE_SIZE: usize = 512;

struct InoCacheSlot {
    seq: AtomicU32,
    key: AtomicU64,
    path: [AtomicU8; 256],
}

static INO_CACHE: [InoCacheSlot; INO_CACHE_SIZE] = [const {
    InoCacheSlot { seq: AtomicU32::new(0), key: AtomicU64::new(0), path: [const { AtomicU8::new(0) }; 256] }
}; INO_CACHE_SIZE];

fn ino_key(fsid: i32, ino: u64) -> u64 {
    (u64::from(fsid as u32) << 48) ^ ino
}

fn record_inode_path(fsid: i32, ino: u64, guest: &CStr) {
    let bytes = guest.to_bytes_with_nul();
    if ino <= 2 || bytes[0] != b'/' || bytes.len() > 256 {
        return;
    }
    let key = ino_key(fsid, ino);
    let slot = &INO_CACHE[key as usize % INO_CACHE_SIZE];
    let seq = slot.seq.load(Relaxed);
    if seq & 1 != 0 || slot.seq.compare_exchange(seq, seq.wrapping_add(1), Acquire, Relaxed).is_err() {
        return;
    }
    fence(Release);
    slot.key.store(key, Relaxed);
    for (dst, &byte) in slot.path.iter().zip(bytes) {
        dst.store(byte, Relaxed);
    }
    slot.seq.store(seq.wrapping_add(2), Release);
}

pub fn mount_point(fsid: i32) -> Option<&'static CStr> {
    active_mounts().iter().find(|m| m.fsid == fsid).map(|m| m.on)
}

pub fn lookup_inode_path(fsid: i32, ino: u64, out: &mut [u8]) -> bool {
    if ino <= 2 {
        return false;
    }
    let key = ino_key(fsid, ino);
    let slot = &INO_CACHE[key as usize % INO_CACHE_SIZE];
    let seq = slot.seq.load(Acquire);
    if seq & 1 != 0 || slot.key.load(Relaxed) != key {
        return false;
    }
    let mut tmp = [0; 256];
    for (dst, src) in tmp.iter_mut().zip(&slot.path) {
        *dst = src.load(Relaxed);
    }
    fence(Acquire);
    let len = tmp[..255].iter().position(|&b| b == 0).unwrap_or(255);
    if slot.seq.load(Relaxed) != seq || len == 0 || len >= out.len() {
        return false;
    }
    out[..=len].copy_from_slice(&tmp[..=len]);
    true
}

pub fn volume_dev(host_path: &CStr) -> i32 {
    let mut root = path::root().to_bytes();
    while root.len() > 1 && root.last() == Some(&b'/') {
        root = &root[..root.len() - 1];
    }
    let host = host_path.to_bytes();
    if let Some(rest) = host.strip_prefix(root) {
        if rest.is_empty() || rest[0] == b'/' {
            return mount_of(rest).fsid;
        }
    }
    if host.strip_prefix(b"/dev").is_some_and(|rest| rest.is_empty() || rest[0] == b'/') {
        return DEV.fsid;
    }
    -1
}

pub fn volume_dev_fd(fd: c_int) -> i32 {
    let mut host = [0; path::kMax];
    if fd_host_path(fd, &mut host) {
        volume_dev(cbuf(&host))
    } else {
        -1
    }
}

pub fn fs_call(c: &mut Ctx, n: c_int, a: &[u64], out: &mut Sys) -> bool {
    unsafe { fs_call_inner(c, n, a, out) }
}

unsafe fn fs_call_inner(_c: &mut Ctx, n: c_int, a: &[u64], out: &mut Sys) -> bool {
    let mut hp = [0; path::kMax];
    let mut hp2 = [0; path::kMax];
    let mut guest = [0; path::kMax];
    *out = match n {
        B_statfs64 | B_fstatfs64 => {
            let e = if n == B_statfs64 {
                at(d::AT_FDCWD_, a[0], true, &mut hp, Some(&mut guest))
            } else {
                let e = fd_guest_path(a[0] as c_int, &mut guest);
                if e == 0 {
                    path::resolve(cbuf(&guest), true, &mut hp, None, None);
                }
                e
            };
            if e != 0 {
                Sys::fail(e)
            } else {
                let mut mount = mount_of(cbuf(&guest).to_bytes());
                if mount.on == c"/" && d::is_macos_sealed_guest_path(cbuf(&guest)) {
                    mount.flags |= 0x1 | 0x40000000;
                }
                fill_statfs(mount, cbuf(&hp), a[1]);
                Sys::ok(0)
            }
        }
        B_getfsstat64 => {
            let mounts = active_mounts();
            if a[0] == 0 {
                Sys::ok(mounts.len() as u64)
            } else {
                let count = ((a[1] / size_of::<Statfs64>() as u64) as i32).clamp(0, mounts.len() as i32);
                for (i, &mount) in mounts[..count as usize].iter().enumerate() {
                    path::resolve(mount.on, true, &mut hp, None, None);
                    fill_statfs(mount, cbuf(&hp), a[0] + (i * size_of::<Statfs64>()) as u64);
                }
                Sys::ok(count as u64)
            }
        }
        B_mkdir | B_mkdirat => {
            let isat = n == B_mkdirat;
            let e = at(if isat { a[0] as c_int } else { d::AT_FDCWD_ }, a[usize::from(isat)], false, &mut hp, None);
            if e != 0 {
                Sys::fail(e)
            } else if d::is_macos_sealed_host_path(cbuf(&hp)) {
                Sys::fail(d::EROFS_)
            } else {
                let want = a[if isat { 2 } else { 1 }] as u32 & 0o7777;
                if libc::mkdir(hp.as_ptr().cast(), (want | 0o700) as libc::mode_t) != 0 {
                    Sys::fail(d::err(errno()))
                } else {
                    if (want & 0o700) != 0o700 {
                        d::set_guest_mode(Some(cbuf(&hp)), -1, want, true);
                    }
                    let cr = *proc::cred();
                    d::set_owner(Some(cbuf(&hp)), -1, cr.euid, cr.egid, true, true);
                    Sys::ok(0)
                }
            }
        }
        B_clonefileat | B_fclonefileat => {
            // clonefileat(src_dirfd, src, dst_dirfd, dst, flags); fclonefileat(srcfd, dst_dirfd,
            // dst, flags). Flags: CLONE_NOFOLLOW 1, CLONE_NOOWNERCOPY 2, CLONE_ACL 4.
            let byfd = n == B_fclonefileat;
            let fl = a[if byfd { 3 } else { 4 }] as u32;
            let e = if byfd {
                let mut g = [0; path::kMax];
                let e = fd_guest_path(a[0] as c_int, &mut g);
                if e != 0 {
                    e
                } else {
                    path::resolve(cbuf(&g), true, &mut hp, None, None)
                }
            } else {
                at(a[0] as c_int, a[1], fl & 1 == 0, &mut hp, None)
            };
            let e = if e != 0 {
                e
            } else {
                at(a[if byfd { 1 } else { 2 }] as c_int, a[if byfd { 2 } else { 3 }], false, &mut hp2, None)
            };
            if e != 0 {
                Sys::fail(e)
            } else if d::is_macos_sealed_host_path(cbuf(&hp2)) {
                Sys::fail(d::EROFS_)
            } else {
                let mut st = zeroed::<libc::stat>();
                if libc::lstat(hp2.as_ptr().cast(), &mut st) == 0 {
                    Sys::fail(d::EEXIST_)
                } else {
                    // Only root keeps the source's owners; anyone else owns the copy.
                    let own = (fl & 2) != 0 || (*proc::cred()).euid != 0;
                    let e = clone_tree(cbuf(&hp), cbuf(&hp2), own, 0);
                    ilog!(kLoad, "clonefile %s -> %s flags %#x: %d", hp.as_ptr(), hp2.as_ptr(), fl, e);
                    if e != 0 {
                        Sys::fail(e)
                    } else {
                        Sys::ok(0)
                    }
                }
            }
        }
        B_rmdir => {
            let e = at(d::AT_FDCWD_, a[0], false, &mut hp, None);
            if e != 0 {
                Sys::fail(e)
            } else if d::is_macos_sealed_host_path(cbuf(&hp)) {
                Sys::fail(d::EROFS_)
            } else {
                ilog!(kLoad, "rmdir %s by pid %d", hp.as_ptr(), proc::self_pid());
                host(libc::rmdir(hp.as_ptr().cast()))
            }
        }
        B_unlink | B_unlinkat => {
            let isat = n == B_unlinkat;
            let e = at(if isat { a[0] as c_int } else { d::AT_FDCWD_ }, a[usize::from(isat)], false, &mut hp, None);
            if e != 0 {
                Sys::fail(e)
            } else if d::is_macos_sealed_host_path(cbuf(&hp)) {
                Sys::fail(d::EROFS_)
            } else {
                let rmd = isat && (a[2] as c_int & d::AT_REMOVEDIR_) != 0;
                if rmd {
                    ilog!(kLoad, "rmdir %s by pid %d", hp.as_ptr(), proc::self_pid());
                }
                host(if rmd { libc::rmdir(hp.as_ptr().cast()) } else { path::unlink_file(cbuf(&hp)) })
            }
        }
        B_rename | B_renameat | B_renameatx_np => {
            let isat = n != B_rename;
            let fd1 = if isat { a[0] as c_int } else { d::AT_FDCWD_ };
            let fd2 = if isat { a[2] as c_int } else { d::AT_FDCWD_ };
            let e = at(fd1, a[if isat { 1 } else { 0 }], false, &mut hp, None);
            let e = if e != 0 { e } else { at(fd2, a[if isat { 3 } else { 1 }], false, &mut hp2, None) };
            if e != 0 {
                Sys::fail(e)
            } else if d::is_macos_sealed_host_path(cbuf(&hp)) || d::is_macos_sealed_host_path(cbuf(&hp2)) {
                Sys::fail(d::EROFS_)
            } else {
                let fl = if n == B_renameatx_np { a[4] as u32 } else { 0 };
                // RENAME_SWAP 0x2 / RENAME_EXCL 0x4 -> Linux RENAME_EXCHANGE / RENAME_NOREPLACE
                let lf = (if fl & 0x2 != 0 { 2u32 } else { 0 }) | (if fl & 0x4 != 0 { 1 } else { 0 });
                if fl & !0x6 != 0 {
                    ilog!(kMissing, "renameatx_np flags %#x", fl);
                }
                if lf != 0 {
                    host(libc::syscall(
                        libc::SYS_renameat2,
                        libc::AT_FDCWD,
                        hp.as_ptr(),
                        libc::AT_FDCWD,
                        hp2.as_ptr(),
                        lf,
                    ))
                } else {
                    match revision::rename(cbuf(&hp), cbuf(&hp2)) {
                        Ok(()) => Sys::ok(0),
                        Err(err) => Sys::fail(err),
                    }
                }
            }
        }
        B_symlink | B_symlinkat => {
            let target = a[0];
            let lp = if n == B_symlink { a[1] } else { a[2] };
            let fd = if n == B_symlink { d::AT_FDCWD_ } else { a[1] as c_int };
            let e = at(fd, lp, false, &mut hp, None);
            if e != 0 {
                Sys::fail(e)
            } else if d::is_macos_sealed_host_path(cbuf(&hp)) {
                Sys::fail(d::EROFS_)
            } else if target == 0 {
                Sys::fail(d::EFAULT_)
            } else {
                host(libc::symlink(target as *const c_char, hp.as_ptr().cast()))
            }
        }
        B_link | B_linkat => {
            let isat = n == B_linkat;
            let e =
                at(if isat { a[0] as c_int } else { d::AT_FDCWD_ }, a[if isat { 1 } else { 0 }], true, &mut hp, None);
            let e = if e != 0 {
                e
            } else {
                at(if isat { a[2] as c_int } else { d::AT_FDCWD_ }, a[if isat { 3 } else { 1 }], false, &mut hp2, None)
            };
            if e != 0 {
                Sys::fail(e)
            } else if d::is_macos_sealed_host_path(cbuf(&hp2)) {
                Sys::fail(d::EROFS_)
            } else if d::is_macos_sealed_host_path(cbuf(&hp)) {
                Sys::fail(d::EXDEV_)
            } else if libc::link(hp.as_ptr().cast(), hp2.as_ptr().cast()) == 0 {
                Sys::ok(0)
            } else {
                let e = path::link_fallback(cbuf(&hp), cbuf(&hp2), errno());
                if e != 0 {
                    Sys::fail(d::err(e))
                } else {
                    Sys::ok(0)
                }
            }
        }
        B_chmod_extended => {
            // (path, uid, gid, mode, xsecurity): -1 leaves an id or the mode alone; ACLs are not kept.
            let e = at(d::AT_FDCWD_, a[0], true, &mut hp, None);
            if e != 0 {
                Sys::fail(e)
            } else if d::is_macos_sealed_host_path(cbuf(&hp)) {
                Sys::fail(d::EROFS_)
            } else {
                let r = if (a[3] as i32) != -1 { d::set_guest_mode(Some(cbuf(&hp)), -1, a[3] as u32, true) } else { 0 };
                if r != 0 {
                    Sys::fail(r)
                } else {
                    Sys::ok(0)
                }
            }
        }
        B_chmod | B_fchmodat => {
            let isat = n == B_fchmodat;
            let e =
                at(if isat { a[0] as c_int } else { d::AT_FDCWD_ }, a[if isat { 1 } else { 0 }], true, &mut hp, None);
            if e != 0 {
                Sys::fail(e)
            } else {
                let r = d::set_guest_mode(Some(cbuf(&hp)), -1, a[if isat { 2 } else { 1 }] as u32, true);
                if r != 0 {
                    Sys::fail(r)
                } else {
                    Sys::ok(0)
                }
            }
        }
        B_fchmod => {
            let r = d::set_guest_mode(None, a[0] as c_int, a[1] as u32, true);
            if r != 0 {
                Sys::fail(r)
            } else {
                Sys::ok(0)
            }
        }
        B_chown | B_lchown | B_fchown | B_fchownat => {
            // (path|fd, uid, gid) / fchownat(dirfd, path, uid, gid, flag); -1 keeps a value
            let follow = n != B_lchown && !(n == B_fchownat && (a[4] & 0x20) != 0);
            let fd = if n == B_fchown { a[0] as c_int } else { -1 };
            let e = if fd < 0 {
                if n == B_fchownat {
                    at(a[0] as c_int, a[1], follow, &mut hp, None)
                } else {
                    at(d::AT_FDCWD_, a[0], follow, &mut hp, None)
                }
            } else {
                0
            };
            if e != 0 {
                Sys::fail(e)
            } else {
                let mut st = zeroed::<libc::stat>();
                let r = if fd >= 0 {
                    libc::fstat(fd, &mut st)
                } else if follow {
                    libc::stat(hp.as_ptr().cast(), &mut st)
                } else {
                    libc::lstat(hp.as_ptr().cast(), &mut st)
                };
                if r != 0 {
                    Sys::fail(d::err(errno()))
                } else {
                    let host_opt = (fd < 0).then(|| cbuf(&hp));
                    d::apply_guest_mode(&mut st, host_opt, fd, follow, true, true);
                    let k = if n == B_fchownat { 2 } else { 1 };
                    let uid = a[k] as u32;
                    let gid = a[k + 1] as u32;
                    let cr = *proc::cred();
                    let jb_chown_ok = host_opt.is_some_and(|hp_cstr| {
                        let root_str = path::root().to_str().unwrap_or("");
                        let jb_on = crate::jailbreak::JailbreakGates::resolve_current(std::path::Path::new(root_str))
                            .jailbreak_enabled;
                        jb_on
                            && hp_cstr.to_str().ok().and_then(|s| s.strip_prefix(root_str)).is_some_and(|gp| {
                                let gp = if gp.starts_with('/') { gp } else { "" };
                                crate::jailbreak::allow_var_jb_chown(gp, true)
                            })
                    });
                    if !jb_chown_ok && cr.euid != 0 && ((uid != u32::MAX && uid != st.st_uid) || st.st_uid != cr.euid) {
                        Sys::fail(d::EPERM_)
                    } else {
                        let err_own = d::set_owner(
                            host_opt,
                            fd,
                            if uid == u32::MAX { st.st_uid } else { uid },
                            if gid == u32::MAX { st.st_gid } else { gid },
                            follow,
                            false,
                        );
                        if err_own != 0 {
                            Sys::fail(err_own)
                        } else {
                            Sys::ok(0)
                        }
                    }
                }
            }
        }
        B_chflags => {
            let e = at(d::AT_FDCWD_, a[0], true, &mut hp, None);
            if e != 0 {
                Sys::fail(e)
            } else {
                let r = revision::set_flags(Some(cbuf(&hp)), -1, a[1] as u32);
                if r != 0 {
                    Sys::fail(r)
                } else {
                    Sys::ok(0)
                }
            }
        }
        B_fchflags => {
            let r = revision::set_flags(None, a[0] as c_int, a[1] as u32);
            if r != 0 {
                Sys::fail(r)
            } else {
                Sys::ok(0)
            }
        }
        B_utimes | B_futimes => do_utimes(n, a, &mut hp),
        B_truncate => {
            let e = at(d::AT_FDCWD_, a[0], true, &mut hp, None);
            if e != 0 {
                Sys::fail(e)
            } else if d::is_macos_sealed_host_path(cbuf(&hp)) {
                Sys::fail(d::EROFS_)
            } else {
                let result = host(libc::truncate(hp.as_ptr().cast(), a[1] as libc::off_t));
                if result.err == 0 {
                    revision::truncated(cbuf(&hp));
                }
                result
            }
        }
        B_ftruncate => {
            let fd = a[0] as c_int;
            if d::is_macos_sealed_fd(fd) {
                Sys::fail(d::EROFS_)
            } else if is_log_file(fd, None) {
                logf!(
                    "ikernel: pid %d (%s) truncates the kernel log (fd %d): refused",
                    proc::self_pid(),
                    (*crate::g_exe_path.get()).as_ptr(),
                    fd
                );
                Sys::ok(0)
            } else {
                let result = host(libc::ftruncate(fd, a[1] as libc::off_t));
                if result.err == 0 {
                    revision::changed(fd);
                }
                result
            }
        }
        // Same strategy as F_FULLFSYNC / F_BARRIERFSYNC in do_fcntl: keep SQLite and app
        // installs from stalling on host block-device flushes during boot.
        B_fsync | B_fsync_nocancel => {
            if libc::fcntl(a[0] as c_int, libc::F_GETFD) < 0 {
                Sys::fail(d::EBADF_)
            } else {
                Sys::ok(0)
            }
        }
        B_sync => Sys::ok(0),
        B___pthread_chdir | B___pthread_fchdir => {
            let error = if n == B___pthread_fchdir {
                pthread_fchdir(a[0] as c_int)
            } else {
                let mut name = [0; K_DARWIN_PATH_MAX];
                let error = copy_in_path(a[0], &mut name);
                if error == 0 {
                    path::thread_chdir(cbuf(&name), None)
                } else {
                    error
                }
            };
            if error == 0 {
                Sys::ok(0)
            } else {
                Sys::fail(error)
            }
        }
        B_chdir => {
            if a[0] == 0 {
                Sys::fail(d::EFAULT_)
            } else {
                let e = path::chdir(CStr::from_ptr(a[0] as *const c_char));
                if e != 0 {
                    Sys::fail(e)
                } else {
                    Sys::ok(0)
                }
            }
        }
        B_fchdir => {
            let e = fd_guest_path(a[0] as c_int, &mut guest);
            if e != 0 {
                Sys::fail(e)
            } else {
                let e = path::chdir(cbuf(&guest));
                if e != 0 {
                    Sys::fail(e)
                } else {
                    Sys::ok(0)
                }
            }
        }
        B_pipe => {
            let mut fds = [0 as c_int; 2];
            if libc::pipe(fds.as_mut_ptr()) != 0 {
                Sys::fail(d::err(errno()))
            } else {
                Sys::ok2(fds[0] as u64, fds[1] as u64)
            }
        }
        B_pipe2 => {
            // Darwin's pipe2(fildes, flags) passes flags in a[1] and returns the pair in x0/x1
            // just like pipe(2); libsystem_kernel stores them into fildes in user space.
            let flags = a[1] as c_int;
            if (flags & !(d::O_NONBLOCK_ | d::O_CLOEXEC_ | d::O_CLOFORK_)) != 0 {
                Sys::fail(d::EINVAL_)
            } else {
                let lflags = (if (flags & d::O_NONBLOCK_) != 0 { libc::O_NONBLOCK } else { 0 })
                    | (if (flags & d::O_CLOEXEC_) != 0 { libc::O_CLOEXEC } else { 0 });
                let mut fds = [0 as c_int; 2];
                if libc::pipe2(fds.as_mut_ptr(), lflags) != 0 {
                    Sys::fail(d::err(errno()))
                } else {
                    Sys::ok2(fds[0] as u64, fds[1] as u64)
                }
            }
        }
        B_poll | B_poll_nocancel => do_poll(a),
        B_select | B_select_nocancel | B_pselect | B_pselect_nocancel => do_select(n, a),
        B_flock => host(libc::flock(a[0] as c_int, a[1] as c_int)),
        B_getdtablesize => Sys::ok(1000),
        B_umask => Sys::ok(u64::from(libc::umask(a[0] as libc::mode_t))),
        B_mkfifo => {
            let e = at(d::AT_FDCWD_, a[0], false, &mut hp, None);
            if e != 0 {
                Sys::fail(e)
            } else if d::is_macos_sealed_host_path(cbuf(&hp)) {
                Sys::fail(d::EROFS_)
            } else {
                host(libc::mkfifo(hp.as_ptr().cast(), a[1] as libc::mode_t))
            }
        }
        B_pathconf | B_fpathconf => {
            // _PC_LINK_MAX 1, NAME_MAX 4, PATH_MAX 5, PIPE_BUF 6, CASE_SENSITIVE 11, ...
            const K_VALS: [i64; 14] = [0, 32767, 255, 255, 255, 1024, 512, 1, 0, 0, 0, 1, 1, 64];
            let name = a[1] as i64;
            Sys::ok(if (0..14).contains(&name) { K_VALS[name as usize] as u64 } else { 0 })
        }
        B_getattrlist | B_getattrlistat | B_fgetattrlist => {
            if n == B_fgetattrlist {
                let fd = a[0] as c_int;
                let e = fd_guest_path(fd, &mut guest);
                if e != 0 {
                    Sys::fail(e)
                } else {
                    path::resolve(cbuf(&guest), true, &mut hp, None, None);
                    do_getattrlist(cbuf(&hp), cbuf(&guest), a[1], a[2], a[3], a[4], fd)
                }
            } else {
                let i = usize::from(n == B_getattrlistat);
                let fd = if i == 0 { d::AT_FDCWD_ } else { a[0] as c_int };
                let options = a[i + 4];
                let e = at(fd, a[i], options & 1 == 0, &mut hp, Some(&mut guest));
                if e != 0 {
                    Sys::fail(e)
                } else {
                    do_getattrlist(cbuf(&hp), cbuf(&guest), a[i + 1], a[i + 2], a[i + 3], options, -1)
                }
            }
        }
        B_setattrlist | B_setattrlistat | B_fsetattrlist => do_setattrlist_call(n, a, &mut hp),
        B_shm_open | B_shm_unlink => {
            // POSIX shared memory objects: files shared by every process through the host file system.
            let mut safe = [0u8; 256];
            sanitize_ipc_name(a[0], &mut safe);
            let hdir = path::shm_dir();
            libc::mkdir(hdir.as_ptr(), 0o777);
            libc::snprintf(hp.as_mut_ptr().cast(), hp.len(), c"%s/%s".as_ptr(), hdir.as_ptr(), safe.as_ptr());
            if n == B_shm_unlink {
                host(libc::unlink(hp.as_ptr().cast()))
            } else {
                host(libc::open(
                    hp.as_ptr().cast(),
                    d::open_flags_to_linux(a[1] as c_int) | libc::O_CLOEXEC,
                    a[2] as libc::c_uint,
                ))
            }
        }
        B_sem_open | B_sem_unlink => do_sem_open(n, a, &mut hp),
        B_sem_close => host(libc::close(a[0] as c_int)),
        B_sem_wait | B_sem_wait_nocancel | B_sem_trywait | B_sem_post => do_sem_op(n, a),
        B_getattrlistbulk => do_getattrlistbulk(a),
        B_getxattr | B_fgetxattr => {
            // (path|fd, name, value, size, position, options)
            let mut nm = [0u8; 256];
            let e = xattr_name(CStr::from_ptr(a[1] as *const c_char), &mut nm);
            if e != 0 {
                Sys::fail(e)
            } else {
                let r = if n == B_fgetxattr {
                    libc::fgetxattr(a[0] as c_int, nm.as_ptr().cast(), a[2] as *mut c_void, a[3] as usize)
                } else {
                    let e = at(d::AT_FDCWD_, a[0], (a[5] & 1) == 0, &mut hp, None);
                    if e != 0 {
                        *out = Sys::fail(e);
                        return true;
                    }
                    if (a[5] & 1) != 0 {
                        libc::lgetxattr(hp.as_ptr().cast(), nm.as_ptr().cast(), a[2] as *mut c_void, a[3] as usize)
                    } else {
                        libc::getxattr(hp.as_ptr().cast(), nm.as_ptr().cast(), a[2] as *mut c_void, a[3] as usize)
                    }
                };
                let e = errno();
                if r < 0 && (e == libc::ENODATA || e == libc::ENOTSUP || e == libc::EOPNOTSUPP) {
                    Sys::fail(d::ENOATTR_)
                } else {
                    host(r as i64)
                }
            }
        }
        B_setxattr | B_fsetxattr => {
            let mut nm = [0u8; 256];
            let e = xattr_name(CStr::from_ptr(a[1] as *const c_char), &mut nm);
            if e != 0 {
                Sys::fail(e)
            } else {
                let r = if n == B_fsetxattr {
                    if d::is_macos_sealed_fd(a[0] as c_int) {
                        *out = Sys::fail(d::EROFS_);
                        return true;
                    }
                    libc::fsetxattr(a[0] as c_int, nm.as_ptr().cast(), a[2] as *const c_void, a[3] as usize, 0)
                } else {
                    let e = at(d::AT_FDCWD_, a[0], (a[5] & 1) == 0, &mut hp, None);
                    if e != 0 {
                        *out = Sys::fail(e);
                        return true;
                    }
                    if d::is_macos_sealed_host_path(cbuf(&hp)) {
                        *out = Sys::fail(d::EROFS_);
                        return true;
                    }
                    libc::setxattr(hp.as_ptr().cast(), nm.as_ptr().cast(), a[2] as *const c_void, a[3] as usize, 0)
                };
                let e = errno();
                if r < 0 && (e == libc::ENOTSUP || e == libc::EOPNOTSUPP) {
                    Sys::ok(0)
                } else {
                    host(r)
                }
            }
        }
        B_removexattr | B_fremovexattr => {
            let mut nm = [0u8; 256];
            let e = xattr_name(CStr::from_ptr(a[1] as *const c_char), &mut nm);
            if e != 0 {
                Sys::fail(e)
            } else {
                let r = if n == B_fremovexattr {
                    if d::is_macos_sealed_fd(a[0] as c_int) {
                        *out = Sys::fail(d::EROFS_);
                        return true;
                    }
                    libc::fremovexattr(a[0] as c_int, nm.as_ptr().cast())
                } else {
                    let e = at(d::AT_FDCWD_, a[0], true, &mut hp, None);
                    if e != 0 {
                        *out = Sys::fail(e);
                        return true;
                    }
                    if d::is_macos_sealed_host_path(cbuf(&hp)) {
                        *out = Sys::fail(d::EROFS_);
                        return true;
                    }
                    libc::removexattr(hp.as_ptr().cast(), nm.as_ptr().cast())
                };
                let e = errno();
                if r < 0 && (e == libc::ENODATA || e == libc::ENOTSUP || e == libc::EOPNOTSUPP) {
                    Sys::fail(d::ENOATTR_)
                } else {
                    host(r)
                }
            }
        }
        B_listxattr | B_flistxattr => Sys::ok(0),
        B_setsid => proc::setsid(),
        B_getsid => proc::getsid(a[0] as i32),
        B_setpgid => proc::setpgid(a[0] as i32, a[1] as i32),
        B_getpgid => proc::getpgid(a[0] as i32),
        B_getpgrp => proc::getpgid(0),
        B_setuid | B_seteuid | B_setgid | B_setegid | B_setreuid | B_setregid => do_setid(n, a),
        B_settid | B_settid_with_pid => {
            // pthread_setugid_np: the calling thread acts as another user until it goes back
            // (installd works as _installd this way). settid_with_pid takes the ids of a process.
            let mut uid = a[0] as u32;
            let mut gid = a[1] as u32;
            let mut missing = false;
            if n == B_settid_with_pid {
                let mut other = proc::Cred::default();
                if a[1] == 0 {
                    uid = proc::kAuthIdNone;
                    gid = proc::kAuthIdNone;
                } else if !proc::cred_of_pid(a[0] as i32, &mut other) {
                    missing = true;
                } else {
                    uid = other.euid;
                    gid = other.egid;
                }
            }
            if missing {
                Sys::fail(d::ESRCH_)
            } else {
                let e = proc::assume_identity(uid, gid);
                let cr = *proc::cred();
                ilog!(kTrap, "  thread cred uid %u gid %u: %d", cr.euid, cr.egid, e);
                if e != 0 {
                    Sys::fail(e)
                } else {
                    Sys::ok(0)
                }
            }
        }
        B_setgroups | B_initgroups | B_setlogin => Sys::ok(0),
        B_getgroups => {
            if a[0] != 0 && a[1] != 0 {
                let g0 = (*proc::cred()).egid;
                write_unaligned(a[1] as *mut u32, g0);
            }
            Sys::ok(1)
        }
        B_getlogin => {
            if a[0] != 0 && a[1] >= 5 {
                core::ptr::copy_nonoverlapping(b"root\0".as_ptr(), a[0] as *mut u8, 5);
            }
            Sys::ok(0)
        }
        B_getpriority | B_setpriority => Sys::ok(0),
        B_mount | B_unmount | B_fmount | B_funmount => {
            if n == B_mount || n == B_unmount {
                let p = if n == B_mount { a[1] } else { a[0] };
                ilog!(kMissing, "%s %s: pretended", bsd_name(n).as_ptr(), p as *const c_char);
            } else {
                ilog!(kMissing, "%s fd %lld: pretended", bsd_name(n).as_ptr(), a[usize::from(n == B_fmount)] as i64);
            }
            Sys::ok(0)
        }
        _ => return false,
    };
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::offset_of;

    #[test]
    fn statfs64_layout_and_conversion() {
        assert_eq!(size_of::<Statfs64>(), 2168);
        assert_eq!(offset_of!(Statfs64, fsid), 48);
        assert_eq!(offset_of!(Statfs64, kind), 60);
        assert_eq!(offset_of!(Statfs64, fstypename), 72);
        assert_eq!(offset_of!(Statfs64, mntonname), 88);
        assert_eq!(offset_of!(Statfs64, mntfromname), 1112);
        let mut host: libc::statfs = unsafe { zeroed() };
        host.f_bsize = 8192;
        host.f_blocks = 25;
        host.f_bfree = 9;
        host.f_bavail = 7;
        host.f_files = 50;
        host.f_ffree = 20;
        let out = statfs64(DEV, &host);
        assert_eq!((out.blocks, out.bfree, out.bavail), (50, 18, 14));
        assert_eq!((out.files, out.ffree), (50, 20));
        assert_eq!(out.fsid, [DEV.fsid, 0x13]);
        assert_eq!(cbuf(&out.fstypename), c"devfs");
        assert_eq!(cbuf(&out.mntonname), c"/dev");
        assert_eq!(out.reserved, [0; 8]);
    }

    #[test]
    fn mount_selection_and_inode_cache() {
        assert_eq!(mount_of(b"/").fsid, ROOT.fsid);
        assert_eq!(mount_of(b"/dev").fsid, DEV.fsid);
        assert_eq!(mount_of(b"/dev/null").fsid, DEV.fsid);
        assert_eq!(mount_of(b"/device").fsid, ROOT.fsid);
        assert_eq!(mount_of(b"/private/var/mobile").fsid, DATA.fsid);
        assert_eq!(mount_point(DEV.fsid), Some(c"/dev"));
        assert_eq!(mount_point(0x7777777), None);

        record_inode_path(DATA.fsid, 2, c"/private/var");
        let mut buf = [0u8; 64];
        assert!(!lookup_inode_path(DATA.fsid, 2, &mut buf));
        record_inode_path(DATA.fsid, 4242, c"/private/var/mobile/test");
        assert!(lookup_inode_path(DATA.fsid, 4242, &mut buf));
        assert_eq!(cbuf(&buf), c"/private/var/mobile/test");
        let mut tiny = [0u8; 4];
        assert!(!lookup_inode_path(DATA.fsid, 4242, &mut tiny));
    }

    #[test]
    fn attr_helpers_and_timespec_normalization() {
        assert_eq!(vnode_type(libc::S_IFREG), 1);
        assert_eq!(vnode_type(libc::S_IFDIR), 2);
        assert_eq!(vnode_type(libc::S_IFLNK), 5);
        assert_eq!(vnode_type(0), 0);

        let ts = normalize_timespec(10, 2_500_000_000);
        assert_eq!((ts.tv_sec, ts.tv_nsec), (12, 500_000_000));
        let ts_neg = normalize_timespec(10, -1);
        assert_eq!((ts_neg.tv_sec, ts_neg.tv_nsec), (9, 999_999_999));
        let ts_hi = normalize_timespec(i64::MAX, 2_000_000_000);
        assert_eq!((ts_hi.tv_sec as i64, ts_hi.tv_nsec as i64), (i64::MAX, 999_999_999));
        let ts_lo = normalize_timespec(i64::MIN, -1);
        assert_eq!((ts_lo.tv_sec as i64, ts_lo.tv_nsec as i64), (i64::MIN, 0));

        let mut st: libc::stat = unsafe { zeroed() };
        st.st_uid = 501;
        st.st_gid = 20;
        st.st_mode = 0o640;
        let root_cr = proc::Cred { euid: 0, egid: 0, ..Default::default() };
        let owner_cr = proc::Cred { euid: 501, egid: 99, ..Default::default() };
        let grp_cr = proc::Cred { euid: 502, egid: 20, ..Default::default() };
        assert!(guest_may_write(&st, &root_cr));
        assert!(guest_may_write(&st, &owner_cr));
        assert!(!guest_may_write(&st, &grp_cr));

        let mut xname = [0u8; 16];
        assert_eq!(xattr_name(c"foo", &mut xname), 0);
        assert_eq!(cbuf(&xname), c"user.foo");
        let mut small = [0u8; 6];
        assert_eq!(xattr_name(c"toolong", &mut small), d::ENAMETOOLONG_);

        let mut ipc = [0u8; 256];
        unsafe { sanitize_ipc_name(c"/foo/bar".as_ptr() as u64, &mut ipc) };
        assert_eq!(cbuf(&ipc), c"_foo_bar");
    }

    #[test]
    fn getattrlist_and_clone_tree_roundtrip() {
        let base = std::env::temp_dir().join(format!("ikernel-bsdfs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src_dir = base.join("src");
        let dst_dir = base.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        let file = src_dir.join("hello.txt");
        std::fs::write(&file, b"hello-bsdfs").unwrap();
        std::os::unix::fs::symlink("hello.txt", src_dir.join("link")).unwrap();

        let file_c = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
        let alist = AttrList {
            bitmap_count: 5,
            reserved: 0,
            common: 0x80000000 | 0x1 | 0x8 | 0x20000000 | 0x40000000,
            volume: 0,
            directory: 0,
            file: 0x2,
            fork: 0,
        };
        let mut buf = [0u8; 256];
        let r = unsafe {
            do_getattrlist(
                &file_c,
                c"/private/var/hello.txt",
                (&alist as *const AttrList) as u64,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
                0,
                -1,
            )
        };
        assert_eq!(r.err, 0);
        let total = u32::from_ne_bytes(buf[0..4].try_into().unwrap()) as usize;
        assert!(total > 24 && total <= buf.len());
        let ret_cmn = u32::from_ne_bytes(buf[4..8].try_into().unwrap());
        // ATTR_CMN_ERROR is omitted from returned set when FSOPT_PACK_INVAL_ATTRS is unset.
        assert_eq!(ret_cmn, 0x80000000 | 0x1 | 0x8 | 0x40000000);
        let ret_file = u32::from_ne_bytes(buf[16..20].try_into().unwrap());
        assert_eq!(ret_file, 0x2);
        // After 4-byte length + 20-byte returned attrset:
        // ATTR_CMN_NAME ref at 24..32, OBJTYPE at 32..36, DATA_PROTECT_FLAGS at 36..40, FILE_DATALENGTH at 40..48.
        let name_off = i32::from_ne_bytes(buf[24..28].try_into().unwrap());
        let name_len = u32::from_ne_bytes(buf[28..32].try_into().unwrap()) as usize;
        assert_eq!(&buf[(24 + name_off as usize)..(24 + name_off as usize + name_len)], b"hello.txt\0");
        assert_eq!(u32::from_ne_bytes(buf[32..36].try_into().unwrap()), 1); // VREG
        assert_eq!(u32::from_ne_bytes(buf[36..40].try_into().unwrap()), 4); // class D
        assert_eq!(u64::from_ne_bytes(buf[40..48].try_into().unwrap()), 11);

        let src_c = std::ffi::CString::new(src_dir.to_str().unwrap()).unwrap();
        let dst_c = std::ffi::CString::new(dst_dir.to_str().unwrap()).unwrap();
        let err = unsafe { clone_tree(&src_c, &dst_c, false, 0) };
        assert_eq!(err, 0);
        assert_eq!(std::fs::read(dst_dir.join("hello.txt")).unwrap(), b"hello-bsdfs");
        assert_eq!(std::fs::read_link(dst_dir.join("link")).unwrap(), std::path::Path::new("hello.txt"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pipe_poll_select_and_misc_calls() {
        let mut ctx = Ctx { uc: null_mut(), th: null_mut() };
        let mut out = Sys::default();

        // pipe2 rejects unknown flags, accepts O_NONBLOCK_ | O_CLOEXEC_.
        assert!(fs_call(&mut ctx, B_pipe2, &[0, 0xdeadbeef], &mut out));
        assert_eq!(out.err, d::EINVAL_);
        assert!(fs_call(&mut ctx, B_pipe2, &[0, (d::O_NONBLOCK_ | d::O_CLOEXEC_) as u64], &mut out));
        assert_eq!(out.err, 0);
        let (rfd, wfd) = (out.v0 as c_int, out.v1 as c_int);

        assert_eq!(unsafe { libc::write(wfd, b"x".as_ptr().cast(), 1) }, 1);
        let mut pfd = libc::pollfd { fd: rfd, events: libc::POLLIN | 0x40, revents: 0 };
        assert!(fs_call(&mut ctx, B_poll, &[(&mut pfd as *mut libc::pollfd) as u64, 1, 10], &mut out));
        assert_eq!(out.err, 0);
        assert_eq!(out.v0, 1);
        assert_eq!(pfd.revents & (libc::POLLIN | 0x40), libc::POLLIN | 0x40);

        let mut rfds = [0u8; 128];
        rfds[(rfd / 8) as usize] |= 1u8 << (rfd % 8);
        let tv: [u32; 4] = [0, 0, 0, 0];
        assert!(fs_call(
            &mut ctx,
            B_select,
            &[(rfd + 1) as u64, rfds.as_mut_ptr() as u64, 0, 0, tv.as_ptr() as u64],
            &mut out,
        ));
        assert_eq!(out.err, 0);
        assert_eq!(out.v0, 1);
        assert_ne!(rfds[(rfd / 8) as usize] & (1u8 << (rfd % 8)), 0);

        assert!(fs_call(&mut ctx, B_fsync, &[rfd as u64], &mut out));
        assert_eq!(out.err, 0);
        unsafe {
            libc::close(rfd);
            libc::close(wfd);
        }
        // Other host tests may acquire the pipe's fd numbers as soon as we close them.
        assert!(fs_call(&mut ctx, B_fsync, &[(-1_i64) as u64], &mut out));
        assert_eq!(out.err, d::EBADF_);

        assert!(fs_call(&mut ctx, B_getdtablesize, &[0], &mut out));
        assert_eq!((out.err, out.v0), (0, 1000));
        assert!(fs_call(&mut ctx, B_pathconf, &[0, 5], &mut out));
        assert_eq!((out.err, out.v0), (0, 1024));
        assert!(fs_call(&mut ctx, B_pathconf, &[0, 99], &mut out));
        assert_eq!((out.err, out.v0), (0, 0));

        let mut login = [0u8; 16];
        assert!(fs_call(&mut ctx, B_getlogin, &[login.as_mut_ptr() as u64, login.len() as u64], &mut out));
        assert_eq!(out.err, 0);
        assert_eq!(cbuf(&login), c"root");
    }
}

fn host(result: impl Into<i64>) -> Sys {
    let result = result.into();
    if result < 0 {
        Sys::fail(d::err(errno()))
    } else {
        Sys::ok(result as u64)
    }
}

#[repr(C)]
struct AttrList {
    bitmap_count: u16,
    reserved: u16,
    common: u32,
    volume: u32,
    directory: u32,
    file: u32,
    fork: u32,
}

#[repr(C)]
struct AttrReference {
    offset: i32,
    length: u32,
}

struct AttrOut {
    buf: *mut u8,
    cap: u32,
    fixed: u32,
    var: u32,
    overflow: bool,
}

impl AttrOut {
    unsafe fn put(&mut self, bytes: &[u8]) {
        let n = bytes.len() as u32;
        if self.fixed + n <= self.cap {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.buf.add(self.fixed as usize), bytes.len());
        } else {
            self.overflow = true;
        }
        self.fixed += align4(n);
    }

    unsafe fn put32(&mut self, v: u32) {
        self.put(&v.to_ne_bytes());
    }
    unsafe fn put64(&mut self, v: u64) {
        self.put(&v.to_ne_bytes());
    }
    unsafe fn words(&mut self, v: &[u32]) {
        self.put(core::slice::from_raw_parts(v.as_ptr().cast(), core::mem::size_of_val(v)));
    }
    unsafe fn time(&mut self, sec: i64, nsec: i64) {
        let pair = [sec, nsec];
        self.put(core::slice::from_raw_parts(pair.as_ptr().cast(), 16));
    }

    unsafe fn reference(&mut self, bytes: &[u8]) {
        let n = bytes.len() as u32;
        let reference = AttrReference { offset: self.var.wrapping_sub(self.fixed) as i32, length: n };
        self.words(&[reference.offset as u32, reference.length]);
        if self.var + n <= self.cap {
            if n != 0 {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.buf.add(self.var as usize), bytes.len());
            }
        } else {
            self.overflow = true;
        }
        self.var += align4(n);
    }
}

const fn align4(n: u32) -> u32 {
    (n + 3) & !3
}

fn cmn_size(bit: u32) -> u32 {
    const SIZES: [u8; 32] =
        [8, 4, 8, 4, 4, 8, 8, 8, 4, 16, 16, 16, 16, 16, 32, 4, 4, 4, 4, 4, 4, 4, 8, 16, 16, 8, 8, 8, 16, 4, 4, 20];
    u32::from(SIZES[bit as usize])
}

fn attr_bits(mask: u32) -> impl Iterator<Item = u32> {
    (0..32).filter(move |&bit| mask & (1 << bit) != 0)
}

fn vnode_type(mode: libc::mode_t) -> u32 {
    match mode & libc::S_IFMT {
        libc::S_IFREG => 1,
        libc::S_IFDIR => 2,
        libc::S_IFBLK => 3,
        libc::S_IFCHR => 4,
        libc::S_IFLNK => 5,
        libc::S_IFSOCK => 6,
        libc::S_IFIFO => 7,
        _ => 0,
    }
}

unsafe fn parent_inode(guest: &CStr, mount: Mount) -> u64 {
    if let Some(slash) = guest.to_bytes().iter().rposition(|&b| b == b'/') {
        if slash > 0 && slash < path::kMax && &guest.to_bytes()[..slash] != mount.on.to_bytes() {
            let mut parent = [0; path::kMax];
            let mut host = [0; path::kMax];
            copy_cstr(&mut parent, &guest.to_bytes()[..slash]);
            let parent = cbuf(&parent);
            let mut st = zeroed::<libc::stat>();
            if path::resolve(parent, true, &mut host, None, None) == 0 && libc::stat(host.as_ptr().cast(), &mut st) == 0
            {
                record_inode_path(mount.fsid, st.st_ino as u64, parent);
                return st.st_ino as u64;
            }
        }
    }
    2
}

unsafe fn dir_entry_count(host: &CStr) -> u32 {
    let dir = libc::opendir(host.as_ptr());
    if dir.is_null() {
        return 0;
    }
    let mut count = 0u32;
    loop {
        let entry = libc::readdir(dir);
        if entry.is_null() {
            break;
        }
        if !matches!(CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes(), b"." | b"..") {
            count = count.wrapping_add(1);
        }
    }
    libc::closedir(dir);
    count
}

unsafe fn do_getattrlist(
    host_path: &CStr,
    guest: &CStr,
    alist: u64,
    buf: u64,
    size: u64,
    options: u64,
    fd: c_int,
) -> Sys {
    let AttrList { common, volume: vol, directory: dir, file, fork, .. } = read_unaligned(alist as *const AttrList);
    ilog!(
        kTrap,
        "  getattrlist %s common %#x vol %#x dir %#x file %#x fork %#x opts %#llx size %llu",
        guest.as_ptr(),
        common,
        vol,
        dir,
        file,
        fork,
        options,
        size
    );
    let follow = options & 1 == 0;
    let mut st = zeroed::<libc::stat>();
    let result = if fd >= 0 {
        libc::fstat(fd, &mut st)
    } else if follow {
        libc::stat(host_path.as_ptr(), &mut st)
    } else {
        libc::lstat(host_path.as_ptr(), &mut st)
    };
    if result != 0 {
        return Sys::fail(d::err(errno()));
    }
    d::apply_guest_mode(&mut st, Some(host_path), fd, follow, common & 0x18000 != 0, common & 0x20000 != 0);

    const CMN_KNOWN: u32 = 0x7fffffff;
    const VOL_KNOWN: u32 = 0xf0ffffff;
    const DIR_KNOWN: u32 = 0x3f;
    const FILE_KNOWN: u32 = 0x37ff & !0x800;
    let returned = common & 0x80000000 != 0;
    if !returned && (common & !CMN_KNOWN | vol & !VOL_KNOWN | dir & !DIR_KNOWN | file & !FILE_KNOWN) != 0 {
        ilog!(
            kMissing,
            "getattrlist %s: unsupported attrs common %#x vol %#x dir %#x file %#x",
            guest.as_ptr(),
            common & !CMN_KNOWN,
            vol & !VOL_KNOWN,
            dir & !DIR_KNOWN,
            file & !FILE_KNOWN
        );
        return Sys::fail(d::EINVAL_);
    }
    let is_dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR;
    let rc = common & CMN_KNOWN;
    let rv = vol & VOL_KNOWN;
    let rd = if is_dir { dir & DIR_KNOWN } else { 0 };
    let rf = if is_dir { 0 } else { file & FILE_KNOWN };
    const VOL: [u32; 31] =
        [4, 4, 8, 8, 8, 8, 8, 4, 4, 4, 4, 4, 8, 8, 4, 8, 8, 32, 16, 4, 8, 4, 4, 8, 0, 0, 0, 0, 8, 8, 40];
    const DIR: [u32; 6] = [4, 4, 4, 8, 4, 8];
    const FILE: [u32; 14] = [4, 8, 8, 4, 4, 4, 4, 4, 8, 8, 8, 0, 8, 8];
    let fixed = 4
        + if returned { 20 } else { 0 }
        + attr_bits(rc).map(|b| align4(cmn_size(b))).sum::<u32>()
        + attr_bits(rv & 0x7fffffff).map(|b| VOL[b as usize]).sum::<u32>()
        + attr_bits(rd).map(|b| DIR[b as usize]).sum::<u32>()
        + attr_bits(rf).map(|b| FILE[b as usize]).sum::<u32>();
    let mut o = AttrOut { buf: buf as *mut u8, cap: size as u32, fixed: 4, var: fixed, overflow: false };
    let error_packed = rc & 0x20000000 != 0 && (!returned || options & 8 != 0);
    if returned {
        let cmn = if error_packed { rc } else { rc & !0x20000000 };
        o.words(&[cmn | 0x80000000, rv, rd, rf, 0]);
    }
    if error_packed {
        o.put32(0);
    }
    let bytes = guest.to_bytes_with_nul();
    let name = match guest.to_bytes().iter().rposition(|&b| b == b'/') {
        Some(i) if i + 2 < bytes.len() => &bytes[i + 1..],
        _ => bytes,
    };
    let mut mnt = mount_of(guest.to_bytes());
    let sealed = mnt.on == c"/" && d::is_macos_sealed_guest_path(guest);
    if sealed {
        mnt.flags |= 0x1 | 0x40000000;
    }
    let vol_root = guest == mnt.on || (guest == c"" && mnt.on == c"/");
    let revision_attrs = rc & (revision::GEN_COUNT | revision::DOCUMENT_ID);
    let (generation, document) = if options & revision::EXTENDED != 0 && revision_attrs != 0 && mnt.fsid == DATA.fsid {
        match revision::attributes(host_path, fd, &st, revision_attrs) {
            Ok(values) => values,
            Err(err) => return Sys::fail(err),
        }
    } else {
        (0, 0)
    };
    let ino = if vol_root { 2 } else { st.st_ino as u64 };
    if !vol_root {
        record_inode_path(mnt.fsid, ino, guest);
    }
    let parent = if vol_root {
        1
    } else if rc & (0x80 | 0x4000000) != 0 {
        parent_inode(guest, mnt)
    } else {
        2
    };
    for bit in attr_bits(rc) {
        match 1 << bit {
            0x1 => o.reference(name),
            0x2 => o.put32(mnt.fsid as u32),
            0x4 => o.words(&[mnt.fsid as u32, 0x1a]),
            0x8 => o.put32(vnode_type(st.st_mode)),
            0x10 => o.put32(29),
            0x20 | 0x40 | 0x2000000 => o.put64(ino),
            0x80 | 0x4000000 => o.put64(parent),
            0x100 => o.put32(0),
            revision::GEN_COUNT => o.put32(generation),
            revision::DOCUMENT_ID => o.put32(document),
            0x200 | 0x800 | 0x10000000 => o.time(st.st_ctime as i64, st.st_ctime_nsec as i64),
            0x400 => o.time(st.st_mtime as i64, st.st_mtime_nsec as i64),
            0x1000 => o.time(st.st_atime as i64, st.st_atime_nsec as i64),
            0x2000 => o.time(0, 0),
            0x4000 => o.put(&[0; 32]),
            0x8000 => o.put32(st.st_uid),
            0x10000 => o.put32(st.st_gid),
            0x20000 => o.put32(st.st_mode as u32 & 0o177777),
            0x40000 => o.put32(d::get_guest_flags((fd < 0).then_some(host_path), fd, follow)),
            0x200000 => o.put32(7),
            0x400000 => o.reference(&[]),
            0x800000 | 0x1000000 => o.put(&[0; 16]),
            0x8000000 => o.reference(bytes),
            0x20000000 => (), // Already placed after the returned set.
            0x40000000 => o.put32(4),
            _ => unreachable!(),
        }
    }
    if rv != 0 {
        let mut hs = zeroed::<libc::statfs>();
        libc::statfs(host_path.as_ptr(), &mut hs);
        let scale = |blocks: u64| blocks.wrapping_mul(hs.f_bsize as u64);
        let (total, free, avail) = (scale(hs.f_blocks as u64), scale(hs.f_bfree as u64), scale(hs.f_bavail as u64));
        let macos = d::g_macos_ssv.load(Relaxed);
        const ORDER: [u32; 27] =
            [0, 1, 2, 3, 4, 23, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 28, 29, 30, 20, 22, 21];
        for bit in ORDER {
            if rv & (1 << bit) == 0 {
                continue;
            }
            match 1 << bit {
                0x1 => o.put32(0x1a),
                0x2 => o.put32(0x4244),
                0x4 => o.put64(total),
                0x8 => o.put64(free),
                0x10 => o.put64(avail),
                0x20 | 0x40 => o.put64(4096),
                0x80 => o.put32(1 << 20),
                0x100 | 0x200 | 0x400 | 0x800 | 0x80000 | 0x200000 | 0x400000 => o.put32(0),
                0x1000 => o.reference(mnt.on.to_bytes_with_nul()),
                0x2000 => o.reference(if macos && mnt.fsid == ROOT.fsid { b"Macintosh HD\0" } else { b"Data\0" }),
                0x4000 => o.put32(mnt.flags),
                0x8000 => o.reference(mnt.from.to_bytes_with_nul()),
                0x10000 | 0x10000000 | 0x20000000 => o.put64(0),
                0x20000 => {
                    let fmt = 0x1
                        | 0x2
                        | 0x4
                        | 0x40
                        | 0x80
                        | 0x100
                        | 0x200
                        | 0x400
                        | 0x800
                        | 0x2000
                        | if macos { 0 } else { 0x4000 }
                        | 0x10000
                        | 0x20000
                        | revision::capabilities(mnt.fsid)
                        | if sealed { 0x02000000 } else { 0 };
                    let interfaces =
                        0x2 | 0x8 | 0x80 | 0x100 | 0x200 | 0x400 | 0x800 | 0x4000 | 0x10000 | 0x40000 | 0x80000;
                    o.words(&[fmt, interfaces, 0, 0, u32::MAX, u32::MAX, 0, 0]);
                }
                0x40000 => {
                    let mut uuid = [0; 16];
                    uuid[0] = mnt.fsid as u8;
                    o.put(&uuid);
                }
                0x100000 => o.reference(b"apfs\0"),
                0x800000 => o.put64(total.wrapping_sub(free)),
                0x40000000 => o.words(&[
                    CMN_KNOWN, VOL_KNOWN, DIR_KNOWN, FILE_KNOWN, 0, CMN_KNOWN, VOL_KNOWN, DIR_KNOWN, FILE_KNOWN, 0,
                ]),
                _ => unreachable!(),
            }
        }
    }
    let blocks = (st.st_blocks as u64).wrapping_mul(512);
    for bit in attr_bits(rd) {
        match 1 << bit {
            0x1 => o.put32(st.st_nlink as u32),
            0x2 => o.put32(dir_entry_count(host_path)),
            0x4 => o.put32(u32::from(vol_root)),
            0x8 => o.put64(blocks),
            0x10 => o.put32(4096),
            0x20 => o.put64(st.st_size as u64),
            _ => unreachable!(),
        }
    }
    for bit in attr_bits(rf) {
        match 1 << bit {
            0x1 => o.put32(st.st_nlink as u32),
            0x2 | 0x200 => o.put64(st.st_size as u64),
            0x4 | 0x400 => o.put64(blocks),
            0x8 | 0x10 => o.put32(4096),
            0x20 => o.put32(d::dev_from_linux(st.st_rdev as u64) as u32),
            0x40 => o.put32(0),
            0x80 => o.put32(1),
            0x100 => o.reference(&[]),
            0x1000 | 0x2000 => o.put64(0),
            _ => unreachable!(),
        }
    }
    if size >= 4 {
        let total = if o.overflow && options & 4 == 0 { size as u32 } else { o.var };
        write_unaligned(buf as *mut u32, total);
    }
    Sys::ok(0)
}

#[repr(C, packed)]
struct LinuxDirent64 {
    ino: u64,
    offset: i64,
    reclen: u16,
    kind: u8,
}

fn dirent64(entry: &[u8]) -> Option<(i64, usize, &CStr)> {
    let header_len = size_of::<LinuxDirent64>();
    if entry.len() <= header_len {
        return None;
    }
    let header = unsafe { read_unaligned(entry.as_ptr().cast::<LinuxDirent64>()) };
    let len = usize::from(header.reclen);
    let name = CStr::from_bytes_until_nul(entry.get(header_len..len)?).ok()?;
    Some((header.offset, len, name))
}

unsafe fn do_getattrlistbulk(a: &[u64]) -> Sys {
    let fd = a[0] as c_int;
    let mut guest = [0; path::kMax];
    let e = fd_guest_path(fd, &mut guest);
    if e != 0 {
        return Sys::fail(e);
    }
    if a[4] & 0x40 != 0 {
        return Sys::ok(0);
    }
    let guest = cbuf(&guest);
    let mut host = [0; path::kMax];
    path::resolve(guest, true, &mut host, None, None);
    let mut used = 0;
    let mut count = 0;
    let mut dbuf = [0u8; 4096];
    loop {
        let mut pos = libc::lseek(fd, 0, libc::SEEK_CUR);
        let nb = libc::syscall(libc::SYS_getdents64, fd, dbuf.as_mut_ptr(), dbuf.len());
        if nb <= 0 {
            break;
        }
        let mut full = false;
        let mut entries = &dbuf[..nb as usize];
        while let Some((offset, len, name)) = dirent64(entries) {
            entries = &entries[len..];
            if matches!(name.to_bytes(), b"." | b"..") {
                pos = offset;
                continue;
            }
            let mut ch = [0; path::kMax];
            let mut cg = [0; path::kMax];
            let prefix = if guest == c"/" { c"" } else { guest };
            libc::snprintf(ch.as_mut_ptr().cast(), ch.len(), c"%s/%s".as_ptr(), host.as_ptr(), name.as_ptr());
            libc::snprintf(cg.as_mut_ptr().cast(), cg.len(), c"%s/%s".as_ptr(), prefix.as_ptr(), name.as_ptr());
            let mut rec = [0u8; 8192];
            let r = do_getattrlist(
                cbuf(&ch),
                cbuf(&cg),
                a[1],
                rec.as_mut_ptr() as u64,
                8184,
                1 | (a[4] & (8 | revision::EXTENDED)),
                -1,
            );
            let len = u32::from_ne_bytes(rec[..4].try_into().unwrap()) as usize;
            if r.err != 0 || !(4..=8184).contains(&len) {
                pos = offset;
                continue;
            }
            let aligned = (len + 7) & !7;
            if aligned as u64 > a[3] - used {
                full = true;
                break;
            }
            rec[..4].copy_from_slice(&(aligned as u32).to_ne_bytes());
            rec[len..aligned].fill(0);
            core::ptr::copy_nonoverlapping(rec.as_ptr(), (a[2] + used) as *mut u8, aligned);
            used += aligned as u64;
            count += 1;
            pos = offset;
        }
        libc::lseek(fd, pos, libc::SEEK_SET);
        if full {
            break;
        }
    }
    Sys::ok(count)
}

const K_DARWIN_PATH_MAX: usize = 1024;

/// A path of the guest's as XNU's copyinstr takes it: EFAULT where it cannot be read,
/// ENAMETOOLONG where it does not end within MAXPATHLEN (1024).
fn copy_in_path(p: u64, out: &mut [u8; K_DARWIN_PATH_MAX]) -> c_int {
    let mut len = 0usize;
    while len < K_DARWIN_PATH_MAX {
        let addr = p.wrapping_add(len as u64);
        let n = (K_DARWIN_PATH_MAX - len).min((4096 - (addr & 4095)) as usize);
        if !copy_in(unsafe { out.as_mut_ptr().add(len).cast() }, addr, n) {
            return d::EFAULT_;
        }
        if out[len..len + n].contains(&0) {
            return 0;
        }
        len += n;
    }
    d::ENAMETOOLONG_
}

static G_FICLONE_UNSUPPORTED: AtomicBool = AtomicBool::new(false);

/// clonefile: dst becomes a copy of src, a file, a symbolic link or a whole directory tree,
/// with the guest's modes, extended attributes and (unless the caller is to own the copy)
/// owners. APFS shares the blocks; here a reflink is tried and otherwise the data is
/// copied. Returns a Darwin errno.
unsafe fn clone_tree(src: &CStr, dst: &CStr, own: bool, depth: c_int) -> c_int {
    let mut st = zeroed::<libc::stat>();
    if libc::lstat(src.as_ptr(), &mut st) != 0 {
        return d::err(errno());
    }
    let mut guest = st;
    d::apply_guest_mode(&mut guest, Some(src), -1, false, true, true);
    let kind = st.st_mode & libc::S_IFMT;
    if kind == libc::S_IFLNK {
        let mut target = [0u8; path::kMax];
        let n = libc::readlink(src.as_ptr(), target.as_mut_ptr().cast(), target.len() - 1);
        if n < 0 {
            return d::err(errno());
        }
        target[n as usize] = 0;
        if libc::symlink(target.as_ptr().cast(), dst.as_ptr()) != 0 {
            return d::err(errno());
        }
    } else if kind == libc::S_IFDIR {
        if depth > 64 {
            return d::ELOOP_;
        }
        if libc::mkdir(dst.as_ptr(), ((st.st_mode as u32 & 0o7777) | 0o700) as libc::mode_t) != 0 {
            return d::err(errno());
        }
        let dir = libc::opendir(src.as_ptr());
        if dir.is_null() {
            return d::err(errno());
        }
        let mut e = 0;
        loop {
            let de = libc::readdir(dir);
            if de.is_null() {
                break;
            }
            let dname = CStr::from_ptr((*de).d_name.as_ptr());
            if matches!(dname.to_bytes(), b"." | b"..") {
                continue;
            }
            let mut s2 = [0u8; path::kMax];
            let mut d2 = [0u8; path::kMax];
            if libc::snprintf(s2.as_mut_ptr().cast(), s2.len(), c"%s/%s".as_ptr(), src.as_ptr(), dname.as_ptr())
                >= s2.len() as c_int
                || libc::snprintf(d2.as_mut_ptr().cast(), d2.len(), c"%s/%s".as_ptr(), dst.as_ptr(), dname.as_ptr())
                    >= d2.len() as c_int
            {
                e = d::ENAMETOOLONG_;
                break;
            }
            e = clone_tree(cbuf(&s2), cbuf(&d2), own, depth + 1);
            if e != 0 {
                break;
            }
        }
        libc::closedir(dir);
        if e != 0 {
            return e;
        }
    } else if kind == libc::S_IFREG {
        let in_fd = libc::open(src.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if in_fd < 0 {
            return d::err(errno());
        }
        let mode = ((st.st_mode as u32 & 0o7777) | 0o600) as libc::c_uint;
        let out_fd = libc::open(dst.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC, mode);
        if out_fd < 0 {
            let e = d::err(errno());
            libc::close(in_fd);
            return e;
        }
        let mut e = 0;
        let mut cloned = false;
        if !G_FICLONE_UNSUPPORTED.load(Relaxed) {
            if libc::ioctl(out_fd, 0x40049409u32 as _, in_fd) == 0 {
                cloned = true;
            } else if matches!(errno(), libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL | libc::ENOSYS) {
                G_FICLONE_UNSUPPORTED.store(true, Relaxed);
            }
        }
        if !cloned {
            let mut left = st.st_size;
            while left > 0 && e == 0 {
                let k = libc::syscall(
                    libc::SYS_copy_file_range,
                    in_fd,
                    null_mut::<libc::off_t>(),
                    out_fd,
                    null_mut::<libc::off_t>(),
                    left as usize,
                    0usize,
                );
                if k > 0 {
                    left -= k as libc::off_t;
                    continue;
                }
                if k == 0 {
                    break;
                }
                if errno() == libc::EINTR {
                    continue;
                }
                // (not across these file systems, or not this kernel): by hand
                let mut buf = [0u8; 1 << 16];
                let mut r;
                loop {
                    r = libc::read(in_fd, buf.as_mut_ptr().cast(), buf.len());
                    if r <= 0 {
                        break;
                    }
                    if libc::write(out_fd, buf.as_ptr().cast(), r as usize) != r {
                        e = d::err(errno());
                        break;
                    }
                }
                if r < 0 {
                    e = d::err(errno());
                }
                break;
            }
        }
        libc::close(in_fd);
        libc::close(out_fd);
        if e != 0 {
            libc::unlink(dst.as_ptr());
            return e;
        }
    } else {
        return d::ENOTSUP_;
    }
    if kind != libc::S_IFLNK {
        // The firmware's own attributes (not the ones the mode and owner are kept in).
        let mut names = [0u8; 4096];
        let mut value = [0u8; 8192];
        let n = libc::llistxattr(src.as_ptr(), names.as_mut_ptr().cast(), names.len());
        let mut i = 0isize;
        while i < n {
            let name = CStr::from_ptr(names.as_ptr().add(i as usize).cast());
            let nb = name.to_bytes();
            i += nb.len() as isize + 1;
            if !nb.starts_with(b"user.") || nb.starts_with(b"user.idroid.") {
                continue;
            }
            let v = libc::lgetxattr(src.as_ptr(), name.as_ptr(), value.as_mut_ptr().cast(), value.len());
            if v >= 0 {
                libc::lsetxattr(dst.as_ptr(), name.as_ptr(), value.as_ptr().cast(), v as usize, 0);
            }
        }
        let gperms = guest.st_mode as u32 & 0o7777;
        let hperms = (st.st_mode as u32 & 0o7777) | if kind == libc::S_IFDIR { 0o700 } else { 0o600 };
        if gperms != hperms {
            d::set_guest_mode(Some(dst), -1, gperms, false);
        }
        let fl = d::get_guest_flags(Some(src), -1, false);
        if fl != 0 {
            d::set_guest_flags(Some(dst), -1, fl, false);
        }
    }
    if own {
        let cr = *proc::cred();
        d::set_owner(Some(dst), -1, cr.euid, cr.egid, false, true);
    } else {
        d::set_owner(Some(dst), -1, guest.st_uid, guest.st_gid, false, true);
    }
    0
}

// ---- setattrlist ------------------------------------------------------------------------

const K_CMN_SET: u32 = 0x51c7ff00;
const K_CMN_VOL_SET: u32 = 0x00006700;
const K_VOL_SET: u32 = 0x80002000;
const K_FILE_SET: u32 = 0x20;
const K_ATTR_MAX_BUFFER: u64 = 8192;
const K_FSOPT_NO_FOLLOW: u64 = 0x1;
const K_FSOPT_UTIMES_NULL: u64 = 0x400;
const K_FSOPT_NO_FOLLOW_ANY: u64 = 0x800;
const K_FSOPT_RESOLVE_BENEATH: u64 = 0x1000;
const K_FSOPT_RESTRICTED_LOOKUP: u64 = K_FSOPT_NO_FOLLOW_ANY | K_FSOPT_RESOLVE_BENEATH;

fn guest_may_write(st: &libc::stat, cr: &proc::Cred) -> bool {
    if cr.euid == 0 {
        return true;
    }
    if st.st_uid == cr.euid {
        return (st.st_mode as u32 & 0o200) != 0;
    }
    if st.st_gid == cr.egid {
        return (st.st_mode as u32 & 0o020) != 0;
    }
    (st.st_mode as u32 & 0o002) != 0
}

fn normalize_timespec(sec_in: i64, nsec_in: i64) -> libc::timespec {
    let mut carry = nsec_in / 1_000_000_000;
    let mut nsec = nsec_in % 1_000_000_000;
    if nsec < 0 {
        nsec += 1_000_000_000;
        carry -= 1;
    }
    let (sec, nsec) = match sec_in.checked_add(carry) {
        Some(s) => (s, nsec),
        None => (sec_in, if carry > 0 { 999_999_999 } else { 0 }),
    };
    libc::timespec { tv_sec: sec as libc::time_t, tv_nsec: nsec as libc::c_long }
}

unsafe fn do_setattrlist(held: c_int, alist: u64, buf: u64, size: u64, options: u64) -> Sys {
    let mut host_path_buf = [0u8; 32];
    libc::snprintf(host_path_buf.as_mut_ptr().cast(), host_path_buf.len(), c"/proc/self/fd/%d".as_ptr(), held);
    let host_path = cbuf(&host_path_buf);
    const FD: c_int = -1;
    const FOLLOW: bool = true;
    let mut st = zeroed::<libc::stat>();
    if libc::fstat(held, &mut st) != 0 {
        return Sys::fail(d::err(errno()));
    }

    let mut al = [0u32; 6]; // bitmapcount|reserved, common, vol, dir, file, fork
    if !copy_in(al.as_mut_ptr().cast(), alist, size_of_val(&al)) {
        return Sys::fail(d::EFAULT_);
    }
    if (al[0] & 0xffff) != 5 {
        return Sys::fail(d::EINVAL_);
    }
    let (common, vol, dir, file, fork) = (al[1], al[2], al[3], al[4], al[5]);
    let bad_mask = if vol != 0 {
        (vol & !K_VOL_SET) != 0 || (common & !K_CMN_VOL_SET) != 0 || file != 0 || fork != 0
    } else {
        (common & !K_CMN_SET) != 0 || dir != 0 || (file & !K_FILE_SET) != 0 || fork != 0
    };
    if bad_mask {
        return Sys::fail(d::EINVAL_);
    }
    if common == 0 && (vol & !0x80000000) == 0 && dir == 0 && file == 0 && fork == 0 {
        return Sys::ok(0);
    }
    if size > K_ATTR_MAX_BUFFER {
        return Sys::fail(d::ENOMEM_);
    }
    let mut data = [0u8; K_ATTR_MAX_BUFFER as usize];
    if size != 0 && !copy_in(data.as_mut_ptr().cast(), buf, size as usize) {
        return Sys::fail(d::EFAULT_);
    }

    let mut off = 0u64;
    let mut has_times = false;
    let mut has_uid = false;
    let mut has_gid = false;
    let mut has_mode = false;
    let mut has_flags = false;
    let mut mode_given = false;
    let mut owner_given = false;
    let mut ts = [
        libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
        libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
    ];
    let mut new_uid = 0u32;
    let mut new_gid = 0u32;
    let mut new_mode = 0u32;
    let mut new_flags = 0u32;
    let mut dropped = 0u32;

    for b in 0..31u32 {
        if common & (1u32 << b) == 0 {
            continue;
        }
        let sz = u64::from(align4(cmn_size(b)));
        if off + sz > size {
            return Sys::fail(d::EINVAL_);
        }
        let p_off = off as usize;
        let p = &data[p_off..p_off + sz as usize];
        off += sz;
        match 1u32 << b {
            0x400 => {
                // ATTR_CMN_MODTIME
                let sec = i64::from_ne_bytes(p[0..8].try_into().unwrap());
                let nsec = i64::from_ne_bytes(p[8..16].try_into().unwrap());
                ts[1] = normalize_timespec(sec, nsec);
                has_times = true;
            }
            0x1000 => {
                // ATTR_CMN_ACCTIME
                let sec = i64::from_ne_bytes(p[0..8].try_into().unwrap());
                let nsec = i64::from_ne_bytes(p[8..16].try_into().unwrap());
                ts[0] = normalize_timespec(sec, nsec);
                has_times = true;
            }
            0x200 | 0x800 | 0x2000 | 0x10000000 => {
                // CRTIME, CHGTIME, BKUPTIME, ADDEDTIME
                has_times = true;
                dropped |= 1u32 << b;
            }
            0x8000 => {
                new_uid = u32::from_ne_bytes(p[0..4].try_into().unwrap());
                has_uid = true;
                owner_given = true;
            }
            0x10000 => {
                new_gid = u32::from_ne_bytes(p[0..4].try_into().unwrap());
                has_gid = true;
                owner_given = true;
            }
            0x20000 => {
                new_mode = u32::from_ne_bytes(p[0..4].try_into().unwrap());
                has_mode = true;
                mode_given = true;
            }
            0x40000 => {
                new_flags = u32::from_ne_bytes(p[0..4].try_into().unwrap());
                has_flags = true;
            }
            0x400000 => {
                // ATTR_CMN_EXTENDED_SECURITY (kauth_filesec)
                let ref_off = i32::from_ne_bytes(p[0..4].try_into().unwrap());
                let ref_len = u32::from_ne_bytes(p[4..8].try_into().unwrap());
                let start = p_off as i64 + i64::from(ref_off);
                if ref_off < 0 || start + 44 > size as i64 {
                    return Sys::fail(d::EINVAL_);
                }
                let start_u = start as usize;
                let magic = u32::from_ne_bytes(data[start_u..start_u + 4].try_into().unwrap());
                let count = u32::from_ne_bytes(data[start_u + 36..start_u + 40].try_into().unwrap());
                let no_acl = count == u32::MAX;
                let whole = 44u64 + if no_acl { 0 } else { u64::from(count) * 24 };
                if magic != 0x012cc16d
                    || (!no_acl && count > 128)
                    || whole != u64::from(ref_len)
                    || (start as u64) + whole > size
                {
                    return Sys::fail(d::EINVAL_);
                }
                dropped |= 1u32 << b;
            }
            _ => dropped |= 1u32 << b,
        }
    }
    if vol & 0x2000 != 0 {
        if off + 8 > size {
            return Sys::fail(d::EINVAL_);
        }
        ilog!(kMissing, "setattrlist: a volume's name is not kept");
        return Sys::fail(d::ENOTSUP_);
    }
    if file & K_FILE_SET != 0 {
        return Sys::fail(d::EINVAL_);
    }
    if dropped != 0 {
        ilog!(kMissing, "setattrlist: common attributes %#x are not kept", dropped);
    }

    // Authorize, against the file as it is.
    let cr = *proc::cred();
    d::apply_guest_mode(&mut st, Some(host_path), FD, FOLLOW, true, true);
    let is_link = (st.st_mode & libc::S_IFMT) == libc::S_IFLNK;
    let root = cr.euid == 0;
    let owner = root || is_link || st.st_uid == cr.euid;
    if has_times && !owner && ((options & K_FSOPT_UTIMES_NULL) == 0 || !guest_may_write(&st, &cr)) {
        return Sys::fail(d::EACCES_);
    }
    new_mode &= 0o7777;
    if has_mode && new_mode == (st.st_mode as u32 & 0o7777) {
        has_mode = false;
    }
    if has_mode && !owner {
        return Sys::fail(d::EACCES_);
    }
    if is_link {
        has_flags = false;
    }
    let old_flags = if is_link { 0 } else { d::get_guest_flags(Some(host_path), FD, FOLLOW) };
    if has_flags {
        if new_flags == old_flags {
            has_flags = false;
        } else if !owner || (!root && ((new_flags ^ old_flags) & 0xffff0000) != 0) {
            return Sys::fail(d::EPERM_);
        }
    }
    if has_uid && new_uid == st.st_uid {
        has_uid = false;
    }
    if has_gid && new_gid == st.st_gid {
        has_gid = false;
    }
    if has_uid && !root {
        return Sys::fail(d::EPERM_);
    }
    if has_gid && !root && (!owner || new_gid != cr.egid) {
        return Sys::fail(d::EPERM_);
    }
    let s_isuid = libc::S_ISUID as u32;
    let s_isgid = libc::S_ISGID as u32;
    if has_mode
        && !root
        && (((new_mode & s_isuid) != 0 && (if has_uid { new_uid } else { st.st_uid }) != cr.euid)
            || ((new_mode & s_isgid) != 0 && (if has_gid { new_gid } else { st.st_gid }) != cr.egid))
    {
        return Sys::fail(d::EPERM_);
    }
    if owner_given && !mode_given && (st.st_mode as u32 & (s_isuid | s_isgid)) != 0 && !is_link {
        new_mode = (st.st_mode as u32 & 0o7777) & !(s_isuid | s_isgid);
        has_mode = true;
    }
    const K_NO_CHANGE: u32 = 0x2 | 0x4 | 0x20000 | 0x40000;
    if (old_flags & K_NO_CHANGE) != 0
        && !(has_flags && ((new_flags ^ old_flags) & K_NO_CHANGE) != 0)
        && (has_times || has_mode || has_uid || has_gid || has_flags)
    {
        return Sys::fail(d::EPERM_);
    }

    if (has_uid || has_gid) && !is_link {
        let e = d::set_owner(
            Some(host_path),
            FD,
            if has_uid { new_uid } else { st.st_uid },
            if has_gid { new_gid } else { st.st_gid },
            FOLLOW,
            false,
        );
        if e != 0 {
            return Sys::fail(e);
        }
    }
    if has_mode {
        let e = d::set_guest_mode(Some(host_path), FD, new_mode, FOLLOW);
        if e != 0 {
            return Sys::fail(e);
        }
    }
    if has_flags {
        let e = revision::set_flags(Some(host_path), held, new_flags);
        if e != 0 {
            return Sys::fail(e);
        }
    }
    if ts[0].tv_nsec != libc::UTIME_OMIT || ts[1].tv_nsec != libc::UTIME_OMIT {
        if libc::utimensat(libc::AT_FDCWD, host_path.as_ptr(), ts.as_ptr(), 0) != 0 {
            return Sys::fail(d::err(errno()));
        }
    }
    Sys::ok(0)
}

unsafe fn do_setattrlist_call(n: c_int, a: &[u64], hp: &mut PathBuf) -> Sys {
    if n == B_fsetattrlist {
        let fd = a[0] as c_int;
        let held = if fd < 0 { -1 } else { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if held < 0 {
            return Sys::fail(d::EBADF_);
        }
        let mut link = [0u8; 32];
        let mut target = [0u8; 8];
        libc::snprintf(link.as_mut_ptr().cast(), link.len(), c"/proc/self/fd/%d".as_ptr(), held);
        let res = if libc::readlink(link.as_ptr().cast(), target.as_mut_ptr().cast(), target.len()) > 0
            && target[0] != b'/'
        {
            Sys::fail(d::EINVAL_)
        } else if d::is_macos_sealed_fd(held) {
            Sys::fail(d::EROFS_)
        } else {
            do_setattrlist(held, a[1], a[2], a[3], a[4])
        };
        libc::close(held);
        return res;
    }
    let isat = n == B_setattrlistat;
    let dirfd = if isat { a[0] as i64 } else { i64::from(d::AT_FDCWD_) };
    let opts = if isat { a[5] } else { a[4] };
    if opts & K_FSOPT_RESTRICTED_LOOKUP != 0 {
        ilog!(
            kMissing,
            "%s: lookup options %#llx are not kept",
            bsd_name(n).as_ptr(),
            opts & K_FSOPT_RESTRICTED_LOOKUP
        );
        return Sys::fail(d::ENOTSUP_);
    }
    let mut name = [0u8; K_DARWIN_PATH_MAX];
    let e = copy_in_path(a[usize::from(isat)], &mut name);
    if e != 0 {
        return Sys::fail(e);
    }
    let name_c = cbuf(&name);
    let len = name_c.to_bytes().len();
    let dir_only = len > 0 && name_c.to_bytes()[len - 1] == b'/';
    let follow = dir_only || (opts & K_FSOPT_NO_FOLLOW) == 0;
    if name_c.to_bytes().first() != Some(&b'/') && (dirfd as i32) != d::AT_FDCWD_ {
        let mut ds = zeroed::<libc::stat>();
        if libc::fstat(dirfd as c_int, &mut ds) != 0 {
            return Sys::fail(d::EBADF_);
        }
        if (ds.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Sys::fail(d::ENOTDIR_);
        }
    }
    let e = at_path(dirfd as c_int, name_c, follow, hp, None);
    if e != 0 {
        return Sys::fail(e);
    }
    if d::is_macos_sealed_host_path(cbuf(hp)) {
        return Sys::fail(d::EROFS_);
    }
    let open_flags = libc::O_PATH
        | libc::O_CLOEXEC
        | if follow { 0 } else { libc::O_NOFOLLOW }
        | if dir_only { libc::O_DIRECTORY } else { 0 };
    let held = libc::open(hp.as_ptr().cast(), open_flags);
    if held < 0 {
        return Sys::fail(d::err(errno()));
    }
    let res = do_setattrlist(
        held,
        a[if isat { 2 } else { 1 }],
        a[if isat { 3 } else { 2 }],
        a[if isat { 4 } else { 3 }],
        opts,
    );
    libc::close(held);
    res
}

fn xattr_name(darwin_name: &CStr, out: &mut [u8]) -> c_int {
    if revision::reserved(darwin_name) {
        return d::EACCES_;
    }
    let n = unsafe { libc::snprintf(out.as_mut_ptr().cast(), out.len(), c"user.%s".as_ptr(), darwin_name.as_ptr()) };
    if n > 0 && (n as usize) < out.len() {
        0
    } else {
        d::ENAMETOOLONG_
    }
}

unsafe fn sanitize_ipc_name(src: u64, out: &mut [u8; 256]) {
    let bytes = CStr::from_ptr(src as *const c_char).to_bytes();
    let n = bytes.len().min(out.len() - 1);
    for (dst, &b) in out[..n].iter_mut().zip(&bytes[..n]) {
        *dst = if b == b'/' { b'_' } else { b };
    }
    out[n] = 0;
}

unsafe fn do_utimes(n: c_int, a: &[u64], hp: &mut PathBuf) -> Sys {
    let mut tv = [zeroed::<libc::timeval>(); 2];
    let mut ts = [zeroed::<libc::timespec>(); 2];
    let has_times = a[1] != 0;
    if has_times {
        let raw = read_unaligned(a[1] as *const [u8; 32]);
        let Ok([(sec0, usec0), (sec1, usec1)]) = crate::jailbreak::decode_darwin_timeval_pair(&raw) else {
            return Sys::fail(d::EINVAL_);
        };
        tv[0] = libc::timeval { tv_sec: sec0 as libc::time_t, tv_usec: usec0 as libc::suseconds_t };
        tv[1] = libc::timeval { tv_sec: sec1 as libc::time_t, tv_usec: usec1 as libc::suseconds_t };
        ts[0] = libc::timespec { tv_sec: sec0 as libc::time_t, tv_nsec: (i64::from(usec0) * 1000) as libc::c_long };
        ts[1] = libc::timespec { tv_sec: sec1 as libc::time_t, tv_nsec: (i64::from(usec1) * 1000) as libc::c_long };
    }
    if n == B_futimes {
        let fd = a[0] as c_int;
        if d::is_macos_sealed_fd(fd) {
            return Sys::fail(d::EROFS_);
        }
        return host(libc::futimens(fd, if has_times { ts.as_ptr() } else { null() }));
    }
    let e = at(d::AT_FDCWD_, a[0], true, hp, None);
    if e != 0 {
        return Sys::fail(e);
    }
    if d::is_macos_sealed_host_path(cbuf(hp)) {
        return Sys::fail(d::EROFS_);
    }
    host(libc::utimes(hp.as_ptr().cast(), if has_times { tv.as_ptr() } else { null() }))
}

unsafe fn do_poll(a: &[u64]) -> Sys {
    // (struct pollfd*, nfds, timeout ms): the layout and the low event bits are Linux's.
    let nfds = a[1] as u32;
    if nfds > 4096 {
        return Sys::fail(d::EINVAL_);
    }
    let gfds = a[0] as *mut libc::pollfd;
    let mut fds = Vec::with_capacity(nfds as usize);
    for i in 0..nfds as usize {
        let mut f = read_unaligned(gfds.add(i));
        f.events = (f.events & 0x3f) | if (f.events & 0xc0) != 0 { libc::POLLIN } else { 0 };
        fds.push(f);
    }
    let r = libc::poll(fds.as_mut_ptr(), nfds as libc::nfds_t, a[2] as c_int);
    if r < 0 {
        return Sys::fail(d::err(errno()));
    }
    for (i, f) in fds.iter().enumerate() {
        let mut g = read_unaligned(gfds.add(i));
        let mut ev = f.revents & 0x3f;
        if (ev & libc::POLLIN) != 0 && (g.events & 0x40) != 0 {
            ev |= 0x40; // POLLRDNORM
        }
        g.revents = ev;
        write_unaligned(gfds.add(i), g);
    }
    Sys::ok(r as u64)
}

unsafe fn do_select(n: c_int, a: &[u64]) -> Sys {
    // (nd, fd_set* in, ou, ex, timeout): timeval for select, timespec (and a signal
    // mask, not applied) for pselect. The sets are bit arrays in both systems.
    let nd = a[0] as c_int;
    if !(0..=4096).contains(&nd) {
        return Sys::fail(d::EINVAL_);
    }
    let ps = n == B_pselect || n == B_pselect_nocancel;
    let sets: [*mut u8; 3] = [
        if a[1] != 0 { a[1] as *mut u8 } else { null_mut() },
        if a[2] != 0 { a[2] as *mut u8 } else { null_mut() },
        if a[3] != 0 { a[3] as *mut u8 } else { null_mut() },
    ];
    const K_EV: [i16; 3] = [libc::POLLIN, libc::POLLOUT, libc::POLLPRI];
    let mut fds = Vec::new();
    for fd in 0..nd {
        let mut ev = 0i16;
        for k in 0..3 {
            if !sets[k].is_null() && ((*sets[k].add((fd / 8) as usize) >> (fd % 8)) & 1) != 0 {
                ev |= K_EV[k];
            }
        }
        if ev != 0 {
            fds.push(libc::pollfd { fd, events: ev, revents: 0 });
        }
    }
    let mut timeout = -1 as c_int;
    if a[4] != 0 {
        let sec = read_unaligned(a[4] as *const i64);
        let sub = if ps {
            read_unaligned((a[4] + 8) as *const i64)
        } else {
            i64::from(read_unaligned((a[4] + 8) as *const i32)) * 1000
        };
        let ms = sec.wrapping_mul(1000).wrapping_add(sub.wrapping_add(999_999) / 1_000_000);
        timeout = if ms > i64::from(i32::MAX) { i32::MAX } else { ms as c_int };
    }
    let r = libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout);
    if r < 0 {
        return Sys::fail(d::err(errno()));
    }
    let set_bytes = (nd as usize + 31) / 32 * 4;
    for &set in &sets {
        if !set.is_null() && set_bytes != 0 {
            core::ptr::write_bytes(set, 0, set_bytes);
        }
    }
    let mut ready = 0u64;
    for f in &fds {
        if (f.revents & libc::POLLNVAL) != 0 {
            return Sys::fail(d::EBADF_);
        }
        for k in 0..3 {
            // An error or hangup makes the descriptor readable and writable, as select reports it.
            let hit = if k == 2 { libc::POLLPRI } else { K_EV[k] | libc::POLLERR | libc::POLLHUP };
            if !sets[k].is_null() && (f.events & K_EV[k]) != 0 && (f.revents & hit) != 0 {
                *sets[k].add((f.fd / 8) as usize) |= 1u8 << (f.fd % 8);
                ready += 1;
            }
        }
    }
    Sys::ok(ready)
}

unsafe fn do_sem_open(n: c_int, a: &[u64], hp: &mut PathBuf) -> Sys {
    // POSIX named semaphores: a counter in a file every process can map, kept beside
    // the shared memory objects (so they too last until the next boot). The guest's
    // sem_t* is the descriptor.
    let mut safe = [0u8; 256];
    sanitize_ipc_name(a[0], &mut safe);
    let hdir = path::shm_dir();
    libc::mkdir(hdir.as_ptr(), 0o777);
    libc::snprintf(hp.as_mut_ptr().cast(), hp.len(), c"%s/sem-%s".as_ptr(), hdir.as_ptr(), safe.as_ptr());
    if n == B_sem_unlink {
        return host(libc::unlink(hp.as_ptr().cast()));
    }
    let oflag = a[1] as c_int;
    let mut lf = libc::O_RDWR | libc::O_CLOEXEC;
    if (oflag & d::O_CREAT_) != 0 {
        lf |= libc::O_CREAT;
    }
    if (oflag & d::O_EXCL_) != 0 {
        lf |= libc::O_EXCL;
    }
    // Created under a private name and linked when its value is in place, so nobody
    // opens a semaphore without one.
    let mut fd = libc::open(hp.as_ptr().cast(), libc::O_RDWR | libc::O_CLOEXEC);
    if fd >= 0 && (lf & libc::O_EXCL) != 0 && (lf & libc::O_CREAT) != 0 {
        libc::close(fd);
        return Sys::fail(d::EEXIST_);
    }
    if fd < 0 && (lf & libc::O_CREAT) != 0 {
        let mut tmp = [0u8; path::kMax + 32];
        libc::snprintf(tmp.as_mut_ptr().cast(), tmp.len(), c"%s.%d".as_ptr(), hp.as_ptr(), libc::getpid());
        fd = libc::open(
            tmp.as_ptr().cast(),
            libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
            0o666 as libc::c_uint,
        );
        if fd >= 0 {
            let v = a[3] as u32;
            let ok = libc::pwrite(fd, (&v as *const u32).cast(), 4, 0) == 4 && libc::ftruncate(fd, 4096) == 0;
            // (Not link(): Android's policy forbids hard links here.)
            if !ok
                || libc::syscall(
                    libc::SYS_renameat2,
                    libc::AT_FDCWD,
                    tmp.as_ptr(),
                    libc::AT_FDCWD,
                    hp.as_ptr(),
                    1u32, // RENAME_NOREPLACE
                ) != 0
            {
                libc::close(fd); // lost a race: the other one's is the semaphore
                libc::unlink(tmp.as_ptr().cast());
                fd = if ok { libc::open(hp.as_ptr().cast(), libc::O_RDWR | libc::O_CLOEXEC) } else { -1 };
            }
        }
    }
    host(fd)
}

unsafe fn do_sem_op(n: c_int, a: &[u64]) -> Sys {
    let m = libc::mmap(null_mut(), 4096, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, a[0] as c_int, 0);
    if m == libc::MAP_FAILED {
        return Sys::fail(d::EINVAL_);
    }
    let w = &*(m as *const AtomicU32);
    let res = if n == B_sem_post {
        w.fetch_add(1, SeqCst);
        shm::wake_all(w);
        Sys::ok(0)
    } else {
        loop {
            let v = w.load(SeqCst);
            if v > 0 {
                if w.compare_exchange_weak(v, v - 1, SeqCst, SeqCst).is_ok() {
                    break Sys::ok(0);
                }
            } else if n == B_sem_trywait {
                break Sys::fail(d::EAGAIN_);
            } else {
                shm::wait(w, 0, -1, None);
            }
        }
    };
    libc::munmap(m, 4096);
    res
}

unsafe fn do_setid(n: c_int, a: &[u64]) -> Sys {
    // XNU's rules: the superuser sets any id (setuid/setgid set all three); others
    // only switch between their real and saved ids.
    let cr = &mut *proc::cred();
    let gid = matches!(n, B_setgid | B_setegid | B_setregid);
    let root = cr.euid == 0;
    let (r, e, sv) =
        if gid { (&mut cr.rgid, &mut cr.egid, &mut cr.svgid) } else { (&mut cr.ruid, &mut cr.euid, &mut cr.svuid) };
    let allowed = |v: u32, r: u32, sv: u32| root || v == r || v == sv;
    let v = a[0] as u32;
    let ok = if matches!(n, B_setreuid | B_setregid) {
        let nr = a[0] as u32;
        let ne = a[1] as u32;
        if (nr != u32::MAX && !allowed(nr, *r, *sv)) || (ne != u32::MAX && !allowed(ne, *r, *sv)) {
            false
        } else {
            if nr != u32::MAX {
                *r = nr;
            }
            if ne != u32::MAX {
                *e = ne;
            }
            if nr != u32::MAX || (ne != u32::MAX && ne != *r) {
                *sv = *e;
            }
            true
        }
    } else if !allowed(v, *r, *sv) {
        false
    } else {
        if matches!(n, B_seteuid | B_setegid) || !root {
            *e = v;
        } else {
            *r = v;
            *e = v;
            *sv = v;
        }
        true
    };
    if !ok {
        return Sys::fail(d::EPERM_);
    }
    ilog!(kTrap, "  cred uid %u/%u/%u gid %u/%u/%u", cr.ruid, cr.euid, cr.svuid, cr.rgid, cr.egid, cr.svgid);
    Sys::ok(0)
}
