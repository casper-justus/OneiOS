// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/darwin.h, kernel/darwin.cpp (G7). Darwin ABI values the kernel speaks to the guest, and conversions from
//! Linux's.

use core::ffi::{c_char, c_int, c_void, CStr};
use core::mem::size_of;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::path;
use crate::sys::{errno, set_errno};

// errno (Darwin values; suffixed to avoid the host's macros).
pub const EPERM_: c_int = 1;
pub const ENOENT_: c_int = 2;
pub const ESRCH_: c_int = 3;
pub const EINTR_: c_int = 4;
pub const EIO_: c_int = 5;
pub const EBADF_: c_int = 9;
pub const ECHILD_: c_int = 10;
pub const EDEADLK_: c_int = 11;
pub const ENOMEM_: c_int = 12;
pub const EACCES_: c_int = 13;
pub const EFAULT_: c_int = 14;
pub const EBUSY_: c_int = 16;
pub const EEXIST_: c_int = 17;
pub const EXDEV_: c_int = 18;
pub const ENXIO_: c_int = 6;
pub const ENOTDIR_: c_int = 20;
pub const EISDIR_: c_int = 21;
pub const EINVAL_: c_int = 22;
pub const EMFILE_: c_int = 24;
pub const ENOTTY_: c_int = 25;
pub const ENOSPC_: c_int = 28;
pub const ESPIPE_: c_int = 29;
pub const EROFS_: c_int = 30;
pub const EPIPE_: c_int = 32;
pub const ERANGE_: c_int = 34;
pub const EAGAIN_: c_int = 35;
pub const EINPROGRESS_: c_int = 36;
pub const EALREADY_: c_int = 37;
pub const ENOTSOCK_: c_int = 38;
pub const ENOPROTOOPT_: c_int = 42;
pub const EPROTONOSUPPORT_: c_int = 43;
pub const ENOTSUP_: c_int = 45;
pub const EAFNOSUPPORT_: c_int = 47;
pub const EADDRNOTAVAIL_: c_int = 49;
pub const ETIMEDOUT_: c_int = 60;
pub const ECONNREFUSED_: c_int = 61;
pub const ELOOP_: c_int = 62;
pub const ENAMETOOLONG_: c_int = 63;
pub const ENOTEMPTY_: c_int = 66;
pub const ENOLCK_: c_int = 77;
pub const ENOSYS_: c_int = 78;
pub const EOVERFLOW_: c_int = 84;
pub const ECANCELED_: c_int = 89;
pub const ENOATTR_: c_int = 93;
pub const EOPNOTSUPP_: c_int = 102;
pub const EOWNERDEAD_: c_int = 105;

/// Linux errno -> Darwin errno.
pub fn err(e: c_int) -> c_int {
    use libc::*;
    if (1..=34).contains(&e) && e != 11 {
        return e;
    }
    match e {
        EAGAIN => EAGAIN_,
        EDEADLK => EDEADLK_,
        ENAMETOOLONG => ENAMETOOLONG_,
        ENOLCK => ENOLCK_,
        ENOSYS => ENOSYS_,
        ENOTEMPTY => ENOTEMPTY_,
        ELOOP => ELOOP_,
        ENOMSG => 91,
        EIDRM => 90,
        ENODATA => ENOATTR_,
        ETIME => 101,
        EPROTO => 100,
        EBADMSG => 94,
        EOVERFLOW => EOVERFLOW_,
        EILSEQ => 92,
        ENOTSOCK => ENOTSOCK_,
        EDESTADDRREQ => 39,
        EMSGSIZE => 40,
        EPROTOTYPE => 41,
        ENOPROTOOPT => ENOPROTOOPT_,
        EPROTONOSUPPORT => EPROTONOSUPPORT_,
        ESOCKTNOSUPPORT => 44,
        EOPNOTSUPP => ENOTSUP_,
        EPFNOSUPPORT => 46,
        EAFNOSUPPORT => EAFNOSUPPORT_,
        EADDRINUSE => 48,
        EADDRNOTAVAIL => 49,
        ENETDOWN => 50,
        ENETUNREACH => 51,
        ENETRESET => 52,
        ECONNABORTED => 53,
        ECONNRESET => 54,
        ENOBUFS => 55,
        EISCONN => 56,
        ENOTCONN => 57,
        ESHUTDOWN => 58,
        ETOOMANYREFS => 59,
        ETIMEDOUT => ETIMEDOUT_,
        ECONNREFUSED => ECONNREFUSED_,
        EHOSTDOWN => 64,
        EHOSTUNREACH => 65,
        EALREADY => EALREADY_,
        EINPROGRESS => EINPROGRESS_,
        ESTALE => 70,
        EDQUOT => 69,
        ECANCELED => ECANCELED_,
        EOWNERDEAD => EOWNERDEAD_,
        ENOTRECOVERABLE => 104,
        _ => EIO_,
    }
}

