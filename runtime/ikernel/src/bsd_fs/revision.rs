// SPDX-License-Identifier: GPL-3.0-or-later

//! Extended common attributes on the writable iPhone Data volume. The document
//! number follows UF_TRACKED, including the replace-by-rename save operation.
//! Counts are checkpointed when read. The write path never touches an xattr.

use super::{cbuf, d, errno, path, shm, volume_dev, volume_dev_fd, DATA};
use core::ffi::{c_int, CStr};
use core::mem::{size_of_val, zeroed};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering::*};

pub(super) const EXTENDED: u64 = 0x20;
pub(super) const GEN_COUNT: u32 = 0x0008_0000;
pub(super) const DOCUMENT_ID: u32 = 0x0010_0000;
const TRACKED: u32 = 0x40;
const COUNTER: &CStr = c"user.idroid.oneios.next-document.v1";
const DOCUMENT: &CStr = c"user.idroid.oneios.document.v1";
const GENERATION: &CStr = c"user.idroid.oneios.write-generation.v1";

pub(super) fn reserved(name: &CStr) -> bool {
    [COUNTER, DOCUMENT, GENERATION].iter().any(|k| k.to_bytes().strip_prefix(b"user.") == Some(name.to_bytes()))
}

struct Shared {
    lock: shm::Lock,
    available: AtomicBool,
    observing: AtomicBool,
    // One entry per low 12 bits of the inode number. A high-word tag
    // distinguishes colliding inodes. The low word counts completed writes.
    writes: [AtomicU64; 4096],
}

static SHARED: AtomicPtr<Shared> = AtomicPtr::new(core::ptr::null_mut());
const UNBOUND: u64 = u64::MAX;
static WRITERS: [AtomicU64; 4096] = [const { AtomicU64::new(0) }; 4096];

pub(crate) fn init() {
    // Zero is unlocked and all counters start empty. Inherit the shared
    // allocation across guest forks, and keep fd bindings process-local.
    SHARED.store(shm::make::<Shared>(1), Release);
}

fn shared() -> Option<&'static Shared> {
    // SAFETY: init publishes the zeroed arena allocation before the first fork.
    unsafe { SHARED.load(Acquire).as_ref() }
}

// Use the existing private idroid namespace. clone_tree omits it, so a
// tracked copy acquires its own number. Never replace an unfamiliar record.
#[derive(Clone, Copy)]
struct Target<'a> {
    path: &'a CStr,
    fd: c_int,
}

const MAGIC: u32 = u32::from_ne_bytes(*b"IOR1");

#[repr(C)]
struct Record<const N: usize> {
    magic: u32,
    words: [u32; N],
}

