// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/path.h, kernel/path.cpp. Guest paths: the guest's "/" is the rootfs directory on the host. Symbolic links
//! are resolved here, component by component, so that absolute link targets stay inside the
//! root (the firmware has many: /var -> private/var, /System/Cryptexes/OS -> ...).

use core::cell::RefCell;
use core::ffi::{c_int, CStr};
use std::ffi::CString;

use crate::darwin;
use crate::global::{cbuf, cstrlen, find, Global};
use crate::sys::{errno, set_errno};

pub const kMax: usize = 4096;

static g_root: Global<[u8; kMax]> = Global::new([0; kMax]);
static g_shm: Global<[u8; kMax + 32]> = Global::new([0; kMax + 32]);
static g_root_len: Global<usize> = Global::new(0);
static g_cwd: Global<[u8; kMax]> = Global::new({
    let mut c = [0u8; kMax];
    c[0] = b'/';
    c
});

struct ThreadCwd {
    path: Vec<u8>,
    dev: libc::dev_t,
    ino: libc::ino_t,
}

thread_local! {
    // One host pthread per guest thread. Empty follows the process directory.
    // Allocate only on first use and reuse the bytes across the worker's opens.
    static THREAD_CWD: RefCell<ThreadCwd> = const {
        RefCell::new(ThreadCwd { path: Vec::new(), dev: 0, ino: 0 })
    };
}

fn root_bytes() -> &'static [u8] {
    // SAFETY: the root is set once at start-up (set_root), before any guest code runs.
    unsafe { &(&*g_root.get())[..*g_root_len.get()] }
}

// Appends component c to the guest path buffer p (length *len).
fn append(p: &mut [u8; kMax], len: &mut usize, c: &[u8]) -> bool {
    let n = c.len();
    if *len + 1 + n + 1 > kMax {
        return false;
    }
    if *len == 0 || p[*len - 1] != b'/' {
        p[*len] = b'/';
        *len += 1;
    }
    p[*len..*len + n].copy_from_slice(c);
    *len += n;
    p[*len] = 0;
    true
}

fn pop(p: &mut [u8; kMax], len: &mut usize) {
    while *len > 1 && p[*len - 1] != b'/' {
        *len -= 1;
    }
    if *len > 1 {
        *len -= 1;
    }
    p[*len] = 0;
}

// guest: a C string's bytes (no NUL).
fn to_host(guest: &[u8], host: &mut [u8; kMax]) -> bool {
    let root = root_bytes();
    let n = guest.len();
    if root.len() + n + 1 > kMax {
        return false;
    }
    host[..root.len()].copy_from_slice(root);
    host[root.len()..root.len() + n].copy_from_slice(guest);
    host[root.len() + n] = 0;
    true
}

fn lstat_mode(path: &[u8]) -> Option<libc::mode_t> {
    // SAFETY: path is NUL-terminated (a to_host result); st is a local.
    unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        if libc::lstat(path.as_ptr().cast(), &mut st) != 0 {
            return None;
        }
        Some(st.st_mode & libc::S_IFMT)
    }
}

pub fn set_root(r_in: &CStr) {
    // Absolute: host paths read back from /proc/self/fd are matched against it.
    let mut abs = [0u8; kMax];
    // SAFETY: realpath writes at most PATH_MAX (4096) bytes into abs.
    let ok = unsafe { !libc::realpath(r_in.as_ptr(), abs.as_mut_ptr().cast()).is_null() };
    let r: &[u8] = if ok { cbuf(&abs).to_bytes() } else { r_in.to_bytes() };
    let mut len = r.len();
    while len > 1 && r[len - 1] == b'/' {
        len -= 1;
    }
    // SAFETY: start-up, before any other thread runs.
    unsafe {
        let root = &mut *g_root.get();
        root[..len].copy_from_slice(&r[..len]);
        root[len] = 0;
        *g_root_len.get() = len;
        let shm = &mut *g_shm.get();
        if shm[0] == 0 {
            libc::snprintf(shm.as_mut_ptr().cast(), shm.len(), c"%s/../.ikernel-shm".as_ptr(), root.as_ptr());
        }
    }
}

pub fn root() -> &'static CStr {
    // SAFETY: set once at start-up.
    cbuf(unsafe { &*g_root.get() })
}

pub fn root_len() -> usize {
    // SAFETY: set once at start-up.
    unsafe { *g_root_len.get() }
}

/// The host directory of this boot's shared memory files (POSIX shared memory and
/// semaphores, IOSurfaces, memory entries): .ikernel-shm beside the root, where the guest
/// cannot list or clean it. A boot empties it. set_shm_parent puts it in another directory
/// (--scratch), so that a program can run beside a system booted on the same root.
pub fn set_shm_parent(dir: &CStr) {
    let mut abs = [0u8; kMax];
    // SAFETY: realpath writes at most PATH_MAX bytes into abs; start-up, before other threads.
    unsafe {
        let d = if libc::realpath(dir.as_ptr(), abs.as_mut_ptr().cast()).is_null() {
            dir.as_ptr()
        } else {
            abs.as_ptr().cast()
        };
        let shm = &mut *g_shm.get();
        libc::snprintf(shm.as_mut_ptr().cast(), shm.len(), c"%s/.ikernel-shm".as_ptr(), d);
    }
}

