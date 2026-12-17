// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/signals.h, kernel/signals.cpp (G7). The guest thread's host block, the signal handlers, the seccomp filter,
//! the probes, and the C entry points entry.S calls (`idroid_thread_host_for_enter`, `idroid_fast_svc_dispatch`,
//! `idroid_signal_dispatch`). See PORTING.md "The trap path" before writing any of them.

use core::cell::Cell;
use core::ffi::{c_char, c_int, c_void, CStr};
use core::mem::{offset_of, size_of};
use core::ptr::{self, null, null_mut};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use crate::darwin as d;
use crate::global::{cbuf, Global};
use crate::ipc::ThreadPort;
use crate::lock::futex_call;
use crate::sys::{
    _aarch64_ctx, errno, fpsimd_context, mcontext_t, set_errno, ucontext_t, FPSIMD_MAGIC, FUTEX_WAIT_PRIVATE,
    FUTEX_WAKE_PRIVATE, HWCAP_PACA,
};
use crate::{commpage, isa_compat, kevent, loader, memobj, proc, trap, vm};

/// At the base of every guest thread's 256 KiB-aligned alternate signal stack.
/// [base, base + kAltStackOffset) sits below sigaltstack so signals can never overwrite
/// the fast-svc scratch/context area even during the stack switch back to guest code.
#[repr(C)]
pub struct ThreadHost {
    pub magic: u64,               // +0
    pub host_x18: u64,            // +8
    pub tsd: u64,                 // +16: guest thread pointer (TPIDRRO_EL0 as the guest sees it)
    thread_port: AtomicU32,       // +24
    pub reply_port: u32,          // +28
    pub guest_tid: u64,           // +32
    pub host_tid: i32,            // +40
    pub in_handler: i32,          // +44
    pub host_tpidr: u64,          // +48: bionic's TLS (entry.S)
    pub in_call: *mut ucontext_t, // +56: the guest's registers while the thread is in a system call, else null
    pub tmp_x15: u64,             // +64: fast-svc scratch for guest x15 (entry.S / trampoline)
    pub tmp_x16: u64,             // +72: fast-svc scratch for guest x16 (entry.S / trampoline)
    pub fast_q: [u64; 64],        // +80: saved guest q0..q31 (512 bytes), 16-byte aligned
    pub fast_uc: ucontext_t,      // +592: guest register frame for userspace fast svc
    // Mach thread_suspend from another thread of the process (thread_suspend_port): the
    // suspends outstanding, and whether the thread stands still for them, with the guest
    // registers it stands with. Futex words.
    pub suspend_count: i32,
    pub stopped: i32,
    pub stopped_uc: *mut ucontext_t,
    pub call_state: i32, // 1 in a system call, 2 once a suspender took the call's registers
    // Per-thread guest POSIX signal state (Darwin 32-bit signal masks, bit dsig-1).
    pub guest_sigmask: u32,
    pub pending_sigs: u32,
    pub sigsuspend_restore_mask: u32,
    pub sigsuspend_temp_mask: u32,
    pub has_sigsuspend_restore: u8,
    pub on_altstack: u8,
    pub _sig_pad: [u8; 2],
    pub altstack_sp: u64,
    pub altstack_size: u64,
    pub altstack_flags: i32,
    pub can_restart: u8,
    pub _altstack_pad: [u8; 3],
    pub restart_pc: u64,
    pub restart_x0: u64,
    pub restart_x16: u64,
    pub restart_pstate: u64,
    thread_port_key: AtomicU64, // appended so the assembly offsets remain unchanged
}

impl ThreadHost {
    pub const kMagic: u64 = 0x524f4944; // "DIOR"
    pub const kStackSize: u64 = 0x40000;
    pub const kAltStackOffset: u64 = 0x2000;

    // Only the owning thread reads the pair. Other threads resolve a name under
    // the IPC lock, then look for that exact object generation in live_find.
    pub(crate) fn thread_port(&self) -> ThreadPort {
        ThreadPort { name: self.thread_port.load(Ordering::Relaxed), key: self.thread_port_key.load(Ordering::Relaxed) }
    }

    pub(crate) fn set_thread_port(&self, port: ThreadPort) {
        self.thread_port.store(port.name, Ordering::Relaxed);
        self.thread_port_key.store(port.key, Ordering::Release);
    }
}

// entry.S's offsets (TH_*, MC_*).
const _: () = assert!(offset_of!(ThreadHost, magic) == 0);
const _: () = assert!(offset_of!(ThreadHost, host_x18) == 8);
const _: () = assert!(offset_of!(ThreadHost, thread_port) == 24);
const _: () = assert!(offset_of!(ThreadHost, host_tpidr) == 48);
const _: () = assert!(offset_of!(ThreadHost, tmp_x15) == 64);
const _: () = assert!(offset_of!(ThreadHost, tmp_x16) == 72);
const _: () = assert!(offset_of!(ThreadHost, fast_q) == 80);
const _: () = assert!(offset_of!(ThreadHost, fast_uc) == 592);
const _: () = assert!(offset_of!(ucontext_t, uc_mcontext) == 176);
const _: () = assert!(offset_of!(mcontext_t, regs) == 8);
const _: () = assert!(offset_of!(mcontext_t, sp) == 256);
const _: () = assert!(offset_of!(mcontext_t, pc) == 264);
const _: () = assert!(offset_of!(mcontext_t, pstate) == 272);
const _: () = assert!(size_of::<ThreadHost>() as u64 <= ThreadHost::kAltStackOffset);

/// kill -PWR PID from outside: every thread of the process logs where its guest code is
/// (the program counter and the frames' return addresses; in a system call, the call's).
/// For a system that has stopped doing something: what each thread waits in.
pub const kDumpSignal: c_int = 30; // SIGPWR, which no guest signal maps to

/// Mach thread_suspend, thread_resume and thread_get_state on a thread of this process named
/// by its thread port (in this process's space), as a garbage collector stops the world with
/// them (Boehm GC's darwin_stop_world, in Unity's IL2CPP). KERN_* results. A thread suspended
/// in guest code stands still in kSuspendSignal's handler; one in a system call stands with the
/// call's guest registers and stops where the call returns to guest code, so it never stops
/// inside the kernel holding a lock.
pub const kSuspendSignal: c_int = 63; // a real-time signal no guest signal maps to

thread_local! {
    /// Host-TLS mirror of this thread's ThreadHost so idroid_enter_guest_regs can load
    /// ThreadHost* into TPIDR_EL0 even when called from a regular host pthread stack.
    static g_tls_th: Cell<*mut ThreadHost> = const { Cell::new(null_mut()) };
}

fn tls_th() -> *mut ThreadHost {
    g_tls_th.with(|t| t.get())
}

/// A futex word of a ThreadHost as an atomic (the C++ uses __atomic builtins on the plain int).
fn word(p: *mut i32) -> &'static AtomicI32 {
    // SAFETY: p is a field of a live, 4-byte aligned ThreadHost block; blocks are never unmapped while listed.
    unsafe { AtomicI32::from_ptr(p) }
}

fn gettid_() -> i32 {
    // SAFETY: gettid has no precondition.
    unsafe { libc::gettid() }
}

fn getpid_() -> i32 {
    // SAFETY: getpid has no precondition.
    unsafe { libc::getpid() }
}

fn exe_path() -> *const c_char {
    // SAFETY: g_exe_path is set at start-up (main.rs) and only read here.
    unsafe { cbuf(&*crate::g_exe_path.get()).as_ptr() }
}

// Darwin POSIX signals that ikernel safely maps to Linux signals for guest delivery/masking.
// Fault signals (SIGILL/SIGTRAP/SIGFPE/SIGBUS/SIGSEGV/SIGSYS), uncatchable signals
// (SIGKILL/SIGSTOP), and ikernel internal signals (kDumpSignal/kSuspendSignal) are excluded.
const kDeliverableDarwinSigs: [c_int; 21] = [
    1,  // SIGHUP
    2,  // SIGINT
    3,  // SIGQUIT
    6,  // SIGABRT
    13, // SIGPIPE
    14, // SIGALRM
    15, // SIGTERM
    16, // SIGURG
    18, // SIGTSTP
    19, // SIGCONT
    20, // SIGCHLD
    21, // SIGTTIN
    22, // SIGTTOU
    23, // SIGIO
    24, // SIGXCPU
    25, // SIGXFSZ
    26, // SIGVTALRM
    27, // SIGPROF
    28, // SIGWINCH
    30, // SIGUSR1
    31, // SIGUSR2
];

fn is_deliverable_darwin_sig(dsig: c_int) -> bool {
    kDeliverableDarwinSigs.contains(&dsig)
}

fn deliverable_linux_to_darwin(lsig: c_int) -> c_int {
    if lsig == libc::SIGSYS
        || lsig == libc::SIGSEGV
        || lsig == libc::SIGBUS
        || lsig == libc::SIGILL
        || lsig == libc::SIGTRAP
        || lsig == libc::SIGFPE
        || lsig == kDumpSignal
        || lsig == kSuspendSignal
    {
        return 0;
    }
    let dsig = proc::linux_signal_to_darwin(lsig);
    if is_deliverable_darwin_sig(dsig) {
        dsig
    } else {
        0
    }
}

const kUncatchableDarwinMask: u32 = (1u32 << (9 - 1)) | (1u32 << (17 - 1));

pub fn create_host_thread(
    t: *mut libc::pthread_t,
    attr: *const libc::pthread_attr_t,
    main: extern "C" fn(*mut c_void) -> *mut c_void,
    arg: *mut c_void,
) -> c_int {
    // SAFETY: plain signal-mask and pthread calls on valid locals; t and attr are the caller's.
    unsafe {
        let mut set: libc::sigset_t = core::mem::zeroed();
        let mut old: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, kDumpSignal);
        libc::sigaddset(&mut set, kSuspendSignal);
        for dsig in kDeliverableDarwinSigs {
            let lsig = proc::darwin_signal_to_linux(dsig);
            if lsig > 0 {
                libc::sigaddset(&mut set, lsig);
            }
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
        let r = libc::pthread_create(t, attr, main, arg);
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, null_mut());
        r
    }
}

/// kDumpSignal reaches guest threads only: the signal entry finds a thread's block from its
/// alternate stack, which the kernel's own threads (timers, the panel's link) do not have.
/// The process starts with it blocked, and a thread takes it while it can run guest code.
fn dump_signal_mask(how: c_int) {
    // SAFETY: as create_host_thread.
    unsafe {
        let mut set: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, kDumpSignal);
        libc::sigaddset(&mut set, kSuspendSignal);
        libc::pthread_sigmask(how, &set, null_mut());
    }
}

/// The blocks (a thread's ThreadHost and the stack its traps run on) of threads that have
/// ended. A thread cannot unmap the stack it is ending on, so its block waits here until
/// the thread is gone and the next new thread takes it over.
#[derive(Clone, Copy)]
struct Retired {
    base: u64,
    tid: i32,
}
const kMaxRetired: usize = 256;
struct RetiredList {
    list: [Retired; kMaxRetired],
    n: usize,
}
static g_retired: Global<RetiredList> =
    Global::new(RetiredList { list: [Retired { base: 0, tid: 0 }; kMaxRetired], n: 0 });
static g_retired_lock: AtomicI32 = AtomicI32::new(0);

struct RetiredHold;
impl RetiredHold {
    fn new() -> Self {
        while g_retired_lock.swap(1, Ordering::Acquire) != 0 {
            // SAFETY: sched_yield has no precondition.
            unsafe { libc::sched_yield() };
        }
        RetiredHold
    }
}
impl Drop for RetiredHold {
    fn drop(&mut self) {
        g_retired_lock.store(0, Ordering::Release);
    }
}

fn thread_gone(tid: i32) -> bool {
    // SAFETY: tgkill with signal 0 only checks the thread exists.
    unsafe { libc::syscall(libc::SYS_tgkill, getpid_(), tid, 0) != 0 && errno() == libc::ESRCH }
}

/// A retired block whose thread is gone (0: none).
fn take_retired() -> u64 {
    let _h = RetiredHold::new();
    // SAFETY: under g_retired_lock.
    let r = unsafe { &mut *g_retired.get() };
    for i in 0..r.n {
        if thread_gone(r.list[i].tid) {
            let base = r.list[i].base;
            r.n -= 1;
            r.list[i] = r.list[r.n];
            return base;
        }
    }
    0
}

/// The threads that can run guest code, for thread_suspend_port to find by their ports.
const kMaxLive: usize = 1024;
static g_live: [AtomicPtr<ThreadHost>; kMaxLive] = [const { AtomicPtr::new(null_mut()) }; kMaxLive];

fn live_add(th: *mut ThreadHost) {
    for slot in &g_live {
        if slot.compare_exchange(null_mut(), th, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            return;
        }
    }
    // SAFETY: th is the caller's live block.
    let tid = unsafe { (*th).host_tid };
    logf!("ikernel: more than %d threads: thread_suspend will not find thread %d", kMaxLive as c_int, tid);
}

fn live_remove(th: *mut ThreadHost) {
    for slot in &g_live {
        if slot.compare_exchange(th, null_mut(), Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            return;
        }
    }
}

fn live_find(port: u32) -> *mut ThreadHost {
    let key = ThreadPort::from_name(port).key;
    if key == 0 {
        return null_mut();
    }
    for slot in &g_live {
        let th = slot.load(Ordering::Acquire);
        // SAFETY: listed blocks stay mapped (retired blocks are reused, never unmapped while listed).
        if !th.is_null() && unsafe { (*th).thread_port_key.load(Ordering::Acquire) } == key {
            return th;
        }
    }
    null_mut()
}

