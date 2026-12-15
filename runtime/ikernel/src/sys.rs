// SPDX-License-Identifier: GPL-3.0-or-later

//! Not a file of kernel/: the Linux arm64 ABI the C++ takes from <ucontext.h>, <asm/sigcontext.h>, <asm/hwcap.h> and
//! <errno.h>. Laid out here (not taken from the libc crate) so the signal frame's layout is the one entry.S's offsets
//! assume on every build, and so host builds (x86_64 tests) compile the same code.

use core::ffi::{c_int, c_void};
use core::mem::{offset_of, size_of};

/// stack_t (arm64).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct stack_t {
    pub ss_sp: *mut c_void,
    pub ss_flags: c_int,
    pub ss_size: usize,
}

/// mcontext_t: the kernel's struct sigcontext (arm64).
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct mcontext_t {
    pub fault_address: u64,
    pub regs: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub pstate: u64,
    /// The C header aligns __reserved to 16 (`__attribute__((__aligned__(16)))`).
    pub __pad: u64,
    pub __reserved: [u8; 4096],
}

/// ucontext_t as bionic lays it out on arm64 (sigset_t is 8 bytes, padded to 128).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ucontext_t {
    pub uc_flags: u64,
    pub uc_link: *mut ucontext_t,
    pub uc_stack: stack_t,
    pub uc_sigmask: u64,
    pub __padding: [u8; 120],
    pub uc_mcontext: mcontext_t,
}

const _: () = assert!(offset_of!(ucontext_t, uc_mcontext) == 176);
const _: () = assert!(offset_of!(mcontext_t, regs) == 8);
const _: () = assert!(offset_of!(mcontext_t, sp) == 256);
const _: () = assert!(offset_of!(mcontext_t, pc) == 264);
const _: () = assert!(offset_of!(mcontext_t, pstate) == 272);
const _: () = assert!(offset_of!(mcontext_t, __reserved) == 288);
const _: () = assert!(size_of::<ucontext_t>() == 4560);

/// struct _aarch64_ctx: the header of each record in mcontext_t::__reserved.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct _aarch64_ctx {
    pub magic: u32,
    pub size: u32,
}

pub const FPSIMD_MAGIC: u32 = 0x46508001;

/// struct fpsimd_context.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct fpsimd_context {
    pub head: _aarch64_ctx,
    pub fpsr: u32,
    pub fpcr: u32,
    pub vregs: [u128; 32],
}

const _: () = assert!(size_of::<fpsimd_context>() == 528);
const _: () = assert!(offset_of!(fpsimd_context, vregs) == 16);

/// siginfo_t's SIGSYS fields (_sigsys: _call_addr at 16, _syscall at 24), which the libc crate does not name.
///
/// # Safety
/// `si` points to a siginfo_t the kernel filled for SIGSYS.
pub unsafe fn si_syscall(si: *const libc::siginfo_t) -> c_int {
    // SAFETY: the caller's.
    unsafe { si.cast::<u8>().add(24).cast::<c_int>().read() }
}

/// # Safety
/// As si_syscall.
pub unsafe fn si_call_addr(si: *const libc::siginfo_t) -> *mut c_void {
    // SAFETY: the caller's.
    unsafe { si.cast::<u8>().add(16).cast::<*mut c_void>().read() }
}

// <asm/hwcap.h> (arm64): getauxval(AT_HWCAP) bits.
pub const HWCAP_FP: u64 = 1 << 0;
pub const HWCAP_ASIMD: u64 = 1 << 1;
pub const HWCAP_EVTSTRM: u64 = 1 << 2;
pub const HWCAP_AES: u64 = 1 << 3;
pub const HWCAP_PMULL: u64 = 1 << 4;
pub const HWCAP_SHA1: u64 = 1 << 5;
pub const HWCAP_SHA2: u64 = 1 << 6;
pub const HWCAP_CRC32: u64 = 1 << 7;
pub const HWCAP_ATOMICS: u64 = 1 << 8;
pub const HWCAP_FPHP: u64 = 1 << 9;
pub const HWCAP_ASIMDHP: u64 = 1 << 10;
pub const HWCAP_CPUID: u64 = 1 << 11;
pub const HWCAP_ASIMDRDM: u64 = 1 << 12;
pub const HWCAP_JSCVT: u64 = 1 << 13;
pub const HWCAP_FCMA: u64 = 1 << 14;
pub const HWCAP_LRCPC: u64 = 1 << 15;
pub const HWCAP_DCPOP: u64 = 1 << 16;
pub const HWCAP_SHA3: u64 = 1 << 17;
pub const HWCAP_SM3: u64 = 1 << 18;
pub const HWCAP_SM4: u64 = 1 << 19;
pub const HWCAP_ASIMDDP: u64 = 1 << 20;
pub const HWCAP_SHA512: u64 = 1 << 21;
pub const HWCAP_SVE: u64 = 1 << 22;
pub const HWCAP_ASIMDFHM: u64 = 1 << 23;
pub const HWCAP_DIT: u64 = 1 << 24;
pub const HWCAP_USCAT: u64 = 1 << 25;
pub const HWCAP_ILRCPC: u64 = 1 << 26;
pub const HWCAP_FLAGM: u64 = 1 << 27;
pub const HWCAP_SSBS: u64 = 1 << 28;
pub const HWCAP_SB: u64 = 1 << 29;
pub const HWCAP_PACA: u64 = 1 << 30;
pub const HWCAP_PACG: u64 = 1 << 31;
// getauxval(AT_HWCAP2) bits.
pub const HWCAP2_DCPODP: u64 = 1 << 0;
pub const HWCAP2_FLAGM2: u64 = 1 << 7;
pub const HWCAP2_FRINT: u64 = 1 << 8;

/// errno.
pub fn errno() -> c_int {
    // SAFETY: the C library's per-thread errno location is always valid.
    unsafe { *errno_location() }
}

pub fn set_errno(e: c_int) {
    // SAFETY: as errno().
    unsafe { *errno_location() = e }
}

#[cfg(target_os = "android")]
unsafe fn errno_location() -> *mut c_int {
    // SAFETY: bionic's __errno() has no precondition.
    unsafe { libc::__errno() }
}

#[cfg(not(target_os = "android"))]
unsafe fn errno_location() -> *mut c_int {
    // SAFETY: glibc's/musl's __errno_location() has no precondition.
    unsafe { libc::__errno_location() }
}

// <linux/futex.h>: the libc crate does not export the _PRIVATE ops on Android.
pub const FUTEX_WAIT_PRIVATE: c_int = libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG;
pub const FUTEX_WAKE_PRIVATE: c_int = libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG;

/// dup3(2), which the libc crate does not export on Android.
///
/// # Safety
/// Plain system call.
pub unsafe fn dup3(oldfd: c_int, newfd: c_int, flags: c_int) -> c_int {
    // SAFETY: the caller's.
    unsafe { libc::syscall(libc::SYS_dup3, oldfd, newfd, flags) as c_int }
}
// <linux/futex.h> PI futex word bits, not exported by the libc crate on Android.
pub const FUTEX_WAITERS: u32 = 0x80000000;
pub const FUTEX_TID_MASK: u32 = 0x3fffffff;
/// <sched.h> SCHED_OTHER (SCHED_NORMAL), not exported by the libc crate on Android.
pub const SCHED_OTHER: c_int = 0;