pub fn shm_dir() -> &'static CStr {
    // SAFETY: set once at start-up.
    cbuf(unsafe { &*g_shm.get() })
}

/// The process directory. A thread override only affects relative lookups.
fn cwd() -> &'static CStr {
    // SAFETY: as the C++ returns its g_cwd: changed only by chdir.
    cbuf(unsafe { &*g_cwd.get() })
}

/// Changes the working directory; returns 0 or a Darwin errno.
pub fn chdir(guest: &CStr) -> c_int {
    change_dir(guest, Directory::Process)
}

/// XNU's __pthread_fchdir(-1) releases just this worker's directory.
pub fn clear_thread_cwd() -> c_int {
    THREAD_CWD.with_borrow_mut(|dir| {
        if dir.path.is_empty() {
            return darwin::EBADF_;
        }
        dir.path.clear();
        0
    })
}

enum Directory<'a> {
    Process,
    Thread(Option<&'a libc::stat>),
}

pub fn thread_chdir(guest: &CStr, source: Option<&libc::stat>) -> c_int {
    change_dir(guest, Directory::Thread(source))
}

fn change_dir(guest: &CStr, target: Directory) -> c_int {
    let mut host = [0u8; kMax];
    let mut resolved = [0u8; kMax];
    let e = resolve(guest, true, &mut host, Some(&mut resolved), None);
    if e != 0 {
        return e;
    }
    // SAFETY: host is NUL-terminated by resolve; st is a local.
    let st = unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        if libc::stat(host.as_ptr().cast(), &mut st) != 0 {
            return darwin::err(errno());
        }
        st
    };
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return darwin::ENOTDIR_;
    }
    let n = cstrlen(&resolved);
    if let Directory::Thread(source) = target {
        if source.is_some_and(|fd| fd.st_dev != st.st_dev || fd.st_ino != st.st_ino) {
            return darwin::ENOENT_;
        }
        // SAFETY: host is a NUL-terminated, resolved directory.
        if unsafe { libc::access(host.as_ptr().cast(), libc::X_OK) } != 0 {
            return darwin::err(errno());
        }
        THREAD_CWD.with_borrow_mut(|dir| {
            dir.path.clear();
            dir.path.extend_from_slice(&resolved[..n]);
            dir.dev = st.st_dev;
            dir.ino = st.st_ino;
        });
        return 0;
    }
    // SAFETY: as the C++'s strcpy into g_cwd.
    unsafe { (&mut *g_cwd.get())[..=n].copy_from_slice(&resolved[..=n]) };
    0
}