fn futex(w: &AtomicI32, op: c_int, val: i32, ts: *const libc::timespec) -> libc::c_long {
    futex_call(w.as_ptr().cast(), op, val, ts)
}

/// Stands still with the guest registers `uc` while the thread is suspended.
fn park(th: *mut ThreadHost, uc: *mut ucontext_t) {
    let saved = errno();
    // SAFETY: th is this thread's live block.
    unsafe {
        let stopped = word(&raw mut (*th).stopped);
        let count = word(&raw mut (*th).suspend_count);
        let stopped_uc = AtomicPtr::from_ptr(&raw mut (*th).stopped_uc);
        loop {
            stopped_uc.store(uc, Ordering::Release);
            stopped.store(1, Ordering::SeqCst);
            futex(stopped, FUTEX_WAKE_PRIVATE, i32::MAX, null());
            loop {
                let c = count.load(Ordering::SeqCst);
                if c <= 0 {
                    break;
                }
                futex(count, FUTEX_WAIT_PRIVATE, c, null());
            }
            stopped.store(0, Ordering::SeqCst);
            // A suspend between the count reaching 0 and `stopped` clearing saw the thread stopped:
            // it stays so.
            if count.load(Ordering::SeqCst) == 0 {
                break;
            }
        }
    }
    set_errno(saved);
}

// Darwin arm64 signal ABI structures (public XNU/Darwin layouts for 64-bit arm64).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DarwinSigInfo {
    signo: i32,
    err: i32,
    code: i32,
    pid: i32,
    uid: u32,
    status: i32,
    addr: u64,
    value: u64,
    band: i64,
    pad: [u64; 7],
}
const _: () = assert!(size_of::<DarwinSigInfo>() == 104);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DarwinSigAltStack {
    ss_sp: u64,
    ss_size: u64,
    ss_flags: i32,
    _pad: i32,
}
const _: () = assert!(size_of::<DarwinSigAltStack>() == 24);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DarwinUContext64 {
    uc_onstack: i32,
    uc_sigmask: u32,
    uc_stack: DarwinSigAltStack,
    uc_link: u64,
    uc_mcsize: u64,
    uc_mcontext: u64,
}
const _: () = assert!(size_of::<DarwinUContext64>() == 56);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DarwinExceptionState64 {
    far: u64,
    esr: u32,
    exception: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DarwinThreadState64 {
    x: [u64; 29],
    fp: u64,
    lr: u64,
    sp: u64,
    pc: u64,
    cpsr: u32,
    pad: u32,
}
const _: () = assert!(size_of::<DarwinThreadState64>() == 272);

#[repr(C)]
#[derive(Clone, Copy)]
struct DarwinNeonState64 {
    v: [u64; 64],
    fpsr: u32,
    fpcr: u32,
    pad: u64,
}
impl Default for DarwinNeonState64 {
    fn default() -> Self {
        Self { v: [0; 64], fpsr: 0, fpcr: 0, pad: 0 }
    }
}
const _: () = assert!(size_of::<DarwinNeonState64>() == 528);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DarwinMContext64 {
    es: DarwinExceptionState64,
    ss: DarwinThreadState64,
    ns: DarwinNeonState64,
}
const _: () = assert!(size_of::<DarwinMContext64>() == 816);

#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct DarwinSigFrame {
    si: DarwinSigInfo,
    _pad0: [u8; 8],
    uc: DarwinUContext64,
    _pad1: [u8; 8],
    mc: DarwinMContext64,
}
const _: () = assert!(offset_of!(DarwinSigFrame, uc) == 112);
const _: () = assert!(offset_of!(DarwinSigFrame, mc) == 176);
const _: () = assert!((size_of::<DarwinSigFrame>() & 15) == 0);

const kDarwinSaOnstack: i32 = 0x0001;
const kDarwinSaRestart: i32 = 0x0002;
const kDarwinSaResethand: i32 = 0x0004;
const kDarwinSaNocldstop: i32 = 0x0008;
const kDarwinSaNodefer: i32 = 0x0010;
const kDarwinSaNocldwait: i32 = 0x0020;
const kDarwinSaSiginfo: i32 = 0x0040;
const kDarwinSsOnstack: i32 = 0x0001;
const kDarwinSsDisable: i32 = 0x0004;
const kUcTrad: i32 = 1;
const kUcFlavor: i32 = 30;
const kUcSetAltStack: u32 = 0x40000000;
const kUcResetAltStack: u32 = 0x80000000;

#[derive(Clone, Copy, Default)]
struct GuestSigAction {
    handler: u64, // 0 = SIG_DFL, 1 = SIG_IGN, else user handler
    tramp: u64,   // _sigtramp address from libsystem_platform
    mask: u32,    // Darwin 32-bit sa_mask
    flags: i32,   // Darwin SA_* flags
}

const kNoGuestSigAction: GuestSigAction = GuestSigAction { handler: 0, tramp: 0, mask: 0, flags: 0 };
static g_guest_actions: Global<[GuestSigAction; 32]> = Global::new([kNoGuestSigAction; 32]);
static g_sigact_lock: AtomicI32 = AtomicI32::new(0);
static g_pending_guest_sigs: AtomicU32 = AtomicU32::new(0);
static g_sigchld_autoreap: AtomicBool = AtomicBool::new(false);
static g_sigchld_caught: AtomicBool = AtomicBool::new(false);
static g_need_reap_children: AtomicBool = AtomicBool::new(false);
static g_pending_siginfo: Global<[[u8; size_of::<libc::siginfo_t>()]; 32]> =
    Global::new([[0u8; size_of::<libc::siginfo_t>()]; 32]);
static g_pending_sender_pid: Global<[i32; 32]> = Global::new([0; 32]);

#[inline]
unsafe fn si_pid(si: *const libc::siginfo_t) -> libc::pid_t {
    // SAFETY: 64-bit Linux/Android <asm-generic/siginfo.h>: _sifields._kill._pid / _sigchld._pid is at offset 16.
    unsafe { si.cast::<u8>().add(16).cast::<libc::pid_t>().read() }
}

#[inline]
unsafe fn si_uid(si: *const libc::siginfo_t) -> u32 {
    // SAFETY: 64-bit Linux/Android <asm-generic/siginfo.h>: _sifields._kill._uid / _sigchld._uid is at offset 20.
    unsafe { si.cast::<u8>().add(20).cast::<u32>().read() }
}

#[inline]
unsafe fn si_status(si: *const libc::siginfo_t) -> c_int {
    // SAFETY: 64-bit Linux/Android <asm-generic/siginfo.h>: _sifields._sigchld._status is at offset 24.
    unsafe { si.cast::<u8>().add(24).cast::<c_int>().read() }
}

fn translate_sender_pid(lsi: *const libc::siginfo_t) -> i32 {
    if lsi.is_null() {
        return 0;
    }
    // SAFETY: lsi is a valid siginfo_t from the kernel.
    let lpid = unsafe { si_pid(lsi) };
    let gpid = if lpid > 0 { proc::guest_pid_of_signal_safe(lpid) } else { -1 };
    if gpid > 0 {
        gpid
    } else {
        lpid
    }
}

struct SigActHold;
impl SigActHold {
    fn new() -> Self {
        while g_sigact_lock.swap(1, Ordering::Acquire) != 0 {
            // SAFETY: sched_yield has no precondition.
            unsafe { libc::sched_yield() };
        }
        SigActHold
    }
}
impl Drop for SigActHold {
    fn drop(&mut self) {
        g_sigact_lock.store(0, Ordering::Release);
    }
}

fn find_fpsimd(m: &mut mcontext_t) -> *mut fpsimd_context {
    let mut p = m.__reserved.as_mut_ptr();
    // SAFETY: end is one past the end of m.__reserved.
    let end = unsafe { p.add(m.__reserved.len()) };
    // SAFETY: walking _aarch64_ctx records bounded within m.__reserved.
    unsafe {
        while (end as usize - p as usize) >= size_of::<_aarch64_ctx>() {
            let hdr = p.cast::<_aarch64_ctx>();
            let sz = (*hdr).size as usize;
            if sz < size_of::<_aarch64_ctx>() || (sz & 15) != 0 || sz > (end as usize - p as usize) {
                break;
            }
            if (*hdr).magic == FPSIMD_MAGIC && sz == size_of::<fpsimd_context>() {
                return p.cast::<fpsimd_context>();
            }
            p = p.add(sz);
        }
    }
    null_mut()
}

#[cfg(target_arch = "aarch64")]
fn read_fpsr_fpcr() -> (u32, u32) {
    let fpsr: u64;
    let fpcr: u64;
    // SAFETY: reading FPSR/FPCR on aarch64 has no memory preconditions.
    unsafe {
        core::arch::asm!("mrs {}, fpsr", out(reg) fpsr, options(nomem, nostack));
        core::arch::asm!("mrs {}, fpcr", out(reg) fpcr, options(nomem, nostack));
    }
    (fpsr as u32, fpcr as u32)
}

#[cfg(not(target_arch = "aarch64"))]
fn read_fpsr_fpcr() -> (u32, u32) {
    (0, 0)
}

fn sync_host_sigmask(dmask: u32) {
    // SAFETY: plain sigemptyset/sigaddset/pthread_sigmask on local sigset_t values.
    unsafe {
        let mut add: libc::sigset_t = core::mem::zeroed();
        let mut del: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&mut add);
        libc::sigemptyset(&mut del);
        for dsig in kDeliverableDarwinSigs {
            let lsig = proc::darwin_signal_to_linux(dsig);
            if lsig <= 0 {
                continue;
            }
            if (dmask & (1u32 << (dsig - 1))) != 0 {
                libc::sigaddset(&mut add, lsig);
            } else {
                libc::sigaddset(&mut del, lsig);
            }
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &add, null_mut());
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &del, null_mut());
    }
}

fn read_host_sigmask_darwin() -> u32 {
    // SAFETY: plain pthread_sigmask query into local sigset_t.
    unsafe {
        let mut cur: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&mut cur);
        libc::pthread_sigmask(libc::SIG_SETMASK, null(), &mut cur);
        let mut dmask = 0u32;
        for dsig in kDeliverableDarwinSigs {
            let lsig = proc::darwin_signal_to_linux(dsig);
            if lsig > 0 && libc::sigismember(&cur, lsig) == 1 {
                dmask |= 1u32 << (dsig - 1);
            }
        }
        dmask
    }
}

fn apply_darwin_mask_to_sigset(dmask: u32, set: &mut libc::sigset_t) {
    // SAFETY: sigaddset/sigdelset on a valid sigset_t.
    unsafe {
        for dsig in kDeliverableDarwinSigs {
            let lsig = proc::darwin_signal_to_linux(dsig);
            if lsig <= 0 {
                continue;
            }
            if (dmask & (1u32 << (dsig - 1))) != 0 {
                libc::sigaddset(set, lsig);
            } else {
                libc::sigdelset(set, lsig);
            }
        }
    }
}