// open(2) flags.
pub const O_RDONLY_: c_int = 0;
pub const O_WRONLY_: c_int = 1;
pub const O_RDWR_: c_int = 2;
pub const O_ACCMODE_: c_int = 3;
pub const O_NONBLOCK_: c_int = 0x4;
pub const O_APPEND_: c_int = 0x8;
pub const O_SHLOCK_: c_int = 0x10;
pub const O_EXLOCK_: c_int = 0x20;
pub const O_ASYNC_: c_int = 0x40;
pub const O_NOFOLLOW_: c_int = 0x100;
pub const O_CREAT_: c_int = 0x200;
pub const O_TRUNC_: c_int = 0x400;
pub const O_EXCL_: c_int = 0x800;
pub const O_EVTONLY_: c_int = 0x8000;
pub const O_NOCTTY_: c_int = 0x20000;
pub const O_DIRECTORY_: c_int = 0x100000;
pub const O_SYMLINK_: c_int = 0x200000;
pub const O_DSYNC_: c_int = 0x400000;
pub const O_CLOEXEC_: c_int = 0x1000000;
pub const O_CLOFORK_: c_int = 0x8000000;
pub const O_NOFOLLOW_ANY_: c_int = 0x20000000;

pub fn open_flags_to_linux(d: c_int) -> c_int {
    open_flags_to_linux_at(d, None)
}

pub fn open_flags_to_linux_at(d: c_int, host_path: Option<&CStr>) -> c_int {
    let mut l = d & O_ACCMODE_;
    if d & O_NONBLOCK_ != 0 {
        l |= libc::O_NONBLOCK;
    }
    if d & O_APPEND_ != 0 {
        l |= libc::O_APPEND;
    }
    if d & O_NOFOLLOW_ != 0 {
        l |= libc::O_NOFOLLOW;
    }
    if d & O_CREAT_ != 0 {
        l |= libc::O_CREAT;
    }
    if d & O_TRUNC_ != 0 {
        l |= libc::O_TRUNC;
    }
    if d & O_EXCL_ != 0 {
        l |= libc::O_EXCL;
    }
    if d & O_NOCTTY_ != 0 {
        l |= libc::O_NOCTTY;
    }
    if d & O_DIRECTORY_ != 0 {
        l |= libc::O_DIRECTORY;
    }
    if d & O_DSYNC_ != 0 {
        l |= libc::O_DSYNC;
    }
    if d & O_CLOEXEC_ != 0 {
        l |= libc::O_CLOEXEC;
    }
    if d & O_SYMLINK_ != 0 {
        // O_SYMLINK opens regular files normally. O_PATH would make fremovexattr
        // fail with EBADF when BrowserEngineKit marks a completed download syncable.
        // Keep O_NOFOLLOW even if a link replaces the file between lstat and open.
        l |= libc::O_NOFOLLOW;
        let is_reg = host_path.is_some_and(|p| {
            // SAFETY: zeroed stat is a valid out buffer; p is a NUL-terminated CStr.
            unsafe {
                let mut st: libc::stat = core::mem::zeroed();
                libc::lstat(p.as_ptr(), &mut st) == 0 && s_isreg(st.st_mode)
            }
        });
        if !is_reg {
            l |= libc::O_PATH;
        }
    }
    l
}