impl Target<'_> {
    fn held_path(self) -> bool {
        // setattrlist holds an O_PATH fd across the authorization and update.
        // Linux requires following our internal fd link for its xattrs.
        self.path.to_bytes().starts_with(b"/proc/self/fd/")
    }

    fn get<const N: usize>(self, key: &CStr) -> Result<Option<[u32; N]>, c_int> {
        let mut value = Record { magic: 0, words: [0; N] };
        let size = size_of_val(&value);
        let buf = core::ptr::addr_of_mut!(value).cast();
        // SAFETY: key and path are terminated, and buf spans size writable bytes.
        let n = unsafe {
            if self.fd >= 0 {
                libc::fgetxattr(self.fd, key.as_ptr(), buf, size)
            } else if self.held_path() {
                libc::getxattr(self.path.as_ptr(), key.as_ptr(), buf, size)
            } else {
                libc::lgetxattr(self.path.as_ptr(), key.as_ptr(), buf, size)
            }
        };
        if n == size as isize && value.magic == MAGIC {
            Ok(Some(value.words))
        } else if n < 0 && errno() == libc::ENODATA {
            Ok(None)
        } else {
            Err(if n < 0 { d::err(errno()) } else { d::EIO_ })
        }
    }

    fn set<const N: usize>(self, key: &CStr, words: &[u32; N], exists: bool) -> Result<(), c_int> {
        let value = Record { magic: MAGIC, words: *words };
        let size = size_of_val(&value);
        let buf = core::ptr::addr_of!(value).cast();
        let mode = if exists { libc::XATTR_REPLACE } else { libc::XATTR_CREATE };
        // SAFETY: key and path are terminated, and buf spans size readable bytes.
        let r = unsafe {
            if self.fd >= 0 {
                libc::fsetxattr(self.fd, key.as_ptr(), buf, size, mode)
            } else if self.held_path() {
                libc::setxattr(self.path.as_ptr(), key.as_ptr(), buf, size, mode)
            } else {
                libc::lsetxattr(self.path.as_ptr(), key.as_ptr(), buf, size, mode)
            }
        };
        if r < 0 {
            Err(d::err(errno()))
        } else {
            Ok(())
        }
    }

    fn clear_document(self) -> Result<(), c_int> {
        if self.get::<1>(DOCUMENT)?.is_none() {
            return Ok(());
        }
        // SAFETY: both names are terminated. Only remove our own private key.
        let result = unsafe {
            if self.fd >= 0 {
                libc::fremovexattr(self.fd, DOCUMENT.as_ptr())
            } else if self.held_path() {
                libc::removexattr(self.path.as_ptr(), DOCUMENT.as_ptr())
            } else {
                libc::lremovexattr(self.path.as_ptr(), DOCUMENT.as_ptr())
            }
        };
        if result < 0 && errno() != libc::ENODATA {
            Err(d::err(errno()))
        } else {
            Ok(())
        }
    }

    fn document(self) -> Result<(u32, bool), c_int> {
        match self.get(DOCUMENT)? {
            Some([0]) => Err(d::EIO_),
            Some([id]) => Ok((id, false)),
            None => {
                let id = counter(true)?;
                self.set(DOCUMENT, &[id], false)?;
                Ok((id, true))
            }
        }
    }
}

// Serialized by the shared lock. Reserve the next number before attaching
// it, so an interrupted creation can leave a gap but cannot reuse a number.
fn counter(allocate: bool) -> Result<u32, c_int> {
    let mut host = [0; path::kMax];
    let err = path::resolve(DATA.on, false, &mut host, None, None);
    if err != 0 {
        return Err(err);
    }
    let root = Target { path: cbuf(&host), fd: -1 };
    if volume_dev(root.path) != DATA.fsid {
        return Err(d::EACCES_);
    }
    let old = root.get::<1>(COUNTER)?;
    let last = old.map_or(0, |[n]| n);
    let next = last.checked_add(u32::from(allocate)).ok_or(d::ENOSPC_)?;
    if allocate || old.is_none() {
        root.set(COUNTER, &[next], old.is_some())?;
    }
    Ok(next)
}

pub(super) fn capabilities(fsid: i32) -> u32 {
    if fsid != DATA.fsid || d::g_macos_ssv.load(Relaxed) {
        return 0;
    }
    let Some(state) = shared() else { return 0 };
    if !state.available.load(Acquire) {
        let _held = shm::Hold::new(&state.lock);
        if counter(false).is_err() {
            return 0;
        }
        state.available.store(true, Release);
    }
    // VOL_CAP_FMT_DOCUMENT_ID and VOL_CAP_FMT_WRITE_GENERATION_COUNT.
    0x0008_0000 | 0x0010_0000
}

// A checkpoint stores the last observed host size and mtime as well as the
// generation. That also catches mapped writes, files changed between boots,
// and descriptors or inodes outside the small fast-path table.
fn bucket(state: &Shared, ino: u64) -> Option<(&AtomicU64, u64)> {
    if ino == 0 || ino >> 12 >= u64::from(u32::MAX) {
        return None;
    }
    Some((&state.writes[(ino & 4095) as usize], ((ino >> 12) + 1) << 32))
}