/// Applies a Darwin 32-bit signal mask onto the 64-bit Linux arm64 `ucontext_t::uc_sigmask` word
/// (signals 1..=64 are bits `lsig - 1`, matching Linux arm64 rt_sigreturn).
fn apply_darwin_mask_to_uc_sigmask(dmask: u32, uc_mask: &mut u64) {
    for dsig in kDeliverableDarwinSigs {
        let lsig = proc::darwin_signal_to_linux(dsig);
        if lsig <= 0 || lsig > 64 {
            continue;
        }
        let bit = 1u64 << (lsig - 1);
        if (dmask & (1u32 << (dsig - 1))) != 0 {
            *uc_mask |= bit;
        } else {
            *uc_mask &= !bit;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn deliver_guest_signal_frame(
    th: *mut ThreadHost,
    uc: *mut ucontext_t,
    dsig: c_int,
    act: &GuestSigAction,
    lsi: *const libc::siginfo_t,
    sender_pid: i32,
    saved_dmask: u32,
    from_host_signal: bool,
) -> bool {
    if act.handler <= 1 || act.tramp == 0 || !vm::in_guest(act.tramp) {
        return false;
    }
    // SAFETY: uc is the live signal/fast-svc frame; th is null or this thread's live ThreadHost block.
    unsafe {
        let m = &mut (*uc).uc_mcontext;
        let frame_sp: u64;
        let mut use_alt = false;
        let frame_size = size_of::<DarwinSigFrame>() as u64;
        if (act.flags & kDarwinSaOnstack) != 0
            && !th.is_null()
            && ((*th).altstack_flags & kDarwinSsDisable) == 0
            && (*th).on_altstack == 0
            && (*th).altstack_sp != 0
            && (*th).altstack_size >= frame_size + 128
        {
            frame_sp = ((*th).altstack_sp + (*th).altstack_size - frame_size) & !15u64;
            use_alt = true;
        } else {
            if m.sp < frame_size + 128 {
                return false;
            }
            frame_sp = (m.sp - 128 - frame_size) & !15u64;
        }
        if !vm::range_in_guest(frame_sp, frame_size) {
            return false;
        }

        let mut frame = DarwinSigFrame::default();
        frame.si.signo = dsig;
        if !lsi.is_null() {
            frame.si.err = if (*lsi).si_errno != 0 { d::err((*lsi).si_errno) } else { 0 };
            frame.si.code = (*lsi).si_code;
            frame.si.pid = sender_pid;
            frame.si.uid = si_uid(lsi);
            frame.si.status = si_status(lsi);
        }
        frame.uc.uc_onstack = if !th.is_null() && (*th).on_altstack != 0 { 1 } else { 0 };
        frame.uc.uc_sigmask = saved_dmask;
        if !th.is_null() {
            frame.uc.uc_stack.ss_sp = (*th).altstack_sp;
            frame.uc.uc_stack.ss_size = (*th).altstack_size;
            frame.uc.uc_stack.ss_flags =
                (*th).altstack_flags | if (*th).on_altstack != 0 { kDarwinSsOnstack } else { 0 };
        } else {
            frame.uc.uc_stack.ss_flags = kDarwinSsDisable;
        }
        frame.uc.uc_mcsize = size_of::<DarwinMContext64>() as u64;
        frame.uc.uc_mcontext = frame_sp + offset_of!(DarwinSigFrame, mc) as u64;

        frame.mc.ss.x.copy_from_slice(&m.regs[..29]);
        frame.mc.ss.fp = m.regs[29];
        frame.mc.ss.lr = m.regs[30];
        frame.mc.ss.sp = m.sp;
        frame.mc.ss.pc = m.pc;
        frame.mc.ss.cpsr = (m.pstate & 0xffffffffu64) as u32;

        if !th.is_null() && uc == &raw mut (*th).fast_uc {
            ptr::copy_nonoverlapping((*th).fast_q.as_ptr(), frame.mc.ns.v.as_mut_ptr(), 64);
            let (fpsr, fpcr) = read_fpsr_fpcr();
            frame.mc.ns.fpsr = fpsr;
            frame.mc.ns.fpcr = fpcr;
        } else {
            let fp = find_fpsimd(m);
            if !fp.is_null() {
                ptr::copy_nonoverlapping(
                    (*fp).vregs.as_ptr().cast::<u8>(),
                    frame.mc.ns.v.as_mut_ptr().cast::<u8>(),
                    size_of_val(&frame.mc.ns.v),
                );
                frame.mc.ns.fpsr = (*fp).fpsr;
                frame.mc.ns.fpcr = (*fp).fpcr;
            }
        }

        ptr::copy_nonoverlapping((&raw const frame).cast::<u8>(), frame_sp as *mut u8, size_of::<DarwinSigFrame>());

        let mut new_dmask = saved_dmask | act.mask;
        if (act.flags & kDarwinSaNodefer) == 0 {
            new_dmask |= 1u32 << (dsig - 1);
        }
        new_dmask &= !kUncatchableDarwinMask;
        if !th.is_null() {
            (*th).guest_sigmask = new_dmask;
            if use_alt {
                (*th).on_altstack = 1;
            }
        }
        if from_host_signal {
            apply_darwin_mask_to_uc_sigmask(new_dmask, &mut (*uc).uc_sigmask);
        } else {
            sync_host_sigmask(new_dmask);
        }

        let orig_pc = m.pc;
        m.regs[0] = act.handler;
        m.regs[1] = if (act.flags & kDarwinSaSiginfo) != 0 { kUcFlavor } else { kUcTrad } as u64;
        m.regs[2] = dsig as u64;
        m.regs[3] = frame_sp + offset_of!(DarwinSigFrame, si) as u64;
        m.regs[4] = frame_sp + offset_of!(DarwinSigFrame, uc) as u64;
        m.regs[5] = 0;
        m.regs[30] = orig_pc;
        m.sp = frame_sp;
        m.pc = act.tramp;
        m.pstate &= !0xf0000000u64;
        true
    }
}

#[inline(never)]
fn deliver_pending_guest_signal(th: *mut ThreadHost, uc: *mut ucontext_t) {
    if (g_need_reap_children.load(Ordering::Acquire) && g_need_reap_children.swap(false, Ordering::AcqRel))
        || (g_sigchld_autoreap.load(Ordering::Acquire)
            && !g_sigchld_caught.load(Ordering::Acquire)
            && proc::take_child_exited())
    {
        proc::reap_auto_reaped_children();
    }
    if th.is_null() {
        return;
    }
    // SAFETY: th is this thread's live ThreadHost block; uc is the live frame.
    unsafe {
        let from_sigsuspend = (*th).has_sigsuspend_restore != 0;
        let check_mask = if from_sigsuspend { (*th).sigsuspend_temp_mask } else { (*th).guest_sigmask };
        let restore_mask = if from_sigsuspend { (*th).sigsuspend_restore_mask } else { (*th).guest_sigmask };
        let can_restart = (*th).can_restart != 0;
        (*th).can_restart = 0;

        let pend_atom = AtomicU32::from_ptr(&raw mut (*th).pending_sigs);
        let th_pend = pend_atom.load(Ordering::Acquire);
        let gl_pend = g_pending_guest_sigs.load(Ordering::Acquire);
        let avail = (th_pend | gl_pend) & !check_mask;
        if avail == 0 {
            if from_sigsuspend {
                (*th).has_sigsuspend_restore = 0;
            }
            return;
        }

        for dsig in 1..=31 {
            let bit = 1u32 << (dsig - 1);
            if (avail & bit) == 0 {
                continue;
            }
            let mut claimed = false;
            if (th_pend & bit) != 0 && (pend_atom.fetch_and(!bit, Ordering::AcqRel) & bit) != 0 {
                claimed = true;
            }
            if !claimed && (gl_pend & bit) != 0 && (g_pending_guest_sigs.fetch_and(!bit, Ordering::AcqRel) & bit) != 0 {
                claimed = true;
            }
            if !claimed {
                continue;
            }

            let act;
            {
                let _h = SigActHold::new();
                let actions = &mut *g_guest_actions.get();
                act = actions[dsig as usize];
                if act.handler > 1 && (act.flags & kDarwinSaResethand) != 0 {
                    actions[dsig as usize] = kNoGuestSigAction;
                    if dsig == 20 {
                        g_sigchld_autoreap.store(false, Ordering::Release);
                        g_sigchld_caught.store(false, Ordering::Release);
                    }
                    let lsig = proc::darwin_signal_to_linux(dsig);
                    if lsig > 0 {
                        libc::signal(lsig, libc::SIG_DFL);
                    }
                }
            }
            let si_copy =
                ptr::read_unaligned((&(*g_pending_siginfo.get())[dsig as usize]).as_ptr().cast::<libc::siginfo_t>());
            let sender_pid = (*g_pending_sender_pid.get())[dsig as usize];
            if act.handler > 1 && act.tramp != 0 {
                (*th).has_sigsuspend_restore = 0;
                if can_restart && (act.flags & kDarwinSaRestart) != 0 {
                    (*uc).uc_mcontext.pc = (*th).restart_pc;
                    (*uc).uc_mcontext.regs[0] = (*th).restart_x0;
                    (*uc).uc_mcontext.regs[16] = (*th).restart_x16;
                    (*uc).uc_mcontext.pstate = (*th).restart_pstate;
                }
                if deliver_guest_signal_frame(th, uc, dsig, &act, &si_copy, sender_pid, restore_mask, false) {
                    return;
                }
            }
        }
        if from_sigsuspend {
            (*th).has_sigsuspend_restore = 0;
        }
    }
}

/// The system call a thread is in: entered, and left (where it stops if suspended meanwhile).
/// call_state is 1 in a call, 2 once a suspender has taken the call's registers as the
/// thread's (the thread is then stopped without a signal, which would interrupt the call).
#[inline]
fn call_enter(th: *mut ThreadHost, uc: *mut ucontext_t) {
    // SAFETY: th is this thread's live block.
    unsafe {
        AtomicPtr::from_ptr(&raw mut (*th).in_call).store(uc, Ordering::Release);
        word(&raw mut (*th).call_state).store(1, Ordering::SeqCst);
    }
}

#[inline]
fn call_leave(th: *mut ThreadHost, uc: *mut ucontext_t) {
    // SAFETY: th is this thread's live block.
    unsafe {
        let was = word(&raw mut (*th).call_state).swap(0, Ordering::SeqCst);
        if was == 2 || word(&raw mut (*th).suspend_count).load(Ordering::SeqCst) > 0 {
            park(th, uc);
        }
        AtomicPtr::from_ptr(&raw mut (*th).in_call).store(null_mut(), Ordering::Release);
        // Fast path after the SEQ_CST exchange above: skip atomic RMWs and signal delivery when
        // no pending signal, autoreap state, or syscall restart/sigsuspend restore is active.
        let work = AtomicU32::from_ptr(&raw mut (*th).pending_sigs).load(Ordering::Relaxed)
            | g_pending_guest_sigs.load(Ordering::Relaxed)
            | u32::from(g_need_reap_children.load(Ordering::Relaxed))
            | u32::from(g_sigchld_autoreap.load(Ordering::Relaxed))
            | u32::from((*th).can_restart)
            | u32::from((*th).has_sigsuspend_restore);
        if work != 0 {
            deliver_pending_guest_signal(th, uc);
        }
    }
}

/// Where a system call returns to guest code: stops there while the thread is suspended.
pub fn stop_if_suspended(th: *mut ThreadHost, uc: *mut ucontext_t) {
    // SAFETY: th is this thread's live block.
    if word(unsafe { &raw mut (*th).suspend_count }).load(Ordering::SeqCst) > 0 {
        park(th, uc);
    }
}

pub fn thread_suspend_port(port: u32) -> c_int {
    let th = live_find(port);
    if th.is_null() {
        logf!("ikernel: thread_suspend: no thread of port %#x", port);
        return 4; // KERN_INVALID_ARGUMENT
    }
    if th == tls_th() {
        return 4; // suspending oneself: nothing would resume it here
    }
    // SAFETY: th is a listed live block.
    let (count, stopped, call_state, host_tid) = unsafe {
        (
            word(&raw mut (*th).suspend_count),
            word(&raw mut (*th).stopped),
            word(&raw mut (*th).call_state),
            (*th).host_tid,
        )
    };
    if count.fetch_add(1, Ordering::SeqCst) > 0 {
        return 0;
    }
    for _tries in 0..500 {
        if stopped.load(Ordering::SeqCst) != 0 {
            return 0;
        }
        match call_state.compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return 0,
            Err(2) => return 0,
            Err(_) => {}
        }
        // SAFETY: tgkill sends kSuspendSignal to the target guest thread.
        if unsafe { libc::syscall(libc::SYS_tgkill, getpid_(), host_tid, kSuspendSignal) } != 0
            && errno() == libc::ESRCH
        {
            return 0;
        }
        let ts = libc::timespec { tv_sec: 0, tv_nsec: 2 * 1000 * 1000 };
        futex(stopped, FUTEX_WAIT_PRIVATE, 0, &ts);
    }
    logf!("ikernel: thread_suspend: thread %d did not stop in a second", host_tid);
    count.fetch_sub(1, Ordering::SeqCst);
    futex(count, FUTEX_WAKE_PRIVATE, i32::MAX, null());
    5 // KERN_FAILURE
}

pub fn thread_resume_port(port: u32) -> c_int {
    let th = live_find(port);
    if th.is_null() {
        return 4;
    }
    // SAFETY: th is a listed live block.
    let count = word(unsafe { &raw mut (*th).suspend_count });
    let mut c = count.load(Ordering::SeqCst);
    loop {
        if c <= 0 {
            return 5; // KERN_FAILURE: not suspended
        }
        match count.compare_exchange(c, c - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => {
                if c == 1 {
                    futex(count, FUTEX_WAKE_PRIVATE, i32::MAX, null());
                }
                return 0;
            }
            Err(now) => c = now,
        }
    }
}

/// ARM_THREAD_STATE64 (flavor 6, 68 words) or ARM_THREAD_STATE (1, unified: 70 words) into
/// `out` (room for `*count` words); `*count` becomes the words written.
pub fn thread_get_state_port(port: u32, flavor: u32, out: *mut u32, count: &mut u32) -> c_int {
    let th = live_find(port);
    if th.is_null() {
        return 4;
    }
    const kWords: u32 = 68; // ARM_THREAD_STATE64_COUNT
    let head: u32 = if flavor == 1 { 2 } else { 0 };
    if (flavor != 6 && flavor != 1) || *count < head + kWords {
        logf!("ikernel: thread_get_state: flavor %u count %u", flavor, *count);
        return 4;
    }
    let uc: *mut ucontext_t = if th == tls_th() {
        // SAFETY: th is this thread's live block.
        unsafe { AtomicPtr::from_ptr(&raw mut (*th).in_call).load(Ordering::Acquire) }
    } else {
        // SAFETY: th is a listed live block.
        let (suspended, host_tid) =
            unsafe { (word(&raw mut (*th).suspend_count).load(Ordering::SeqCst), (*th).host_tid) };
        if suspended <= 0 {
            logf!("ikernel: thread_get_state of thread %d, which is not suspended", host_tid);
            return 5;
        }
        // SAFETY: th is a listed live block.
        unsafe {
            if word(&raw mut (*th).stopped).load(Ordering::SeqCst) != 0 {
                AtomicPtr::from_ptr(&raw mut (*th).stopped_uc).load(Ordering::Acquire)
            } else {
                AtomicPtr::from_ptr(&raw mut (*th).in_call).load(Ordering::Acquire)
            }
        }
    };
    if uc.is_null() {
        return 5;
    }
    // SAFETY: uc is the stopped or in-call frame; out has room for *count words (the caller's contract).
    unsafe {
        let m = &(*uc).uc_mcontext;
        // arm_thread_state64: x0..x28, fp, lr, sp, pc, cpsr, flags (NO_PTRAUTH: plain pointers)
        let mut st = [0u64; 34];
        st[..29].copy_from_slice(&m.regs[..29]);
        st[29] = m.regs[29];
        st[30] = m.regs[30];
        st[31] = m.sp;
        st[32] = m.pc;
        st[33] = u64::from(m.pstate as u32) | (1u64 << 32);
        if head != 0 {
            *out = 6; // ARM_THREAD_STATE64
            *out.add(1) = kWords;
        }
        core::ptr::copy_nonoverlapping(st.as_ptr().cast::<u8>(), out.add(head as usize).cast::<u8>(), size_of_val(&st));
    }
    *count = head + kWords;
    0
}

/// The calling thread is about to end (pthread_exit follows): its block may be reused once
/// it is gone.
pub fn thread_retire() {
    let th = current_thread();
    if th.is_null() {
        return;
    }
    dump_signal_mask(libc::SIG_BLOCK);
    live_remove(th);
    let _h = RetiredHold::new();
    // SAFETY: under g_retired_lock.
    let r = unsafe { &mut *g_retired.get() };
    if r.n == kMaxRetired {
        // Full: give back the ones whose threads are gone.
        let mut i = 0;
        while i < r.n {
            if thread_gone(r.list[i].tid) {
                // SAFETY: the block's thread is gone; nothing uses its stack.
                unsafe { libc::munmap(r.list[i].base as *mut c_void, ThreadHost::kStackSize as usize) };
                r.n -= 1;
                r.list[i] = r.list[r.n];
            } else {
                i += 1;
            }
        }
    }
    if r.n < kMaxRetired {
        r.list[r.n] = Retired { base: th as u64, tid: gettid_() };
        r.n += 1;
    }
}

/// In a forked child.
pub fn threads_retired_reset() {
    // After fork: the list's lock may have been held by a thread that is not here. The
    // blocks listed are threads' of the parent, gone here: the next new threads take them.
    g_retired_lock.store(0, Ordering::SeqCst);
    // The threads of the parent but this one are not here.
    let me = tls_th();
    for slot in &g_live {
        if slot.load(Ordering::SeqCst) != me {
            slot.store(null_mut(), Ordering::SeqCst);
        }
    }
}

#[cfg(target_arch = "aarch64")]
fn host_x18_tpidr() -> (u64, u64) {
    let x18: u64;
    let tpidr: u64;
    // SAFETY: reads two registers.
    unsafe {
        core::arch::asm!("mov {}, x18", out(reg) x18, options(nomem, nostack, preserves_flags));
        core::arch::asm!("mrs {}, tpidr_el0", out(reg) tpidr, options(nomem, nostack, preserves_flags));
    }
    (x18, tpidr)
}
#[cfg(not(target_arch = "aarch64"))]
fn host_x18_tpidr() -> (u64, u64) {
    (0, 0)
}

/// Sets up the calling host thread to run guest code: alternate stack with its
/// ThreadHost, pointer-authentication keys off. Returns the block.
pub fn thread_prepare() -> *mut ThreadHost {
    // 256 KiB, aligned to its size so the handler finds the block from sp.
    const kSize: u64 = ThreadHost::kStackSize;
    let mut base = take_retired();
    if base == 0 {
        // SAFETY: fresh anonymous mapping trimmed to one 256 KiB-aligned block.
        let raw = unsafe {
            libc::mmap(
                null_mut(),
                (2 * kSize) as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            fatal!("alt stack");
        }
        let raw = raw as u64;
        base = (raw + kSize - 1) & !(kSize - 1);
        // SAFETY: trimming the unaligned prefix and suffix of our fresh 2*kSize mapping.
        unsafe {
            if base > raw {
                libc::munmap(raw as *mut c_void, (base - raw) as usize);
            }
            let end = raw + 2 * kSize;
            if end > base + kSize {
                libc::munmap((base + kSize) as *mut c_void, (end - base - kSize) as usize);
            }
        }
    }
    let th = base as *mut ThreadHost;
    let (x18, tpidr) = host_x18_tpidr();
    // SAFETY: the block is freshly mapped or retired and belongs exclusively to this thread now.
    unsafe {
        core::ptr::write_bytes(th.cast::<u8>(), 0, offset_of!(ThreadHost, fast_q));
        (*th).thread_port_key.store(0, Ordering::Relaxed);
        (*th).fast_uc.uc_mcontext.fault_address = 0;
        (*th).magic = ThreadHost::kMagic;
        (*th).host_x18 = x18;
        (*th).host_tpidr = tpidr;
        (*th).host_tid = gettid_();
        (*th).suspend_count = 0;
        (*th).stopped = 0;
        (*th).stopped_uc = null_mut();
        (*th).call_state = 0;
        (*th).pending_sigs = 0;
        (*th).sigsuspend_restore_mask = 0;
        (*th).sigsuspend_temp_mask = 0;
        (*th).has_sigsuspend_restore = 0;
        (*th).on_altstack = 0;
        (*th).altstack_sp = 0;
        (*th).altstack_size = 0;
        (*th).altstack_flags = kDarwinSsDisable;
        (*th).can_restart = 0;
    }
    g_tls_th.with(|t| t.set(th));
    live_add(th);
    // SAFETY: sigaltstack points to the upper portion of our owned 256 KiB block.
    let alt_ok = unsafe {
        let mut ss: libc::stack_t = core::mem::zeroed();
        ss.ss_sp = (base + ThreadHost::kAltStackOffset) as *mut c_void;
        ss.ss_size = (kSize - ThreadHost::kAltStackOffset) as usize;
        libc::sigaltstack(&ss, null_mut()) == 0
    };
    if !alt_ok {
        fatal!("sigaltstack");
    }
    dump_signal_mask(libc::SIG_UNBLOCK);
    // SAFETY: th is this thread's live block.
    unsafe {
        if (*th).host_tid == getpid_() {
            (*th).guest_sigmask = read_host_sigmask_darwin();
        } else {
            // Non-leader threads inherit the creator's mask in host_thread_main (threads.cpp).
            (*th).guest_sigmask = 0;
        }
    }
    // Apple's code signs pointers; with the address keys off every PAC* leaves the
    // pointer as it is and every AUT* passes, as the preprocessed cache expects.
    // A processor without PAuth has no keys (its PAC instructions trap: isa_compat.cpp); one
    // with them cannot run the cache with its keys on, which needs the key-control prctl
    // (Linux 5.13, or a backport such as Android 5.10 GKI) to turn off.
    // SAFETY: prctl and getauxval have no memory preconditions.
    let pac_fail = unsafe {
        libc::prctl(
            60, // PR_PAC_SET_ENABLED_KEYS
            0xf as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        ) != 0
            && (libc::getauxval(libc::AT_HWCAP) as u64 & HWCAP_PACA) != 0
    };
    if pac_fail {
        fatal!(
            "the processor has pointer authentication, and its keys cannot be turned off (PR_PAC_SET_ENABLED_KEYS needs Linux 5.13 or later, or a kernel with the backport)"
        );
    }
    th
}

/// Valid inside the signal handler (null on a thread that runs no guest code).
#[inline(never)]
pub fn current_thread() -> *mut ThreadHost {
    let probe = 0u8;
    let sp = core::hint::black_box(&probe) as *const u8 as u64;
    let th = (sp & !(ThreadHost::kStackSize - 1)) as *mut ThreadHost;
    // SAFETY: the C++ contract: called on a guest thread's alternate stack or a stack whose aligned base is mapped.
    if unsafe { (*th).magic } == ThreadHost::kMagic {
        th
    } else {
        null_mut()
    }
}

/// Logs the return addresses of the guest frames from the frame record at fp outwards.
pub fn log_guest_frames(mut fp: u64) {
    // Frame-pointer walk through guest frames.
    let mut i: c_int = 0;
    while i < 32 && vm::in_guest(fp) && (fp & 7) == 0 {
        // SAFETY: fp is an aligned guest address (guest memory is this process's).
        let (next, ret) = unsafe { (*(fp as *const u64), *((fp + 8) as *const u64)) };
        logf!("  frame %2d %#llx", i, ret & 0x0000007FFFFFFFFF);
        if next <= fp {
            break;
        }
        fp = next;
        i += 1;
    }
}

/// Reads guest memory that may not be mapped: false where any of it is not.
fn read_guest(addr: u64, out: *mut c_void, n: usize) -> bool {
    let local = libc::iovec { iov_base: out, iov_len: n };
    let remote = libc::iovec { iov_base: addr as *mut c_void, iov_len: n };
    // SAFETY: process_vm_readv on our own process checks the remote range; out holds n bytes.
    unsafe {
        libc::process_vm_readv(libc::syscall(libc::SYS_getpid) as libc::pid_t, &local, 1, &remote, 1, 0) == n as isize
    }
}

/// A C string of the guest's, for the log: up to cap - 1 bytes, as far as it can be read.
fn read_guest_string(addr: u64, out: &mut [u8]) {
    let cap = out.len();
    if cap == 0 {
        return;
    }
    let mut n = 0usize;
    while n + 1 < cap {
        // To the end of the page, so that a string that ends before unmapped memory is read.
        let cur = addr.wrapping_add(n as u64);
        let want = (cap - 1 - n).min((vm::kPage - cur % vm::kPage) as usize);
        if !read_guest(cur, out[n..].as_mut_ptr().cast(), want) {
            break;
        }
        if let Some(z) = out[n..n + want].iter().position(|&b| b == 0) {
            n += z;
            break;
        }
        n += want;
    }
    out[n] = 0;
    for c in &mut out[..n] {
        if *c == b'\n' {
            *c = b' ';
        }
    }
}

static g_crash_cmds: Global<[u8; 1 << 16]> = Global::new([0; 1 << 16]);

/// What the process's libraries left for the crash reporter: each image of the shared cache
/// may have a __crash_info section (crashreporter_annotations_t: a version, then pointers to
/// a message, a signature, a backtrace and a second message), where abort(), assertions,
/// the Swift runtime, libdispatch and others put the reason before they stop the process.
/// On a phone the reason is in the crash log; here it is logged with the fault.
pub fn log_crash_messages() {
    // SAFETY: g_cache is set once the cache is mapped and only read here.
    let base = unsafe { (*loader::g_cache.get()).base };
    let mut images = [0u32; 2]; // imagesOffset, imagesCount
    if base == 0 || !read_guest(base + 0x1c0, images.as_mut_ptr().cast(), 8) || images[1] > 20000 {
        return;
    }
    #[repr(C)]
    #[derive(Default)]
    struct Info {
        address: u64,
        mod_time: u64,
        inode: u64,
        path_offset: u32,
        pad: u32,
    }
    const kNames: [&CStr; 5] = [c"", c"message", c"signature", c"backtrace", c"message 2"];
    // SAFETY: the crash path runs on one thread of the process at a time, as the C++ function-static buffer assumes.
    let cmds = unsafe { &mut *g_crash_cmds.get() };
    for i in 0..images[1] {
        let mut info = Info::default();
        if !read_guest(
            base + u64::from(images[0]) + u64::from(i) * size_of::<Info>() as u64,
            (&raw mut info).cast(),
            size_of::<Info>(),
        ) {
            return;
        }
        let mut mh = [0u32; 8]; // mach_header_64: magic, cputype, cpusubtype, filetype, ncmds, sizeofcmds
        if !read_guest(info.address, mh.as_mut_ptr().cast(), 32) || mh[0] != 0xfeedfacf || mh[5] > (1 << 20) {
            continue;
        }
        let size = mh[5].min(cmds.len() as u32) as usize;
        if !read_guest(info.address + 32, cmds.as_mut_ptr().cast(), size) {
            continue;
        }
        let rd = |at: usize| u32::from_le_bytes([cmds[at], cmds[at + 1], cmds[at + 2], cmds[at + 3]]);
        let mut at = 0usize;
        let mut k = 0u32;
        while k < mh[4] && at + 8 <= size {
            let cmd = rd(at);
            let len = rd(at + 4) as usize;
            if len < 8 || len > size - at {
                break;
            }
            if cmd == 0x19 && len >= 72 {
                // LC_SEGMENT_64, its sections after 72 bytes, 80 each
                let nsects = rd(at + 64);
                let mut n = 0u32;
                while n < nsects && 72 + (n as usize + 1) * 80 <= len {
                    let sect = &cmds[at + 72 + n as usize * 80..at + 72 + n as usize * 80 + 80];
                    n += 1;
                    if !sect.starts_with(b"__crash_info\0") {
                        continue;
                    }
                    let addr = u64::from_le_bytes(sect[32..40].try_into().unwrap_or([0; 8]));
                    let mut fields = [0u64; 5];
                    if !read_guest(addr, fields.as_mut_ptr().cast(), 40) {
                        continue;
                    }
                    for f in 1..5 {
                        if fields[f] == 0 {
                            continue;
                        }
                        let mut text = [0u8; 1024];
                        let mut path = [0u8; 256];
                        read_guest_string(fields[f], &mut text);
                        read_guest_string(base + u64::from(info.path_offset), &mut path);
                        let pl = cbuf(&path).to_bytes();
                        let name = match pl.iter().rposition(|&b| b == b'/') {
                            Some(s) => &path[s + 1..],
                            None => &path[..],
                        };
                        if text[0] != 0 {
                            logf!(
                                "  %s's %s: %s",
                                name.as_ptr() as *const c_char,
                                kNames[f].as_ptr(),
                                text.as_ptr() as *const c_char
                            );
                        }
                    }
                }
            }
            at += len;
            k += 1;
        }
    }
}

/// --probe: debugging breakpoints in guest code. A probe logs the registers when its
/// address is reached, up to its hit limit. The instruction is put back to run; a second
/// breakpoint on the next instruction re-arms the probe (not after a branch: one hit).
#[derive(Clone, Copy)]
struct Probe {
    addr: u64,
    orig: u32,
    next_orig: u32,
    hits_left: c_int,
    armed: bool,
    rearm_armed: bool,
    reg: c_int, // -1, or: also log the 8 bytes at x[reg] + off
    off: i64,
    off2: i64, // INT64_MIN, or: and the 8 bytes at that value + off2
}
const kNoProbe: Probe = Probe {
    addr: 0,
    orig: 0,
    next_orig: 0,
    hits_left: 0,
    armed: false,
    rearm_armed: false,
    reg: -1,
    off: 0,
    off2: i64::MIN,
};
struct Probes {
    p: [Probe; 64],
    n: usize,
}
static g_probes: Global<Probes> = Global::new(Probes { p: [kNoProbe; 64], n: 0 });
const kProbeBrk: u32 = 0xD420FA00; // brk #0x7d0
const kRearmBrk: u32 = 0xD420FA20; // brk #0x7d1

fn poke(addr: u64, insn: u32) -> bool {
    vm::write_code(addr, (&raw const insn).cast(), 4)
}

fn is_branch(i: u32) -> bool {
    (i & 0x7C000000) == 0x14000000 // b, bl
        || (i & 0xFF000010) == 0x54000000 // b.cond
        || (i & 0x7E000000) == 0x34000000 // cbz, cbnz
        || (i & 0x7E000000) == 0x36000000 // tbz, tbnz
        || (i & 0xFE000000) == 0xD6000000 // br, blr, ret (and the authenticated forms)
}

fn probe_hit(uc: *mut ucontext_t) -> bool {
    // SAFETY: uc is the live signal frame; the probe table is the C++ global, set before the probes are armed.
    let (m, probes) = unsafe { (&(*uc).uc_mcontext, &mut *g_probes.get()) };
    for k in 0..probes.n {
        let p = &mut probes.p[k];
        if m.pc == p.addr && p.armed {
            logf!(
                "probe %#llx tid %d: x0 %#llx x1 %#llx x2 %#llx x3 %#llx x8 %#llx x9 %#llx x19 %#llx x20 %#llx lr %#llx",
                p.addr,
                gettid_(),
                m.regs[0],
                m.regs[1],
                m.regs[2],
                m.regs[3],
                m.regs[8],
                m.regs[9],
                m.regs[19],
                m.regs[20],
                m.regs[30]
            );
            if p.reg >= 0 {
                let a = m.regs[p.reg as usize].wrapping_add(p.off as u64);
                let mut v: u64 = 0;
                let mut v2: u64 = 0;
                if vm::range_in_guest(a, 8) {
                    // SAFETY: checked in_guest range.
                    v = unsafe { core::ptr::read_unaligned(a as *const u64) };
                }
                if p.off2 != i64::MIN && vm::range_in_guest(v.wrapping_add(p.off2 as u64), 8) {
                    // SAFETY: checked in_guest range.
                    v2 = unsafe { core::ptr::read_unaligned(v.wrapping_add(p.off2 as u64) as *const u64) };
                }
                logf!(
                    "  [x%d+%#llx] = %#llx%s%#llx",
                    p.reg,
                    p.off as u64,
                    v,
                    if p.off2 != i64::MIN { c" -> ".as_ptr() } else { c" ".as_ptr() },
                    v2
                );
            }
            poke(p.addr, p.orig);
            p.armed = false;
            p.hits_left -= 1;
            if p.hits_left > 0 && !is_branch(p.orig) {
                // SAFETY: p.addr + 4 is the next guest instruction after a non-branch at p.addr.
                p.next_orig = unsafe { core::ptr::read_unaligned((p.addr + 4) as *const u32) };
                p.rearm_armed = poke(p.addr + 4, kRearmBrk);
            }
            return true;
        }
        if m.pc == p.addr + 4 && p.rearm_armed {
            poke(p.addr + 4, p.next_orig);
            p.rearm_armed = false;
            p.armed = poke(p.addr, kProbeBrk);
            return true;
        }
    }
    false
}

fn crash_report(sig: c_int, si: *mut libc::siginfo_t, uc: *mut ucontext_t, why: &CStr) {
    // SAFETY: si and uc are the live signal's.
    let (m, si_code, si_addr) = unsafe { (&(*uc).uc_mcontext, (*si).si_code, (*si).si_addr() as u64) };
    if sig == libc::SIGTRAP || sig == libc::SIGSEGV {
        kevent::dump_recent();
    }
    logf!(
        "ikernel: guest %s (%s pid %d): signal %d code %d pc %#llx lr %#llx sp %#llx fault %#llx",
        why.as_ptr(),
        exe_path(),
        proc::self_pid(),
        sig,
        si_code,
        m.pc,
        m.regs[30],
        m.sp,
        si_addr
    );
    let mut i = 0usize;
    while i < 30 {
        logf!(
            "  x%-2d %016llx x%-2d %016llx x%-2d %016llx x%-2d %016llx",
            i as c_int,
            m.regs[i],
            (i + 1) as c_int,
            m.regs[i + 1],
            (i + 2) as c_int,
            if i + 2 < 31 { m.regs[i + 2] } else { 0 },
            (i + 3) as c_int,
            if i + 3 < 31 { m.regs[i + 3] } else { 0 }
        );
        i += 4;
    }
    log_guest_frames(m.regs[29]);
    log_crash_messages();
}

/// Apple implementation-defined system registers some cache code touches; emulated
/// here because the host CPU has none of them.
fn emulate_sysreg(uc: *mut ucontext_t) -> bool {
    // SAFETY: uc is the live signal frame; pc is guest code (mapped, it just faulted on an instruction there).
    unsafe {
        let m = &mut (*uc).uc_mcontext;
        let insn = core::ptr::read_unaligned(m.pc as *const u32);
        if (insn & 0xFFD00000) != 0xD5100000 {
            return false; // MSR/MRS (op0=2/3)
        }
        let read = insn & (1 << 21) != 0;
        let reg = (insn >> 5) & 0xFFFF;
        let rt = (insn & 31) as usize;
        let mut value: u64 = 0;
        match reg {
            0xF78D | 0xDE85 => {
                // S3_6_C15_C1_5: SPRR/TPRO permission (JIT write protect): no-op
                // S3_3_C13_C0_5: TPIDR2_EL0 (SME) when the host lacks it
            }
            0xE7D6 | 0xE7D5 => {
                // S3_4_C15_C10_6: ACNTPCT_EL0; S3_4_C15_C10_5
                value = commpage::absolute_time().wrapping_sub(*((vm::kCommpage + 0x88) as *const u64));
            }
            _ => return false,
        }
        if read && rt != 31 {
            m.regs[rt] = value;
        }
        m.pc += 4;
    }
    true
}

/// kDumpSignal. The thread the process's signal reaches sends it on to each of the others,
/// one at a time so that their lines do not mix, and then answers for itself.
fn dump_guest_threads(si: *mut libc::siginfo_t, uc: *mut ucontext_t) {
    let saved = errno();
    let self_ = gettid_();
    // SAFETY: si and uc are the live signal's; the directory read stays within buf.
    unsafe {
        if (*si).si_code == libc::SI_USER {
            let fd = libc::open(c"/proc/self/task".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
            let mut buf = [0u8; 4096];
            if fd >= 0 {
                loop {
                    let n = libc::syscall(libc::SYS_getdents64, fd, buf.as_mut_ptr(), buf.len());
                    if n <= 0 {
                        break;
                    }
                    let mut at = 0usize;
                    while at < n as usize {
                        // linux_dirent64: ino, off, reclen (u16 at 16), type, name (at 19)
                        let len = u16::from_ne_bytes([buf[at + 16], buf[at + 17]]) as usize;
                        if len == 0 {
                            break;
                        }
                        let tid = libc::atoi(buf.as_ptr().add(at + 19).cast());
                        at += len;
                        if tid <= 0 || tid == self_ {
                            continue;
                        }
                        if libc::syscall(libc::SYS_tgkill, libc::syscall(libc::SYS_getpid), tid, kDumpSignal) == 0 {
                            let ts = libc::timespec { tv_sec: 0, tv_nsec: 20 * 1000 * 1000 };
                            libc::nanosleep(&ts, null_mut());
                        }
                    }
                }
                libc::close(fd);
            }
        }
    }
    let th = current_thread();
    // SAFETY: uc is the live signal frame; th is this thread's live block if non-null.
    let g: *mut ucontext_t = unsafe {
        if vm::in_guest((*uc).uc_mcontext.pc) {
            uc
        } else if !th.is_null() {
            AtomicPtr::from_ptr(&raw mut (*th).in_call).load(Ordering::Acquire)
        } else {
            null_mut()
        }
    };
    if g.is_null() {
        logf!("ikernel: thread %d (%s pid %d): not in guest code", self_, exe_path(), proc::self_pid());
    } else {
        // SAFETY: g is either uc or this thread's active in_call frame.
        let m = unsafe { &(*g).uc_mcontext };
        logf!(
            "ikernel: thread %d (%s pid %d): %s pc %#llx lr %#llx x16 %lld x0 %#llx x1 %#llx x2 %#llx",
            self_,
            exe_path(),
            proc::self_pid(),
            if g == uc { c"running".as_ptr() } else { c"in a call".as_ptr() },
            m.pc,
            m.regs[30],
            m.regs[16] as i64,
            m.regs[0],
            m.regs[1],
            m.regs[2]
        );
        log_guest_frames(m.regs[29]);
    }
    set_errno(saved);
}

/// --probe ADDR[:HITS[:REG:OFF[:OFF2]]] (hex address and offsets): log the registers when guest code reaches ADDR (in
/// the programs --only names, or all). probes_arm() plants them once the image is mapped.
/// (C++ defaults: reg -1, off 0, off2 INT64_MIN.)
pub fn probe_add(addr: u64, hits: c_int, reg: c_int, off: i64, off2: i64) {
    // SAFETY: called while parsing the command line, before any guest thread runs.
    let probes = unsafe { &mut *g_probes.get() };
    if probes.n < 64 {
        probes.p[probes.n] =
            Probe { addr, orig: 0, next_orig: 0, hits_left: hits, armed: false, rearm_armed: false, reg, off, off2 };
        probes.n += 1;
    }
}

static g_probes_on: AtomicBool = AtomicBool::new(false);
static g_probe_traps: AtomicU32 = AtomicU32::new(0);
/// --probe-after N: arm at the program's Nth trap.
pub static g_probe_after: AtomicU32 = AtomicU32::new(2000);

pub fn probes_enable(on: bool) {
    g_probes_on.store(on, Ordering::Relaxed);
    g_probe_traps.store(0, Ordering::SeqCst); // counted from this program's start
}

/// Every trap: arms the probes at the program's 2000th.
pub fn probe_tick() {
    if g_probes_on.load(Ordering::Relaxed) {
        // SAFETY: the counts are set before guest code runs.
        let (np, nk) = unsafe { ((*g_probes.get()).n, (*g_pokes.get()).n) };
        if (np != 0 || nk != 0) && g_probe_traps.fetch_add(1, Ordering::SeqCst) == g_probe_after.load(Ordering::Relaxed)
        {
            probes_arm();
        }
    }
}

/// --poke ADDR=INSN: an instruction written over guest code (experiments before a patch
/// goes into tools/fwprep/cache.go); applied with the probes.
#[derive(Clone, Copy)]
struct Poke {
    addr: u64,
    insn: u32,
}
struct Pokes {
    p: [Poke; 16],
    n: usize,
}
static g_pokes: Global<Pokes> = Global::new(Pokes { p: [Poke { addr: 0, insn: 0 }; 16], n: 0 });

pub fn poke_add(addr: u64, insn: u32) {
    // SAFETY: called while parsing the command line, before any guest thread runs.
    let pokes = unsafe { &mut *g_pokes.get() };
    if pokes.n < 16 {
        pokes.p[pokes.n] = Poke { addr, insn };
        pokes.n += 1;
    }
}

pub fn probes_arm() {
    // SAFETY: the tables are set before guest code runs; probes_arm runs once per program.
    let (pokes, probes) = unsafe { (&*g_pokes.get(), &mut *g_probes.get()) };
    for k in 0..pokes.n {
        let ok = poke(pokes.p[k].addr, pokes.p[k].insn);
        logf!(
            "ikernel: poke %#llx = %#x: %s",
            pokes.p[k].addr,
            pokes.p[k].insn,
            if ok { c"done".as_ptr() } else { c"cannot write".as_ptr() }
        );
    }
    for k in 0..probes.n {
        let p = &mut probes.p[k];
        // SAFETY: p.addr is a mapped guest instruction address configured by --probe.
        p.orig = unsafe { core::ptr::read_unaligned(p.addr as *const u32) };
        p.armed = poke(p.addr, kProbeBrk);
        logf!(
            "ikernel: probe %#llx (%#x): %s",
            p.addr,
            p.orig,
            if p.armed { c"armed".as_ptr() } else { c"cannot write".as_ptr() }
        );
    }
}

/// Installs the signal handlers (process-wide) and the seccomp filter that traps every
/// `svc` issued from the guest range (inherited by new threads and forks).
pub fn install_signal_handlers() {
    isa_compat::init();
    // SAFETY: sigaction with a zeroed, filled-in struct; the handler is entry.S's.
    let mut sa: libc::sigaction = unsafe { core::mem::zeroed() };
    sa.sa_sigaction = signal_entry_addr();
    sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
    // SAFETY: valid local sigset_t.
    unsafe { libc::sigemptyset(&mut sa.sa_mask) };
    for s in [libc::SIGSYS, libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGTRAP, libc::SIGFPE] {
        // SAFETY: valid sigaction struct.
        if unsafe { libc::sigaction(s, &sa, null_mut()) } != 0 {
            fatal!("sigaction %d", s);
        }
    }
    sa.sa_flags |= libc::SA_RESTART;
    // SAFETY: valid sigaction struct.
    if unsafe { libc::sigaction(kDumpSignal, &sa, null_mut()) } != 0 {
        fatal!("sigaction %d", kDumpSignal);
    }
    // SAFETY: valid sigaction struct.
    if unsafe { libc::sigaction(kSuspendSignal, &sa, null_mut()) } != 0 {
        fatal!("sigaction %d", kSuspendSignal);
    }
    dump_signal_mask(libc::SIG_BLOCK);
}

/// Guest POSIX signal disposition, mask, sigsuspend, sigaltstack, and sigreturn.
pub fn guest_sigaction(dsig: c_int, nsa_addr: u64, osa_addr: u64) -> c_int {
    if !(1..=31).contains(&dsig) {
        return d::EINVAL_;
    }
    if nsa_addr != 0 && (dsig == 9 || dsig == 17) {
        return d::EINVAL_;
    }
    if osa_addr != 0 && !vm::range_in_guest(osa_addr, 16) {
        return d::EFAULT_;
    }
    if nsa_addr != 0 && !vm::range_in_guest(nsa_addr, 24) {
        return d::EFAULT_;
    }

    let mut old_act: GuestSigAction;
    let mut new_act = GuestSigAction::default();
    if nsa_addr != 0 {
        // SAFETY: nsa_addr..nsa_addr+24 was verified in_guest above.
        unsafe {
            let src = nsa_addr as *const u8;
            new_act.handler = ptr::read_unaligned(src.cast::<u64>());
            new_act.tramp = ptr::read_unaligned(src.add(8).cast::<u64>());
            new_act.mask = ptr::read_unaligned(src.add(16).cast::<u32>()) & !kUncatchableDarwinMask;
            new_act.flags = ptr::read_unaligned(src.add(20).cast::<i32>());
        }
    }

    {
        let _h = SigActHold::new();
        // SAFETY: guarded by g_sigact_lock.
        unsafe {
            let actions = &mut *g_guest_actions.get();
            old_act = actions[dsig as usize];
            if old_act.handler == 0 && is_deliverable_darwin_sig(dsig) {
                let lsig = proc::darwin_signal_to_linux(dsig);
                let mut cur: libc::sigaction = core::mem::zeroed();
                if lsig > 0 && libc::sigaction(lsig, null(), &mut cur) == 0 && cur.sa_sigaction == libc::SIG_IGN {
                    old_act.handler = 1;
                }
            }
            if nsa_addr != 0 {
                actions[dsig as usize] = new_act;
                if is_deliverable_darwin_sig(dsig) {
                    let lsig = proc::darwin_signal_to_linux(dsig);
                    if lsig > 0 {
                        let mut sa: libc::sigaction = core::mem::zeroed();
                        libc::sigemptyset(&mut sa.sa_mask);
                        if dsig == 20 {
                            // SIGCHLD
                            let autoreap = new_act.handler == 1 || (new_act.flags & kDarwinSaNocldwait) != 0;
                            let caught = new_act.handler > 1 && new_act.tramp != 0 && vm::in_guest(new_act.tramp);
                            g_sigchld_autoreap.store(autoreap, Ordering::Release);
                            g_sigchld_caught.store(caught, Ordering::Release);
                            if autoreap {
                                g_need_reap_children.store(true, Ordering::Release);
                            }
                            // Never forward SIG_IGN or SA_NOCLDWAIT on SIGCHLD to Linux: kernel auto-reaping
                            // would bypass ikernel's waitpid cleanup and leak shared Proc table slots.
                            // When SIGCHLD is not caught by the guest (SIG_DFL, SIG_IGN, or SIG_DFL|SA_NOCLDWAIT),
                            // keep Linux SIG_DFL so exiting children never interrupt blocking syscalls (read,
                            // poll, select, pselect, nanosleep, ...) with EINTR; ikernel reaps zombies internally.
                            if !caught {
                                sa.sa_sigaction = libc::SIG_DFL;
                                if (new_act.flags & kDarwinSaNocldstop) != 0 {
                                    sa.sa_flags |= libc::SA_NOCLDSTOP;
                                }
                                libc::sigaction(lsig, &sa, null_mut());
                            } else {
                                sa.sa_sigaction = signal_entry_addr();
                                sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
                                if (new_act.flags & kDarwinSaNodefer) != 0 {
                                    sa.sa_flags |= libc::SA_NODEFER;
                                }
                                if (new_act.flags & kDarwinSaNocldstop) != 0 {
                                    sa.sa_flags |= libc::SA_NOCLDSTOP;
                                }
                                apply_darwin_mask_to_sigset(new_act.mask, &mut sa.sa_mask);
                                libc::sigaction(lsig, &sa, null_mut());
                            }
                        } else if new_act.handler == 0 || new_act.handler == 1 {
                            sa.sa_sigaction = if new_act.handler == 1 { libc::SIG_IGN } else { libc::SIG_DFL };
                            libc::sigaction(lsig, &sa, null_mut());
                        } else if new_act.tramp != 0 && vm::in_guest(new_act.tramp) {
                            // Do not set Linux SA_RESTART: caught signals must interrupt blocking host
                            // syscalls so call_leave delivers the guest handler immediately; eligible
                            // syscalls with guest SA_RESTART are rewound in deliver_pending_guest_signal.
                            sa.sa_sigaction = signal_entry_addr();
                            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
                            if (new_act.flags & kDarwinSaNodefer) != 0 {
                                sa.sa_flags |= libc::SA_NODEFER;
                            }
                            apply_darwin_mask_to_sigset(new_act.mask, &mut sa.sa_mask);
                            libc::sigaction(lsig, &sa, null_mut());
                        }
                    }
                }
            }
        }
    }

    if osa_addr != 0 {
        // SAFETY: osa_addr..osa_addr+16 was verified in_guest above.
        unsafe {
            let dst = osa_addr as *mut u8;
            ptr::write_bytes(dst, 0, 16);
            ptr::write_unaligned(dst.cast::<u64>(), old_act.handler);
            ptr::write_unaligned(dst.add(8).cast::<u32>(), old_act.mask);
            ptr::write_unaligned(dst.add(12).cast::<i32>(), old_act.flags);
        }
    }
    0
}

pub fn guest_sigprocmask(th: *mut ThreadHost, how: c_int, set_addr: u64, oset_addr: u64) -> c_int {
    if oset_addr != 0 && !vm::range_in_guest(oset_addr, 4) {
        return d::EFAULT_;
    }
    if set_addr != 0 && !vm::range_in_guest(set_addr, 4) {
        return d::EFAULT_;
    }
    if set_addr != 0 && how != 1 && how != 2 && how != 3 {
        return d::EINVAL_;
    }
    // SAFETY: th is null or this thread's live ThreadHost block; addresses verified in_guest above.
    unsafe {
        let old = if !th.is_null() { (*th).guest_sigmask } else { read_host_sigmask_darwin() };
        if oset_addr != 0 {
            ptr::write_unaligned(oset_addr as *mut u32, old);
        }
        if set_addr != 0 {
            let dmask = ptr::read_unaligned(set_addr as *const u32) & !kUncatchableDarwinMask;
            let next = if how == 1 {
                // SIG_BLOCK
                old | dmask
            } else if how == 2 {
                // SIG_UNBLOCK
                old & !dmask
            } else {
                dmask
            };
            if !th.is_null() {
                (*th).guest_sigmask = next;
            }
            sync_host_sigmask(next);
        }
    }
    0
}

pub fn guest_sigsuspend(th: *mut ThreadHost, mut dmask: u32) -> c_int {
    dmask &= !kUncatchableDarwinMask;
    // SAFETY: th is null or this thread's live ThreadHost block; sigmask/sigsuspend on locals.
    unsafe {
        let old_dmask = if !th.is_null() { (*th).guest_sigmask } else { read_host_sigmask_darwin() };
        // Block all deliverable host signals before checking pending bits so a signal arriving
        // right before ::sigsuspend cannot be queued without waking the wait (lost wakeup).
        let mut all_deliv: libc::sigset_t = core::mem::zeroed();
        let mut saved_lmask: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&mut all_deliv);
        for dsig in kDeliverableDarwinSigs {
            let lsig = proc::darwin_signal_to_linux(dsig);
            if lsig > 0 {
                libc::sigaddset(&mut all_deliv, lsig);
            }
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &all_deliv, &mut saved_lmask);
        let mut lmask = saved_lmask;
        apply_darwin_mask_to_sigset(dmask, &mut lmask);

        loop {
            if (g_need_reap_children.load(Ordering::Acquire) && g_need_reap_children.swap(false, Ordering::AcqRel))
                || (g_sigchld_autoreap.load(Ordering::Acquire)
                    && !g_sigchld_caught.load(Ordering::Acquire)
                    && proc::take_child_exited())
            {
                proc::reap_auto_reaped_children();
            }
            let th_pend = if !th.is_null() {
                AtomicU32::from_ptr(&raw mut (*th).pending_sigs).load(Ordering::Acquire)
            } else {
                0
            };
            let gl_pend = g_pending_guest_sigs.load(Ordering::Acquire);
            if ((th_pend | gl_pend) & !dmask) != 0 {
                if !th.is_null() {
                    (*th).sigsuspend_restore_mask = old_dmask;
                    (*th).sigsuspend_temp_mask = dmask;
                    (*th).has_sigsuspend_restore = 1;
                }
                libc::pthread_sigmask(libc::SIG_SETMASK, &saved_lmask, null_mut());
                return d::EINTR_;
            }
            libc::sigsuspend(&lmask);
        }
    }
}

pub fn guest_sigaltstack(th: *mut ThreadHost, nss_addr: u64, oss_addr: u64) -> c_int {
    let sz = size_of::<DarwinSigAltStack>() as u64;
    if oss_addr != 0 && !vm::range_in_guest(oss_addr, sz) {
        return d::EFAULT_;
    }
    if nss_addr != 0 && !vm::range_in_guest(nss_addr, sz) {
        return d::EFAULT_;
    }
    // SAFETY: th is null or this thread's live block; addresses verified in_guest above.
    unsafe {
        if oss_addr != 0 {
            let mut oss = DarwinSigAltStack::default();
            if !th.is_null() {
                oss.ss_sp = (*th).altstack_sp;
                oss.ss_size = (*th).altstack_size;
                oss.ss_flags = (*th).altstack_flags | if (*th).on_altstack != 0 { kDarwinSsOnstack } else { 0 };
            } else {
                oss.ss_flags = kDarwinSsDisable;
            }
            ptr::write_unaligned(oss_addr as *mut DarwinSigAltStack, oss);
        }
        if nss_addr != 0 && !th.is_null() {
            if (*th).on_altstack != 0 {
                return d::EPERM_;
            }
            let nss = ptr::read_unaligned(nss_addr as *const DarwinSigAltStack);
            if (nss.ss_flags & !kDarwinSsDisable) != 0 {
                return d::EINVAL_;
            }
            if (nss.ss_flags & kDarwinSsDisable) != 0 {
                (*th).altstack_sp = 0;
                (*th).altstack_size = 0;
                (*th).altstack_flags = kDarwinSsDisable;
            } else {
                if nss.ss_size < 32768 {
                    return d::ENOMEM_;
                }
                (*th).altstack_sp = nss.ss_sp;
                (*th).altstack_size = nss.ss_size;
                (*th).altstack_flags = 0;
            }
        }
    }
    0
}

pub fn guest_sigreturn(
    th: *mut ThreadHost,
    uc: *mut ucontext_t,
    uctx_addr: u64,
    infostyle: c_int,
    err_out: &mut c_int,
) -> bool {
    *err_out = 0;
    if uctx_addr == 0 {
        let style = infostyle as u32;
        if !th.is_null() {
            // SAFETY: th is this thread's live ThreadHost block.
            unsafe {
                if style == kUcSetAltStack {
                    (*th).on_altstack = 1;
                } else if style == kUcResetAltStack {
                    (*th).on_altstack = 0;
                }
            }
        }
        return false;
    }
    if !vm::range_in_guest(uctx_addr, size_of::<DarwinUContext64>() as u64) {
        *err_out = d::EFAULT_;
        return false;
    }
    // SAFETY: uctx_addr verified in_guest above.
    let duc = unsafe { ptr::read_unaligned(uctx_addr as *const DarwinUContext64) };
    if !vm::range_in_guest(duc.uc_mcontext, size_of::<DarwinMContext64>() as u64) {
        *err_out = d::EFAULT_;
        return false;
    }
    // SAFETY: duc.uc_mcontext verified in_guest above.
    let dmc = unsafe { ptr::read_unaligned(duc.uc_mcontext as *const DarwinMContext64) };
    if !vm::in_guest(dmc.ss.pc) {
        *err_out = d::EINVAL_;
        return false;
    }

    // SAFETY: uc is the live signal/fast-svc frame; th is null or this thread's live block.
    unsafe {
        let m = &mut (*uc).uc_mcontext;
        m.regs[..29].copy_from_slice(&dmc.ss.x);
        m.regs[29] = dmc.ss.fp;
        m.regs[30] = dmc.ss.lr;
        m.sp = dmc.ss.sp;
        m.pc = dmc.ss.pc;
        m.pstate = (m.pstate & !0xf0000000u64) | (u64::from(dmc.ss.cpsr) & 0xf0000000u64);

        if !th.is_null() && uc == &raw mut (*th).fast_uc {
            ptr::copy_nonoverlapping(dmc.ns.v.as_ptr(), (*th).fast_q.as_mut_ptr(), 64);
        } else {
            let fp = find_fpsimd(m);
            if !fp.is_null() {
                ptr::copy_nonoverlapping(
                    dmc.ns.v.as_ptr().cast::<u8>(),
                    (*fp).vregs.as_mut_ptr().cast::<u8>(),
                    size_of_val(&dmc.ns.v),
                );
                (*fp).fpsr = dmc.ns.fpsr;
                (*fp).fpcr = dmc.ns.fpcr;
            }
        }

        let restored_mask = duc.uc_sigmask & !kUncatchableDarwinMask;
        if !th.is_null() {
            (*th).on_altstack = if duc.uc_onstack != 0 { 1 } else { 0 };
            (*th).guest_sigmask = restored_mask;
        }
        sync_host_sigmask(restored_mask);
    }
    true
}

pub fn guest_signal_is_caught(dsig: c_int) -> bool {
    if !(1..=31).contains(&dsig) || !is_deliverable_darwin_sig(dsig) {
        return false;
    }
    let _h = SigActHold::new();
    // SAFETY: guarded by g_sigact_lock.
    let act = unsafe { (*g_guest_actions.get())[dsig as usize] };
    act.handler > 1 && act.tramp != 0
}

pub fn guest_signal_has_pending(th: *mut ThreadHost) -> bool {
    // SAFETY: th is null or this thread's live ThreadHost block.
    let (mask, th_pend) = if !th.is_null() {
        unsafe { ((*th).guest_sigmask, AtomicU32::from_ptr(&raw mut (*th).pending_sigs).load(Ordering::Acquire)) }
    } else {
        (0, 0)
    };
    let gl_pend = g_pending_guest_sigs.load(Ordering::Acquire);
    ((th_pend | gl_pend) & !mask) != 0
}

pub fn guest_sigchld_autoreap() -> bool {
    g_sigchld_autoreap.load(Ordering::Acquire)
}

pub fn guest_signals_set_mask(th: *mut ThreadHost, mut dmask: u32) {
    dmask &= !kUncatchableDarwinMask;
    if !th.is_null() {
        // SAFETY: th is this thread's live ThreadHost block.
        unsafe { (*th).guest_sigmask = dmask };
    }
    sync_host_sigmask(dmask);
}

pub fn guest_signals_reset_default(dmask: u32) {
    let _h = SigActHold::new();
    // SAFETY: guarded by g_sigact_lock.
    unsafe {
        let actions = &mut *g_guest_actions.get();
        for dsig in kDeliverableDarwinSigs {
            if (dmask & (1u32 << (dsig - 1))) == 0 {
                continue;
            }
            actions[dsig as usize] = kNoGuestSigAction;
            if dsig == 20 {
                g_sigchld_autoreap.store(false, Ordering::Release);
                g_sigchld_caught.store(false, Ordering::Release);
            }
            let lsig = proc::darwin_signal_to_linux(dsig);
            if lsig > 0 {
                libc::signal(lsig, libc::SIG_DFL);
            }
        }
    }
}

pub fn guest_signals_on_fork(th: *mut ThreadHost) {
    g_sigact_lock.store(0, Ordering::Relaxed);
    g_pending_guest_sigs.store(0, Ordering::Relaxed);
    g_need_reap_children.store(false, Ordering::Relaxed);
    // SAFETY: single-threaded in forked child.
    unsafe {
        *g_pending_sender_pid.get() = [0; 32];
        if !th.is_null() {
            (*th).set_thread_port(ThreadPort::default());
            (*th).pending_sigs = 0;
            (*th).has_sigsuspend_restore = 0;
            (*th).can_restart = 0;
        }
    }
}

pub fn guest_signals_on_exec(th: *mut ThreadHost) {
    {
        let _h = SigActHold::new();
        // SAFETY: guarded by g_sigact_lock.
        unsafe {
            let actions = &mut *g_guest_actions.get();
            for dsig in 1..=31 {
                if actions[dsig as usize].handler > 1 {
                    actions[dsig as usize] = kNoGuestSigAction;
                    if dsig == 20 {
                        g_sigchld_autoreap.store(false, Ordering::Release);
                        g_sigchld_caught.store(false, Ordering::Release);
                    }
                    if is_deliverable_darwin_sig(dsig) {
                        let lsig = proc::darwin_signal_to_linux(dsig);
                        if lsig > 0 {
                            libc::signal(lsig, libc::SIG_DFL);
                        }
                    }
                }
            }
        }
    }
    g_pending_guest_sigs.store(0, Ordering::Relaxed);
    g_need_reap_children.store(false, Ordering::Relaxed);
    // SAFETY: single-threaded at exec.
    unsafe {
        *g_pending_sender_pid.get() = [0; 32];
        if !th.is_null() {
            (*th).set_thread_port(ThreadPort::default());
            (*th).pending_sigs = 0;
            (*th).has_sigsuspend_restore = 0;
            (*th).can_restart = 0;
            (*th).on_altstack = 0;
            (*th).altstack_sp = 0;
            (*th).altstack_size = 0;
            (*th).altstack_flags = kDarwinSsDisable;
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "android"))]
fn signal_entry_addr() -> libc::sighandler_t {
    idroid_signal_entry as *const () as usize as libc::sighandler_t
}
#[cfg(not(all(target_arch = "aarch64", target_os = "android")))]
fn signal_entry_addr() -> libc::sighandler_t {
    libc::SIG_DFL
}

/// struct sock_filter / sock_fprog (linux/filter.h).
#[repr(C)]
struct sock_filter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}
#[repr(C)]
struct sock_fprog {
    len: u16,
    filter: *const sock_filter,
}
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JGE_K: u16 = 0x05 | 0x30 | 0x00;
const BPF_RET_K: u16 = 0x06 | 0x00;
const SECCOMP_RET_TRAP: u32 = 0x00030000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff0000;
const SECCOMP_FILTER_FLAG_TSYNC: libc::c_ulong = 1;
/// offsetof(struct seccomp_data, instruction_pointer).
const kSeccompIp: u32 = 8;

pub fn install_seccomp() {
    // Trap every syscall whose pc is in [kGuestLo, kGuestHi): the guest's code.
    let f = [
        sock_filter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: kSeccompIp + 4 },
        sock_filter { code: BPF_JMP_JGE_K, jt: 0, jf: 2, k: (vm::kGuestLo >> 32) as u32 },
        sock_filter { code: BPF_JMP_JGE_K, jt: 1, jf: 0, k: (vm::kGuestHi >> 32) as u32 },
        sock_filter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_TRAP },
        sock_filter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW },
    ];
    let prog = sock_fprog { len: f.len() as u16, filter: f.as_ptr() };
    // SAFETY: prctl has no memory preconditions.
    let no_new_privs_ok = unsafe {
        libc::prctl(
            libc::PR_SET_NO_NEW_PRIVS,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        ) == 0
    };
    if !no_new_privs_ok {
        fatal!("no_new_privs");
    }
    // TSYNC: every thread of the process gets the filter.
    // SAFETY: seccomp reads prog and f, which outlive the call.
    let seccomp_ok = unsafe {
        libc::syscall(libc::SYS_seccomp, libc::SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC, &raw const prog) == 0
    };
    if !seccomp_ok {
        // SAFETY: strerror returns a NUL-terminated string.
        let err = unsafe { libc::strerror(errno()) };
        fatal!("seccomp: %s", err);
    }
}