// mmap(2).
pub const MAP_SHARED_: c_int = 0x1;
pub const MAP_PRIVATE_: c_int = 0x2;
pub const MAP_FIXED_: c_int = 0x10;
pub const MAP_NORESERVE_: c_int = 0x40;
pub const MAP_JIT_: c_int = 0x800;
pub const MAP_ANON_: c_int = 0x1000;
pub const MAP_TPRO_: c_int = 0x80000;

pub const AT_FDCWD_: c_int = -2;
pub const AT_SYMLINK_NOFOLLOW_: c_int = 0x20;
pub const AT_REMOVEDIR_: c_int = 0x80;

/// struct timespec (Darwin, 64-bit).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct timespec_ {
    pub sec: i64,
    pub nsec: i64,
}

/// struct stat64 (Darwin, 144 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct stat64_ {
    pub dev: i32,
    pub mode: u16,
    pub nlink: u16,
    pub ino: u64,
    pub uid: u32,
    pub gid: u32,
    pub rdev: i32,
    pub pad0: i32,
    pub atime: timespec_,
    pub mtime: timespec_,
    pub ctime: timespec_,
    pub birthtime: timespec_,
    pub size: i64,
    pub blocks: i64,
    pub blksize: i32,
    pub flags: u32,
    pub gen: u32,
    pub lspare: i32,
    pub qspare: [i64; 2],
}
const _: () = assert!(size_of::<stat64_>() == 144);

pub fn stat_from_linux(s: &libc::stat, o: &mut stat64_) {
    *o = stat64_::default();
    o.dev = s.st_dev as i32;
    o.mode = s.st_mode as u16;
    o.nlink = s.st_nlink as u16;
    o.ino = s.st_ino;
    // The guest owner (apply_guest_mode), not the host's.
    o.uid = s.st_uid;
    o.gid = s.st_gid;
    o.rdev = dev_from_linux(s.st_rdev);
    o.atime = timespec_ { sec: s.st_atime, nsec: s.st_atime_nsec };
    o.mtime = timespec_ { sec: s.st_mtime, nsec: s.st_mtime_nsec };
    o.ctime = timespec_ { sec: s.st_ctime, nsec: s.st_ctime_nsec };
    o.birthtime = o.ctime;
    o.size = s.st_size;
    o.blocks = s.st_blocks;
    o.blksize = s.st_blksize as i32;
}

pub const kBlobLinks: &CStr = c"user.idroid.bloblinks";

/// Darwin's dev_t from Linux's: the major in the top 8 bits, the minor in the low 24.
pub fn dev_from_linux(dev: u64) -> i32 {
    // Linux: the major in bits 8..19, the minor in bits 0..7 and 20..31.
    let major = ((dev >> 8) & 0xfff) as u32;
    let minor = ((dev & 0xff) | ((dev >> 12) & 0xfff00)) as u32;
    // Darwin keeps 8 bits of major and 24 of minor; no device here has a major over 255.
    (((major & 0xff) << 24) | (minor & 0xffffff)) as i32
}

const kModeAttr: &CStr = c"user.idroid.mode";
const kOwnerAttr: &CStr = c"user.idroid.owner";
const kFlagsAttr: &CStr = c"user.idroid.flags";

/// The C++ `const char* host_path` (null when the call names a descriptor).
#[inline]
fn cp(p: Option<&CStr>) -> *const c_char {
    p.map_or(core::ptr::null(), |p| p.as_ptr())
}

/// `fd >= 0 ? fstat : (follow ? stat : lstat)`.
fn stat_of(host_path: Option<&CStr>, fd: c_int, follow: bool, st: &mut libc::stat) -> c_int {
    // SAFETY: st is a valid out buffer; host_path is a C string when fd < 0 (the C++ contract).
    unsafe {
        if fd >= 0 {
            libc::fstat(fd, st)
        } else if follow {
            libc::stat(cp(host_path), st)
        } else {
            libc::lstat(cp(host_path), st)
        }
    }
}

/// `fd >= 0 ? fgetxattr : (follow ? getxattr : lgetxattr)`.
fn getx(host_path: Option<&CStr>, fd: c_int, follow: bool, name: &CStr, v: *mut c_void, n: usize) -> isize {
    // SAFETY: v holds n bytes; host_path is a C string when fd < 0.
    unsafe {
        if fd >= 0 {
            libc::fgetxattr(fd, name.as_ptr(), v, n)
        } else if follow {
            libc::getxattr(cp(host_path), name.as_ptr(), v, n)
        } else {
            libc::lgetxattr(cp(host_path), name.as_ptr(), v, n)
        }
    }
}