/// Resolves a guest path (relative to cwd or base_guest if given) to a host path.
/// follow_last: resolve a symbolic link in the last component. Returns 0 or a Darwin
/// errno (ELOOP, ENAMETOOLONG). A missing component is not an error here: the host call
/// on the result reports it.
pub fn resolve(
    guest: &CStr,
    follow_last: bool,
    host_out: &mut [u8; kMax],
    guest_out: Option<&mut [u8; kMax]>,
    base: Option<&CStr>,
) -> c_int {
    // pending: the rest of the path still to walk; out: the resolved guest prefix.
    let mut pending = [0u8; kMax];
    let mut out = [0u8; kMax];
    let mut link = [0u8; kMax];
    let mut tmp = [0u8; kMax];
    let g = guest.to_bytes();
    let plen = g.len();
    if plen >= kMax {
        return darwin::ENAMETOOLONG_;
    }
    if plen == 0 {
        return darwin::ENOENT_;
    }
    pending[..plen].copy_from_slice(g);
    pending[plen] = 0;
    let mut olen;
    if g[0] == b'/' {
        out[0] = b'/';
        out[1] = 0;
        olen = 1;
    } else if let Some(base) = base {
        olen = base.to_bytes().len();
        out[..=olen].copy_from_slice(base.to_bytes_with_nul());
    } else {
        let (len, identity) = THREAD_CWD.with_borrow(|dir| {
            let b = if dir.path.is_empty() { cwd().to_bytes() } else { dir.path.as_slice() };
            out[..b.len()].copy_from_slice(b);
            (b.len(), (!dir.path.is_empty()).then_some((dir.dev, dir.ino)))
        });
        olen = len;
        // This path model does not hold the caller's descriptor open. Fail on a
        // moved directory rather than opening an unrelated replacement by name.
        if let Some(expected) = identity {
            if !to_host(&out[..olen], host_out) {
                return darwin::ENAMETOOLONG_;
            }
            // SAFETY: to_host terminated the path, and st is a local.
            unsafe {
                let mut st: libc::stat = core::mem::zeroed();
                if libc::lstat(host_out.as_ptr().cast(), &mut st) != 0 {
                    return darwin::err(errno());
                }
                if (st.st_dev, st.st_ino) != expected {
                    return darwin::ENOENT_;
                }
            }
        }
    }
    let mut links = 0;
    // Darwin's /.nofollow/ prefix (XNU vfs_lookup.c) forbids traversing symlinks.
    // A rename can still address a final symlink itself, as follow_last is false.
    const PREFIX: &[u8] = b"/.nofollow/";
    let nofollow = g.starts_with(PREFIX);
    let mut pos = if nofollow { PREFIX.len() } else { 0 };
    loop {
        while pending[pos] == b'/' {
            pos += 1;
        }
        if pending[pos] == 0 {
            break;
        }
        let mut end = pos;
        while pending[end] != 0 && pending[end] != b'/' {
            end += 1;
        }
        let n = end - pos;
        let mut last = true;
        let mut k = end;
        while pending[k] != 0 {
            if pending[k] != b'/' {
                last = false;
                break;
            }
            k += 1;
        }
        // "." and ".." are entries of a directory: what they follow has to be one. A file
        // before them is ENOTDIR, as XNU's namei answers, and one that is not there ENOENT.
        if (n == 1 && pending[pos] == b'.') || (n == 2 && pending[pos] == b'.' && pending[pos + 1] == b'.') {
            if !to_host(&out[..olen], &mut tmp) {
                return darwin::ENAMETOOLONG_;
            }
            match lstat_mode(&tmp) {
                None => return darwin::err(errno()),
                Some(m) if m != libc::S_IFDIR => return darwin::ENOTDIR_,
                Some(_) => {}
            }
            if n == 2 {
                pop(&mut out, &mut olen);
            }
            pos = end;
            continue;
        }
        let saved = olen;
        let mut comp = [0u8; kMax];
        comp[..n].copy_from_slice(&pending[pos..end]);
        if !append(&mut out, &mut olen, &comp[..n]) {
            return darwin::ENAMETOOLONG_;
        }
        pos = end;
        if last && !follow_last {
            break;
        }
        if !to_host(&out[..olen], &mut tmp) {
            return darwin::ENAMETOOLONG_;
        }
        if lstat_mode(&tmp) != Some(libc::S_IFLNK) {
            continue;
        }
        if nofollow {
            return darwin::ELOOP_;
        }
        links += 1;
        if links > 32 {
            return darwin::ELOOP_;
        }
        // SAFETY: tmp is NUL-terminated; readlink writes at most link.len() - 1 bytes.
        let ln = unsafe { libc::readlink(tmp.as_ptr().cast(), link.as_mut_ptr().cast(), link.len() - 1) };
        if ln <= 0 {
            continue;
        }
        let ln = ln as usize;
        link[ln] = 0;
        // New pending = link target + rest of the old pending.
        let rest = cstrlen(&pending[pos..]);
        if ln + rest + 1 >= kMax {
            return darwin::ENAMETOOLONG_;
        }
        pending.copy_within(pos..pos + rest + 1, ln);
        pending[..ln].copy_from_slice(&link[..ln]);
        pos = 0;
        if link[0] == b'/' {
            out[0] = b'/';
            out[1] = 0;
            olen = 1;
        } else {
            olen = saved;
            out[olen] = 0;
            if olen == 0 {
                out[0] = b'/';
                out[1] = 0;
                olen = 1;
            }
        }
    }
    if let Some(go) = guest_out {
        go[..=olen].copy_from_slice(&out[..=olen]);
    }
    // Device nodes are the host's (null, zero, random, urandom, tty, ...).
    if out.starts_with(b"/dev/") && olen < kMax {
        host_out[..=olen].copy_from_slice(&out[..=olen]);
        return 0;
    }
    if !to_host(&out[..olen], host_out) {
        return darwin::ENAMETOOLONG_;
    }
    ilog!(kPath, "path %s -> %s", guest.as_ptr(), host_out.as_ptr());
    0
}

fn network_cache_link(src: &[u8], dst: &[u8]) -> bool {
    let Some(cache) = find(src, b"/NetworkCache/") else { return false };
    let Some(blobs) = find(&src[cache..], b"/Blobs/").map(|b| cache + b) else { return false };
    // strncmp(src, dst, blobs - src): dst has src's first `blobs` bytes.
    if dst.len() < blobs || src[..blobs] != dst[..blobs] {
        return false;
    }
    let record = &dst[blobs..];
    record.starts_with(b"/Records/") && record.ends_with(b"-blob")
}

fn c(s: &[u8]) -> CString {
    // The bytes come from C strings (no NUL inside).
    CString::new(s).unwrap_or_default()
}