// ---- entry.S <-> Rust ----------------------------------------------------------------------------------------------

/// Called by entry.S's idroid_enter_guest_regs before it sets TPIDR_EL0: the calling thread's block.
/// Always prefer host TLS (set in thread_prepare): calling current_thread() from a
/// regular bionic pthread stack could probe its guard page at (sp & ~(256KiB - 1)).
#[no_mangle]
pub extern "C" fn idroid_thread_host_for_enter() -> *mut ThreadHost {
    let th = tls_th();
    if !th.is_null() {
        return th;
    }
    current_thread()
}

/// Called by entry.S's idroid_fast_svc_entry on the ThreadHost's stack, with bionic's TPIDR_EL0 and x18 back.
#[no_mangle]
pub extern "C" fn idroid_fast_svc_dispatch(th: *mut ThreadHost, uc: *mut ucontext_t) {
    call_enter(th, uc);
    trap::dispatch(uc);
    call_leave(th, uc);
}

/// Called by entry.S's idroid_signal_entry (SA_SIGINFO|SA_ONSTACK handler) with the host's TPIDR_EL0 and x18.
#[no_mangle]
pub extern "C" fn idroid_signal_dispatch(sig: c_int, si: *mut libc::siginfo_t, ctx: *mut c_void) {
    let uc = ctx as *mut ucontext_t;
    // SAFETY: si and ctx are the live signal's siginfo and ucontext.
    let (pc, si_code, addr) = unsafe { ((*uc).uc_mcontext.pc, (*si).si_code, (*si).si_addr() as u64) };
    if sig == kDumpSignal {
        dump_guest_threads(si, uc);
        return;
    }
    if sig == kSuspendSignal {
        // thread_suspend_port: in guest code the thread stands here; in a call the suspender
        // takes the call's registers (call_state); elsewhere (on the way in or out of a call)
        // the suspender sends again.
        let th = current_thread();
        if !th.is_null() && vm::in_guest(pc) {
            stop_if_suspended(th, uc);
        }
        return;
    }
    let dsig = deliverable_linux_to_darwin(sig);
    if dsig != 0 {
        // Capture guest sender PID before signalling autoreap, so deferred delivery still sees
        // the child's guest PID even if automatic reaping retires its Proc slot first.
        let sender_pid = translate_sender_pid(si);
        if dsig == 20 /*SIGCHLD*/ && g_sigchld_autoreap.load(Ordering::Acquire) {
            g_need_reap_children.store(true, Ordering::Release);
        }
        let mut th = current_thread();
        if th.is_null() {
            th = tls_th();
        }
        if vm::in_guest(pc) && !th.is_null() && g_sigact_lock.swap(1, Ordering::Acquire) == 0 {
            // SAFETY: acquired g_sigact_lock.
            let act = unsafe {
                let actions = &mut *g_guest_actions.get();
                let act = actions[dsig as usize];
                if act.handler > 1 && (act.flags & kDarwinSaResethand) != 0 {
                    actions[dsig as usize] = kNoGuestSigAction;
                    if dsig == 20 {
                        g_sigchld_autoreap.store(false, Ordering::Release);
                        g_sigchld_caught.store(false, Ordering::Release);
                    }
                    libc::signal(sig, libc::SIG_DFL);
                }
                act
            };
            g_sigact_lock.store(0, Ordering::Release);
            if act.handler > 1 && act.tramp != 0 {
                // SAFETY: th is this thread's live block.
                let saved_mask = unsafe { (*th).guest_sigmask };
                if deliver_guest_signal_frame(th, uc, dsig, &act, si, sender_pid, saved_mask, true) {
                    return;
                }
            }
            return;
        }
        if dsig == 20 && g_sigchld_autoreap.load(Ordering::Acquire) && !g_sigchld_caught.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: pending siginfo/sender_pid slots indexed by 1..=31.
        unsafe {
            if !si.is_null() {
                ptr::copy_nonoverlapping(
                    si.cast::<u8>(),
                    (&mut (*g_pending_siginfo.get())[dsig as usize]).as_mut_ptr(),
                    size_of::<libc::siginfo_t>(),
                );
            }
            (*g_pending_sender_pid.get())[dsig as usize] = sender_pid;
        }
        let bit = 1u32 << (dsig - 1);
        if !th.is_null() {
            // SAFETY: th is this thread's live block.
            unsafe { AtomicU32::from_ptr(&raw mut (*th).pending_sigs).fetch_or(bit, Ordering::Release) };
        } else {
            g_pending_guest_sigs.fetch_or(bit, Ordering::Release);
        }
        return;
    }
    // A write into memory that is being made shareable: it waited, and goes again.
    if sig == libc::SIGSEGV && vm::write_held(addr) {
        return;
    }
    // Lazily realize a cross-task mach_vm_map / mach_vm_remap published into this task.
    if sig == libc::SIGSEGV && memobj::on_remote_fault(addr) {
        return;
    }
    // A write into a write-protected CoW snapshot range: restore writability and retry.
    if sig == libc::SIGSEGV && si_code == SEGV_ACCERR && pc != addr && memobj::on_write_fault(addr) {
        return;
    }
    // A fault inside idroid_guest_cas32 (unmapped or read-only guest memory): return -1.
    #[cfg(all(target_arch = "aarch64", target_os = "android"))]
    if (sig == libc::SIGSEGV || sig == libc::SIGBUS)
        && pc >= (&raw const idroid_guest_cas32_fault_lo) as u64
        && pc < (&raw const idroid_guest_cas32_fault_hi) as u64
    {
        // SAFETY: uc is the live signal frame; recover is entry.S's label.
        unsafe { (*uc).uc_mcontext.pc = (&raw const idroid_guest_cas32_recover) as u64 };
        return;
    }
    if !vm::in_guest(pc) {
        // A fault in the kernel itself: report and die with the default action.
        // SAFETY: uc is the live signal frame.
        let (lr, mut fp) = unsafe { ((*uc).uc_mcontext.regs[30], (*uc).uc_mcontext.regs[29]) };
        logf!("ikernel: host fault signal %d pc %#llx lr %#llx addr %#llx (%s)", sig, pc, lr, addr, exe_path());
        // Host frame chain (symbolize with llvm-addr2line -e build/android/ikernel).
        let mut i: c_int = 0;
        while i < 12 && fp != 0 && (fp & 7) == 0 {
            // SAFETY: walking the host stack frame chain from fp.
            let f = unsafe { core::ptr::read_unaligned(fp as *const [u64; 2]) };
            logf!("  host frame %d %#llx", i, f[1]);
            if f[0] <= fp {
                break;
            }
            fp = f[0];
            i += 1;
        }
        if si_code <= 0 {
            // Sent by kill(1): dump guest stacks of threads waiting in syscalls and recent kevents.
            for slot in &g_live {
                let lt = slot.load(Ordering::Acquire);
                if lt.is_null() {
                    continue;
                }
                // SAFETY: listed ThreadHost blocks stay mapped while listed; guc is its active in_call frame.
                let (host_tid, guc) =
                    unsafe { ((*lt).host_tid, AtomicPtr::from_ptr(&raw mut (*lt).in_call).load(Ordering::Acquire)) };
                if !guc.is_null() {
                    // SAFETY: guc is non-null from in_call.
                    let (gpc, glr, gfp) =
                        unsafe { ((*guc).uc_mcontext.pc, (*guc).uc_mcontext.regs[30], (*guc).uc_mcontext.regs[29]) };
                    if vm::in_guest(gpc) {
                        logf!("  guest tid %d pc %#llx lr %#llx", host_tid, gpc, glr);
                        log_guest_frames(gfp);
                    }
                }
            }
            kevent::dump_recent();
        }
        // SAFETY: restore default disposition before returning to re-raise the fault.
        unsafe { libc::signal(sig, libc::SIG_DFL) };
        return;
    }
    match sig {
        libc::SIGSYS => {
            let th = current_thread();
            if !th.is_null() {
                call_enter(th, uc);
            }
            trap::dispatch(uc);
            if !th.is_null() {
                call_leave(th, uc);
                // Linux rt_sigreturn restores uc_sigmask on return from SIGSYS; mirror the
                // thread's final Darwin mask so sigprocmask/sigreturn/signal delivery persist.
                // SAFETY: th and uc are live for this signal frame.
                unsafe { apply_darwin_mask_to_uc_sigmask((*th).guest_sigmask, &mut (*uc).uc_sigmask) };
            }
            return;
        }
        libc::SIGILL => {
            // SAFETY: uc is the live signal frame and pc is in guest code.
            if si_code == ILL_ILLOPC && unsafe { isa_compat::emulate(uc) } {
                return;
            }
            if emulate_sysreg(uc) {
                return;
            }
            crash_report(sig, si, uc, c"illegal instruction");
        }
        libc::SIGTRAP => {
            if probe_hit(uc) {
                return;
            }
            crash_report(sig, si, uc, c"breakpoint (brk)");
        }
        _ => crash_report(sig, si, uc, c"fault"),
    }
    trap::guest_crashed(sig);
}

