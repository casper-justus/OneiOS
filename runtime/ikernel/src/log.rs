// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/log.h, kernel/log.cpp. Logging that is safe to call from the trap handler: formats into a stack buffer and
//! writes it with one write(2). No allocation.
//!
//! C++'s `logf(fmt, ...)`, `ILOG(kind, ...)` and `fatal(fmt, ...)` are the macros `logf!`, `ilog!` and `fatal!`, with
//! the same printf format strings: they format with the C library's snprintf, so a line is byte for byte the C++
//! one. Arguments are C's (u64 for %llx, i32 for %d, `.as_ptr()` of a C string for %s, f64 for %f).

use core::ffi::{c_char, c_int, CStr};
use core::sync::atomic::{AtomicU32, Ordering};

use crate::global::{cbuf, Global};

/// enum class Log.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Log(pub u32);

impl Log {
    pub const kTrap: Log = Log(1 << 0); // every trap with arguments and result
    pub const kMissing: Log = Log(1 << 1); // unimplemented traps, sysctls, MIG routines
    pub const kLoad: Log = Log(1 << 2); // loader decisions
    pub const kVm: Log = Log(1 << 3); // address space changes
    pub const kPath: Log = Log(1 << 4); // guest path resolution
    pub const kEnter: Log = Log(1 << 5); // every trap at entry (to see calls that block)
    pub const kCaller: Log = Log(1 << 6); // with trap: the guest return address of each call
    pub const kFrames: Log = Log(1 << 7); // the display: swaps a second and how long each waited for its picture;
                                          // a moving finger's samples a second and how they were spaced
}

// Silent by default (pass --log missing,trap,... to enable): unbuffered kMissing writes
// otherwise emit hundreds of thousands of lines per boot. Fatal/crash/dump logf() lines
// are unconditional.
pub static g_log_mask: AtomicU32 = AtomicU32::new(0);
/// --only PROG,PROG: the detailed kinds (trap, enter, vm, path) only in these programs.
pub static g_log_only: Global<[u8; 256]> = Global::new([0; 256]);
static g_full: AtomicU32 = AtomicU32::new(0);

pub fn g_log_full_mask() -> u32 {
    g_full.load(Ordering::Relaxed)
}

/// Called when a process takes on a program: applies --only.
pub fn log_program(base: &CStr) {
    // SAFETY: g_log_only is written once, by main before the first program.
    let only = unsafe { &*g_log_only.get() };
    if only[0] == 0 {
        return;
    }
    if g_full.load(Ordering::Relaxed) == 0 {
        g_full.store(g_log_mask.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    const kDetail: u32 = Log::kTrap.0 | Log::kEnter.0 | Log::kVm.0 | Log::kPath.0 | Log::kCaller.0;
    let base = base.to_bytes();
    let only = cbuf(only).to_bytes();
    let mut matched = false;
    let mut p = 0;
    while p < only.len() {
        let e = only[p..].iter().position(|&b| b == b',');
        let len = e.unwrap_or(only.len() - p);
        if &only[p..p + len] == base {
            matched = true;
        }
        p += len + usize::from(e.is_some());
    }
    let full = g_full.load(Ordering::Relaxed);
    g_log_mask.store(if matched { full } else { full & !kDetail }, Ordering::Relaxed);
}

/// The kernel's own log descriptor (a dup of the host stderr at a high number); the guest
/// cannot close or replace it.
pub const kLogFd: c_int = 1000;

pub fn log_init() {
    // Its own open file description in append mode when stderr is a file: guests share
    // stdout/stderr's offset and may seek it (or write over the kernel's lines).
    let mut path = [0u8; 512];
    // SAFETY: plain system calls on buffers of the stated sizes.
    unsafe {
        let n = libc::readlink(c"/proc/self/fd/2".as_ptr(), path.as_mut_ptr().cast(), path.len() - 1);
        let mut st: libc::stat = core::mem::zeroed();
        if n > 0 && libc::fstat(2, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFREG {
            path[n as usize] = 0;
            let fd = libc::open(path.as_ptr().cast(), libc::O_WRONLY | libc::O_APPEND | libc::O_CLOEXEC);
            if fd >= 0 {
                crate::sys::dup3(fd, kLogFd, libc::O_CLOEXEC);
                libc::close(fd);
                return;
            }
        }
        crate::sys::dup3(2, kLogFd, libc::O_CLOEXEC);
    }
}

/// True if fd / host path is the kernel log's file (the guest must not truncate it).
pub fn is_log_file(fd: c_int, path: Option<&CStr>) -> bool {
    // SAFETY: plain system calls into zeroed stat buffers.
    unsafe {
        let mut a: libc::stat = core::mem::zeroed();
        let mut b: libc::stat = core::mem::zeroed();
        if libc::fstat(kLogFd, &mut a) != 0 || (a.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return false;
        }
        let r = match path {
            Some(p) => libc::stat(p.as_ptr(), &mut b),
            None => libc::fstat(fd, &mut b),
        };
        r == 0 && a.st_dev == b.st_dev && a.st_ino == b.st_ino
    }
}

#[inline]
pub fn log_on(l: Log) -> bool {
    (g_log_mask.load(Ordering::Relaxed) & l.0) != 0
}

/// vlogf: `format` fills the buffer as vsnprintf(buf, cap, fmt, ap) would and returns its result; the line is then
/// clipped, ended with a newline if it has none, and written to kLogFd with one write(2).
#[inline(never)]
pub fn vlogf<F: FnOnce(*mut c_char, usize) -> c_int>(format: F) {
    let mut buf = [0u8; 4608];
    let n = format(buf.as_mut_ptr().cast(), buf.len() - 1);
    if n < 0 {
        return;
    }
    let mut n = n as usize;
    if n > buf.len() - 2 {
        n = buf.len() - 2;
    }
    if n == 0 || buf[n - 1] != b'\n' {
        buf[n] = b'\n';
        n += 1;
    }
    // SAFETY: n <= buf.len().
    let _ignored = unsafe { libc::write(kLogFd, buf.as_ptr().cast(), n) };
}

/// logf(fmt, ...): a printf format literal and its C arguments.
macro_rules! logf {
    ($fmt:literal $(, $arg:expr)* $(,)?) => {
        $crate::log::vlogf(|buf, cap| {
            // SAFETY: a NUL-terminated format literal and C-typed arguments, as the C++ passes them.
            #[allow(unused_unsafe)]
            unsafe { ::libc::snprintf(buf, cap, concat!($fmt, "\0").as_ptr().cast() $(, $arg)*) }
        })
    };
}

/// ILOG(kind, fmt, ...): logf when the kind is on.
macro_rules! ilog {
    ($kind:ident, $fmt:literal $(, $arg:expr)* $(,)?) => {
        if $crate::log::log_on($crate::log::Log::$kind) {
            logf!($fmt $(, $arg)*);
        }
    };
}

/// fatal(fmt, ...): logs "ikernel: fatal:" and the message, then _exit(134).
macro_rules! fatal {
    ($fmt:literal $(, $arg:expr)* $(,)?) => {{
        logf!("ikernel: fatal:");
        logf!($fmt $(, $arg)*);
        // SAFETY: _exit has no precondition.
        unsafe { ::libc::_exit(134) }
    }};
}