fn generation(state: &Shared, file: Target<'_>, st: &libc::stat) -> Result<u32, c_int> {
    let old = file.get::<6>(GENERATION)?;
    state.observing.store(true, Release);
    let sec = st.st_mtime as u64;
    let size = st.st_size as u64;
    let mut stamp = [1, st.st_mtime_nsec as u32, sec as u32, (sec >> 32) as u32, size as u32, (size >> 32) as u32];
    let ino = st.st_ino;
    let mut changes = 0;
    if let Some((slot, tag)) = bucket(state, ino) {
        let pending = slot.swap(tag, AcqRel);
        if pending >> 32 == tag >> 32 {
            changes = pending as u32;
        }
    }
    if let Some(prev) = old {
        if prev[0] == 0 {
            return Err(d::EIO_);
        }
        if changes == 0 && prev[1..] == stamp[1..] {
            return Ok(prev[0]);
        }
        stamp[0] = prev[0].wrapping_add(changes.max(1)).max(1);
    }
    file.set(GENERATION, &stamp, old.is_some())?;
    Ok(stamp[0])
}

pub(super) fn attributes(host: &CStr, fd: c_int, st: &libc::stat, requested: u32) -> Result<(u32, u32), c_int> {
    if d::g_macos_ssv.load(Relaxed)
        || !matches!(st.st_mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFDIR)
        || volume_dev(host) != DATA.fsid
        || st.st_nlink == 0
    {
        return Ok((0, 0));
    }
    let Some(state) = shared() else { return Err(d::EIO_) };
    let _held = shm::Hold::new(&state.lock);
    let file = Target { path: host, fd };
    let doc = if requested & DOCUMENT_ID != 0 && d::get_guest_flags(Some(host), fd, false) & TRACKED != 0 {
        file.document()?.0
    } else {
        0
    };
    let count = if requested & GEN_COUNT != 0 {
        if let Some(slot) = WRITERS.get(fd as usize) {
            slot.store(st.st_ino, Relaxed);
        }
        generation(state, file, st)?
    } else {
        0
    };
    Ok((count, doc))
}

pub(crate) fn opened(fd: c_int, host: &CStr, flags: c_int) {
    let Some(slot) = WRITERS.get(fd as usize) else { return };
    let writing = flags & (libc::O_ACCMODE | libc::O_TRUNC) != libc::O_RDONLY;
    let track = writing && !d::g_macos_ssv.load(Relaxed) && volume_dev(host) == DATA.fsid;
    slot.store(if track { UNBOUND } else { 0 }, Relaxed);
    if track && flags & libc::O_TRUNC != 0 {
        changed(fd);
    }
}

pub(crate) fn duplicated(from: c_int, to: c_int) {
    if let Some(slot) = WRITERS.get(to as usize) {
        slot.store(WRITERS.get(from as usize).map_or(0, |s| s.load(Relaxed)), Relaxed);
    }
}

pub(crate) fn closed(fd: c_int) {
    if let Some(slot) = WRITERS.get(fd as usize) {
        slot.store(0, Relaxed);
    }
}

fn mark(state: &Shared, ino: u64) {
    if let Some((slot, tag)) = bucket(state, ino) {
        // Never charge a replacement inode if a colliding observation won.
        #[allow(deprecated)] // try_update is newer than the workspace's Rust 1.88.
        let _ = slot.fetch_update(Relaxed, Relaxed, |old| {
            (old >> 32 == tag >> 32).then(|| tag | u64::from((old as u32).saturating_add(1)))
        });
    }
}

pub(crate) fn changed(fd: c_int) {
    let Some(slot) = WRITERS.get(fd as usize) else { return };
    let mut ino = slot.load(Relaxed);
    if ino == 0 {
        return;
    }
    let Some(state) = shared() else { return };
    if !state.observing.load(Acquire) {
        return;
    }
    if ino == UNBOUND {
        // Resolve a writable Data descriptor at most once, only when it
        // actually receives a write after a generation has been requested.
        let mut st: libc::stat = unsafe { zeroed() };
        ino = if unsafe { libc::fstat(fd, &mut st) } == 0 && st.st_mode & libc::S_IFMT == libc::S_IFREG {
            st.st_ino
        } else {
            0
        };
        slot.store(ino, Relaxed);
    }
    mark(state, ino);
}