/// <signal.h> si_code values.
const SEGV_ACCERR: c_int = 2;
const ILL_ILLOPC: c_int = 1;

// Exported by entry.S (aarch64-linux-android only, assembled by build.rs).
#[cfg(all(target_arch = "aarch64", target_os = "android"))]
extern "C" {
    /// regs: x0..x7, sp, pc, x18
    pub fn idroid_enter_guest_regs(regs: *const u64) -> !;
    /// Userspace fast-svc entry jumped to from rewritten svc #0x80 trampolines (entry.S).
    pub fn idroid_fast_svc_entry();
    /// The signal handler sigaction installs (entry.S): switches TPIDR_EL0 and x18, calls idroid_signal_dispatch.
    pub fn idroid_signal_entry(sig: c_int, si: *mut libc::siginfo_t, ctx: *mut c_void);
    /// Fault-contained 32-bit atomic compare-exchange on aligned guest memory (entry.S).
    /// Returns 1 on swap, 0 on mismatch (*expected updated), -1 on SIGSEGV/SIGBUS.
    pub fn idroid_guest_cas32(addr: *mut u32, expected: *mut u32, desired: u32) -> c_int;
    pub static idroid_guest_cas32_fault_lo: [u8; 0];
    pub static idroid_guest_cas32_fault_hi: [u8; 0];
    pub static idroid_guest_cas32_recover: [u8; 0];
}