/// `fd >= 0 ? fsetxattr : (follow ? setxattr : lsetxattr)`.
fn setx(host_path: Option<&CStr>, fd: c_int, follow: bool, name: &CStr, v: *const c_void, n: usize) -> c_int {
    // SAFETY: v holds n bytes; host_path is a C string when fd < 0.
    unsafe {
        if fd >= 0 {
            libc::fsetxattr(fd, name.as_ptr(), v, n, 0)
        } else if follow {
            libc::setxattr(cp(host_path), name.as_ptr(), v, n, 0)
        } else {
            libc::lsetxattr(cp(host_path), name.as_ptr(), v, n, 0)
        }
    }
}

/// `fd >= 0 ? fremovexattr : (follow ? removexattr : lremovexattr)`.
fn removex(host_path: Option<&CStr>, fd: c_int, follow: bool, name: &CStr) -> c_int {
    // SAFETY: host_path is a C string when fd < 0.
    unsafe {
        if fd >= 0 {
            libc::fremovexattr(fd, name.as_ptr())
        } else if follow {
            libc::removexattr(cp(host_path), name.as_ptr())
        } else {
            libc::lremovexattr(cp(host_path), name.as_ptr())
        }
    }
}

#[inline]
fn s_isdir(m: u32) -> bool {
    m & libc::S_IFMT == libc::S_IFDIR
}
#[inline]
fn s_isreg(m: u32) -> bool {
    m & libc::S_IFMT == libc::S_IFREG
}
#[inline]
fn s_islnk(m: u32) -> bool {
    m & libc::S_IFMT == libc::S_IFLNK
}

fn sealed(host_path: Option<&CStr>, fd: c_int) -> bool {
    match host_path {
        Some(p) => is_macos_sealed_host_path(p),
        None => is_macos_sealed_fd(fd),
    }
}

/// readlink("/proc/self/fd/N") into buf; the length, or <= 0.
fn fd_path(fd: c_int, buf: &mut [u8]) -> isize {
    let mut proc_ = [0u8; 32];
    // SAFETY: snprintf and readlink write within the stated sizes.
    unsafe {
        libc::snprintf(proc_.as_mut_ptr().cast(), proc_.len(), c"/proc/self/fd/%d".as_ptr(), fd);
        let n = libc::readlink(proc_.as_ptr().cast(), buf.as_mut_ptr().cast(), buf.len() - 1);
        if n > 0 {
            buf[n as usize] = 0;
        }
        n
    }
}

/// The guest runs as root, the host process as an ordinary user: permission bits that
/// would lock the owner out (a 0555 directory, a 0444 file) are kept on the host with
/// owner access added, and the guest's own mode lives in the xattr user.idroid.mode.
/// Either a host path (lchmod semantics when !follow) or an fd (host_path None).
pub fn set_guest_mode(host_path: Option<&CStr>, fd: c_int, mode: u32, follow: bool) -> c_int {
    if sealed(host_path, fd) {
        return EROFS_;
    }
    // SAFETY: zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    let mut r = stat_of(host_path, fd, follow, &mut st);
    if r != 0 {
        return err(errno());
    }
    if s_islnk(st.st_mode) {
        return 0; // symlink modes do not matter on Linux
    }
    let perms = mode & 0o7777;
    let host_perms = perms | if s_isdir(st.st_mode) { 0o700 } else { 0o600 };
    // SAFETY: host_path is a C string when fd < 0.
    r = unsafe {
        if fd >= 0 {
            libc::fchmod(fd, host_perms)
        } else {
            libc::chmod(cp(host_path), host_perms)
        }
    };
    if r != 0 {
        return err(errno());
    }
    let v = perms as u16;
    if host_perms != perms {
        // set_guest_mode always uses the followed setxattr for a path, as the C++ does.
        setx(host_path, fd, true, kModeAttr, (&v as *const u16).cast(), 2);
    } else {
        removex(host_path, fd, true, kModeAttr);
    }
    0
}