pub(super) fn truncated(host: &CStr) {
    let Some(state) = shared() else { return };
    if !state.observing.load(Acquire) || volume_dev(host) != DATA.fsid {
        return;
    }
    let mut st: libc::stat = unsafe { zeroed() };
    if unsafe { libc::lstat(host.as_ptr(), &mut st) } == 0 {
        mark(state, st.st_ino);
    }
}

pub(super) fn set_flags(host: Option<&CStr>, fd: c_int, flags: u32) -> c_int {
    let data = !d::g_macos_ssv.load(Relaxed)
        && if fd >= 0 { volume_dev_fd(fd) } else { host.map_or(-1, volume_dev) } == DATA.fsid;
    let fd = if host.is_some() { -1 } else { fd };
    let Some(state) = shared().filter(|_| data) else {
        return d::set_guest_flags(host, fd, flags, true);
    };
    let _held = shm::Hold::new(&state.lock);
    let before = d::get_guest_flags(host, fd, true);
    let file = Target { path: host.unwrap_or(c""), fd };
    let assigned = if flags & TRACKED != 0 && before & TRACKED == 0 {
        match file.document() {
            Ok((_, assigned)) => assigned,
            Err(err) => return err,
        }
    } else {
        false
    };
    let err = d::set_guest_flags(host, fd, flags, true);
    if err != 0 && assigned {
        let _ = file.clear_document();
    }
    if err == 0 && before & TRACKED != 0 && flags & TRACKED == 0 {
        if let Err(err) = file.clear_document() {
            let _ = d::set_guest_flags(host, fd, before, true);
            return err;
        }
    }
    err
}

// A save commonly renames an untracked temporary file over a tracked
// document. Preserve the destination identity, but never replace the
// identity of an independently tracked source. Handle ordinary rename
// only: exclusive rename and exchange retain the inodes' own metadata.
pub(super) fn rename(src: &CStr, dst: &CStr) -> Result<(), c_int> {
    let perform = || {
        // SAFETY: both paths are resolved and terminated.
        if unsafe { libc::rename(src.as_ptr(), dst.as_ptr()) } == 0 {
            Ok(())
        } else {
            Err(d::err(errno()))
        }
    };
    let Some(state) = shared() else { return perform() };
    if d::g_macos_ssv.load(Relaxed) || volume_dev(dst) != DATA.fsid || volume_dev(src) != DATA.fsid {
        return perform();
    }
    let _held = shm::Hold::new(&state.lock);
    if d::get_guest_flags(Some(dst), -1, false) & TRACKED == 0 {
        return perform();
    }
    let flags = d::get_guest_flags(Some(src), -1, false);
    if flags & TRACKED != 0 {
        return perform();
    }
    let mut old: libc::stat = unsafe { zeroed() };
    let mut new: libc::stat = unsafe { zeroed() };
    // A symlink or an existing hard link must never inherit a second
    // live identity. Let rename itself diagnose invalid source paths.
    if unsafe { libc::lstat(src.as_ptr(), &mut new) } != 0
        || unsafe { libc::lstat(dst.as_ptr(), &mut old) } != 0
        || old.st_nlink != 1
        || new.st_nlink != 1
        || old.st_mode & libc::S_IFMT != libc::S_IFREG
        || new.st_mode & libc::S_IFMT != libc::S_IFREG
    {
        return perform();
    }
    let (id, _) = Target { path: dst, fd: -1 }.document()?;
    let incoming = Target { path: src, fd: -1 };
    incoming.set(DOCUMENT, &[id], false)?;
    let err = d::set_guest_flags(Some(src), -1, flags | TRACKED, false);
    if err != 0 {
        incoming.clear_document()?;
        return Err(err);
    }
    if let Err(err) = perform() {
        // Restore exactly the previous source flags on a failed save.
        let restored = d::set_guest_flags(Some(src), -1, flags, false);
        incoming.clear_document()?;
        return Err(if restored == 0 { err } else { restored });
    }
    Ok(())
}
