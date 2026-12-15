// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/trap.h, kernel/trap.cpp (G7). Trap dispatch: every guest `svc #0x80` arrives here (SIGSYS from seccomp, or
//! the fast svc entry).
//!
//! x16 selects the call, as XNU's handle_svc does:
//!   0x80000000      platform call (x3 = code: 2 set cthread, 3 get cthread)
//!   negative        Mach trap -x16; result (kern_return_t) in x0
//!   0               indirect BSD syscall, number in x0, arguments from x1
//!   positive        BSD syscall; on error PSTATE.C is set and x0 = errno
//!
//! namespace idroid::trap spans many .cpp files; each function lives in the module of the file that defines it and is
//! re-exported here, so `trap::copy_in` works as in C++.

use core::ffi::{c_int, CStr};

use crate::log::{log_on, Log};
use crate::signals::{current_thread, guest_sigreturn, probe_tick};
use crate::{commpage, darwin, gen, proc, vm};

use crate::signals::ThreadHost;
use crate::sys::ucontext_t;

pub use crate::bsd::{bsd, reset_sync_after_fork};
#[allow(unused_imports)] // trap.h's namespace: callers may name these trap::...
pub use crate::bsd_fs::{volume_dev, volume_dev_fd};
#[allow(unused_imports)]
pub use crate::bsd_if::net_ipv4_route;
#[allow(unused_imports)]
pub use crate::bsd_lock::do_fcntl_lock;
pub use crate::bsd_misc::audit_auid_of;
#[allow(unused_imports)]
pub use crate::bsd_net::{
    necp_after_fork, necp_before_fork, necp_clofork, necp_duplicated, necp_reset, necp_route_event, necp_route_tick,
    net_fd_closed, NecpReset,
};
pub use crate::bsd_sysctl::{copy_in, copy_out};
pub use crate::codesign::entitlement;
pub use crate::mach::mach;

pub struct Ctx {
    pub uc: *mut ucontext_t,
    pub th: *mut ThreadHost,
}

impl Ctx {
    /// The guest's x0..x30 (uc_mcontext.regs).
    pub fn x(&self) -> *mut u64 {
        // SAFETY: uc is the live signal or fast-svc frame for the whole call.
        unsafe { (*self.uc).uc_mcontext.regs.as_mut_ptr() }
    }
}

/// A BSD result: err == 0 -> v0 (and v1 for the calls that return two values).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Sys {
    pub err: c_int,
    pub v0: u64,
    pub v1: u64,
}

impl Sys {
    /// Sys::ok(v) (C++'s v1 default 0).
    pub const fn ok(v: u64) -> Sys {
        Sys { err: 0, v0: v, v1: 0 }
    }
    /// Sys::ok(v, v1).
    pub const fn ok2(v: u64, v1: u64) -> Sys {
        Sys { err: 0, v0: v, v1 }
    }
    pub const fn fail(e: c_int) -> Sys {
        Sys { err: e, v0: 0, v1: 0 }
    }
}

/// The guest's return addresses: lr, then the frame-pointer chain (frames are in guest
/// memory, which is this process's memory).
fn log_frames(tid: c_int, uc: *const ucontext_t) {
    let mut buf = [0u8; 1024];
    let cap = buf.len();
    // SAFETY: uc is the live frame; snprintf writes within the stated sizes; the frame records are checked to lie in
    // the guest range before they are read.
    unsafe {
        let m = &(*uc).uc_mcontext;
        let mut n =
            libc::snprintf(buf.as_mut_ptr().cast(), cap, c"[%d]   from %#llx lr %#llx".as_ptr(), tid, m.pc, m.regs[30]);
        let mut fp = m.regs[29];
        let mut i = 0;
        while i < 24 && (fp & 7) == 0 && vm::range_in_guest(fp, 16) {
            let f = core::ptr::read_unaligned(fp as *const [u64; 2]);
            if f[1] == 0 {
                break;
            }
            n += libc::snprintf(
                buf.as_mut_ptr().add(n as usize).cast(),
                cap - n as usize,
                c" %#llx".as_ptr(),
                f[1] & 0xffffffffff,
            );
            if n >= cap as c_int - 24 || f[0] <= fp {
                break;
            }
            fp = f[0];
            i += 1;
        }
    }
    logf!("%s", buf.as_ptr());
}

pub fn bsd_name(n: c_int) -> &'static CStr {
    if n >= 0 && (n as usize) < gen::kBsd.len() {
        if let Some(name) = gen::kBsd[n as usize].name {
            return name;
        }
    }
    c"?"
}

pub fn mach_name(n: c_int) -> &'static CStr {
    if n >= 0 && (n as usize) < gen::kMach.len() {
        if let Some(name) = gen::kMach[n as usize].name {
            return name;
        }
    }
    c"?"
}