// Host-build stand-ins when entry.S is not assembled (unit tests on x86_64/non-Android).
#[cfg(not(all(target_arch = "aarch64", target_os = "android")))]
pub unsafe extern "C" fn idroid_enter_guest_regs(_regs: *const u64) -> ! {
    panic!("idroid_enter_guest_regs is aarch64-linux-android only")
}

#[cfg(not(all(target_arch = "aarch64", target_os = "android")))]
pub unsafe extern "C" fn idroid_fast_svc_entry() {
    panic!("idroid_fast_svc_entry is aarch64-linux-android only")
}

#[cfg(not(all(target_arch = "aarch64", target_os = "android")))]
pub unsafe extern "C" fn idroid_guest_cas32(addr: *mut u32, expected: *mut u32, desired: u32) -> c_int {
    // SAFETY: host test fallback on aligned mapped memory.
    let exp = unsafe { *expected };
    match unsafe { AtomicU32::from_ptr(addr) }.compare_exchange(exp, desired, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => 1,
        Err(actual) => {
            unsafe { *expected = actual };
            0
        }
    }
}

// entry.S is kernel/entry.S verbatim, assembled by build.rs with the NDK clang and linked as libidroid_entry.a.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bpf_and_thread_host_layouts() {
        assert_eq!(size_of::<sock_filter>(), 8);
        assert_eq!(size_of::<sock_fprog>(), 16);
        assert_eq!(offset_of!(ThreadHost, host_x18), 8);
        assert_eq!(offset_of!(ThreadHost, host_tpidr), 48);
        assert_eq!(offset_of!(ThreadHost, tmp_x15), 64);
        assert_eq!(offset_of!(ThreadHost, tmp_x16), 72);
        assert_eq!(offset_of!(ThreadHost, fast_q), 80);
        assert_eq!(offset_of!(ThreadHost, fast_uc), 592);
        assert!(size_of::<ThreadHost>() as u64 <= ThreadHost::kAltStackOffset);
    }

    #[test]
    fn branch_decoder_matches_arm64() {
        assert!(is_branch(0x14000004)); // b +16
        assert!(is_branch(0x94000004)); // bl +16
        assert!(is_branch(0x54000040)); // b.eq +8
        assert!(is_branch(0xB4000040)); // cbz x0, +8
        assert!(is_branch(0x35000040)); // cbnz w0, +8
        assert!(is_branch(0x36000040)); // tbz w0, #0, +8
        assert!(is_branch(0xB7000040)); // tbnz x0, #32, +8
        assert!(is_branch(0xD65F03C0)); // ret
        assert!(is_branch(0xD61F0200)); // br x16
        assert!(is_branch(0xD63F0200)); // blr x16
        assert!(is_branch(0xD65F0BFF)); // retaa
        assert!(!is_branch(0xD503201F)); // nop
        assert!(!is_branch(0xD4001001)); // svc #0x80
        assert!(!is_branch(0x910003FD)); // mov x29, sp
    }

    #[test]
    fn emulate_sysreg_handles_sprr_and_tpidr2() {
        // MRS x3, S3_6_C15_C1_5 (0xD5300000 | (0xF78D << 5) | 3)
        let mrs_sprr: u32 = 0xD5300000 | (0xF78D << 5) | 3;
        // MSR S3_3_C13_C0_5, x5 (0xD5100000 | (0xDE85 << 5) | 5)
        let msr_tpidr2: u32 = 0xD5100000 | (0xDE85 << 5) | 5;
        // Unknown sysreg 0x8000
        let mrs_unknown: u32 = 0xD5300000 | (0x8000 << 5) | 1;
        let nop: u32 = 0xD503201F;

        // SAFETY: ucontext_t is POD.
        let mut uc: ucontext_t = unsafe { core::mem::zeroed() };
        uc.uc_mcontext.regs[3] = 0xdeadbeef;
        uc.uc_mcontext.pc = &raw const mrs_sprr as u64;
        assert!(emulate_sysreg(&raw mut uc));
        assert_eq!(uc.uc_mcontext.regs[3], 0);
        assert_eq!(uc.uc_mcontext.pc, (&raw const mrs_sprr as u64) + 4);

        uc.uc_mcontext.regs[5] = 0x1234;
        uc.uc_mcontext.pc = &raw const msr_tpidr2 as u64;
        assert!(emulate_sysreg(&raw mut uc));
        assert_eq!(uc.uc_mcontext.regs[5], 0x1234);
        assert_eq!(uc.uc_mcontext.pc, (&raw const msr_tpidr2 as u64) + 4);

        uc.uc_mcontext.pc = &raw const mrs_unknown as u64;
        assert!(!emulate_sysreg(&raw mut uc));
        assert_eq!(uc.uc_mcontext.pc, &raw const mrs_unknown as u64);

        uc.uc_mcontext.pc = &raw const nop as u64;
        assert!(!emulate_sysreg(&raw mut uc));
    }

    #[test]
    fn suspend_and_state_reject_unknown_port() {
        assert_eq!(thread_suspend_port(0), 4);
        assert_eq!(thread_resume_port(0), 4);
        let mut out = [0u32; 70];
        let mut count = 70u32;
        assert_eq!(thread_get_state_port(0, 6, out.as_mut_ptr(), &mut count), 4);
        assert_eq!(thread_get_state_port(0xdead, 6, out.as_mut_ptr(), &mut count), 4);
    }

    #[test]
    fn darwin_signal_abi_and_helpers() {
        assert_eq!(size_of::<DarwinSigInfo>(), 104);
        assert_eq!(size_of::<DarwinSigAltStack>(), 24);
        assert_eq!(size_of::<DarwinUContext64>(), 56);
        assert_eq!(size_of::<DarwinThreadState64>(), 272);
        assert_eq!(size_of::<DarwinNeonState64>(), 528);
        assert_eq!(size_of::<DarwinMContext64>(), 816);
        assert_eq!(offset_of!(DarwinSigFrame, uc), 112);
        assert_eq!(offset_of!(DarwinSigFrame, mc), 176);
        assert_eq!(size_of::<DarwinSigFrame>() & 15, 0);

        // Deliverable signal filtering excludes fault/uncatchable/internal signals.
        assert_eq!(deliverable_linux_to_darwin(libc::SIGSYS), 0);
        assert_eq!(deliverable_linux_to_darwin(libc::SIGSEGV), 0);
        assert_eq!(deliverable_linux_to_darwin(libc::SIGKILL), 0);
        assert_eq!(deliverable_linux_to_darwin(libc::SIGSTOP), 0);
        assert_eq!(deliverable_linux_to_darwin(kDumpSignal), 0);
        assert_eq!(deliverable_linux_to_darwin(kSuspendSignal), 0);
        assert_eq!(deliverable_linux_to_darwin(libc::SIGCHLD), 20);
        assert_eq!(deliverable_linux_to_darwin(libc::SIGUSR1), 30);
        assert_eq!(deliverable_linux_to_darwin(libc::SIGUSR2), 31);
        assert_eq!(deliverable_linux_to_darwin(libc::SIGINT), 2);

        // apply_darwin_mask_to_uc_sigmask sets/clears mapped Linux bits without touching unrelated bits.
        let mut uc_mask = 1u64 << (libc::SIGSEGV - 1);
        let dmask = (1u32 << (20 - 1)) | (1u32 << (30 - 1)); // SIGCHLD | SIGUSR1
        apply_darwin_mask_to_uc_sigmask(dmask, &mut uc_mask);
        assert_ne!(uc_mask & (1u64 << (libc::SIGSEGV - 1)), 0);
        assert_ne!(uc_mask & (1u64 << (libc::SIGCHLD - 1)), 0);
        assert_ne!(uc_mask & (1u64 << (libc::SIGUSR1 - 1)), 0);
        assert_eq!(uc_mask & (1u64 << (libc::SIGUSR2 - 1)), 0);
        apply_darwin_mask_to_uc_sigmask(0, &mut uc_mask);
        assert_ne!(uc_mask & (1u64 << (libc::SIGSEGV - 1)), 0);
        assert_eq!(uc_mask & (1u64 << (libc::SIGCHLD - 1)), 0);
        assert_eq!(uc_mask & (1u64 << (libc::SIGUSR1 - 1)), 0);

        // sigaction validation & sigreturn altstack toggle.
        assert_eq!(guest_sigaction(0, 0, 0), d::EINVAL_);
        assert_eq!(guest_sigaction(32, 0, 0), d::EINVAL_);
        assert_eq!(guest_sigaction(9, 1, 0), d::EINVAL_);
        assert_eq!(guest_sigaction(17, 1, 0), d::EINVAL_);
        assert!(!guest_signal_is_caught(0));
        assert!(!guest_signal_is_caught(9));
        assert!(!guest_signal_is_caught(32));

        // SAFETY: zeroed ThreadHost / ucontext_t for host unit testing.
        let mut th: ThreadHost = unsafe { core::mem::zeroed() };
        let mut uc: ucontext_t = unsafe { core::mem::zeroed() };
        let mut err = 0;
        assert!(!guest_sigreturn(&raw mut th, &raw mut uc, 0, kUcSetAltStack as c_int, &mut err));
        assert_eq!(err, 0);
        assert_eq!(th.on_altstack, 1);
        assert!(!guest_sigreturn(&raw mut th, &raw mut uc, 0, kUcResetAltStack as c_int, &mut err));
        assert_eq!(err, 0);
        assert_eq!(th.on_altstack, 0);

        // guest_signal_has_pending respects per-thread mask.
        th.pending_sigs = 1u32 << (30 - 1);
        th.guest_sigmask = 0;
        assert!(guest_signal_has_pending(&raw mut th));
        th.guest_sigmask = 1u32 << (30 - 1);
        assert!(!guest_signal_has_pending(&raw mut th));
        guest_signals_on_fork(&raw mut th);
        assert_eq!(th.pending_sigs, 0);
        guest_signals_on_exec(&raw mut th);
        assert_eq!(th.altstack_flags, kDarwinSsDisable);
    }
}