/// Files on the immutable System volume or /dev never carry user.idroid.* xattrs and are
/// always owned by root (0:0) with host permissions and flags == 0. Skipping xattr queries
/// on them avoids three getxattr syscalls per stat/getattrlist during LaunchServices and
/// dyld scans.
pub fn is_immutable_system_path(host_path: Option<&CStr>) -> bool {
    let Some(hp) = host_path else { return false };
    let h = hp.to_bytes();
    if h.starts_with(b"/dev/") || h == b"/dev" {
        return true;
    }
    let root = path::root().to_bytes();
    let rl = path::root_len();
    if rl == 0 || h.len() < rl || h[..rl] != root[..rl] {
        return false;
    }
    let rel = &h[rl..];
    if rel.first() != Some(&b'/') {
        return false;
    }
    let matches = |prefix: &[u8]| {
        let n = prefix.len();
        rel.starts_with(prefix) && (rel.len() == n || rel[n] == b'/')
    };
    matches(b"/System") || matches(b"/Applications") || matches(b"/usr") || matches(b"/bin") || matches(b"/sbin")
}

/// BSD file flags (chflags/fchflags, e.g. UF_DATAVAULT), persisted in user.idroid.flags.
pub fn set_guest_flags(host_path: Option<&CStr>, fd: c_int, flags: u32, follow: bool) -> c_int {
    if sealed(host_path, fd) {
        return EROFS_;
    }
    // SAFETY: zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    let r = stat_of(host_path, fd, follow, &mut st);
    if r != 0 {
        return err(errno());
    }
    // Linux forbids user.* xattrs (EPERM) on anything other than regular files and directories
    // (sockets, FIFOs, symlinks, device nodes).
    if !s_isreg(st.st_mode) && !s_isdir(st.st_mode) {
        return 0;
    }
    if flags == 0 {
        removex(host_path, fd, follow, kFlagsAttr);
        return 0;
    }
    let r = setx(host_path, fd, follow, kFlagsAttr, (&flags as *const u32).cast(), 4);
    if r != 0 {
        let e = errno();
        if e != libc::ENOTSUP && e != libc::EOPNOTSUPP {
            return err(e);
        }
    }
    0
}

/// True when running a macOS guest whose immutable System trees carry SF_RESTRICTED.
pub static g_macos_ssv: AtomicBool = AtomicBool::new(false);

/// True when a guest path, host path, or open fd targets the read-only sealed macOS System
/// volume (/System outside /System/Volumes/Data, /usr, /bin, /sbin).
pub fn is_macos_sealed_guest_path(guest_path: &CStr) -> bool {
    if !g_macos_ssv.load(Ordering::Relaxed) {
        return false;
    }
    let g = guest_path.to_bytes();
    let pfx = |s: &[u8]| {
        let len = s.len();
        g.starts_with(s) && (g.len() == len || g[len] == b'/')
    };
    (pfx(b"/System") && !pfx(b"/System/Volumes/Data")) || pfx(b"/usr") || pfx(b"/bin") || pfx(b"/sbin")
}

pub fn is_macos_sealed_host_path(host_path: &CStr) -> bool {
    if !g_macos_ssv.load(Ordering::Relaxed) {
        return false;
    }
    let h = host_path.to_bytes_with_nul();
    let root = path::root().to_bytes();
    let rl = path::root_len();
    if rl == 0 || h.len() <= rl || h[..rl] != root[..rl] {
        return false;
    }
    let rel = &h[rl..];
    // rel keeps its terminator, so it is a C string.
    rel[0] == b'/' && is_macos_sealed_guest_path(CStr::from_bytes_with_nul(rel).unwrap_or(c""))
}

pub fn is_macos_sealed_fd(fd: c_int) -> bool {
    if !g_macos_ssv.load(Ordering::Relaxed) || fd < 0 {
        return false;
    }
    let mut buf = [0u8; 4096];
    let n = fd_path(fd, &mut buf);
    if n <= 0 {
        return false;
    }
    is_macos_sealed_host_path(CStr::from_bytes_until_nul(&buf).unwrap_or(c""))
}