pub fn dispatch(uc: *mut ucontext_t) {
    // Probes go in once the program is past its start (dyld maps over the cache's pages).
    probe_tick();
    let mut c = Ctx { uc, th: current_thread() };
    let x = c.x();
    // SAFETY: x points at the live frame's 31 registers; th is null or this thread's block.
    unsafe {
        let x = core::slice::from_raw_parts_mut(x, 31);
        let tid = if c.th.is_null() { 0 } else { (*c.th).host_tid };
        let num = x[16];
        // The ARM time traps use a 32-bit call number in w16. The guest never sleeps.
        // XNU osfmk/mach/arm/traps.h: MACH_ARM_TRAP_ABSTIME and MACH_ARM_TRAP_CONTTIME.
        const kArmAbsTime: i32 = -3;
        const kArmContTime: i32 = -4;
        if num as i32 == kArmAbsTime || num as i32 == kArmContTime {
            x[0] = commpage::absolute_time();
            return;
        }
        if num == 0x80000000 {
            // platform call
            match x[3] as u32 {
                2 => {
                    // set cthread: the guest's TPIDRRO_EL0, which its code reads from x18
                    if !c.th.is_null() {
                        (*c.th).tsd = x[0];
                    }
                    x[18] = x[0];
                }
                3 => {
                    x[0] = if c.th.is_null() { x[18] } else { (*c.th).tsd };
                }
                _ => {
                    ilog!(kMissing, "platform call %llu", x[3]);
                }
            }
            return;
        }
        if (num as i64) < 0 {
            let n = (-(num as i64)) as c_int;
            let mut a = [0u64; 9];
            a.copy_from_slice(&x[..9]);
            ilog!(
                kEnter,
                "[%d] > mach %s(%#llx, %#llx, %#llx, %#llx, %#llx, %#llx)",
                tid,
                mach_name(n).as_ptr(),
                x[0],
                x[1],
                x[2],
                x[3],
                x[4],
                x[5]
            );
            if log_on(Log::kTrap) && log_on(Log::kCaller) {
                log_frames(tid, uc);
            }
            let kr = mach(&mut c, n, &a);
            ilog!(
                kTrap,
                "[%d] mach %s(%#llx, %#llx, %#llx, %#llx) = %#llx",
                tid,
                mach_name(n).as_ptr(),
                a[0],
                a[1],
                a[2],
                a[3],
                kr
            );
            let x = core::slice::from_raw_parts_mut(c.x(), 31);
            x[0] = kr;
            return;
        }
        let mut n = num as c_int;
        let orig_x0 = x[0];
        let orig_x16 = x[16];
        let orig_pstate = (*uc).uc_mcontext.pstate;
        let mut a = [0u64; 9];
        if n == 0 {
            n = x[0] as c_int;
            a[..8].copy_from_slice(&x[1..9]);
            a[8] = 0;
        } else {
            a.copy_from_slice(&x[..9]);
        }
        ilog!(kEnter, "[%d] > %s(%#llx, %#llx, %#llx, %#llx)", tid, bsd_name(n).as_ptr(), a[0], a[1], a[2], a[3]);
        if log_on(Log::kTrap) && log_on(Log::kCaller) {
            log_frames(tid, uc);
        }
        if n == gen::B_sigreturn {
            let mut err: c_int = 0;
            if guest_sigreturn(c.th, uc, a[0], a[1] as c_int, &mut err) {
                ilog!(kTrap, "[%d] sigreturn(%#llx, %#llx) -> pc %#llx", tid, a[0], a[1], (*uc).uc_mcontext.pc);
                return;
            }
            const kCarry: u64 = 1 << 29;
            let x = core::slice::from_raw_parts_mut(c.x(), 31);
            if err != 0 {
                x[0] = err as u64;
                (*uc).uc_mcontext.pstate |= kCarry;
            } else {
                x[0] = 0;
                x[1] = 0;
                (*uc).uc_mcontext.pstate &= !kCarry;
            }
            return;
        }
        let r = bsd(&mut c, n, &a);
        ilog!(
            kTrap,
            "[%d] %s(%#llx, %#llx, %#llx, %#llx) = %s%#llx",
            tid,
            bsd_name(n).as_ptr(),
            a[0],
            a[1],
            a[2],
            a[3],
            if r.err != 0 { c"errno ".as_ptr() } else { c"".as_ptr() },
            if r.err != 0 { r.err as u64 } else { r.v0 }
        );
        const kCarry: u64 = 1 << 29;
        let x = core::slice::from_raw_parts_mut(c.x(), 31);
        if r.err != 0 {
            if r.err == darwin::EINTR_ && !c.th.is_null() {
                match n {
                    gen::B_read
                    | gen::B_read_nocancel
                    | gen::B_write
                    | gen::B_write_nocancel
                    | gen::B_pread
                    | gen::B_pread_nocancel
                    | gen::B_pwrite
                    | gen::B_pwrite_nocancel
                    | gen::B_readv
                    | gen::B_readv_nocancel
                    | gen::B_writev
                    | gen::B_writev_nocancel
                    | gen::B_wait4
                    | gen::B_wait4_nocancel
                    | gen::B_accept
                    | gen::B_accept_nocancel
                    | gen::B_recvfrom
                    | gen::B_recvfrom_nocancel
                    | gen::B_recvmsg
                    | gen::B_recvmsg_nocancel
                    | gen::B_sendto
                    | gen::B_sendto_nocancel
                    | gen::B_sendmsg
                    | gen::B_sendmsg_nocancel
                    | gen::B_flock => {
                        (*c.th).restart_pc = (*uc).uc_mcontext.pc - 4;
                        (*c.th).restart_x0 = orig_x0;
                        (*c.th).restart_x16 = orig_x16;
                        (*c.th).restart_pstate = orig_pstate;
                        (*c.th).can_restart = 1;
                    }
                    _ => {}
                }
            }
            x[0] = r.err as u64;
            (*uc).uc_mcontext.pstate |= kCarry;
        } else {
            x[0] = r.v0;
            x[1] = r.v1;
            (*uc).uc_mcontext.pstate &= !kCarry;
        }
    }
}

pub fn guest_crashed(sig: c_int) -> ! {
    logf!("ikernel: guest process ends on signal %d", sig);
    proc::on_exit(proc::linux_signal_to_darwin(sig));
    // SAFETY: plain libc calls; the parent's wait sees the signal.
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
        libc::_exit(128 + sig)
    }
}