// WebKit counts each immutable body once via Blobs and deletes it when only
// that name remains. Android can deny hard links, so give the hash and records
// aliases to one file outside WebKit's non-recursive scan of Blobs.
fn publish_blob(fd: c_int, src: &CStr, dst: &CStr) -> c_int {
    let mut body: Vec<u8> = src.to_bytes().to_vec();
    let mut links: u32 = 1;
    // SAFETY: plain system calls on NUL-terminated paths and a 4-byte xattr value.
    unsafe {
        if find(&body, b"/Blobs/.idroid/").is_some() {
            if libc::fgetxattr(fd, darwin::kBlobLinks.as_ptr(), (&raw mut links).cast(), 4) != 4 {
                return libc::EIO;
            }
        } else {
            let mut st: libc::stat = core::mem::zeroed();
            if libc::fstat(fd, &mut st) != 0 {
                return errno();
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_nlink != 1 {
                return libc::EACCES;
            }
            let cut = body.iter().rposition(|&b| b == b'/').map_or(0, |p| p + 1);
            let parent = body[..cut].to_vec();
            let mut dir = parent.clone();
            dir.extend_from_slice(b".idroid");
            let mut target = b".idroid/".to_vec();
            target.extend_from_slice(st.st_ino.to_string().as_bytes());
            body = parent;
            body.extend_from_slice(&target);
            let (dir, target, body_c) = (c(&dir), c(&target), c(&body));
            if libc::mkdir(dir.as_ptr(), 0o700) != 0 && errno() != libc::EEXIST {
                return errno();
            }
            if libc::lstat(dir.as_ptr(), &mut st) != 0 || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
                return libc::ENOTDIR;
            }
            if libc::fsetxattr(fd, darwin::kBlobLinks.as_ptr(), (&raw mut links).cast(), 4, 0) != 0 {
                return errno();
            }
            // Exchange the file and its alias without a window where the hash is missing.
            if libc::symlink(target.as_ptr(), body_c.as_ptr()) != 0 {
                return errno();
            }
            if libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                src.as_ptr(),
                libc::AT_FDCWD,
                body_c.as_ptr(),
                2, /*RENAME_EXCHANGE*/
            ) != 0
            {
                let error = errno();
                libc::unlink(body_c.as_ptr());
                return error;
            }
        }
        let alias = c(&body[root_len().min(body.len())..]);
        if libc::symlink(alias.as_ptr(), dst.as_ptr()) != 0 {
            return errno();
        }
        links += 1;
        if libc::fsetxattr(fd, darwin::kBlobLinks.as_ptr(), (&raw mut links).cast(), 4, 0) == 0 {
            return 0;
        }
        let error = errno();
        libc::unlink(dst.as_ptr());
        error
    }
}

/// Resolved host paths. After link fails, return the Linux errno or zero for
/// a shared NetworkCache body.
pub fn link_fallback(src: &CStr, dst: &CStr, error: c_int) -> c_int {
    if error != libc::EACCES && error != libc::EPERM {
        return error;
    }
    if !src.to_bytes().starts_with(root_bytes()) || !network_cache_link(src.to_bytes(), dst.to_bytes()) {
        return error;
    }
    // SAFETY: plain system calls on NUL-terminated paths.
    unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        if libc::lstat(dst.as_ptr(), &mut st) == 0 {
            return libc::EEXIST;
        }
        let fd = libc::open(src.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW);
        if fd < 0 {
            return errno();
        }
        let error = if libc::flock(fd, libc::LOCK_EX) != 0 { errno() } else { publish_blob(fd, src, dst) };
        libc::close(fd);
        error
    }
}