pub fn get_guest_flags(host_path: Option<&CStr>, fd: c_int, follow: bool) -> u32 {
    let mut fd_buf = [0u8; 4096];
    let mut p = host_path;
    if p.is_none() && fd >= 0 && fd_path(fd, &mut fd_buf) > 0 {
        p = CStr::from_bytes_until_nul(&fd_buf).ok();
    }
    if let Some(pp) = p {
        if is_macos_sealed_host_path(pp) {
            return 0x00080000; // SF_RESTRICTED
        }
    }
    if p.is_some() && is_immutable_system_path(p) {
        return 0;
    }
    let mut flags: u32 = 0;
    let n = getx(host_path, fd, follow, kFlagsAttr, (&mut flags as *mut u32).cast(), 4);
    if n == 4 {
        flags
    } else {
        0
    }
}

/// darwin.cpp's external helper (not in darwin.h): the owner a file without the owner xattr has.
/// Without a recorded owner: the mobile user's home is mobile's (501), the rest root's.
pub fn default_owner(host_path: Option<&CStr>, fd: c_int) -> u32 {
    let mut buf = [0u8; 4096];
    // A descriptor, or a file named through one (/proc/self/fd/N): where it is says whose.
    let through_fd = host_path.is_some_and(|p| p.to_bytes().starts_with(b"/proc/self/fd/"));
    let hp: &[u8] = if host_path.is_none() || through_fd {
        let n = if through_fd {
            // SAFETY: host_path is a C string; readlink writes within buf.
            let n = unsafe { libc::readlink(cp(host_path), buf.as_mut_ptr().cast(), buf.len() - 1) };
            if n > 0 {
                buf[n as usize] = 0;
            }
            n
        } else {
            fd_path(fd, &mut buf)
        };
        if n <= 0 {
            return 0;
        }
        &buf[..n as usize]
    } else {
        host_path.map_or(&[][..], |p| p.to_bytes())
    };
    if let Some(i) = find(hp, b"/private/var/mobile") {
        let m = &hp[i + 19..];
        if m.is_empty() || m[0] == b'/' {
            return 501;
        }
    }
    if let Some(i) = find(hp, b"/Users/") {
        let u = &hp[i + 7..];
        if !u.is_empty() && !u.starts_with(b"Shared") {
            return 501;
        }
    }
    0
}

/// strstr: the first index of needle in hay.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Guest file owner (kept in an xattr; the host's is the App's). A new file is its creator's.
/// Returns 0 or a Darwin errno when the owner could not be recorded (a symbolic link's
/// cannot: Linux gives a link no user xattrs, and answers EPERM).
pub fn set_owner(host_path: Option<&CStr>, fd: c_int, uid: u32, gid: u32, follow: bool, is_new: bool) -> c_int {
    if sealed(host_path, fd) {
        return EROFS_;
    }
    let v: [u32; 2] = [uid, gid];
    let def = default_owner(host_path, fd);
    let r;
    if uid == def && gid == def {
        if is_new {
            return 0;
        }
        r = removex(host_path, fd, follow, kOwnerAttr);
        if r != 0 && errno() == libc::ENODATA {
            return 0; // none was recorded: it is the default already
        }
    } else {
        r = setx(host_path, fd, follow, kOwnerAttr, v.as_ptr().cast(), 8);
    }
    // Linux forbids user.* xattrs (EPERM) on anything other than regular files and directories
    // (sockets, FIFOs, symlinks, device nodes). Callers already check guest credentials;
    // propagating EPERM from setxattr breaks callers that forward set_owner()
    // errors (such as setattrlist() with ATTR_CMN_OWNERID/ATTR_CMN_GRPID).
    if r != 0 && errno() == libc::EPERM {
        // SAFETY: zeroed stat is a valid out buffer.
        let mut st: libc::stat = unsafe { core::mem::zeroed() };
        let sr = stat_of(host_path, fd, follow, &mut st);
        if sr == 0 && !s_isreg(st.st_mode) && !s_isdir(st.st_mode) {
            return 0;
        }
        set_errno(libc::EPERM);
    }
    // A file system without extended attributes keeps no owner, as it keeps no flags.
    if r != 0 {
        let e = errno();
        if e != libc::ENOTSUP && e != libc::EOPNOTSUPP {
            return err(e);
        }
    }
    0
}

