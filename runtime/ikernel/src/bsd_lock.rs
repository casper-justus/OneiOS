// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/bsd_lock.h, kernel/bsd_lock.cpp (G1): fcntl's advisory record locks (namespace idroid::trap).
//!
//! Darwin and the host have the same lock model - a lock belongs to the process for the plain commands and to the
//! open file description for the F_OFD_* ones - so each command is the host's fcntl with Darwin's struct flock
//! converted. Only the owner pid a query reports is the guest's to say.

use core::ffi::c_int;
use core::mem::size_of;

use crate::darwin as d;
use crate::proc;
use crate::sys::errno;
use crate::trap::Sys;
use crate::vm;

// <fcntl.h>: on a 64-bit host the *64 commands are the plain ones (F_GETLK64 == F_GETLK).
const F_GETLK64: c_int = libc::F_GETLK;
const F_SETLK64: c_int = libc::F_SETLK;
const F_SETLKW64: c_int = libc::F_SETLKW;
const F_OFD_GETLK: c_int = 36;
const F_OFD_SETLK: c_int = 37;
const F_OFD_SETLKW: c_int = 38;

/// Darwin's struct flock: start, len, pid, type (1 read, 2 unlock, 3 write), whence.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DFlock {
    start: i64,
    len: i64,
    pid: i32,
    type_: i16,
    whence: i16,
}
const _: () = assert!(size_of::<DFlock>() == 24);

/// struct flocktimeout's timespec, after the flock.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DTimespec {
    sec: i64,
    nsec: i64,
}

fn gp<T>(addr: u64) -> *mut T {
    addr as usize as *mut T
}

/// The fcntl commands that lock: F_GETLK, F_SETLK, F_SETLKW, F_SETLKWTIMEOUT and their
/// F_OFD_* variants. arg is the guest address of Darwin's struct flock (struct
/// flocktimeout for the timed ones).
pub fn do_fcntl_lock(fd: c_int, cmd: c_int, arg: u64) -> Sys {
    let dsz = size_of::<DFlock>() as u64;
    if !vm::range_in_guest(arg, dsz) {
        return Sys::fail(d::EFAULT_);
    }
    // SAFETY: the range is in the guest's address space (checked above); the guest's memory may be unaligned.
    let mut df: DFlock = unsafe { gp::<DFlock>(arg).read_unaligned() };
    // SAFETY: flock64 is plain data.
    let mut lf: libc::flock64 = unsafe { core::mem::zeroed() };
    lf.l_type = (if df.type_ == 1 {
        libc::F_RDLCK
    } else if df.type_ == 3 {
        libc::F_WRLCK
    } else {
        libc::F_UNLCK
    }) as _;
    lf.l_whence = df.whence as _;
    lf.l_start = df.start;
    lf.l_len = df.len;
    lf.l_pid = 0;
    let mut lcmd = match cmd {
        7 => F_GETLK64,
        8 => F_SETLK64,
        9 => F_SETLKW64,
        90 => F_OFD_SETLK,
        91 => F_OFD_SETLKW,
        _ => F_OFD_GETLK,
    };
    if cmd == 10 || cmd == 93 {
        // struct flocktimeout: the flock, then a timespec. Linux has no timed lock wait:
        // try, and try again every 5 ms until the time is up.
        if !vm::range_in_guest(arg + dsz, size_of::<DTimespec>() as u64) {
            return Sys::fail(d::EFAULT_);
        }
        // SAFETY: checked above.
        let to: DTimespec = unsafe { gp::<DTimespec>(arg + dsz).read_unaligned() };
        let mut left_ms = to.sec * 1000 + to.nsec / 1000000;
        lcmd = if cmd == 10 { F_SETLK64 } else { F_OFD_SETLK };
        loop {
            // SAFETY: fcntl with a live flock64.
            if unsafe { libc::fcntl(fd, lcmd, &mut lf as *mut libc::flock64) } == 0 {
                return Sys::ok(0);
            }
            let e = errno();
            if e != libc::EAGAIN && e != libc::EACCES {
                return Sys::fail(d::err(e));
            }
            if left_ms <= 0 {
                return Sys::fail(d::ETIMEDOUT_);
            }
            // SAFETY: usleep has no precondition.
            unsafe { libc::usleep(5000) };
            left_ms -= 5;
        }
    }
    // SAFETY: fcntl with a live flock64.
    if unsafe { libc::fcntl(fd, lcmd, &mut lf as *mut libc::flock64) } != 0 {
        return Sys::fail(d::err(errno()));
    }
    if cmd == 7 || cmd == 92 {
        let t = lf.l_type as c_int;
        df.type_ = if t == libc::F_RDLCK {
            1
        } else if t == libc::F_WRLCK {
            3
        } else {
            2
        };
        df.whence = lf.l_whence as i16;
        df.start = lf.l_start;
        df.len = lf.l_len;
        // XNU reports the owner process's pid, and -1 for a lock it cannot name one for
        // (an OFD or flock lock). The host's pid is not the guest's.
        df.pid = if lf.l_pid > 0 { proc::guest_pid_of(lf.l_pid) } else { lf.l_pid };
        // SAFETY: the range was checked at the top.
        unsafe { gp::<DFlock>(arg).write_unaligned(df) };
    }
    Sys::ok(0)
}