/// unlink_file follows unlink(2)'s return convention.
pub fn unlink_file(name: &CStr) -> c_int {
    let nb = name.to_bytes();
    let rl = root_len();
    // SAFETY (each block below): plain system calls on NUL-terminated paths.
    if find(nb, b"/NetworkCache/").is_none()
        || !nb.starts_with(root_bytes())
        || (find(nb, b"/Blobs/").is_none() && !nb.ends_with(b"-blob"))
    {
        return unsafe { libc::unlink(name.as_ptr()) };
    }
    let mut body = [0u8; kMax];
    let rest = CStr::from_bytes_with_nul(&name.to_bytes_with_nul()[rl..]).unwrap_or(c"");
    if resolve(rest, true, &mut body, None, None) != 0 || cbuf(&body) == name {
        return unsafe { libc::unlink(name.as_ptr()) };
    }
    let bb = cbuf(&body).to_bytes();
    let backing = find(bb, b"/Blobs/.idroid/");
    match backing {
        Some(b) if nb.len() >= b && bb[..b] == nb[..b] => {}
        _ => return unsafe { libc::unlink(name.as_ptr()) },
    }
    unsafe {
        let fd =
            libc::open(body.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK);
        if fd < 0 {
            return if errno() == libc::ENOENT { libc::unlink(name.as_ptr()) } else { -1 };
        }
        let mut links: u32 = 0;
        let mut error = 0;
        if libc::flock(fd, libc::LOCK_EX) != 0 {
            error = errno();
        } else if libc::fgetxattr(fd, darwin::kBlobLinks.as_ptr(), (&raw mut links).cast(), 4) != 4 || links == 0 {
            error = if libc::unlink(name.as_ptr()) != 0 { errno() } else { 0 };
        } else {
            links -= 1;
            if libc::fsetxattr(fd, darwin::kBlobLinks.as_ptr(), (&raw mut links).cast(), 4, 0) != 0 {
                error = errno();
            } else if libc::unlink(name.as_ptr()) != 0 {
                error = errno();
                links += 1;
                libc::fsetxattr(fd, darwin::kBlobLinks.as_ptr(), (&raw mut links).cast(), 4, 0);
            } else if links == 0 && libc::unlink(body.as_ptr().cast()) != 0 {
                error = errno();
            }
        }
        libc::close(fd);
        if error == 0 {
            return 0;
        }
        set_errno(error);
        -1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gen::{B___pthread_chdir, B___pthread_fchdir, B_open_dprotected_np};
    use crate::trap::{Ctx, Sys};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::symlink;

    fn syscall(num: c_int, args: &[u64]) -> Sys {
        let mut ctx = Ctx { uc: std::ptr::null_mut(), th: std::ptr::null_mut() };
        crate::bsd::bsd(&mut ctx, num, args)
    }

    /// One root for every test of this module (the root is process-wide, set once as at start-up).
    fn test_root() -> &'static std::path::Path {
        static ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        ROOT.get_or_init(|| {
            let base = std::env::temp_dir().join(format!("ikernel-path-test-{}", std::process::id()));
            let root = base.join("root");
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(root.join("private/var/mobile")).unwrap();
            std::fs::create_dir_all(root.join("System/Cryptexes/OS/usr/lib")).unwrap();
            std::fs::write(root.join("private/var/file"), b"x").unwrap();
            symlink("private/var", root.join("var")).unwrap();
            symlink("/System/Cryptexes/OS/usr", root.join("System/os-usr")).unwrap();
            symlink("../file", root.join("private/var/mobile/up")).unwrap();
            symlink("loop2", root.join("loop1")).unwrap();
            symlink("loop1", root.join("loop2")).unwrap();
            let c = CString::new(format!("{}/", root.display())).unwrap();
            set_root(&c);
            root
        })
    }

    fn host(guest: &str, follow: bool) -> (c_int, String, String) {
        let root = test_root();
        let mut h = [0u8; kMax];
        let mut g = [0u8; kMax];
        let e = resolve(&CString::new(guest).unwrap(), follow, &mut h, Some(&mut g), None);
        let rel = cbuf(&h).to_str().unwrap().strip_prefix(root.to_str().unwrap()).unwrap_or("?").to_string();
        (e, rel, cbuf(&g).to_str().unwrap().to_string())
    }

    #[test]
    fn root_is_absolute_without_trailing_slash() {
        let root = test_root();
        assert_eq!(root.to_str().unwrap().as_bytes(), root_bytes());
        assert_eq!(root_len(), root.to_str().unwrap().len());
        assert!(shm_dir().to_str().unwrap().ends_with("/root/../.ikernel-shm"));
    }

    #[test]
    fn links_resolve_inside_the_root() {
        assert_eq!(host("/var/mobile", true), (0, "/private/var/mobile".into(), "/private/var/mobile".into()));
        assert_eq!(host("/System/os-usr/lib", true).1, "/System/Cryptexes/OS/usr/lib");
        assert_eq!(host("/var/mobile/up", true).1, "/private/var/file");
        // The last component is a link that is not followed.
        assert_eq!(host("/var/mobile/up", false).1, "/private/var/mobile/up");
        assert_eq!(host("/var", false).1, "/var");
    }

    #[test]
    fn nofollow_prefix_forbids_traversing_symlinks() {
        assert_eq!(
            host("/.nofollow/private/var/file", false),
            (0, "/private/var/file".into(), "/private/var/file".into())
        );
        assert_eq!(
            host("/.nofollow//private/var/file", true),
            (0, "/private/var/file".into(), "/private/var/file".into())
        );
        assert_eq!(host("/.nofollow/var/file", false).0, darwin::ELOOP_);
        assert_eq!(host("/.nofollow/var", true).0, darwin::ELOOP_);
        assert_eq!(host("/.nofollow/var", false), (0, "/var".into(), "/var".into()));
        assert_eq!(host("/.nofollow-other", true), (0, "/.nofollow-other".into(), "/.nofollow-other".into()));
    }

    #[test]
    fn dots_and_errors() {
        assert_eq!(host("/private/./var/../var/mobile/..", true).1, "/private/var");
        assert_eq!(host("/private/var/file/.", true).0, darwin::ENOTDIR_);
        assert_eq!(host("/loop1", true).0, darwin::ELOOP_);
        assert_eq!(host("", true).0, darwin::ENOENT_);
        let long = "a".repeat(kMax);
        assert_eq!(host(&long, true).0, darwin::ENAMETOOLONG_);
        // A missing component is not an error here.
        assert_eq!(host("/nope/x", true), (0, "/nope/x".into(), "/nope/x".into()));
    }

    #[test]
    fn device_nodes_are_the_hosts() {
        let mut h = [0u8; kMax];
        test_root();
        assert_eq!(resolve(c"/dev/null", true, &mut h, None, None), 0);
        assert_eq!(cbuf(&h), c"/dev/null");
    }

    #[test]
    fn relative_to_base_and_chdir() {
        let _guard = crate::shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        test_root();
        let mut h = [0u8; kMax];
        let mut g = [0u8; kMax];
        assert_eq!(resolve(c"mobile", true, &mut h, Some(&mut g), Some(c"/private/var")), 0);
        assert_eq!(cbuf(&g), c"/private/var/mobile");
        assert_eq!(chdir(c"/var"), 0);
        assert_eq!(cwd(), c"/private/var");
        assert_eq!(resolve(c"mobile/..", true, &mut h, Some(&mut g), None), 0);
        assert_eq!(cbuf(&g), c"/private/var");
        assert_eq!(chdir(c"/private/var/file"), darwin::ENOTDIR_);
        assert_eq!(chdir(c"/"), 0);
    }

    #[test]
    fn file_provider_volume_requires_data_revision_support() {
        use crate::gen::{B_fgetattrlist, B_getattrlist};
        let _guard = crate::shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::shm::init();
        crate::proc::init_first(1);
        let root = test_root();
        let dir = std::fs::File::open(root.join("private/var/mobile")).unwrap();
        // The 24B156 fstatfs_ext fast path reads f_flags at byte offset 44.
        let attrs = [5u32, 0x80000004, 0x8078d001, 0, 0, 0];
        let mut info = [0u32; 535];
        let args = [dir.as_raw_fd() as u64, attrs.as_ptr() as u64, info.as_mut_ptr() as u64, 2140, 0x200];
        assert_eq!(syscall(B_fgetattrlist, &args), Sys::ok(0));
        assert_eq!(info[11] & 0x1001, 0x1000, "local writable mount");
        let base = 36 + info[9] as usize;
        let bytes = unsafe { std::slice::from_raw_parts(info.as_ptr().cast::<u8>(), 2140) };
        assert_eq!(cbuf(&bytes[base..]), c"/private/var");
        // FPFSVolume asks for ATTR_CMN_DEVID and ATTR_VOL_CAPABILITIES.
        let attrs = [5u32, 2, 0x80020000, 0, 0, 0];
        let caps = |path: &CStr| {
            let mut caps = [0u32; 10];
            let args = [path.as_ptr() as u64, attrs.as_ptr() as u64, caps.as_mut_ptr() as u64, 40, 0x21];
            assert_eq!(syscall(B_getattrlist, &args), Sys::ok(0));
            assert_eq!(caps[0], 40);
            caps
        };
        let data = caps(c"/private/var");
        assert_eq!(data[1], info[6]);
        assert_eq!(data[3] & 0x90000, 0x90000, "clone and exclusive rename");
        assert_eq!(data[2] & 0x180000, 0x180000, "document IDs and write generation counts");
        assert_eq!(caps(c"/")[2] & 0x180000, 0);
    }

    #[test]
    fn generation_counts_successful_data_writes_and_truncation() {
        use crate::gen::{B_close, B_dup, B_fgetattrlist, B_ftruncate, B_getattrlist, B_open, B_pwrite, B_write};
        let _guard = crate::shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::shm::init();
        crate::proc::init_first(1);
        let root = test_root();
        let name = c"/private/var/mobile/revision-writes".as_ptr() as u64;
        let flags = darwin::O_CREAT_ | darwin::O_RDWR_ | darwin::O_EXCL_;
        let opened = syscall(B_open, &[name, flags as u64, 0o600]);
        assert_eq!(opened.err, 0);
        let fd = opened.v0;
        let attrs = [5u32, 0x00180000, 0, 0, 0, 0];
        let revision = |call, arg, options| {
            let mut rec = [0u32; 3];
            let args = [arg, attrs.as_ptr() as u64, rec.as_mut_ptr() as u64, 12, options];
            assert_eq!(syscall(call, &args), Sys::ok(0));
            assert_eq!(rec[0], 12);
            (rec[1], rec[2])
        };
        assert_eq!(revision(B_getattrlist, name, 0), (0, 0));
        assert_eq!(revision(B_getattrlist, name, 0x20), (1, 0));
        let source = b"abcdefgh".as_ptr() as u64;
        assert_eq!(syscall(B_write, &[fd, source, 8]), Sys::ok(8));
        let duplicate = syscall(B_dup, &[fd]);
        assert_eq!(duplicate.err, 0);
        assert_eq!(syscall(B_pwrite, &[duplicate.v0, source, 8, 0]), Sys::ok(8));
        assert_eq!(syscall(B_close, &[duplicate.v0]), Sys::ok(0));
        assert_eq!(revision(B_fgetattrlist, fd, 0x20), (3, 0));
        assert_eq!(syscall(B_write, &[fd, source, 0]), Sys::ok(0));
        assert_ne!(syscall(B_pwrite, &[fd, source, 8, u64::MAX]).err, 0);
        assert_eq!(revision(B_getattrlist, name, 0x20), (3, 0));
        assert_eq!(syscall(B_ftruncate, &[fd, 3]), Sys::ok(0));
        assert_eq!(revision(B_fgetattrlist, fd, 0x20), (4, 0));
        assert_eq!(syscall(B_close, &[fd]), Sys::ok(0));
        // An older runtime or a mapped write can modify the same file without
        // passing through the current session's write counter.
        crate::bsd_fs::revision::init();
        assert_eq!(revision(B_getattrlist, name, 0x20), (4, 0));
        std::fs::write(root.join("private/var/mobile/revision-writes"), b"changed").unwrap();
        assert_eq!(revision(B_getattrlist, name, 0x20), (5, 0));
        assert_eq!(revision(B_getattrlist, name, 0x20), (5, 0));
    }

    #[test]
    fn document_identity_follows_tracked_saves_but_not_clones() {
        use crate::gen::{B_chflags, B_clonefileat, B_getattrlist, B_rename, B_renameatx_np};
        let _guard = crate::shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::shm::init();
        crate::proc::init_first(1);
        let root = test_root();
        let existing = root.join("private/var/mobile/revision-doc");
        std::fs::write(&existing, b"old").unwrap();
        std::fs::write(root.join("private/var/mobile/revision-temp"), b"new").unwrap();
        let file = c"/private/var/mobile/revision-doc".as_ptr() as u64;
        let temp = c"/private/var/mobile/revision-temp".as_ptr() as u64;
        let saved = c"/private/var/mobile/revision-saved".as_ptr() as u64;
        let copy = c"/private/var/mobile/revision-copy".as_ptr() as u64;
        let cwd = darwin::AT_FDCWD_ as u64;
        let id = |name: u64| {
            let attrs = [5u32, 0x00100000, 0, 0, 0, 0];
            let mut rec = [0u32; 2];
            let args = [name, attrs.as_ptr() as u64, rec.as_mut_ptr() as u64, 8, 0x20];
            assert_eq!(syscall(B_getattrlist, &args), Sys::ok(0));
            assert_eq!(rec[0], 8);
            rec[1]
        };
        assert_eq!(id(file), 0);
        // Older installs already have UF_TRACKED but lack a document record.
        let existing = CString::new(existing.to_str().unwrap()).unwrap();
        assert_eq!(darwin::set_guest_flags(Some(&existing), -1, 0x40, true), 0);
        let original = id(file);
        assert_ne!(original, 0);
        crate::bsd_fs::revision::init();
        assert_eq!(id(file), original);
        assert_eq!(syscall(B_renameatx_np, &[cwd, temp, cwd, file, 4]), Sys::fail(darwin::EEXIST_));
        assert_eq!((id(temp), id(file)), (0, original));
        assert_eq!(syscall(B_rename, &[temp, file]), Sys::ok(0));
        assert_eq!(std::fs::read(root.join("private/var/mobile/revision-doc")).unwrap(), b"new");
        assert_eq!(id(file), original);
        assert_eq!(syscall(B_rename, &[file, saved]), Sys::ok(0));
        assert_eq!(id(saved), original);
        assert_eq!(syscall(B_clonefileat, &[cwd, saved, cwd, copy, 0]), Sys::ok(0));
        let copy_id = id(copy);
        assert_ne!(copy_id, 0);
        assert_ne!(copy_id, original);
        assert_eq!(syscall(B_chflags, &[saved, 0]), Sys::ok(0));
        assert_eq!(id(saved), 0);
        assert_eq!(syscall(B_chflags, &[saved, 0x40]), Sys::ok(0));
        let next_id = id(saved);
        assert!(![0, copy_id, original].contains(&next_id));
        assert_eq!(syscall(B_rename, &[copy, saved]), Sys::ok(0));
        assert_eq!(id(saved), copy_id);
    }

    #[test]
    fn setattrlist_tracking_reaches_bulk_directory_reads() {
        use crate::gen::{B_getattrlistbulk, B_setattrlist};
        let _guard = crate::shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::shm::init();
        crate::proc::init_first(1);
        let base = test_root().join("private/var/mobile/revision-bulk");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("item"), b"one").unwrap();
        // setattrlist imports arguments from guest addresses and holds O_PATH
        // across authorization. Supply a mapping hint without replacing pages.
        let page = unsafe {
            libc::mmap(
                (crate::vm::kGuestLo + 0x100000) as *mut _,
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        let address = page as u64;
        assert!(crate::vm::range_in_guest(address, 4096));
        let name = c"/private/var/mobile/revision-bulk/item".to_bytes_with_nul();
        let set = [5u32, 0x40000, 0, 0, 0, 0, 0x40];
        // SAFETY: both values fit, with the trailing flags word at offset 152.
        unsafe {
            std::ptr::copy_nonoverlapping(name.as_ptr(), page.cast(), name.len());
            page.byte_add(128).cast::<[u32; 7]>().write(set);
        }
        let result = syscall(B_setattrlist, &[address, address + 128, address + 152, 4, 0]);
        assert_eq!(unsafe { libc::munmap(page, 4096) }, 0);
        assert_eq!(result, Sys::ok(0));
        let dir = std::fs::File::open(base).unwrap();
        let attrs = [5u32, 0x80180000, 0, 0, 0, 0];
        let mut rec = [0u32; 8];
        let args = [dir.as_raw_fd() as u64, attrs.as_ptr() as u64, rec.as_mut_ptr() as u64, 32, 0x20];
        assert_eq!(syscall(B_getattrlistbulk, &args), Sys::ok(1));
        assert_eq!(&rec[..7], &[32, 0x80180000, 0, 0, 0, 0, 1]);
        assert_ne!(rec[7], 0);
    }

    #[test]
    fn private_revision_records_reject_guests_and_preserve_unknown_xattrs() {
        use crate::gen::{B_fchflags, B_fsetxattr};
        let _guard = crate::shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::shm::init();
        crate::proc::init_first(1);
        let root = test_root();
        let data = root.join("private/var/mobile/revision-private");
        let file = std::fs::File::create_new(&data).unwrap();
        let fd = file.as_raw_fd();
        let value = b"original";
        let private = c"user.idroid.oneios.document.v1";
        // A pre-existing value has the same size, but no native version tag.
        let ret =
            unsafe { libc::fsetxattr(fd, private.as_ptr(), value.as_ptr().cast(), value.len(), libc::XATTR_CREATE) };
        assert_eq!(ret, 0);
        let args = [fd as u64, c"idroid.oneios.document.v1".as_ptr() as u64, b"no".as_ptr() as u64, 2, 0, 0];
        assert_eq!(syscall(B_fsetxattr, &args), Sys::fail(darwin::EACCES_));
        assert_eq!(syscall(B_fchflags, &[fd as u64, 0x40]), Sys::fail(darwin::EIO_));
        assert_eq!(darwin::get_guest_flags(None, fd, true) & 0x40, 0);
        let mut after = [0; 8];
        let n = unsafe { libc::fgetxattr(fd, private.as_ptr(), after.as_mut_ptr().cast(), after.len()) };
        assert_eq!(n, 8);
        assert_eq!(&after, value);
    }

    #[test]
    fn pthread_fchdir_scopes_a_relative_protected_open_to_one_worker() {
        let _guard = crate::shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::shm::init();
        crate::proc::init_first(1);
        let root = test_root();
        let dir = std::fs::File::open(root.join("private/var/mobile")).unwrap();
        assert_eq!(syscall(B___pthread_fchdir, &[dir.as_raw_fd() as u64]), Sys::ok(0));
        drop(dir);
        assert_eq!(std::thread::spawn(|| host("indexState", true).1).join().unwrap(), "/indexState");
        let flags = darwin::O_CREAT_ | darwin::O_RDWR_ | darwin::O_EXCL_;
        let args = [c"indexState".as_ptr() as u64, flags as u64, 3, 0, 0o600];
        let opened = syscall(B_open_dprotected_np, &args);
        assert_eq!(opened.err, 0);
        // SAFETY: successful open returns a new, owned descriptor.
        let mut file = unsafe { std::fs::File::from_raw_fd(opened.v0 as c_int) };
        std::io::Write::write_all(&mut file, b"index").unwrap();
        assert_eq!(syscall(B_open_dprotected_np, &args), Sys::fail(darwin::EEXIST_));
        assert_eq!(syscall(B___pthread_fchdir, &[u32::MAX as u64]), Sys::ok(0));
        assert_eq!(host("indexState", true).1, "/indexState");
        assert_eq!(std::fs::read(root.join("private/var/mobile/indexState")).unwrap(), b"index");
        assert!(!root.join("indexState").exists());
    }

    #[test]
    fn pthread_chdir_rejects_bad_directories_and_honors_explicit_bases() {
        let _guard = crate::shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = test_root();
        // copy_in_path accepts only guest memory. Supply an address hint without MAP_FIXED.
        let buf = unsafe {
            libc::mmap(
                crate::vm::kGuestLo as *mut _,
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert!(crate::vm::range_in_guest(buf as u64, 4096));
        let enter = |name: &CStr| {
            let bytes = name.to_bytes_with_nul();
            assert!(bytes.len() <= 4096);
            // SAFETY: the fresh page is writable and large enough.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cast(), bytes.len()) };
            syscall(B___pthread_chdir, &[buf as u64])
        };
        assert_eq!(syscall(B___pthread_chdir, &[0]), Sys::fail(darwin::EFAULT_));
        assert_eq!(enter(c"/var"), Sys::ok(0));
        assert_eq!(enter(c"mobile"), Sys::ok(0));
        let file = std::fs::File::open(root.join("private/var/file")).unwrap();
        assert_eq!(syscall(B___pthread_fchdir, &[file.as_raw_fd() as u64]), Sys::fail(darwin::ENOTDIR_));
        assert_eq!(syscall(B___pthread_fchdir, &[(-2_i64) as u64]), Sys::fail(darwin::EBADF_));
        let outside = std::fs::File::open(root.parent().unwrap()).unwrap();
        assert_eq!(syscall(B___pthread_fchdir, &[outside.as_raw_fd() as u64]), Sys::fail(darwin::EACCES_));
        assert_eq!(enter(c"missing"), Sys::fail(darwin::ENOENT_));
        // SAFETY: release the anonymous page obtained above.
        unsafe { libc::munmap(buf, 4096) };
        assert_eq!(host(".", true).1, "/private/var/mobile");
        assert_eq!(host("/System", true).1, "/System");
        let mut h = [0u8; kMax];
        let mut g = [0u8; kMax];
        assert_eq!(resolve(c"file", true, &mut h, Some(&mut g), Some(c"/private/var")), 0);
        assert_eq!(cbuf(&g), c"/private/var/file");
        assert_eq!(syscall(B___pthread_fchdir, &[u64::MAX]), Sys::ok(0));
        assert_eq!(syscall(B___pthread_fchdir, &[u64::MAX]), Sys::fail(darwin::EBADF_));
        assert_eq!(host(".", true).1, "/");
    }

    #[test]
    fn pthread_fchdir_does_not_follow_a_replacement_directory() {
        let _guard = crate::shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = test_root().join("index-dir");
        std::fs::create_dir(&dir).unwrap();
        let source = std::fs::File::open(&dir).unwrap();
        assert_eq!(syscall(B___pthread_fchdir, &[source.as_raw_fd() as u64]), Sys::ok(0));
        std::fs::rename(&dir, dir.with_extension("moved")).unwrap();
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(host("indexState", true).0, darwin::ENOENT_);
        assert_eq!(syscall(B___pthread_fchdir, &[u64::MAX]), Sys::ok(0));
    }

    #[test]
    fn network_cache_names() {
        assert!(network_cache_link(b"/r/NetworkCache/v/Blobs/abc", b"/r/NetworkCache/v/Records/x/y-blob"));
        assert!(!network_cache_link(b"/r/NetworkCache/v/Blobs/abc", b"/r/NetworkCache/v/Records/x/y"));
        assert!(!network_cache_link(b"/r/NetworkCache/v/abc", b"/r/NetworkCache/v/Records/x-blob"));
        assert!(!network_cache_link(b"/r/NetworkCache/v/Blobs/abc", b"/s/NetworkCache/v/Records/x-blob"));
    }
}