/// Puts the guest's mode into a host stat result (owner/mode lookups can be skipped when unneeded).
pub fn apply_guest_mode(
    st: &mut libc::stat,
    host_path: Option<&CStr>,
    fd: c_int,
    follow: bool,
    need_owner: bool,
    need_mode: bool,
) {
    // WebKit counts a body once while its Blobs entry has at least one record link.
    if let Some(hp) = host_path {
        if st.st_nlink != 0 && s_isreg(st.st_mode) && find(hp.to_bytes(), b"/Blobs/.idroid/").is_some() {
            let mut links: u32 = 0;
            // fd >= 0 ? fgetxattr : lgetxattr (never the followed form).
            let n = getx(host_path, fd, false, kBlobLinks, (&mut links as *mut u32).cast(), 4);
            if n == 4 {
                st.st_nlink = links as _;
            }
        }
    }
    if !need_owner && !need_mode {
        return;
    }
    if host_path.is_some() && is_immutable_system_path(host_path) {
        if need_owner {
            st.st_uid = 0;
            st.st_gid = 0;
        }
        return;
    }
    if need_owner {
        let mut own = [0u32; 2];
        let on = getx(host_path, fd, follow, kOwnerAttr, own.as_mut_ptr().cast(), 8);
        if on == 8 {
            st.st_uid = own[0];
            st.st_gid = own[1];
        } else {
            let d = default_owner(host_path, fd);
            st.st_uid = d;
            st.st_gid = d;
        }
    }
    if !need_mode || s_islnk(st.st_mode) {
        return;
    }
    let mut v: u16 = 0;
    let n = getx(host_path, fd, follow, kModeAttr, (&mut v as *mut u16).cast(), 2);
    if n == 2 {
        st.st_mode = (st.st_mode & libc::S_IFMT) | (v as u32 & 0o7777);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::fs::symlink;

    #[test]
    fn o_symlink_preserves_regular_file_access() {
        let dir = std::env::temp_dir().join(format!("ikernel-darwin-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let reg = dir.join("reg");
        let lnk = dir.join("lnk");
        let missing = dir.join("missing");
        std::fs::write(&reg, b"ok").unwrap();
        symlink("reg", &lnk).unwrap();

        let reg_c = CString::new(reg.to_str().unwrap()).unwrap();
        let lnk_c = CString::new(lnk.to_str().unwrap()).unwrap();
        let missing_c = CString::new(missing.to_str().unwrap()).unwrap();
        let dflags = O_SYMLINK_ | O_NONBLOCK_;

        // Without a host path or on non-regular files, O_SYMLINK maps to O_NOFOLLOW | O_PATH.
        assert_eq!(open_flags_to_linux(dflags), libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_PATH);
        assert_eq!(open_flags_to_linux_at(dflags, Some(&lnk_c)), libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_PATH);
        assert_eq!(
            open_flags_to_linux_at(dflags, Some(&missing_c)),
            libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_PATH
        );

        // On a regular file, O_SYMLINK keeps O_NOFOLLOW but omits O_PATH so fd operations work.
        let reg_flags = open_flags_to_linux_at(dflags, Some(&reg_c));
        assert_eq!(reg_flags, libc::O_NONBLOCK | libc::O_NOFOLLOW);
        unsafe {
            let fd = libc::open(reg_c.as_ptr(), reg_flags);
            assert!(fd >= 0);
            let mut st: libc::stat = core::mem::zeroed();
            assert_eq!(libc::fstat(fd, &mut st), 0);
            assert!(s_isreg(st.st_mode));
            let mut buf = [0u8; 2];
            assert_eq!(libc::read(fd, buf.as_mut_ptr().cast(), 2), 2);
            assert_eq!(&buf, b"ok");
            libc::close(fd);

            let lfd = libc::open(lnk_c.as_ptr(), open_flags_to_linux_at(dflags, Some(&lnk_c)));
            assert!(lfd >= 0);
            let mut lst: libc::stat = core::mem::zeroed();
            assert_eq!(libc::fstat(lfd, &mut lst), 0);
            assert!(s_islnk(lst.st_mode));
            libc::close(lfd);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
