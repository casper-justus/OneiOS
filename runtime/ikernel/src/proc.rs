// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/proc.h, kernel/proc.cpp (G4). Guest processes: one host process each. The process table lives in the shared
//! arena; guest pids are this kernel's own (launchd is 1), mapped to host pids.

use core::cell::{Cell, RefCell, UnsafeCell};
use core::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr};
use core::ptr::{self, addr_of, addr_of_mut, null, null_mut};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicPtr, AtomicU32, AtomicU8, Ordering};

use crate::darwin as d;
use crate::global::{cbuf, copy_cstr, find, Global};
use crate::log::{kLogFd, log_on, log_program, Log};
use crate::signals::{
    current_thread, guest_sigchld_autoreap, guest_signal_has_pending, guest_signal_is_caught, guest_signals_on_exec,
    guest_signals_on_fork, guest_signals_reset_default, guest_signals_set_mask, probes_enable, thread_prepare,
};
use crate::sys::{errno, set_errno};
use crate::trap::{Ctx, Sys};
use crate::{
    battery, commpage, gpu, hostlink, identity, iokit, iosurface, ipc, kevent, loader, mig, path, shm, threads, torch,
    trap, vm,
};

const kMaxProcs: usize = 512;

/// --guest-env KEY=VALUE: added to the environment of every program spawned or exec'd
/// (debugging: OS_ACTIVITY_DT_MODE=1 sends os_log to stderr, which the trap log shows).
pub static g_guest_env: Global<[*const c_char; 16]> = Global::new([null(); 16]);
pub static g_nguest_env: AtomicI32 = AtomicI32::new(0);
/// --refresh HZ, as the variable Core Animation reads its display's beat from (null: none):
/// added to the environment of every program.
pub static g_panel_env: AtomicPtr<c_char> = AtomicPtr::new(null_mut());

/// Default process group for launchd (pid 1).
pub const kProcessGroup: i32 = 1;

/// This process's credentials (XNU keeps them per process, across fork and exec).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Cred {
    pub ruid: u32,
    pub euid: u32,
    pub svuid: u32,
    pub rgid: u32,
    pub egid: u32,
    pub svgid: u32,
}

pub const kAuthIdNone: u32 = u32::MAX - 100; // Darwin KAUTH_UID_NONE / KAUTH_GID_NONE

/// The persona a process runs in (kNoPersona: none, or no such process): the one it was
/// spawned into, or its parent's. A process no spawn put into one is in none on the phone's
/// root, as this kernel has always answered there, and in the system persona on any other
/// (the watch's): its containermanagerd refuses a client that is in no persona. The one answer
/// for every caller, persona(2) and the task's bank voucher alike.
pub const kNoPersona: u32 = 0xffffffff;
pub const kSystemPersona: u32 = 99; // PERSONA_SYSTEM_UID

/// What sysctl's KERN_PROC_PID reports of a process, read at once (false: no such process).
/// An exited one stays in the table until its parent reaps it.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Info {
    pub comm: [u8; 17], // the executable's name (p_comm)
    pub ppid: i32,
    pub cred: Cred,
    pub exited: bool,
}

// TODO(base): move to sys.rs (siginfo_t _sigchld fields not exported as struct fields on Android libc).
const CLD_EXITED: c_int = 1;

/// # Safety
/// `si` points to a siginfo_t filled by waitid(2) for SIGCHLD.
#[inline]
unsafe fn si_pid(si: *const libc::siginfo_t) -> libc::pid_t {
    // SAFETY: 64-bit Linux/Android <asm-generic/siginfo.h>: _sifields._sigchld._pid is at offset 16.
    unsafe { si.cast::<u8>().add(16).cast::<libc::pid_t>().read() }
}

/// # Safety
/// `si` points to a siginfo_t filled by waitid(2) for SIGCHLD.
#[inline]
unsafe fn si_status(si: *const libc::siginfo_t) -> c_int {
    // SAFETY: 64-bit Linux/Android <asm-generic/siginfo.h>: _sifields._sigchld._status is at offset 24.
    unsafe { si.cast::<u8>().add(24).cast::<c_int>().read() }
}

#[cfg(target_arch = "aarch64")]
fn enter_guest(r: &threads::GuestRegs) -> ! {
    // SAFETY: entry.S's entry with x0..x7, sp, pc, x18 laid out as GuestRegs.
    unsafe { crate::signals::idroid_enter_guest_regs(r.x.as_ptr()) }
}

#[cfg(not(target_arch = "aarch64"))]
fn enter_guest(r: &threads::GuestRegs) -> ! {
    let _ = r;
    panic!("guest code runs on aarch64 only")
}

fn fork_guest() -> libc::pid_t {
    // AIO submission can check a descriptor under the torch lock. Acquire
    // the queue first here too, before taking the per-driver fork locks.
    let aio = crate::bsd_aio::before_fork();
    battery::before_fork();
    crate::baseband::before_fork();
    crate::brightness::before_fork();
    hostlink::battery_before_fork();
    hostlink::volume_before_fork();
    torch::before_fork();
    hostlink::torch_before_fork();
    trap::necp_before_fork();
    let (child, saved_errno) = aio.fork();
    trap::necp_after_fork();
    hostlink::torch_after_fork(child == 0);
    torch::after_fork(child == 0);
    hostlink::volume_after_fork(child == 0);
    hostlink::battery_after_fork(child == 0);
    crate::brightness::after_fork(child == 0);
    crate::baseband::after_fork(child == 0);
    battery::after_fork(child == 0);
    set_errno(saved_errno);
    child
}

#[repr(C)]
struct Proc {
    used: bool,
    exited: bool,
    pid: i32,
    ppid: i32,
    pgid: i32,
    sid: i32,
    host_pid: i32,
    host_pgid: i32,
    task: i32,
    status: i32,
    kill_request: KillRequest, // pending until waitid confirms SIGKILL, cleared with the slot
    suspend_count: AtomicI32,  // > 0: held before entering guest code
    suspend_seq: AtomicU32,
    execs: u32, // EVFILT_PROC: images entered (NOTE_EXEC)
    forks: u32, // children created (NOTE_FORK)
    path: [u8; 512],
    comm: [u8; 17],               // the executable's name (p_comm, MAXCOMLEN), from its full path
    cred: Cred,                   // inherited by spawned children
    persona: u32,                 // kNoPersona, or the persona it was spawned into (inherited)
    asid: i32,                    // audit session id (default 100000, inherited)
    task_gone: bool,              // its task (port space) has been destroyed
    sandboxed: bool,              // a sandbox profile was applied to it (inherited); see set_sandboxed
    child_exited: AtomicU32,      // nonzero when a child exited (for lock-free SIGCHLD autoreap)
    container: [u8; 512],         // sandbox data container path, if containerized
    pending_container: [u8; 512], // issued to this pid, not inherited on fork or spawn
}

#[repr(C)]
struct Table {
    lock: shm::Lock,
    display_starts: [DisplayStart; DISPLAY_CLIENTS.len()],
    events: AtomicU32,       // bumped on every exec, fork and exit (EVFILT_PROC)
    slots: [*mut c_void; 8], // shared kernel objects other modules keep (by name below)
    next_pid: i32,
    mem_level: AtomicI32, // host memory pressure for every guest process (in the arena,
    // so forks and other processes read pid 1's live value)
    sched_setattr_logged: AtomicU32, // 1 once sched_setattr failure errno has been logged
    sched_readback_logged: AtomicU32, // 1 once UI sched nice/uclamp readback has been logged
    procs: [Proc; kMaxProcs],        // a slot stays taken until the process is reaped
}

static g: AtomicPtr<Table> = AtomicPtr::new(null_mut());
static g_self: AtomicI32 = AtomicI32::new(0); // slot (== task) of this process
static g_fallback_events: AtomicU32 = AtomicU32::new(0);
static g_fallback_sched_setattr_logged: AtomicU32 = AtomicU32::new(0);
static g_fallback_sched_readback_logged: AtomicU32 = AtomicU32::new(0);

#[inline]
fn table_ptr() -> *mut Table {
    g.load(Ordering::Relaxed)
}

#[inline]
unsafe fn self_ptr() -> *mut Proc {
    let t = table_ptr();
    let idx = g_self.load(Ordering::Relaxed) as usize;
    // SAFETY: init_first initialized g and g_self < kMaxProcs.
    unsafe { addr_of_mut!((*t).procs[idx]) }
}

/// Under the process lock, claim the task once. The IPC slot and the process
/// table entry have independent lifetimes. Destroy the task after unlocking.
unsafe fn take_task(p: *mut Proc) -> c_int {
    // SAFETY: caller holds g->lock and p is a valid Proc slot.
    unsafe {
        if (*p).task_gone {
            return -1;
        }
        (*p).task_gone = true;
        (*p).task
    }
}

/// A failed fork (host == 0), or a child reaped after a failed spawn. A watcher
/// or a concurrent wait4 may already have retired the task or the process.
fn discard_child(pslot: usize, slot: c_int, pid: i32, host: libc::pid_t) {
    let t = table_ptr();
    let task = {
        // SAFETY: t is the live shared process table; lock guards procs[pslot].
        unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            let p = addr_of_mut!((*t).procs[pslot]);
            if !(*p).used || (*p).pid != pid || (*p).host_pid != host || (*p).task != slot {
                return;
            }
            (*p).exited = true;
            (*p).used = false;
            take_task(p)
        }
    };
    if task >= 0 {
        ipc::task_destroy(task, pid);
    }
}

/// p_comm as XNU sets it at exec: the last component of the full path, before `path` may
/// cut it off.
unsafe fn set_comm(p: *mut Proc, full_path: &CStr) {
    let bytes = full_path.to_bytes();
    let base = match bytes.iter().rposition(|&b| b == b'/') {
        Some(i) => &bytes[i + 1..],
        None => bytes,
    };
    // SAFETY: p is a valid Proc slot; copy_cstr matches snprintf(p.comm, 17, "%s", base).
    unsafe { copy_cstr(&mut (*p).comm, base) };
}

/// An exec of a running process (not a spawned child's first image): NOTE_EXEC.
fn note_exec() {
    let t = table_ptr();
    // SAFETY: t is the live shared process table.
    unsafe {
        {
            let _h = shm::Hold::new(&(*t).lock);
            let s = self_ptr();
            (*s).execs = (*s).execs.wrapping_add(1);
        }
        shm::wake_all(&(*t).events);
    }
}

unsafe fn by_pid(t: *mut Table, pid: i32) -> *mut Proc {
    for k in 0..kMaxProcs {
        // SAFETY: k < kMaxProcs and caller holds g->lock (or reads fixed table).
        let p = unsafe { addr_of_mut!((*t).procs[k]) };
        // SAFETY: p is in bounds of procs.
        if unsafe { (*p).used && (*p).pid == pid } {
            return p;
        }
    }
    null_mut()
}

/// posix_spawn's persona attributes (_posix_spawn_persona_info: id, flags, uid, gid): the
/// process enters the persona, with the ids the flags name (POSIX_SPAWN_PERSONA_UID/GID).
unsafe fn adopt_persona(p: *mut Proc, info: &[u32; 4]) {
    // SAFETY: p is a valid Proc slot, guarded by g->lock.
    unsafe {
        (*p).persona = info[0];
        if (info[1] & 0x10000) != 0 {
            (*p).cred.ruid = info[2];
            (*p).cred.euid = info[2];
            (*p).cred.svuid = info[2];
        }
        if (info[1] & 0x20000) != 0 {
            (*p).cred.rgid = info[3];
            (*p).cred.egid = info[3];
            (*p).cred.svgid = info[3];
        }
    }
}

unsafe fn by_host_pid(t: *mut Table, hp: i32) -> *mut Proc {
    for k in 0..kMaxProcs {
        // SAFETY: k < kMaxProcs and caller holds g->lock.
        let p = unsafe { addr_of_mut!((*t).procs[k]) };
        // SAFETY: p is in bounds of procs.
        if unsafe { (*p).used && (*p).host_pid == hp } {
            return p;
        }
    }
    null_mut()
}

/// True when --only names this program (or is not given).
fn only_matches(gpath: &CStr) -> bool {
    // SAFETY: g_log_only is set once at start-up before any guest code runs.
    let only_buf = unsafe { &*crate::log::g_log_only.get() };
    if only_buf[0] == 0 {
        return true;
    }
    let gp = gpath.to_bytes();
    let base = match gp.iter().rposition(|&b| b == b'/') {
        Some(i) => &gp[i + 1..],
        None => gp,
    };
    let only = cbuf(only_buf).to_bytes();
    let mut p = 0;
    while p < only.len() {
        let e = only[p..].iter().position(|&b| b == b',');
        let len = e.unwrap_or(only.len() - p);
        if &only[p..p + len] == base {
            return true;
        }
        p += len + usize::from(e.is_some());
    }
    false
}

const kGuestEnvCap: usize = 24;

fn is_program_base(path: &[u8], target: &[u8]) -> bool {
    let base = path.iter().rposition(|&b| b == b'/').map_or(path, |i| &path[i + 1..]);
    base == target
}

fn env_has_key(entries: &[*const c_char], key_eq: &[u8]) -> bool {
    entries.iter().any(|&p| {
        if p.is_null() {
            return false;
        }
        // SAFETY: callers pass valid NUL-terminated C strings.
        unsafe { CStr::from_ptr(p).to_bytes().starts_with(key_eq) }
    })
}

/// The strings added to a program's environment, into `out` (room for `kGuestEnvCap`): the --guest-env
/// ones, or none of them when --only names other programs (some daemons do not survive a
/// changed environment), the panel's, which every program gets, bluetoothd's HCI transport,
/// and 24B156 QuartzCore's fixed-rate APT disable for compositor/UI processes.
fn guest_env(gpath: &CStr, out: &mut [*const c_char; kGuestEnvCap]) -> usize {
    let mut n = 0usize;
    if only_matches(gpath) {
        let ng = g_nguest_env.load(Ordering::Relaxed).clamp(0, 16) as usize;
        // SAFETY: g_guest_env[0..ng] are valid NUL-terminated strings set once at start-up.
        unsafe {
            let env = &*g_guest_env.get();
            for i in 0..ng {
                // A later --guest-env of the same name replaces this one (ikernel.args, which follows
                // the app's options, overrides them): a guest's getenv finds the first of a name.
                let ei = env[i];
                let eq = libc::strchr(ei, b'=' as c_int);
                let len = if !eq.is_null() { eq.offset_from(ei) as usize + 1 } else { libc::strlen(ei) + 1 };
                let mut replaced = false;
                let mut j = i + 1;
                while j < ng && !replaced {
                    replaced = libc::strncmp(ei, env[j], len) == 0;
                    j += 1;
                }
                if !replaced {
                    out[n] = ei;
                    n += 1;
                }
            }
        }
    }
    let panel = g_panel_env.load(Ordering::Relaxed);
    if !panel.is_null() && n < out.len() {
        out[n] = panel as *const c_char;
        n += 1;
    }
    if crate::bt::is_bluetoothd(gpath) && crate::bt::is_available() && n < out.len() {
        out[n] = crate::bt::kBtEnv.as_ptr();
        n += 1;
    }
    if wants_ca_disable_apt(gpath.to_bytes(), crate::iokit::vsync_on())
        && !env_has_key(&out[..n], b"CA_DISABLE_APT=")
        && n < out.len()
    {
        out[n] = kCaDisableAptEnv.as_ptr();
        n += 1;
        if is_program_base(gpath.to_bytes(), b"backboardd") && !g_ca_disable_apt_logged.swap(true, Ordering::Relaxed) {
            let hz = hostlink::g_refresh_hz.load(Ordering::Relaxed);
            logf!(
                "ikernel: display vsync: backboardd starts with CA_DISABLE_APT=1 (%d Hz fixed CADisplayTimer pacing; disables 24B156 APT 2x/4x quantum cap; IKERNEL_VSYNC=0: off)",
                hz
            );
        }
    }
    n
}

// 24B156 QuartzCore removed CA_FORCE_TIMER and always paces IOMFBServer via CADisplayTimer
// (IOMFBServer::add_vsync_source -> refresh_timer_interval). On iPhone18,2, CADeviceSupportsAPT
// defaults to 1 (also enabling CAFrameRateArbitrationEnabled and CADevicePrefers60HzAPT), which
// sets AppleDisplay flags bits 4 and 8 so hardware_minimum_frame_duration() returns 2 and
// preferred_frame_duration() returns 4 (expecting a 240 Hz sub-frame quantum). With
// CA_HEARTBEAT_RATE=120 that halved backboardd to a 60 FPS cap (30 FPS idle). Setting
// CA_DISABLE_APT=1 disables APT + arbitration so minimum/preferred_frame_duration == 1 and
// CADisplayTimer ticks at the exact panel refresh rate (120 Hz = 8.333 ms). IKERNEL_VSYNC=0 turns
// it off as a rollback switch.
const kCaDisableAptEnv: &CStr = c"CA_DISABLE_APT=1";
static g_ca_disable_apt_logged: AtomicBool = AtomicBool::new(false);

fn wants_ca_disable_apt(path: &[u8], vsync_on: bool) -> bool {
    if !vsync_on {
        return false;
    }
    is_program_base(path, b"backboardd")
        || is_program_base(path, b"SpringBoard")
        || (find(path, b".app/").is_some() && find(path, b".appex/").is_none())
}

// Release iOS launchd strips DYLD_INSERT_LIBRARIES from launchd.plist EnvironmentVariables
// ("Disallowing environment variable: DYLD_INSERT_LIBRARIES"), preventing SpringBoard from loading
// /usr/local/lib/liboneios-ultra-island.dylib. Inject it cleanly at spawn/exec time whenever the
// dylib is present in the guest root (ikernel's AMFI policy already allows library insertion).
const kUltraIslandDylibPath: &CStr = c"/usr/local/lib/liboneios-ultra-island.dylib";
const kDyldInsertPrefix: &[u8] = b"DYLD_INSERT_LIBRARIES=";
static g_ultra_island_logged: AtomicBool = AtomicBool::new(false);

// xnuhost publishes this only with both session mounts in place. Resolve it once before fork.
// Keep the catalog client separate from account authentication, provisioning and protected media.
static NATIVE_SAPD: AtomicBool = AtomicBool::new(false);
const MESCAL: &[u8] = b"/private/var/oneios/native-sapd/lib/libhakios-mescal.dylib";

fn mescal_client(path: &[u8], enabled: bool) -> bool {
    if !enabled {
        return false;
    }
    let path = path
        .strip_prefix(b"/private/preboot/Cryptexes/OS")
        .or_else(|| path.strip_prefix(b"/System/Cryptexes/OS"))
        .unwrap_or(path);
    matches!(path,
        b"/Applications/AppStore.app/AppStore"
        // 24B156 StocksKit signs quote requests inside Stocks itself.
        | b"/Applications/Stocks.app/Stocks"
        | b"/Applications/Weather.app/Weather"
        | b"/Applications/Weather.app/PlugIns/WeatherWidget.appex/WeatherWidget"
        | b"/Applications/Music.app/Music"
        | b"/System/Library/PrivateFrameworks/AppStoreDaemon.framework/Support/appstored"
        | b"/System/Library/PrivateFrameworks/AppleMediaServices.framework/amsaccountsd"
        | b"/System/Library/PrivateFrameworks/iTunesStore.framework/Support/itunesstored"
        | b"/System/Library/PrivateFrameworks/iTunesCloud.framework/Support/itunescloudd"
        | b"/System/Library/Frameworks/StoreKit.framework/Support/storekitd"
        | b"/System/Library/PrivateFrameworks/WeatherDaemon.framework/weatherd"
        | b"/System/Library/Frameworks/WeatherKit.framework/XPCServices/com.apple.weatherkit.authservice.xpc/com.apple.weatherkit.authservice"
    )
}

fn service_dylib(program: &CStr) -> Option<&'static [u8]> {
    let path = program.to_bytes();
    if mescal_client(path, NATIVE_SAPD.load(Ordering::Relaxed)) {
        logf!("ikernel: sapd: Mescal client requested for %s", program.as_ptr());
        return Some(MESCAL);
    }
    wants_ultra_island_dylib(path, is_program_base(path, b"SpringBoard") && ultra_island_dylib_exists())
}

fn ultra_island_dylib_exists() -> bool {
    let mut hp = [0u8; path::kMax];
    if path::resolve(kUltraIslandDylibPath, true, &mut hp, None, None) != 0 {
        return false;
    }
    // SAFETY: hp is NUL-terminated by path::resolve.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    unsafe {
        libc::stat(hp.as_ptr().cast(), &mut st) == 0
            && (st.st_mode & libc::S_IFMT) == libc::S_IFREG
            && libc::access(hp.as_ptr().cast(), libc::R_OK) == 0
    }
}

fn wants_ultra_island_dylib(path: &[u8], exists: bool) -> Option<&'static [u8]> {
    (exists && is_program_base(path, b"SpringBoard")).then_some(kUltraIslandDylibPath.to_bytes())
}

/// Builds a NUL-terminated `DYLD_INSERT_LIBRARIES=<merged>` entry without duplicating `dylib`.
fn merge_dyld_insert_entry(existing_val: &[u8], dylib: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(kDyldInsertPrefix.len() + existing_val.len() + 1 + dylib.len() + 1);
    out.extend_from_slice(kDyldInsertPrefix);
    if existing_val.is_empty() {
        out.extend_from_slice(dylib);
    } else if existing_val.split(|&b| b == b':').any(|part| part == dylib) {
        out.extend_from_slice(existing_val);
    } else {
        out.extend_from_slice(existing_val);
        out.push(b':');
        out.extend_from_slice(dylib);
    }
    out.push(0);
    out
}

unsafe fn find_env_value(envp: *mut *mut c_char, key_eq: &[u8]) -> Option<*const c_char> {
    if envp.is_null() {
        return None;
    }
    // SAFETY: envp is a NULL-terminated array of NUL-terminated C strings.
    unsafe {
        let mut s = envp;
        while !(*s).is_null() {
            let bytes = CStr::from_ptr(*s).to_bytes();
            if bytes.starts_with(key_eq) {
                return Some((*s).add(key_eq.len()));
            }
            s = s.add(1);
        }
    }
    None
}

/// Copies a NULL-terminated guest string array into the host heap.
/// `extra`: strings appended to the copy (--guest-env, for every program's environment).
unsafe fn copy_strings(arr: u64, extra: &[*const c_char]) -> *mut *mut c_char {
    // SAFETY: forwarded with no dylib insertion.
    unsafe { copy_env_strings(arr, extra, None) }
}

/// Like `copy_strings`, additionally preserving explicit guest `CA_DISABLE_APT=` overrides and
/// merging an optional `DYLD_INSERT_LIBRARIES` path without shadowing an existing entry.
unsafe fn copy_env_strings(arr: u64, extra: &[*const c_char], insert_dylib: Option<&[u8]>) -> *mut *mut c_char {
    let v = arr as *const u64;
    let mut n = 0usize;
    // SAFETY: v is null or a NUL-terminated array of guest string pointers.
    unsafe {
        if !v.is_null() {
            while *v.add(n) != 0 {
                n += 1;
            }
        }
        let extra_cap = extra.len() + usize::from(insert_dylib.is_some());
        let r = libc::calloc(n + extra_cap + 1, core::mem::size_of::<*mut c_char>()).cast::<*mut c_char>();
        let mut out_len = 0usize;
        let mut guest_has_ca_disable_apt = false;
        for i in 0..n {
            let src = (*v.add(i)) as *const c_char;
            if CStr::from_ptr(src).to_bytes().starts_with(b"CA_DISABLE_APT=") {
                guest_has_ca_disable_apt = true;
            }
            *r.add(out_len) = libc::strdup(src);
            out_len += 1;
        }
        for &s in extra {
            if guest_has_ca_disable_apt && CStr::from_ptr(s).to_bytes().starts_with(b"CA_DISABLE_APT=") {
                continue;
            }
            *r.add(out_len) = libc::strdup(s);
            out_len += 1;
        }
        if let Some(dylib) = insert_dylib {
            let mut merged = false;
            for i in 0..out_len {
                let bytes = CStr::from_ptr(*r.add(i)).to_bytes();
                if let Some(existing_val) = bytes.strip_prefix(kDyldInsertPrefix) {
                    let entry = merge_dyld_insert_entry(existing_val, dylib);
                    let dup = libc::strdup(entry.as_ptr().cast());
                    libc::free((*r.add(i)).cast());
                    *r.add(i) = dup;
                    merged = true;
                    break;
                }
            }
            if !merged {
                let entry = merge_dyld_insert_entry(b"", dylib);
                *r.add(out_len) = libc::strdup(entry.as_ptr().cast());
            }
        }
        r
    }
}

unsafe fn free_strings(arr: *mut *mut c_char) {
    if arr.is_null() {
        return;
    }
    // SAFETY: arr was allocated by copy_strings via calloc/strdup.
    unsafe {
        let mut s = arr;
        while !(*s).is_null() {
            libc::free((*s).cast());
            s = s.add(1);
        }
        libc::free(arr.cast());
    }
}

const kSigMap: [[c_int; 2]; 19] = [
    // Darwin, Linux (those that differ)
    [7, 0], // SIGEMT
    [10, libc::SIGBUS],
    [12, libc::SIGSYS],
    [16, libc::SIGURG],
    [17, libc::SIGSTOP],
    [18, libc::SIGTSTP],
    [19, libc::SIGCONT],
    [20, libc::SIGCHLD],
    [23, libc::SIGIO],
    [29, 0], // SIGINFO
    [30, libc::SIGUSR1],
    [31, libc::SIGUSR2],
    [21, libc::SIGTTIN],
    [22, libc::SIGTTOU],
    [24, libc::SIGXCPU],
    [25, libc::SIGXFSZ],
    [26, libc::SIGVTALRM],
    [27, libc::SIGPROF],
    [28, libc::SIGWINCH],
];

fn wait_status_to_darwin(st: c_int) -> c_int {
    if libc::WIFSIGNALED(st) {
        return (st & !0x7f) | (linux_signal_to_darwin(libc::WTERMSIG(st)) & 0x7f);
    }
    if libc::WIFSTOPPED(st) {
        return (linux_signal_to_darwin(libc::WSTOPSIG(st)) << 8) | 0x7f;
    }
    st
}

pub fn darwin_signal_to_linux(sig: c_int) -> c_int {
    for m in &kSigMap {
        if m[0] == sig {
            return m[1];
        }
    }
    sig
}

pub fn linux_signal_to_darwin(sig: c_int) -> c_int {
    for m in &kSigMap {
        if m[1] == sig && m[1] != 0 {
            return m[0];
        }
    }
    sig
}

const kSlotNames: [Option<&CStr>; 8] =
    [Some(c"personas"), Some(c"fileports"), Some(c"audit"), None, None, None, None, None];

/// A kernel object shared by every process, created in the first one (names are fixed in
/// proc.cpp: "personas").
pub fn shared_slot(name: &CStr, size: usize) -> *mut c_void {
    let t = table_ptr();
    for (i, slot_name) in kSlotNames.iter().enumerate() {
        if let Some(sn) = slot_name {
            if *sn == name {
                // Made by the first process (before any fork), so every process has the same pointer.
                // SAFETY: t is the live shared process table; slot creation runs in init_first before fork.
                unsafe {
                    if (*t).slots[i].is_null() {
                        (*t).slots[i] = shm::alloc(size);
                    }
                    return (*t).slots[i];
                }
            }
        }
    }
    null_mut()
}

/// Sets up the process table with the first process (pid 1, task 0).
pub fn init_first(pid: i32) {
    NATIVE_SAPD.store(pid == 1 && std::env::var("ONEIOS_NATIVE_SAPD").as_deref() == Ok("1"), Ordering::Relaxed);
    crate::bsd_fs::revision::init();
    let t = shm::make::<Table>(1);
    g.store(t, Ordering::Relaxed);
    // SAFETY: t is freshly allocated from shm, single-threaded start-up.
    unsafe {
        (*t).next_pid = pid + 1;
        (*t).mem_level.store(80, Ordering::SeqCst); // until the first pressure look, as this level always answered
        shared_slot(c"personas", 32 * 1024);
        shared_slot(c"fileports", 64 * 1024);
        shared_slot(c"audit", 16 * 1024);
        let p = addr_of_mut!((*t).procs[0]);
        (*p).used = true;
        (*p).pid = pid;
        (*p).ppid = 0;
        (*p).pgid = pid;
        (*p).sid = pid;
        (*p).host_pid = libc::getpid();
        (*p).host_pgid = libc::getpgrp();
        (*p).task = 0;
        (*p).persona = kNoPersona;
        (*p).asid = 100000;
    }
    g_self.store(0, Ordering::Relaxed);
}

pub fn self_pid() -> i32 {
    // SAFETY: init_first initialized g and self_ptr().
    unsafe { (*self_ptr()).pid }
}

/// EVFILT_PROC: a shared word bumped (and futex-woken) on every exec, fork and exit, and a
/// process's counters. False if there is no such process.
pub fn events_word() -> &'static AtomicU32 {
    let t = table_ptr();
    if t.is_null() {
        &g_fallback_events
    } else {
        // SAFETY: t lives in the shared arena for the lifetime of the process.
        unsafe { &(*t).events }
    }
}

pub fn event_state(pid: i32, execs: &mut u32, forks: &mut u32, exited: &mut bool, status: &mut i32) -> bool {
    let t = table_ptr();
    // SAFETY: t is the live shared process table; lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if p.is_null() {
            return false;
        }
        *execs = (*p).execs;
        *forks = (*p).forks;
        *exited = (*p).exited;
        *status = (*p).status;
        true
    }
}

/// The task index of a live process (-1: none or exited).
pub fn task_of_pid(pid: i32) -> c_int {
    let t = table_ptr();
    // SAFETY: t is the live shared process table; lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if !p.is_null() && !(*p).exited {
            (*p).task
        } else {
            -1
        }
    }
}

/// Normal-CFS scheduling tier applied at `exec_image` (strictly `SCHED_OTHER`, never realtime) so CoreAnimation
/// compositing (`backboardd`), SpringBoard UI/Liquid Glass/Control Center, and foreground apps execute on Big/Prime
/// cores instead of stalling on LITTLE cores while background `.appex` extensions stay at normal priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UiSchedTier {
    /// `backboardd` and `SpringBoard`: `nice -8`, `uclamp.min = 768` (75% utilization clamp -> Big/Prime cores).
    CompositorOrShell,
    /// Foreground apps under `/Applications/` or `/var/containers/Bundle/Application/` (excluding `.appex` extensions):
    /// `nice -4`, `uclamp.min = 512`.
    ForegroundApp,
    /// Heavy background wallpaper/poster extensions (`MercuryPosterExtension`, etc.) so they cannot starve compositing:
    /// `nice +4`, `uclamp.min = 0`.
    BackgroundPoster,
    /// All other daemons and helpers: explicit reset to `nice 0`, `uclamp.min = 0` so boosted parents never leak clamp.
    Default,
}

impl UiSchedTier {
    fn nice(self) -> c_int {
        match self {
            UiSchedTier::CompositorOrShell => -8,
            UiSchedTier::ForegroundApp => -4,
            UiSchedTier::BackgroundPoster => 4,
            UiSchedTier::Default => 0,
        }
    }

    fn uclamp_min(self) -> u32 {
        match self {
            UiSchedTier::CompositorOrShell => 768,
            UiSchedTier::ForegroundApp => 512,
            UiSchedTier::BackgroundPoster | UiSchedTier::Default => 0,
        }
    }
}

fn classify_ui_sched_tier(path: &[u8]) -> UiSchedTier {
    let base = match path.iter().rposition(|&b| b == b'/') {
        Some(slash) => &path[slash + 1..],
        None => path,
    };
    if base == b"backboardd" || base == b"SpringBoard" {
        return UiSchedTier::CompositorOrShell;
    }
    if find(base, b"PosterExtension").is_some() || base == b"PosterBoard" {
        return UiSchedTier::BackgroundPoster;
    }
    let is_app_bundle = path.starts_with(b"/Applications/")
        || path.starts_with(b"/var/containers/Bundle/Application/")
        || path.starts_with(b"/private/var/containers/Bundle/Application/");
    if is_app_bundle && find(path, b".appex/").is_none() {
        return UiSchedTier::ForegroundApp;
    }
    UiSchedTier::Default
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SchedAttr {
    size: u32,
    policy: u32,
    flags: u64,
    nice: i32,
    priority: u32,
    runtime: u64,
    deadline: u64,
    period: u64,
    util_min: u32,
    util_max: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SchedReadback {
    policy: u32,
    nice: c_int,
    util_min: u32,
}

/// This process (and, through fork, its children) was refused a uclamp change: EPERM without CAP_SYS_NICE.
static g_uclamp_denied: AtomicBool = AtomicBool::new(false);

/// Whether a readback misses the tier: the policy must stay SCHED_OTHER and the nice must take; the uclamp
/// only counts where this process may set it (`uclamp_here`).
fn ui_sched_mismatch(got: SchedReadback, tier: UiSchedTier, uclamp_here: bool) -> bool {
    got.policy != crate::sys::SCHED_OTHER as u32
        || got.nice != tier.nice()
        || (uclamp_here && got.util_min != tier.uclamp_min())
}

fn sched_log_once(flag: &AtomicU32) -> bool {
    flag.swap(1, Ordering::AcqRel) == 0
}

fn sched_setattr_log_flag() -> &'static AtomicU32 {
    let t = table_ptr();
    if t.is_null() {
        &g_fallback_sched_setattr_logged
    } else {
        // SAFETY: t lives in the shared arena for the lifetime of the process.
        unsafe { &(*t).sched_setattr_logged }
    }
}

fn sched_readback_log_flag() -> &'static AtomicU32 {
    let t = table_ptr();
    if t.is_null() {
        &g_fallback_sched_readback_logged
    } else {
        // SAFETY: t lives in the shared arena for the lifetime of the process.
        unsafe { &(*t).sched_readback_logged }
    }
}

/// Reads back this thread's effective Linux scheduling policy, nice value, and `uclamp.min` via `SYS_sched_getattr`
/// and `getpriority(PRIO_PROCESS, 0)`.
fn read_current_sched() -> Result<SchedReadback, c_int> {
    let mut attr = SchedAttr::default();
    let size = core::mem::size_of::<SchedAttr>() as u32;
    let rc = loop {
        // SAFETY: valid SchedAttr buffer of `size` bytes passed to SYS_sched_getattr for calling thread (tid 0).
        let r = unsafe { libc::syscall(libc::SYS_sched_getattr, 0i32, &raw mut attr, size, 0u32) };
        if r == 0 || errno() != libc::EINTR {
            break r;
        }
    };
    if rc != 0 {
        return Err(errno());
    }
    set_errno(0);
    // SAFETY: getpriority(PRIO_PROCESS, 0) queries only the calling thread's nice value.
    let eff_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    let nice = if eff_nice == -1 && errno() != 0 { attr.nice } else { eff_nice };
    Ok(SchedReadback { policy: attr.policy, nice, util_min: attr.util_min })
}

/// Applies the normal-CFS (`SCHED_OTHER`) nice + `uclamp.min` tier for `path` to the current process/thread, verifies
/// `sched_setattr` / `nice` readback, and logs ONCE if `sched_setattr` fails with `errno` instead of silently ignoring.
/// Never switches to realtime (`SCHED_FIFO`/`SCHED_RR`) so One UI's return path is always preserved.
fn apply_ui_sched_tier(path: &[u8]) {
    let tier = classify_ui_sched_tier(path);
    let base = match path.iter().rposition(|&b| b == b'/') {
        Some(slash) => &path[slash + 1..],
        None => path,
    };
    let mut name_buf = [0u8; 64];
    copy_cstr(&mut name_buf, base);
    let name_cstr = cbuf(&name_buf);

    // SAFETY: setpriority(PRIO_PROCESS, 0, nice) adjusts only the calling thread under SCHED_OTHER.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, tier.nice()) };
    // SCHED_FLAG_KEEP_POLICY (0x08) | SCHED_FLAG_KEEP_PARAMS (0x10) | SCHED_FLAG_UTIL_CLAMP_MIN (0x20)
    let attr = SchedAttr {
        size: core::mem::size_of::<SchedAttr>() as u32,
        policy: crate::sys::SCHED_OTHER as u32,
        flags: 0x08 | 0x10 | 0x20,
        nice: 0,
        priority: 0,
        runtime: 0,
        deadline: 0,
        period: 0,
        util_min: tier.uclamp_min(),
        util_max: 0,
    };
    // xnuhost drops CAP_SYS_NICE from the ikernel tree (realtime.rs: it bounds the realtime band), and this
    // kernel refuses any uclamp change without it (Boot #17: errno 1, even for 0). Once refused in a process,
    // its children (forked, then exec_image) inherit the answer and skip the call. The nice value above is
    // within RLIMIT_NICE and takes; xnuhost (kgsl_boost.rs UiClamp, which keeps CAP_SYS_NICE) mirrors the
    // tier's uclamp.min onto the threads from their nice during touch and animation, SCHED_OTHER only.
    let denied = g_uclamp_denied.load(Ordering::Relaxed);
    if !denied {
        let rc = loop {
            // SAFETY: complete sched_attr struct passed to SYS_sched_setattr for calling thread (tid 0); stays SCHED_OTHER.
            let r = unsafe { libc::syscall(libc::SYS_sched_setattr, 0i32, &raw const attr, 0u32) };
            if r == 0 || errno() != libc::EINTR {
                break r;
            }
        };
        if rc != 0 {
            let err = errno();
            if err == libc::EPERM {
                g_uclamp_denied.store(true, Ordering::Relaxed);
            }
            if sched_log_once(sched_setattr_log_flag()) {
                logf!(
                    "ikernel: sched_setattr(uclamp.min=%u) refused for %s: errno %d (no CAP_SYS_NICE in the ikernel tree, by design): nice only here, xnuhost mirrors uclamp.min from nice",
                    tier.uclamp_min() as c_uint,
                    name_cstr.as_ptr(),
                    err
                );
            }
        }
    }
    let uclamp_here = !g_uclamp_denied.load(Ordering::Relaxed);
    if let Ok(got) = read_current_sched() {
        let mismatch = ui_sched_mismatch(got, tier, uclamp_here);
        if (mismatch || tier == UiSchedTier::CompositorOrShell) && sched_log_once(sched_readback_log_flag()) {
            logf!(
                "ikernel: ui sched %s: policy=%u nice=%d (want %d) uclamp.min=%u (want %u)",
                name_cstr.as_ptr(),
                got.policy as c_uint,
                got.nice,
                tier.nice(),
                got.util_min as c_uint,
                tier.uclamp_min() as c_uint
            );
        }
    }
}

// On 24B156 ChronoKit's SwiftUI setup and CopresenceCore's display clone observer
// both query CADisplay during startup. QuartzCore can abort after five seconds
// without a render server. Give each stock child one independent wait for BackBoard.
struct DisplayClient {
    path: &'static CStr,
    name: &'static CStr,
    timeout_ns: i64,
}

const DISPLAY_CLIENTS: &[DisplayClient] = &[
    DisplayClient {
        path: c"/System/Library/PrivateFrameworks/ChronoCore.framework/Support/chronod",
        name: c"chronod",
        // Boot 34 took 16 s from Chrono launch to the first swap.
        timeout_ns: 18_000_000_000,
    },
    DisplayClient {
        path: c"/System/Library/PrivateFrameworks/TelephonyUtilities.framework/callservicesd",
        name: c"callservicesd",
        // Boot 36 took 11.54 s from BackBoard's early exit to its replacement's first swap.
        timeout_ns: 12_000_000_000,
    },
];

fn display_client_index(path: &CStr) -> Option<usize> {
    DISPLAY_CLIENTS.iter().position(|client| client.path == path)
}

// The shared process table starts zeroed. A timeout also consumes this one chance.
#[derive(Default)]
struct DisplayStart(AtomicU32);

impl DisplayStart {
    const CLAIMED: u32 = 1;
    const READY: u32 = 2;

    fn wait_once(&self, timeout_ns: i64) -> Option<bool> {
        self.0.compare_exchange(0, Self::CLAIMED, Ordering::AcqRel, Ordering::Acquire).ok()?;
        // FUTEX_WAIT rechecks CLAIMED if the worker arrived between the CAS and
        // the syscall. Fail open on timeout or interruption even without a panel.
        shm::wait(&self.0, Self::CLAIMED, timeout_ns, None);
        Some(self.0.load(Ordering::Acquire) == Self::READY)
    }

    fn ready(&self) {
        if self.0.swap(Self::READY, Ordering::AcqRel) == Self::CLAIMED {
            shm::futex_wake_one(&self.0);
        }
    }
}

pub(crate) fn backboard_swaps_started() {
    // SAFETY: the swap worker runs after init_first. The table is shared across fork.
    for start in unsafe { &(*table_ptr()).display_starts } {
        start.ready();
    }
}

fn wait_for_backboard(path: &CStr) {
    let Some(index) = display_client_index(path) else { return };
    if g_self.load(Ordering::Relaxed) == 0
        || !identity::phone()
        || identity::get().os_build() != c"24B156"
        || !gpu::present()
    {
        return;
    }
    // SAFETY: init_first allocated the process table before this child forked.
    let start = unsafe { &(*table_ptr()).display_starts[index] };
    let client = &DISPLAY_CLIENTS[index];
    if let Some(ready) = start.wait_once(client.timeout_ns) {
        logf!(
            "ikernel: %s startup: %s",
            client.name.as_ptr(),
            if ready { c"BackBoard swaps ready" } else { c"bounded fallback" }.as_ptr()
        );
    }
}

/// Replaces this process's guest image with `path` and enters it (dyld). The strings are
/// copied before the old image goes. Used by the first process, posix_spawn's child and
/// execve. argv and envp are null-terminated arrays of C strings.
pub fn exec_image(path_in: &CStr, argv_in: *const *const c_char, envp_in: *const *const c_char) -> ! {
    // Copy everything that may live in the old image first.
    let mut path_buf = [0u8; 1024];
    copy_cstr(&mut path_buf, path_in.to_bytes());
    let path_cstr = cbuf(&path_buf);

    let (argc, argv, envp) = unsafe {
        let mut argc: c_int = 0;
        let mut nenv: c_int = 0;
        if !argv_in.is_null() {
            while !(*argv_in.add(argc as usize)).is_null() {
                argc += 1;
            }
        }
        if !envp_in.is_null() {
            while !(*envp_in.add(nenv as usize)).is_null() {
                nenv += 1;
            }
        }
        let argv = libc::calloc((argc + 1) as usize, core::mem::size_of::<*mut c_char>()).cast::<*mut c_char>();
        let envp = libc::calloc((nenv + 1) as usize, core::mem::size_of::<*mut c_char>()).cast::<*mut c_char>();
        for i in 0..argc as usize {
            *argv.add(i) = libc::strdup(*argv_in.add(i));
        }
        for i in 0..nenv as usize {
            *envp.add(i) = libc::strdup(*envp_in.add(i));
        }
        (argc, argv, envp)
    };

    // SAFETY: single-threaded exec image replacement; updates process globals and self slot.
    unsafe {
        copy_cstr(&mut *crate::g_exe_path.get(), path_cstr.to_bytes());
        let s = self_ptr();
        copy_cstr(&mut (*s).path, path_cstr.to_bytes());
        set_comm(s, path_cstr);
    }
    {
        // The host thread name shows the guest program in ps/top (15 characters).
        let bytes = path_cstr.to_bytes();
        let base_off = bytes.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
        let base_cstr = CStr::from_bytes_with_nul(&path_buf[base_off..=bytes.len()]).unwrap_or(path_cstr);
        // SAFETY: PR_SET_NAME copies at most 16 bytes from the NUL-terminated string.
        unsafe {
            libc::prctl(libc::PR_SET_NAME, base_cstr.as_ptr(), 0usize, 0usize, 0usize);
        }
        log_program(base_cstr);
    }
    apply_ui_sched_tier(path_cstr.to_bytes());

    // SAFETY: fcntl(0, F_GETFD) has no preconditions.
    let fd0_open = unsafe { libc::fcntl(0, libc::F_GETFD) >= 0 };
    ilog!(kLoad, "exec %s: fd0 %s", path_cstr.as_ptr(), if fd0_open { c"open".as_ptr() } else { c"closed".as_ptr() });
    iosurface::reset();
    gpu::reset();
    loader::reset_and_map_shared_cache(loader::shared_cache_dir());
    commpage::install();
    let mut exe = loader::Image::default();
    let e = loader::map_executable(path_cstr, &mut exe);
    if e != 0 {
        logf!("ikernel: cannot load %s: errno %d", path_cstr.as_ptr(), e);
        on_exit(127 << 8);
        // SAFETY: _exit has no preconditions.
        unsafe { libc::_exit(127) };
    }
    // The Sandbox policy puts a program into a sandbox as it is entered when its signature
    // names a profile, or when it is an app (those run in containers). "temporary-sandbox"
    // is the profile of daemons that have none of their own yet: it restricts nothing, and
    // such a process does not count as sandboxed (LaunchServices lets it map its database).
    const kProfileKeys: [&CStr; 3] =
        [c"com.apple.private.sandbox.profile:embedded", c"com.apple.private.sandbox.profile", c"seatbelt-profiles"];
    let mut profile = find(path_cstr.to_bytes(), b"/var/containers/Bundle/Application/").is_some();
    let mut value = [0u8; 128];
    for key in &kProfileKeys {
        if trap::entitlement(path_cstr, key, &mut value) && cbuf(&value).to_bytes() != b"temporary-sandbox" {
            profile = true;
        }
    }
    if trap::entitlement(path_cstr, c"com.apple.private.security.container-required", &mut value) {
        profile = true;
    }
    if profile {
        set_sandboxed();
    }
    probes_enable(only_matches(path_cstr));
    let mut th = current_thread();
    if th.is_null() {
        th = thread_prepare();
    }
    guest_signals_on_exec(th);
    let thread_port = ipc::ThreadPort::create();
    // SAFETY: th is this thread's live ThreadHost block.
    unsafe {
        (*th).host_tid = libc::gettid();
        (*th).set_thread_port(thread_port);
        (*th).reply_port = 0;
        // An execve's call does not return to the old image: the thread is in no call.
        (*th).in_call = null_mut();
        (*th).call_state = 0;
        (*th).suspend_count = 0;
        (*th).stopped = 0;
    }
    let mut lo: u64 = 0;
    let mut hi: u64 = 0;
    let sp = loader::build_stack(&exe, path_cstr, argc, argv.cast(), envp.cast(), &mut lo, &mut hi, thread_port.name);
    let mut dyld = loader::Image::default();
    let de = loader::map_dylinker(c"/usr/lib/dyld", &mut dyld);
    if de != 0 {
        fatal!("cannot load dyld: errno %d", de);
    }

    // posix_spawn with START_SUSPENDED: hold until task_resume/pid_resume.
    loop {
        // SAFETY: self_ptr() is this process's live Proc slot in shared memory.
        let (seq, sc) = unsafe {
            let s = self_ptr();
            ((*s).suspend_seq.load(Ordering::SeqCst), (*s).suspend_count.load(Ordering::Acquire))
        };
        if sc <= 0 {
            break;
        }
        // SAFETY: suspend_seq lives in shared memory for the lifetime of the arena.
        unsafe { shm::wait(&(*self_ptr()).suspend_seq, seq, -1, None) };
    }

    loader::radio::prepare(path_cstr);
    wait_for_backboard(path_cstr);
    ilog!(kLoad, "exec %s: dyld %#llx sp %#llx", path_cstr.as_ptr(), dyld.entry, sp);
    let r = threads::GuestRegs { x: [0; 8], sp, pc: dyld.entry, x18: 0 };
    enter_guest(&r);
}

/// The guest process is ending (exit or a fatal signal): release its kernel objects.
pub fn on_exit(status: c_int) {
    let t = table_ptr();
    if t.is_null() {
        return;
    }
    // SAFETY: t is the live shared process table.
    let (pid, task, path_ptr) = unsafe {
        let s = self_ptr();
        ((*s).pid, (*s).task, (*s).path.as_ptr())
    };
    if pid == 1 || log_on(Log::kLoad) {
        logf!("ikernel: pid %d (%s) exits, status %#x", pid, path_ptr, status);
    }
    // SAFETY: lock guards procs; wake_all wakes waiters on events.
    unsafe {
        {
            let _h = shm::Hold::new(&(*t).lock);
            let s = self_ptr();
            (*s).status = status;
            (*s).exited = true; // its task slot may be reused; the entry waits for the reaper
            let parent = by_pid(t, (*s).ppid);
            if !parent.is_null() {
                (*parent).child_exited.store(1, Ordering::Release);
            }
        }
        shm::wake_all(&(*t).events);
    }
    torch::on_process_exit();
    ipc::task_destroy(task, pid);
    // SAFETY: lock guards self_ptr().task_gone.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        (*self_ptr()).task_gone = true;
    }
}

/// Host memory pressure as the guest's memorystatus level (kern.memorystatus_level,
/// memorystatus_get_level): XNU exposes available memory as a percentage of total memory
/// (0..100, falling as pressure rises; the base answered a constant 80). iOS sheds processes
/// itself when memory runs out, lowest priority first; ikernel has no memorystatus daemon,
/// and until now the first thing to die under Android pressure was the panel app whole
/// (LMK-killed, every guest process in it). So pid 1, from poll_children, watches the host's
/// MemAvailable and under pressure kills restartable guest processes: on-demand extensions
/// (widget and poster .appex processes, which launchd starts again when asked) below 12%,
/// and non-core system daemons below 6%. Core daemons (including iDroid's own installer and
/// DNS daemons), active camera capture, and foreground apps are never shed.
pub fn memorystatus_level() -> i32 {
    let t = table_ptr();
    if t.is_null() {
        80
    } else {
        // SAFETY: t lives in the shared arena.
        unsafe { (*t).mem_level.load(Ordering::SeqCst) }
    }
}

fn protected_daemon(path: &[u8]) -> bool {
    const kProtectedPaths: [&[u8]; 4] = [
        b"/usr/libexec/idroid-installd",
        b"/usr/libexec/idroid-dns",
        b"/usr/libexec/cameracaptured",
        b"/usr/libexec/ikernel-gpsd",
    ];
    for &prot in &kProtectedPaths {
        if path == prot {
            return true;
        }
    }
    // Core system daemons matching fwprep's launchdCoreKeepLabels set, matched by
    // full executable basename rather than 16-byte truncated p.comm (which would
    // truncate containermanagerd, iconservicesagent, MobileFileIntegrity, etc.).
    let base = match path.iter().rposition(|&b| b == b'/') {
        Some(slash) => &path[slash + 1..],
        None => path,
    };
    const kCore: [&[u8]; 43] = [
        b"launchd",
        b"SpringBoard",
        b"backboardd",
        b"runningboardd",
        b"configd",
        b"logd",
        b"tccd",
        b"securityd",
        b"notifyd",
        b"distnoted",
        b"fseventsd",
        b"containermanagerd",
        b"cfprefsd",
        b"lsd",
        b"trustd",
        b"timed",
        b"powerd",
        b"powerexceptionsd",
        b"UserEventAgent",
        b"mDNSResponder",
        b"audiomxd",
        b"iconservicesagent",
        b"pkd",
        b"fontservicesd",
        b"keybagd",
        b"usermanagerd",
        b"MobileFileIntegrity",
        b"apfs_iosd",
        b"syslogd",
        b"bluetoothd",
        b"wifid",
        b"WirelessRadioManager",
        b"PerfPowerServices",
        b"seld",
        b"aonsensed",
        b"dhcp6d",
        b"sntpd",
        b"ClarityBoard",
        b"checkerboard",
        b"idroid-installd",
        b"idroid-dns",
        b"cameracaptured",
        b"ikernel-gpsd",
    ];
    for &k in &kCore {
        if base == k {
            return true;
        }
    }
    false
}

fn parse_meminfo_kb(line: &[u8], prefix: &[u8]) -> Option<c_long> {
    let rest = line.strip_prefix(prefix)?;
    let mut i = 0;
    while i < rest.len() && (rest[i] == b' ' || rest[i] == b'\t') {
        i += 1;
    }
    let start = i;
    while i < rest.len() && rest[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return None;
    }
    let mut v: c_long = 0;
    for &b in &rest[start..i] {
        v = v.saturating_mul(10).saturating_add((b - b'0') as c_long);
    }
    Some(v)
}

fn steady_now_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: plain clock_gettime into a local timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as i64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec as i64)
}

#[derive(Clone, Copy)]
struct Victim {
    pid: i32,
    host: i32,
    tier: c_int,
    path: [u8; 256],
}

#[derive(Clone, Copy)]
struct ShedEntry {
    hash: u64,
    at_ns: i64,
}

const kCooldownCap: usize = 512;
const kCooldownNs: i64 = 20_000_000_000;
static g_shed_last_ns: AtomicI64 = AtomicI64::new(0);
static g_shed: Global<[ShedEntry; kCooldownCap]> = Global::new([ShedEntry { hash: 0, at_ns: 0 }; kCooldownCap]);

thread_local! {
    static t_victims: RefCell<Vec<Victim>> = const { RefCell::new(Vec::new()) };
}

fn shed_under_pressure() {
    let now = steady_now_ns();
    // Claim this second's look only when actually taking it: poll_children runs on every
    // process event, and stamping the time on every call would push the next look out forever
    // exactly while events churn.
    let last = g_shed_last_ns.load(Ordering::SeqCst);
    if now - last < 1_000_000_000 {
        return;
    }
    if g_shed_last_ns.compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }

    let mut total_kb: c_long = 0;
    let mut avail_kb: c_long = 0;
    // SAFETY: standard fopen/fgets/fclose on /proc/meminfo with a local buffer.
    unsafe {
        let f = libc::fopen(c"/proc/meminfo".as_ptr(), c"r".as_ptr());
        if !f.is_null() {
            let mut line = [0u8; 128];
            while !libc::fgets(line.as_mut_ptr().cast(), line.len() as c_int, f).is_null() {
                let bytes = cbuf(&line).to_bytes();
                if let Some(v) = parse_meminfo_kb(bytes, b"MemTotal:") {
                    total_kb = v;
                    continue;
                }
                if let Some(v) = parse_meminfo_kb(bytes, b"MemAvailable:") {
                    avail_kb = v;
                    break;
                }
            }
            libc::fclose(f);
        }
    }
    if total_kb <= 0 {
        return;
    }
    let mut pct = avail_kb * 100 / total_kb;
    if pct < 0 {
        pct = 0;
    }
    if pct > 100 {
        pct = 100;
    }
    let t = table_ptr();
    // SAFETY: t is the live shared process table.
    unsafe { (*t).mem_level.store(pct as i32, Ordering::SeqCst) };
    if pct >= 12 {
        return;
    }
    let severe = pct < 6;

    t_victims.with(|cell| {
        let mut victims = cell.borrow_mut();
        victims.clear();
        // SAFETY: t is the live shared process table; lock guards procs.
        unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            for k in 0..kMaxProcs {
                let p = addr_of!((*t).procs[k]);
                if !(*p).used || (*p).exited || (*p).host_pid <= 0 || (*p).pid == 1 {
                    continue;
                }
                let gp = cbuf(&(*p).path).to_bytes();
                let tier = if find(gp, b".appex/").is_some() {
                    0 // on-demand extension: shed first, restarted when asked again
                } else if severe
                    && !protected_daemon(gp)
                    && find(gp, b".app/").is_none()
                    && (gp.starts_with(b"/usr/libexec/") || gp.starts_with(b"/System/Library/"))
                {
                    1 // a non-core system daemon binary, never an app or protected daemon
                } else {
                    continue;
                };
                let mut v = Victim { pid: (*p).pid, host: (*p).host_pid, tier, path: [0; 256] };
                copy_cstr(&mut v.path, gp);
                victims.push(v);
            }
        }
        // A batch a tick, lowest tier first. Shed processes come back (chronod respawns a shed
        // widget extension), so not the same path twice in 20 s: re-killing it each second is churn,
        // not relief. Capacity 512 (> 20 s * 16 severe kills/s = 320), only expired slots reused,
        // and entries are recorded only after a successful kill.
        let budget = if severe { 16 } else { 8 };
        let mut killed = 0;
        // SAFETY: serialized by g_shed_last_ns CAS (at most one caller per second).
        let shed = unsafe { &mut *g_shed.get() };
        for tier in 0..=1 {
            if killed >= budget {
                break;
            }
            for v in victims.iter() {
                if killed >= budget {
                    break;
                }
                if v.tier != tier {
                    continue;
                }
                let mut vh: u64 = 1469598103934665603;
                for &b in cbuf(&v.path).to_bytes() {
                    vh ^= u64::from(b);
                    vh = vh.wrapping_mul(1099511628211);
                }
                if vh == 0 {
                    vh = 1;
                }
                let mut recent = false;
                let mut free_slot: isize = -1;
                for (j, entry) in shed.iter().enumerate() {
                    if entry.hash == vh && now - entry.at_ns < kCooldownNs {
                        recent = true;
                        break;
                    }
                    if free_slot < 0 && (entry.hash == 0 || now - entry.at_ns >= kCooldownNs) {
                        free_slot = j as isize;
                    }
                }
                if recent {
                    continue;
                }
                if send_kill(v.pid, Some(v.host), KillRequest::jetsam()).is_err() {
                    continue;
                }
                killed += 1;
                if free_slot >= 0 {
                    shed[free_slot as usize].hash = vh;
                    shed[free_slot as usize].at_ns = now;
                }
                // SAFETY: t is the live shared process table.
                let lvl = unsafe { (*t).mem_level.load(Ordering::SeqCst) };
                logf!(
                    "ikernel: jetsam: pid %d (%s, host %d) shed at memory level %d (available %ld of %ld kB)",
                    v.pid,
                    v.path.as_ptr(),
                    v.host,
                    lvl,
                    avail_kb,
                    total_kb
                );
            }
        }
    });
}

#[derive(Clone, Copy)]
struct Child {
    slot: usize,
    host: libc::pid_t,
    pid: i32,
}

thread_local! {
    static t_kids: RefCell<Vec<Child>> = const { RefCell::new(Vec::new()) };
}

/// A process that is killed (SIGKILL from another guest, from Android, a crash inside the
/// kernel) never gets to say so. Its parent finds out here: called from time to time in
/// every process that has children, it marks those that have died exited (EVFILT_PROC
/// then tells the guest, which reaps them) and ends their tasks. Returns whether this
/// process has children that run.
pub fn poll_children() -> bool {
    let t = table_ptr();
    let my_pid = self_pid();
    let running = t_kids.with(|cell| {
        let mut kids = cell.borrow_mut();
        kids.clear();
        // SAFETY: t is the live shared process table; lock guards procs.
        unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            for k in 0..kMaxProcs {
                let p = addr_of!((*t).procs[k]);
                if !(*p).used || (*p).exited || (*p).ppid != my_pid || (*p).host_pid <= 0 {
                    continue;
                }
                kids.push(Child { slot: k, host: (*p).host_pid, pid: (*p).pid });
            }
        }
        let mut running = false;
        for &kid in kids.iter() {
            // SAFETY: local zeroed siginfo_t passed to waitid(2).
            let (wait_ok, pid_seen, code, st) = unsafe {
                let mut si: libc::siginfo_t = core::mem::zeroed();
                // WNOWAIT: the guest's wait4 collects it.
                let r = libc::waitid(
                    libc::P_PID,
                    kid.host as libc::id_t,
                    &mut si,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                );
                (r == 0, si_pid(&si), si.si_code, si_status(&si))
            };
            if !wait_ok || pid_seen == 0 {
                running = true;
                continue;
            }
            // SAFETY: t is the live shared process table; lock guards procs[kid.slot].
            let (task, pid, path_copy, request) = unsafe {
                let _h = shm::Hold::new(&(*t).lock);
                let p = addr_of_mut!((*t).procs[kid.slot]);
                if !(*p).used || (*p).exited || (*p).pid != kid.pid || (*p).host_pid != kid.host {
                    continue;
                }
                let pid = (*p).pid;
                let path_copy = (*p).path;
                (*p).status = if code == CLD_EXITED { (st & 0xff) << 8 } else { linux_signal_to_darwin(st) & 0x7f };
                (*p).exited = true;
                (*self_ptr()).child_exited.store(1, Ordering::Release);
                (take_task(p), pid, path_copy, (*p).kill_request)
            };
            if code == libc::CLD_KILLED && st == libc::SIGKILL && request.sender != 0 {
                // The pressure path already logged the victim and available memory.
                if request.sender > 0 {
                    logf!(
                        "ikernel: pid %d (%s, host %d) SIGKILL requested by guest pid %d (%s) namespace %u code %#llx",
                        pid,
                        path_copy.as_ptr(),
                        kid.host,
                        request.sender,
                        request.comm.as_ptr(),
                        request.namespace,
                        request.code
                    );
                }
            } else {
                logf!(
                    "ikernel: pid %d (%s, host %d) ended without notice: %s %d",
                    pid,
                    path_copy.as_ptr(),
                    kid.host,
                    if code == CLD_EXITED { c"exit status".as_ptr() } else { c"host signal".as_ptr() },
                    st
                );
            }
            if task >= 0 {
                ipc::task_destroy(task, kid.pid);
            }
            torch::release_process(kid.host);
            // SAFETY: t lives in the shared arena.
            unsafe { shm::wake_all(&(*t).events) };
        }
        running
    });
    if my_pid == 1 {
        shed_under_pressure();
    }
    running
}

// Return the same executable path that was checked, for process metadata and the loader.
fn checked_exec_path(requested: &CStr) -> Result<&CStr, c_int> {
    let mut hpath = [0u8; path::kMax];
    let effective_gpath = crate::gnss::gpsd_exec_override(requested).unwrap_or(requested);
    let e = path::resolve(effective_gpath, true, &mut hpath, None, None);
    if e != 0 {
        return Err(e);
    }
    // SAFETY: hpath is NUL-terminated by path::resolve.
    if unsafe { libc::access(hpath.as_ptr().cast(), libc::X_OK) } != 0 {
        return Err(d::err(errno()));
    }
    Ok(effective_gpath)
}

/// posix_spawn(pid_t* pid, const char* path, struct _posix_spawn_args_desc* adesc,
///             char** argv, char** envp)
pub fn posix_spawn(_c: &mut Ctx, a: &[u64]) -> Sys {
    // SAFETY: guest passed a NUL-terminated path string in a[1].
    let requested = unsafe { CStr::from_ptr(a[1] as *const c_char) };
    let effective_gpath = match checked_exec_path(requested) {
        Ok(path) => path,
        Err(e) => return Sys::fail(e),
    };
    let gpath = effective_gpath.as_ptr();
    let mut flags: i16 = 0;
    let mut fa: u64 = 0;
    let mut pa: u64 = 0;
    let mut sigdefault: u32 = 0;
    let mut sigmask: u32 = 0;
    let mut spawn_pgroup: i32 = 0;
    let mut persona: [u32; 4] = [0; 4];
    let mut have_persona = false;
    let mut spawn_sandbox = false;
    let mut spawn_container = [0u8; 512];
    if a[2] != 0 {
        // SAFETY: a[2] is the guest's _posix_spawn_args_desc pointer.
        unsafe {
            let desc = a[2] as *const u64;
            let attr = *desc.add(1);
            fa = *desc.add(3);
            pa = *desc.add(5);
            if *desc.add(6) >= 8 && *desc.add(7) != 0 {
                // _posix_spawn_mac_policy_extensions: {alloc, count, {policy name[128], data, length}...}.
                // Data for the "Sandbox" policy is sandbox_spawnattrs_t: container length at +0x0c and
                // null-terminated container path at +0x50 (_sandbox_spawnattrs_setcontainer).
                let mx = *desc.add(7) as *const u8;
                let count = ptr::read_unaligned(mx.add(4).cast::<i32>());
                let mut i: i32 = 0;
                while i < count && 8 + (i as u64 + 1) * 144 <= *desc.add(6) {
                    let ent = mx.add(8 + (i as usize) * 144);
                    if libc::strncmp(ent.cast(), c"Sandbox".as_ptr(), 128) == 0 {
                        spawn_sandbox = true;
                        let sdata = ptr::read_unaligned(ent.add(128).cast::<u64>());
                        let slen = ptr::read_unaligned(ent.add(136).cast::<u64>());
                        if sdata != 0 && slen > 0x50 && vm::range_in_guest(sdata, 0x51) {
                            let clen = ptr::read_unaligned((sdata + 0x0c) as *const u32);
                            if clen > 0
                                && (clen as usize) < spawn_container.len()
                                && 0x50u64 + u64::from(clen) <= slen
                                && vm::range_in_guest(sdata + 0x50, u64::from(clen))
                            {
                                ptr::copy_nonoverlapping(
                                    (sdata + 0x50) as *const u8,
                                    spawn_container.as_mut_ptr(),
                                    clen as usize,
                                );
                                spawn_container[clen as usize] = 0;
                            } else {
                                let cp = (sdata + 0x50) as *const u8;
                                if *cp == b'/' {
                                    let mut maxn = slen - 0x50;
                                    if maxn >= spawn_container.len() as u64 {
                                        maxn = (spawn_container.len() - 1) as u64;
                                    }
                                    let n = libc::strnlen(cp.cast(), maxn as usize);
                                    ptr::copy_nonoverlapping(cp, spawn_container.as_mut_ptr(), n);
                                    spawn_container[n] = 0;
                                }
                            }
                        }
                    }
                    i += 1;
                }
            }
            if *desc.add(10) >= 16 && *desc.add(11) != 0 {
                // _posix_spawn_persona_info: id, flags, uid, gid, ...
                ptr::copy_nonoverlapping((*desc.add(11)) as *const u8, persona.as_mut_ptr().cast::<u8>(), 16);
                have_persona = true;
            }
            if attr != 0 {
                // Darwin _posix_spawnattr: psa_flags (+0), psa_sigdefault (+4), psa_sigmask (+8), psa_pgroup (+12).
                flags = ptr::read_unaligned(attr as *const i16);
                sigdefault = ptr::read_unaligned((attr + 4) as *const u32);
                sigmask = ptr::read_unaligned((attr + 8) as *const u32);
                spawn_pgroup = ptr::read_unaligned((attr + 12) as *const i32);
            }
        }
        if have_persona {
            ilog!(
                kLoad,
                "posix_spawn %s: persona id %u flags %#x uid %u gid %u",
                gpath,
                persona[0],
                persona[1],
                persona[2],
                persona[3]
            );
        }
    }
    let setexec = (flags & 0x40) != 0;
    let want_setpgroup = (flags & 0x02) != 0 && (flags & 0x400) == 0;
    let t = table_ptr();
    if want_setpgroup {
        if spawn_pgroup < 0 {
            return Sys::fail(d::EINVAL_);
        }
        if setexec {
            // XNU ends the process when SETEXEC cannot set the group (tests/abi/spawn_group.c).
            // Check before changing credentials, ports or files, and never enter the new image.
            if setpgid(0, spawn_pgroup).err != 0 {
                trap::guest_crashed(libc::SIGKILL);
            }
        } else if spawn_pgroup > 0 {
            let found = unsafe {
                let _h = shm::Hold::new(&(*t).lock);
                let s = self_ptr();
                let self_sid = if (*s).sid != 0 { (*s).sid } else { kProcessGroup };
                let mut found = false;
                for k in 0..kMaxProcs {
                    let p = addr_of!((*t).procs[k]);
                    let p_sid = if (*p).sid != 0 { (*p).sid } else { kProcessGroup };
                    if (*p).used && !(*p).exited && (*p).pgid == spawn_pgroup && p_sid == self_sid && (*p).host_pgid > 0
                    {
                        found = true;
                        break;
                    }
                }
                if !found {
                    let leader = by_pid(t, spawn_pgroup);
                    if !leader.is_null()
                        && !(*leader).exited
                        && (if (*leader).sid != 0 { (*leader).sid } else { kProcessGroup }) == self_sid
                        && (*leader).host_pid > 0
                    {
                        found = true;
                    }
                }
                found
            };
            if !found {
                return Sys::fail(d::EPERM_);
            }
        }
    }

    // SAFETY: a[3] and a[4] are guest argv/envp arrays.
    let argv = unsafe { copy_strings(a[3], &[]) };
    let mut added: [*const c_char; kGuestEnvCap] = [null(); kGuestEnvCap];
    let nadded = guest_env(effective_gpath, &mut added);
    let insert = service_dylib(effective_gpath);
    // SAFETY: a[4] is guest envp; added[..nadded] are valid C strings.
    let envp = unsafe { copy_env_strings(a[4], &added[..nadded], insert) };
    if insert == Some(kUltraIslandDylibPath.to_bytes()) && !g_ultra_island_logged.swap(true, Ordering::Relaxed) {
        // SAFETY: envp is the live array returned by copy_env_strings.
        let model = unsafe { find_env_value(envp, b"ONEIOS_ULTRA_MODEL=") };
        logf!(
            "ikernel: ultra-island: injecting %s into SpringBoard (ONEIOS_ULTRA_MODEL=%s)",
            kUltraIslandDylibPath.as_ptr(),
            model.unwrap_or(c"<unset>".as_ptr())
        );
    }
    if spawn_container[0] == 0 && !envp.is_null() {
        // Fallback when launchd/runningboardd passes the app's Data container via
        // CFFIXED_USER_HOME or HOME without sandbox_spawnattrs_setcontainer.
        let is_container_home = |v: &[u8]| {
            v.starts_with(b"/private/var/mobile/Containers/Data/")
                || v.starts_with(b"/var/mobile/Containers/Data/")
                || v.starts_with(b"/private/var/containers/Data/")
        };
        let mut found: Option<&[u8]> = None;
        // SAFETY: envp is a null-terminated array of strdup'd C strings.
        unsafe {
            let mut s = envp;
            while !(*s).is_null() {
                let bytes = CStr::from_ptr(*s).to_bytes();
                if let Some(rest) = bytes.strip_prefix(b"CFFIXED_USER_HOME=") {
                    if is_container_home(rest) {
                        found = Some(rest);
                        break;
                    }
                }
                if found.is_none() {
                    if let Some(rest) = bytes.strip_prefix(b"HOME=") {
                        if is_container_home(rest) {
                            found = Some(rest);
                        }
                    }
                }
                s = s.add(1);
            }
        }
        if let Some(f) = found {
            copy_cstr(&mut spawn_container, f);
        }
    }

    let pid: i32;
    let slot: c_int; // the child's task
    let pslot: usize; // its process table slot
    if setexec {
        // SAFETY: t is the live shared process table; self_ptr() is this process's slot.
        unsafe {
            let s = self_ptr();
            pid = (*s).pid;
            slot = (*s).task;
            pslot = g_self.load(Ordering::Relaxed) as usize;
            if have_persona {
                let _h = shm::Hold::new(&(*t).lock);
                adopt_persona(s, &persona);
            }
            if spawn_sandbox {
                (*s).sandboxed = true;
            }
            if spawn_container[0] != 0 {
                let _h = shm::Hold::new(&(*t).lock);
                copy_cstr(&mut (*s).container, cbuf(&spawn_container).to_bytes());
            }
        }
    } else {
        if guest_sigchld_autoreap() {
            reap_auto_reaped_children();
        }
        // SAFETY: t is the live shared process table; lock guards slot allocation.
        let alloc = unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            let mut found_slot: Option<usize> = None;
            for k in 0..kMaxProcs {
                if !(*t).procs[k].used {
                    found_slot = Some(k);
                    break;
                }
            }
            let Some(ps) = found_slot else {
                return {
                    free_strings(argv);
                    free_strings(envp);
                    Sys::fail(d::EAGAIN_)
                };
            };
            let new_pid = (*t).next_pid;
            (*t).next_pid += 1;
            let s = self_ptr();
            let new_slot = ipc::task_create_for_spawn(new_pid, (*s).task);
            if new_slot < 0 {
                free_strings(argv);
                free_strings(envp);
                return Sys::fail(d::EAGAIN_);
            }
            let p = addr_of_mut!((*t).procs[ps]);
            ptr::write_bytes(p, 0, 1);
            (*p).used = true;
            (*p).pid = new_pid;
            (*p).ppid = (*s).pid;
            (*p).pgid = if (*s).pgid != 0 { (*s).pgid } else { kProcessGroup };
            (*p).sid = if (*s).sid != 0 { (*s).sid } else { kProcessGroup };
            (*p).host_pgid = (*s).host_pgid;
            (*p).cred = (*s).cred;
            (*p).persona = (*s).persona;
            (*p).asid = if (*s).asid != 0 { (*s).asid } else { 100000 };
            (*p).sandboxed = (*s).sandboxed || spawn_sandbox;
            if spawn_container[0] != 0 {
                copy_cstr(&mut (*p).container, cbuf(&spawn_container).to_bytes());
            } else {
                (*p).container = (*s).container;
            }
            if have_persona {
                adopt_persona(p, &persona);
            }
            (*s).forks = (*s).forks.wrapping_add(1);
            shm::wake_all(&(*t).events);
            (*p).task = new_slot;
            (*p).suspend_count.store(if (flags & 0x80) != 0 { 1 } else { 0 }, Ordering::Relaxed); // POSIX_SPAWN_START_SUSPENDED
            copy_cstr(&mut (*p).path, effective_gpath.to_bytes());
            set_comm(p, effective_gpath);
            (new_pid, new_slot, ps)
        };
        pid = alloc.0;
        slot = alloc.1;
        pslot = alloc.2;
    }

    // Port actions: special ports for the child (TASK_BOOTSTRAP_PORT, ...).
    if pa != 0 {
        // SAFETY: pa points to guest _posix_spawn_port_actions.
        let count = unsafe { ptr::read_unaligned((pa + 4) as *const c_int) };
        let limit = count.clamp(0, 4096) as usize; // a job with many services has hundreds (watch ports)
        for i in 0..limit {
            // SAFETY: each port action is 24 bytes starting at pa + 8.
            let (ty, port, which) = unsafe {
                let act = (pa as *const u8).add(8 + i * 24);
                (
                    ptr::read_unaligned(act.cast::<c_int>()),
                    ptr::read_unaligned(act.add(8).cast::<u32>()),
                    ptr::read_unaligned(act.add(20).cast::<c_int>()),
                )
            };
            ilog!(kLoad, "posix_spawn %s: port action type %d port %#x which %d", gpath, ty, port, which);
            if ty == 0 {
                ipc::special_port_set(slot, which, port); // PSPA_SPECIAL
            } else if ty == 2 {
                // PSPA_AU_SESSION
                let mut asid_val: u64 = 0;
                if ipc::kobject_of(port, Some(&mut asid_val)) == mig::Kobj::kAuditSession && asid_val != 0 {
                    // SAFETY: lock guards procs[pslot].asid.
                    unsafe {
                        let _h = shm::Hold::new(&(*t).lock);
                        (*t).procs[pslot].asid = asid_val as i32;
                    }
                }
            } else if ty == 4 {
                ipc::registered_set(slot, which, port); // PSPA_REGISTERED_PORTS
            } else {
                ilog!(kMissing, "posix_spawn port action type %d", ty);
            }
        }
    }

    let finish = |result: Sys| {
        // SAFETY: argv and envp were allocated by copy_strings.
        unsafe {
            free_strings(argv);
            free_strings(envp);
        }
        result
    };

    let host = if setexec { 0 } else { fork_guest() };
    if host < 0 {
        let e = errno();
        discard_child(pslot, slot, pid, 0);
        return finish(Sys::fail(d::err(e)));
    }
    if host > 0 {
        // SAFETY: lock guards procs[pslot].host_pid.
        unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            let p = addr_of_mut!((*t).procs[pslot]);
            if (*p).used && (*p).pid == pid {
                (*p).host_pid = host;
            }
        }
        if want_setpgroup {
            let pr = setpgid(pid, spawn_pgroup);
            if pr.err != 0 {
                let want_pgid = if spawn_pgroup != 0 { spawn_pgroup } else { pid };
                if pgid_of(pid) != want_pgid {
                    // SAFETY: plain kill and waitpid on our freshly forked child.
                    unsafe {
                        libc::kill(host, libc::SIGKILL);
                        let mut st: c_int = 0;
                        while libc::waitpid(host, &mut st, 0) < 0 && errno() == libc::EINTR {}
                    }
                    discard_child(pslot, slot, pid, host);
                    return finish(pr);
                }
            }
        }
        if a[0] != 0 {
            // SAFETY: guest pid_t* out pointer.
            unsafe { ptr::write_unaligned(a[0] as *mut i32, pid) };
        }
        ilog!(kTrap, "  posix_spawn %s -> pid %d (host %d, task %d)", gpath, pid, host, slot);
        return finish(Sys::ok(0));
    }

    // Child (or exec in place).
    if !setexec {
        g_self.store(pslot as i32, Ordering::Relaxed);
        // SAFETY: lock guards procs[pslot].host_pid.
        unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            (*t).procs[pslot].host_pid = libc::getpid();
        }
        ipc::become_task(slot);
        threads::reset_after_fork();
        kevent::reset_after_fork();
        gpu::reset_after_fork();
        iosurface::reset_after_fork();
        iokit::reset_after_fork();
        trap::reset_sync_after_fork();
        guest_signals_on_fork(current_thread());
        trap::necp_reset(trap::NecpReset::Spawn);
    }

    if setexec {
        crate::bsd_aio::exec();
    }
    // File actions.
    let mut keep = [false; 1025];
    if fa != 0 {
        // SAFETY: fa points to guest _posix_spawn_file_actions.
        let count = unsafe { ptr::read_unaligned((fa + 4) as *const c_int) };
        let limit = count.clamp(0, 256) as usize;
        for i in 0..limit {
            // SAFETY: each file action is 1040 bytes starting at fa + 8.
            let act = unsafe { (fa as *const u8).add(8 + i * 1040) };
            let (ty, fd) =
                unsafe { (ptr::read_unaligned(act.cast::<c_int>()), ptr::read_unaligned(act.add(4).cast::<c_int>())) };
            if ty == 2 {
                // SAFETY: DUP2 action stores newfd at +8.
                let nfd = unsafe { ptr::read_unaligned(act.add(8).cast::<c_int>()) };
                if (0..1024).contains(&nfd) {
                    keep[nfd as usize] = true;
                }
            } else if (0..1024).contains(&fd) && ty != 1 {
                keep[fd as usize] = true;
            }
            // POSIX_SPAWN_SETEXEC keeps this process's kevent state (no reset_after_fork): the
            // descriptor an action closes or replaces is no longer the socket it held back.
            if ty == 1 {
                if setexec {
                    kevent::socket_gone(fd);
                }
                trap::net_fd_closed(fd);
            }
            match ty {
                0 => {
                    // OPEN
                    // SAFETY: OPEN action has oflag (+8), mode (+12), path (+14).
                    let (oflag, mode, fpath) = unsafe {
                        (
                            ptr::read_unaligned(act.add(8).cast::<c_int>()),
                            ptr::read_unaligned(act.add(12).cast::<u16>()),
                            CStr::from_ptr(act.add(14).cast()),
                        )
                    };
                    let mut hp = [0u8; path::kMax];
                    if path::resolve(fpath, (oflag & d::O_NOFOLLOW_) == 0, &mut hp, None, None) == 0 {
                        // SAFETY: hp is NUL-terminated by path::resolve.
                        unsafe {
                            let nfd = libc::open(hp.as_ptr().cast(), d::open_flags_to_linux(oflag), mode as c_uint);
                            if nfd >= 0 && nfd != fd {
                                if libc::dup2(nfd, fd) >= 0 {
                                    if setexec {
                                        kevent::socket_gone(fd);
                                    }
                                    trap::net_fd_closed(fd);
                                }
                                libc::close(nfd);
                            }
                        }
                    }
                }
                1 => {
                    // CLOSE
                    // SAFETY: plain close(2).
                    unsafe { libc::close(fd) };
                }
                2 => {
                    // DUP2
                    // SAFETY: DUP2 action stores newfd at +8.
                    unsafe {
                        let nfd = ptr::read_unaligned(act.add(8).cast::<c_int>());
                        if libc::dup2(fd, nfd) >= 0 && fd != nfd {
                            if setexec {
                                kevent::socket_duplicated(fd, nfd);
                            }
                            trap::net_fd_closed(nfd);
                            trap::necp_duplicated(fd, nfd, false);
                        }
                    }
                }
                3 => {
                    // INHERIT
                    // SAFETY: plain fcntl(2).
                    unsafe {
                        let fl = libc::fcntl(fd, libc::F_GETFD);
                        if fl >= 0 {
                            libc::fcntl(fd, libc::F_SETFD, fl & !libc::FD_CLOEXEC);
                        }
                    }
                }
                5 => {
                    // CHDIR
                    // SAFETY: CHDIR action stores path at +8.
                    let dir = unsafe { CStr::from_ptr(act.add(8).cast()) };
                    path::chdir(dir);
                }
                _ => {
                    ilog!(kMissing, "posix_spawn file action %d", ty);
                }
            }
        }
    }
    if (flags & 0x4000) != 0 {
        // CLOEXEC_DEFAULT: descriptors no action named are closed
        for fd in 0..1024 as c_int {
            if !keep[fd as usize] && fd != kLogFd {
                if setexec {
                    kevent::socket_gone(fd);
                }
                trap::net_fd_closed(fd);
                // SAFETY: plain close(2).
                unsafe { libc::close(fd) };
            }
        }
    }
    if (flags & 0x400) != 0 {
        let _ = setsid(); // POSIX_SPAWN_SETSID
    } else if want_setpgroup && !setexec {
        let _ = setpgid(0, spawn_pgroup); // also set by the parent
    }
    if (flags & 0x04) != 0 {
        // POSIX_SPAWN_SETSIGDEF: reset specified signals to SIG_DFL
        guest_signals_reset_default(sigdefault);
    }
    if (flags & 0x08) != 0 {
        // POSIX_SPAWN_SETSIGMASK: apply signal mask
        guest_signals_set_mask(current_thread(), sigmask);
    }
    if setexec {
        note_exec();
    }
    trap::necp_reset(trap::NecpReset::Exec);
    exec_image(effective_gpath, argv.cast(), envp.cast());
}

/// fork(): the child is a copy of this process (the host's fork) with only the calling
/// thread, as a new task with an empty port space that inherits the special ports.
/// Returns the child's pid and 0 to the parent, and (anything, 1) to the child.
pub fn fork() -> Sys {
    if guest_sigchld_autoreap() {
        reap_auto_reaped_children();
    }
    let t = table_ptr();
    let (pid, slot, pslot) = unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let mut found_slot: Option<usize> = None;
        for k in 0..kMaxProcs {
            if !(*t).procs[k].used {
                found_slot = Some(k);
                break;
            }
        }
        let Some(ps) = found_slot else {
            return Sys::fail(d::EAGAIN_);
        };
        let pid = (*t).next_pid;
        (*t).next_pid += 1;
        let s = self_ptr();
        let slot = ipc::task_create_for_spawn(pid, (*s).task);
        if slot < 0 {
            return Sys::fail(d::EAGAIN_);
        }
        let p = addr_of_mut!((*t).procs[ps]);
        ptr::write_bytes(p, 0, 1);
        (*p).used = true;
        (*p).pid = pid;
        (*p).ppid = (*s).pid;
        (*p).pgid = if (*s).pgid != 0 { (*s).pgid } else { kProcessGroup };
        (*p).sid = if (*s).sid != 0 { (*s).sid } else { kProcessGroup };
        (*p).host_pgid = (*s).host_pgid;
        (*p).cred = (*s).cred;
        (*p).persona = (*s).persona;
        (*p).asid = if (*s).asid != 0 { (*s).asid } else { 100000 };
        (*p).sandboxed = (*s).sandboxed;
        (*p).container = (*s).container;
        (*p).task = slot;
        copy_cstr(&mut (*p).path, cbuf(&(*s).path).to_bytes());
        (*p).comm = (*s).comm;
        (*s).forks = (*s).forks.wrapping_add(1);
        shm::wake_all(&(*t).events);
        (pid, slot, ps)
    };
    let host = fork_guest();
    if host < 0 {
        let e = errno();
        discard_child(pslot, slot, pid, 0);
        return Sys::fail(d::err(e));
    }
    if host > 0 {
        // SAFETY: lock guards procs[pslot].host_pid.
        unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            let p = addr_of_mut!((*t).procs[pslot]);
            if (*p).used && (*p).pid == pid {
                (*p).host_pid = host;
            }
        }
        ilog!(kTrap, "  fork -> pid %d (host %d, task %d)", pid, host, slot);
        return Sys::ok2(pid as u64, 0);
    }
    g_self.store(pslot as i32, Ordering::Relaxed);
    // SAFETY: lock guards procs[pslot].host_pid.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        (*t).procs[pslot].host_pid = libc::getpid();
    }
    ipc::become_task(slot);
    threads::reset_after_fork();
    kevent::reset_after_fork();
    gpu::reset_after_fork();
    iosurface::reset_after_fork();
    iokit::reset_after_fork();
    trap::reset_sync_after_fork();
    let th = current_thread();
    if !th.is_null() {
        guest_signals_on_fork(th);
        let thread_port = ipc::ThreadPort::create();
        // SAFETY: th is this thread's live ThreadHost block.
        unsafe {
            (*th).host_tid = libc::gettid();
            (*th).set_thread_port(thread_port);
            (*th).reply_port = 0;
        }
    }
    trap::necp_reset(trap::NecpReset::Fork);
    Sys::ok2(pid as u64, 1)
}

/// execve(path, argv, envp)
pub fn execve(_c: &mut Ctx, a: &[u64]) -> Sys {
    // SAFETY: guest passed a NUL-terminated path string in a[0].
    let requested = unsafe { CStr::from_ptr(a[0] as *const c_char) };
    let effective_gpath = match checked_exec_path(requested) {
        Ok(path) => path,
        Err(e) => return Sys::fail(e),
    };
    let mut path_copy = [0u8; 1024];
    copy_cstr(&mut path_copy, effective_gpath.to_bytes());
    // SAFETY: a[1] and a[2] are guest argv/envp arrays.
    let argv = unsafe { copy_strings(a[1], &[]) };
    let mut added: [*const c_char; kGuestEnvCap] = [null(); kGuestEnvCap];
    let nadded = guest_env(effective_gpath, &mut added);
    let insert = service_dylib(effective_gpath);
    // SAFETY: a[2] is guest envp; added[..nadded] are valid C strings.
    let envp = unsafe { copy_env_strings(a[2], &added[..nadded], insert) };
    if insert == Some(kUltraIslandDylibPath.to_bytes()) && !g_ultra_island_logged.swap(true, Ordering::Relaxed) {
        // SAFETY: envp is the live array returned by copy_env_strings.
        let model = unsafe { find_env_value(envp, b"ONEIOS_ULTRA_MODEL=") };
        logf!(
            "ikernel: ultra-island: injecting %s into SpringBoard (ONEIOS_ULTRA_MODEL=%s)",
            kUltraIslandDylibPath.as_ptr(),
            model.unwrap_or(c"<unset>".as_ptr())
        );
    }
    // Other threads of the old image end with it (exec keeps only the calling thread).
    crate::bsd_aio::exec();
    threads::kill_others();
    threads::reset_after_fork();
    kevent::reset_after_fork();
    gpu::reset_after_fork();
    iosurface::reset_after_fork();
    iokit::reset_after_fork();
    trap::reset_sync_after_fork();
    note_exec();
    trap::necp_reset(trap::NecpReset::Exec);
    exec_image(cbuf(&path_copy), argv.cast(), envp.cast());
}

// The identity the calling thread has assumed (settid), if any: that of the process whose
// pid is t_assumed_by. A fork's child (another pid) acts as its process again: XNU takes
// the child's credentials from the process, not from the forking thread.
thread_local! {
    static t_assumed_by: Cell<i32> = const { Cell::new(0) }; // 0: none
    static t_cred: UnsafeCell<Cred> = const {
        UnsafeCell::new(Cred { ruid: 0, euid: 0, svuid: 0, rgid: 0, egid: 0, svgid: 0 })
    };
}

fn assumed() -> bool {
    let by = t_assumed_by.with(|c| c.get());
    by != 0 && by == self_pid()
}

/// The calling thread's: the process's, unless the thread has assumed another identity
/// (settid, pthread_setugid_np), which then is what it acts as. (C++ returns Cred&.)
pub fn cred() -> *mut Cred {
    if assumed() {
        t_cred.with(|c| c.get())
    } else {
        // SAFETY: self_ptr() is this process's live Proc slot.
        unsafe { addr_of_mut!((*self_ptr()).cred) }
    }
}

/// Whether the calling thread acts as an identity it assumed (settid), not as its process.
pub fn assumed_identity() -> bool {
    assumed()
}

/// settid: the calling thread takes uid/gid as its identity, or goes back to the
/// process's when uid is kAuthIdNone. Returns 0 or a Darwin errno.
pub fn assume_identity(uid: u32, gid: u32) -> c_int {
    // SAFETY: self_ptr() is this process's live Proc slot.
    let euid = unsafe { (*self_ptr()).cred.euid };
    if euid != 0 {
        return d::EPERM_;
    }
    if uid == kAuthIdNone {
        if !assumed() {
            return d::EPERM_;
        }
        t_assumed_by.with(|c| c.set(0));
        return 0;
    }
    if assumed() {
        return d::EPERM_;
    }
    t_cred.with(|c| {
        // SAFETY: thread-local cell, accessed only by the current thread.
        unsafe {
            *c.get() = Cred { ruid: uid, euid: uid, svuid: uid, rgid: gid, egid: gid, svgid: gid };
        }
    });
    t_assumed_by.with(|c| c.set(self_pid()));
    0
}

// The Sandbox policy. Profiles are not evaluated here, so nothing is ever denied; what is
// kept is whether a process has had one applied, which programs ask about themselves
// (sandbox_check with no operation) and some insist on.
/// Whether a sandbox profile has been applied to a process (at spawn, or by itself).
pub fn set_sandboxed() {
    // SAFETY: self_ptr() is this process's live Proc slot.
    unsafe { (*self_ptr()).sandboxed = true };
}

pub fn sandboxed(pid: i32) -> bool {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        !p.is_null() && (*p).sandboxed
    }
}

/// The sandbox data container path of a process (empty if uncontainerized).
pub fn set_container(pid: i32, path_in: &CStr) {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let target = if pid != 0 { pid } else { (*self_ptr()).pid };
        let p = by_pid(t, target);
        if p.is_null() {
            return;
        }
        let b = path_in.to_bytes();
        if !b.is_empty() {
            copy_cstr(&mut (*p).container, b);
        } else {
            (*p).container[0] = 0;
        }
    }
}

/// A targeted sandbox container extension takes effect only when the recipient consumes it.
pub fn issue_container(pid: i32, path_in: &CStr) {
    let b = path_in.to_bytes();
    if pid <= 0 || b.first().copied() != Some(b'/') || b.len() >= 512 {
        return;
    }
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if !p.is_null() {
            copy_cstr(&mut (*p).pending_container, b);
        }
    }
}

pub fn consume_container(path_in: &CStr) {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = self_ptr();
        if (*p).pending_container[0] == 0 || cbuf(&(*p).pending_container) != path_in {
            return;
        }
        copy_cstr(&mut (*p).container, cbuf(&(*p).pending_container).to_bytes());
        (*p).pending_container[0] = 0;
    }
}

/// out.len() is the C++ cap.
pub fn container_of_pid(pid: i32, out: &mut [u8]) -> bool {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let target = if pid != 0 { pid } else { (*self_ptr()).pid };
        let p = by_pid(t, target);
        if p.is_null() || (*p).container[0] == 0 {
            return false;
        }
        copy_cstr(out, cbuf(&(*p).container).to_bytes());
        true
    }
}

pub fn persona_of_pid(pid: i32) -> u32 {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    let persona = unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if p.is_null() {
            return kNoPersona;
        }
        (*p).persona
    };
    if persona == kNoPersona && identity::watch() {
        return kSystemPersona;
    }
    persona
}

/// The audit session id (au_asid_t) of this process or another (default 100000).
pub fn asid() -> i32 {
    // SAFETY: self_ptr() is this process's live Proc slot.
    let v = unsafe { (*self_ptr()).asid };
    if v != 0 {
        v
    } else {
        100000
    }
}

pub fn set_asid(id: i32) {
    let t = table_ptr();
    // SAFETY: lock guards self_ptr().asid.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        (*self_ptr()).asid = if id != 0 { id } else { 100000 };
    }
}

pub fn asid_of_pid(pid: i32) -> i32 {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if !p.is_null() && (*p).asid != 0 {
            (*p).asid
        } else {
            100000
        }
    }
}

/// Another process's credentials (false: no such process).
pub fn cred_of_pid(pid: i32, out: &mut Cred) -> bool {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if p.is_null() {
            return false;
        }
        *out = (*p).cred;
        true
    }
}

/// The host pids of the guest processes that run (up to out.len()). Returns how many.
pub fn host_pids(out: &mut [i32]) -> c_int {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let mut n = 0usize;
        for k in 0..kMaxProcs {
            let p = addr_of!((*t).procs[k]);
            if (*p).used && !(*p).exited && (*p).host_pid > 0 && n < out.len() {
                out[n] = (*p).host_pid;
                n += 1;
            }
        }
        n as c_int
    }
}

/// -1: no such process.
pub fn host_pid_of(pid: i32) -> i32 {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if !p.is_null() {
            (*p).host_pid
        } else {
            -1
        }
    }
}

pub fn setsid() -> Sys {
    let t = table_ptr();
    // SAFETY: plain setsid(2).
    let r = unsafe { libc::setsid() };
    if r < 0 {
        // Allow best-effort fallback only when the first guest process (pid 1) inherited host
        // process-group leadership from its launcher; real forked children get POSIX EPERM if
        // already a process group leader.
        // SAFETY: lock guards self_ptr().
        return unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            let s = self_ptr();
            if (*s).pid != 1 && (*s).pgid == (*s).pid {
                return Sys::fail(d::EPERM_);
            }
            (*s).sid = (*s).pid;
            (*s).pgid = (*s).pid;
            (*s).host_pgid = libc::getpgrp();
            Sys::ok((*s).pid as u64)
        };
    }
    // SAFETY: lock guards self_ptr().
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let s = self_ptr();
        (*s).sid = (*s).pid;
        (*s).pgid = (*s).pid;
        (*s).host_pgid = r;
        Sys::ok((*s).pid as u64)
    }
}

pub fn getsid(gpid: i32) -> Sys {
    if gpid < 0 {
        return Sys::fail(d::EINVAL_);
    }
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let target = if gpid != 0 { gpid } else { (*self_ptr()).pid };
        let p = by_pid(t, target);
        if p.is_null() || (*p).exited {
            return Sys::fail(d::ESRCH_);
        }
        let sid = if (*p).sid != 0 { (*p).sid } else { kProcessGroup };
        Sys::ok(sid as u64)
    }
}

pub fn setpgid(gpid: i32, gpgid: i32) -> Sys {
    if gpid < 0 || gpgid < 0 {
        return Sys::fail(d::EINVAL_);
    }
    let t = table_ptr();
    let target_gpid = if gpid != 0 { gpid } else { self_pid() };
    let target_gpgid = if gpgid != 0 { gpgid } else { target_gpid };
    let (target_hpid, target_hpgid) = unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let target = by_pid(t, target_gpid);
        if target.is_null() || (*target).exited {
            return Sys::fail(d::ESRCH_);
        }
        // The first guest process can lead a session without leading its host's.
        if (*target).sid == (*target).pid {
            return Sys::fail(d::EPERM_);
        }
        let thpid = (*target).host_pid;
        let mut thpgid: libc::pid_t = -1;
        if target_gpgid == target_gpid {
            thpgid = (*target).host_pid;
        } else {
            for k in 0..kMaxProcs {
                let p = addr_of!((*t).procs[k]);
                if (*p).used
                    && !(*p).exited
                    && (*p).pgid == target_gpgid
                    && (*p).sid == (*target).sid
                    && (*p).host_pgid > 0
                {
                    thpgid = (*p).host_pgid;
                    break;
                }
            }
            if thpgid <= 0 {
                let leader = by_pid(t, target_gpgid);
                if !leader.is_null() && !(*leader).exited && (*leader).sid == (*target).sid && (*leader).host_pid > 0 {
                    thpgid = (*leader).host_pid;
                }
            }
            if thpgid <= 0 {
                return Sys::fail(d::EPERM_);
            }
        }
        (thpid, thpgid)
    };
    // SAFETY: plain setpgid(2).
    if unsafe { libc::setpgid(target_hpid, target_hpgid) } != 0 {
        return Sys::fail(d::err(errno()));
    }
    // SAFETY: lock guards target's pgid/host_pgid.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let target = by_pid(t, target_gpid);
        if !target.is_null() {
            (*target).pgid = target_gpgid;
            (*target).host_pgid = target_hpgid;
        }
    }
    Sys::ok(0)
}

pub fn getpgid(gpid: i32) -> Sys {
    if gpid < 0 {
        return Sys::fail(d::EINVAL_);
    }
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let target = if gpid != 0 { gpid } else { (*self_ptr()).pid };
        let p = by_pid(t, target);
        if p.is_null() || (*p).exited {
            return Sys::fail(d::ESRCH_);
        }
        let pgid = if (*p).pgid != 0 { (*p).pgid } else { kProcessGroup };
        Sys::ok(pgid as u64)
    }
}

pub fn pgid_of(gpid: i32) -> i32 {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let target = if gpid != 0 { gpid } else { (*self_ptr()).pid };
        let p = by_pid(t, target);
        if !p.is_null() && (*p).pgid != 0 {
            (*p).pgid
        } else {
            kProcessGroup
        }
    }
}

pub fn host_pgid_of_guest(guest_pgid: i32) -> i32 {
    if guest_pgid <= 0 {
        return -1;
    }
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        for k in 0..kMaxProcs {
            let p = addr_of!((*t).procs[k]);
            if (*p).used && !(*p).exited && (*p).pgid == guest_pgid && (*p).host_pgid > 0 {
                return (*p).host_pgid;
            }
        }
        let leader = by_pid(t, guest_pgid);
        if !leader.is_null() && !(*leader).exited && (*leader).host_pid > 0 {
            return (*leader).host_pid;
        }
        -1
    }
}

pub fn guest_pgid_of_host(host_pgid: i32) -> i32 {
    if host_pgid <= 0 {
        return kProcessGroup;
    }
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        for k in 0..kMaxProcs {
            let p = addr_of!((*t).procs[k]);
            if (*p).used && !(*p).exited && (*p).host_pgid == host_pgid && (*p).pgid > 0 {
                return (*p).pgid;
            }
        }
        for k in 0..kMaxProcs {
            let p = addr_of!((*t).procs[k]);
            if (*p).used && (*p).host_pgid == host_pgid && (*p).pgid > 0 {
                return (*p).pgid;
            }
        }
        let leader = by_host_pid(t, host_pgid);
        if !leader.is_null() {
            return if (*leader).pgid != 0 { (*leader).pgid } else { (*leader).pid };
        }
        kProcessGroup
    }
}

/// -1: not a guest process.
pub fn guest_pid_of(host_pid: i32) -> i32 {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_host_pid(t, host_pid);
        if !p.is_null() {
            (*p).pid
        } else {
            -1
        }
    }
}

/// Lock-free scan safe inside signal handlers.
pub fn guest_pid_of_signal_safe(host_pid: i32) -> i32 {
    let t = table_ptr();
    if t.is_null() || host_pid <= 0 {
        return -1;
    }
    for i in 0..kMaxProcs {
        // SAFETY: t is the live shared table; atomic loads match proc.cpp's lock-free scan.
        unsafe {
            let p = addr_of_mut!((*t).procs[i]);
            let used = AtomicU8::from_ptr(addr_of_mut!((*p).used).cast::<u8>());
            if used.load(Ordering::Acquire) == 0 {
                continue;
            }
            let hp = AtomicI32::from_ptr(addr_of_mut!((*p).host_pid));
            if hp.load(Ordering::Relaxed) == host_pid {
                let pid = AtomicI32::from_ptr(addr_of_mut!((*p).pid)).load(Ordering::Relaxed);
                if used.load(Ordering::Acquire) != 0 && hp.load(Ordering::Relaxed) == host_pid {
                    return pid;
                }
            }
        }
    }
    -1
}

/// Lock-free check-and-clear of child-exited flag for self.
pub fn take_child_exited() -> bool {
    let t = table_ptr();
    if t.is_null() {
        return false;
    }
    // SAFETY: self_ptr() lives in the shared arena.
    let exited = unsafe { &(*self_ptr()).child_exited };
    // Most traps find no work. Only contend for the cache line on an actual exit.
    exited.load(Ordering::Acquire) != 0 && exited.swap(0, Ordering::AcqRel) != 0
}

/// Reap zombies when guest sets SIGCHLD SIG_IGN/SA_NOCLDWAIT.
pub fn reap_auto_reaped_children() {
    let t = table_ptr();
    let mut st: c_int = 0;
    loop {
        // SAFETY: plain non-blocking waitpid(2).
        let r = unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) };
        if r <= 0 {
            break;
        }
        let mut out_pid: i32 = 0;
        let mut reap_task: c_int = -1;
        // SAFETY: lock guards procs.
        unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            let p = by_host_pid(t, r);
            if !p.is_null() {
                out_pid = (*p).pid;
                if libc::WIFEXITED(st) || libc::WIFSIGNALED(st) {
                    (*p).exited = true;
                    (*p).used = false;
                    reap_task = take_task(p);
                }
            }
        }
        if reap_task >= 0 {
            ipc::task_destroy(reap_task, out_pid);
        }
        if libc::WIFEXITED(st) || libc::WIFSIGNALED(st) {
            torch::release_process(r);
        }
    }
}

/// wait4(pid, status*, options, rusage*)
pub fn wait4(c: &mut Ctx, a: &[u64]) -> Sys {
    let autoreap = guest_sigchld_autoreap();
    if autoreap {
        reap_auto_reaped_children();
    }
    let t = table_ptr();
    let gpid = a[0] as i32;
    let mut hpid: libc::pid_t = -1;
    if gpid > 0 {
        // SAFETY: lock guards procs.
        unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            let p = by_pid(t, gpid);
            if p.is_null() || (*p).ppid != (*self_ptr()).pid {
                return Sys::fail(d::ECHILD_);
            }
            hpid = (*p).host_pid;
        }
    }
    let options = (a[2] as c_int) & (libc::WNOHANG | libc::WUNTRACED);
    loop {
        let mut st: c_int = 0;
        let mut r: libc::pid_t;
        loop {
            // SAFETY: plain waitpid(2).
            r = unsafe { libc::waitpid(hpid, &mut st, options) };
            if r < 0 && errno() == libc::EINTR && guest_signal_has_pending(c.th) {
                return Sys::fail(d::EINTR_);
            }
            if !(r < 0 && errno() == libc::EINTR) {
                break;
            }
        }
        if r < 0 {
            return Sys::fail(d::err(errno()));
        }
        if r == 0 {
            return Sys::ok(0);
        }
        let mut out_pid: i32 = 0;
        let mut reap_task: c_int = -1;
        // SAFETY: lock guards procs.
        unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            let p = by_host_pid(t, r);
            if !p.is_null() {
                out_pid = (*p).pid;
                if libc::WIFEXITED(st) || libc::WIFSIGNALED(st) {
                    (*p).exited = true;
                    (*p).used = false;
                    reap_task = take_task(p);
                }
            }
        }
        if reap_task >= 0 {
            ipc::task_destroy(reap_task, out_pid); // when the child could not (killed)
        }
        if libc::WIFEXITED(st) || libc::WIFSIGNALED(st) {
            torch::release_process(r);
        }
        if autoreap && (libc::WIFEXITED(st) || libc::WIFSIGNALED(st)) {
            continue;
        }
        let dst = wait_status_to_darwin(st);
        // SAFETY: a[1] and a[3] are guest out pointers when non-null.
        unsafe {
            if a[1] != 0 {
                ptr::write_unaligned(a[1] as *mut c_int, dst);
            }
            if a[3] != 0 {
                ptr::write_bytes(a[3] as *mut u8, 0, 144);
            }
        }
        return Sys::ok(out_pid as u64);
    }
}

/// Keep only the fixed Darwin exit reason, never pointers into another process.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KillRequest {
    sender: i32, // 0 = no request, -1 = ikernel memory pressure
    comm: [u8; 17],
    pub namespace: u32,
    pub code: u64,
    pub flags: u64,
}

impl KillRequest {
    fn jetsam() -> Self {
        // OS_REASON_JETSAM, JETSAM_REASON_GENERIC
        Self { sender: -1, namespace: 1, code: 1, ..Self::default() }
    }

    fn signal() -> Self {
        // OS_REASON_SIGNAL
        Self { namespace: 2, code: libc::SIGKILL as u64, ..Self::default() }
    }
}

pub fn child_exit_reason(pid: i32) -> Result<KillRequest, c_int> {
    let t = table_ptr();
    // SAFETY: the lock protects the slot and its lifetime through the snapshot.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if p.is_null() {
            return Err(d::ESRCH_);
        }
        if (*p).ppid != self_pid() {
            return Err(d::EACCES_);
        }
        if !(*p).exited || (*p).status != libc::SIGKILL || (*p).kill_request.sender == 0 {
            return Err(d::ENOENT_);
        }
        Ok((*p).kill_request)
    }
}

/// Serialize delivery and attribution against poll_children. Group and pressure
/// snapshots need revalidation, and must not block once per victim.
fn send_kill(pid: i32, snapshot: Option<libc::pid_t>, mut request: KillRequest) -> Result<(), c_int> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let t = table_ptr();
    // SAFETY: only a live guest with a positive host pid can be targeted. The
    // table lock covers lookup, signal delivery and recording the first request.
    let pidfd = unsafe {
        let hold = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if p.is_null() || (*p).exited || (*p).host_pid <= 0 || snapshot.is_some_and(|h| h != (*p).host_pid) {
            return Err(d::ESRCH_);
        }
        let host = (*p).host_pid;
        if request.sender == 0 {
            request.sender = self_pid();
            request.comm = (*self_ptr()).comm;
        }
        if p == self_ptr() {
            // A successful self-kill never returns to release a shared lock.
            if (*p).kill_request.sender == 0 {
                (*p).kill_request = request;
            }
            drop(hold);
            if libc::kill(host, libc::SIGKILL) == 0 {
                return Ok(());
            }
            let err = d::err(errno());
            let _hold = shm::Hold::new(&(*t).lock);
            if (*p).kill_request == request {
                (*p).kill_request = KillRequest::default();
            }
            return Err(err);
        }
        // kill(2) can succeed for a zombie. A late cleanup request must not
        // claim an earlier host kill just because waitid has not run yet.
        let fd = libc::syscall(libc::SYS_pidfd_open, host, 0) as c_int;
        let pidfd = (fd >= 0).then(|| OwnedFd::from_raw_fd(fd));
        let result = if pidfd.is_some() {
            let mut watch = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            if libc::poll(&mut watch, 1, 0) > 0 {
                return Err(d::ESRCH_);
            }
            libc::syscall(libc::SYS_pidfd_send_signal, fd, libc::SIGKILL, null::<libc::siginfo_t>(), 0) as c_int
        } else if errno() == libc::ESRCH {
            return Err(d::ESRCH_);
        } else {
            libc::kill(host, libc::SIGKILL)
        };
        if result != 0 {
            return Err(d::err(errno()));
        }
        if (*p).kill_request.sender == 0 {
            (*p).kill_request = request;
        }
        pidfd
    };
    if snapshot.is_none() {
        // One bounded wait replaces up to 50 /proc reads and 2 ms sleeps.
        // On older kernels the parent still has its periodic waitid fallback.
        if let Some(pidfd) = pidfd {
            let mut fd = libc::pollfd { fd: pidfd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one initialized descriptor, owned through the wait.
            unsafe { libc::poll(&mut fd, 1, 100) };
        }
        shm::wake_all(events_word());
    }
    Ok(())
}

pub fn terminate_with_payload(pid: i32, namespace: u32, code: u64, flags: u64) -> Sys {
    if pid <= 0 {
        return Sys::fail(d::EINVAL_);
    }
    // XNU build_userspace_exit_reason: filter user flags, clear ABORT for a
    // different target, set FROM_USERSPACE and default to GENERATE_CRASH_REPORT.
    let flags = (flags & 0x18c1) | 4 | if flags & 1 == 0 { 2 } else { 0 };
    let request = KillRequest { namespace, code, flags, ..KillRequest::default() };
    send_kill(pid, None, request).map_or_else(Sys::fail, |_| Sys::ok(0))
}

/// kill(pid, signum, posix)
pub fn kill(_c: &mut Ctx, a: &[u64]) -> Sys {
    let t = table_ptr();
    let gpid = a[0] as i32;
    let sig = darwin_signal_to_linux(a[1] as c_int);
    if gpid == -1 {
        ilog!(kMissing, "kill to all processes (-1)");
        return Sys::ok(0);
    }
    if gpid <= 0 {
        // Signal a guest process group: gpid == 0 targets self's group; gpid < -1 targets -gpid.
        // Deliver individually to live guest host_pids in the group so host processes are never hit.
        // SAFETY: self_ptr() is this process's live Proc slot.
        let target_gpgid = if gpid == 0 { unsafe { (*self_ptr()).pgid } } else { gpid.wrapping_neg() };
        let mut targets = [(0i32, 0 as libc::pid_t); kMaxProcs];
        let mut ntargets = 0usize;
        // SAFETY: lock guards procs.
        unsafe {
            let _h = shm::Hold::new(&(*t).lock);
            let my_pid = (*self_ptr()).pid;
            for k in 0..kMaxProcs {
                let p = addr_of_mut!((*t).procs[k]);
                if !(*p).used || (*p).exited || (*p).pgid != target_gpgid || (*p).host_pid <= 0 {
                    continue;
                }
                if sig == libc::SIGCONT && (*p).suspend_count.load(Ordering::Acquire) > 0 {
                    (*p).suspend_count.store(0, Ordering::Release);
                    shm::wake_all(&(*p).suspend_seq);
                }
                if (*p).pid == my_pid
                    && sig != 0
                    && sig != libc::SIGKILL
                    && sig != libc::SIGSTOP
                    && sig != libc::SIGCONT
                    && !guest_signal_is_caught(a[1] as c_int)
                {
                    continue;
                }
                targets[ntargets] = ((*p).pid, (*p).host_pid);
                ntargets += 1;
            }
        }
        if ntargets == 0 {
            return Sys::fail(d::ESRCH_);
        }
        if sig == 0 {
            return Sys::ok(0);
        }
        let mut sent = 0;
        let mut last_err = 0;
        for &(pid, target) in &targets[..ntargets] {
            if sig == libc::SIGKILL {
                match send_kill(pid, Some(target), KillRequest::signal()) {
                    Ok(()) => sent += 1,
                    Err(e) => last_err = e,
                }
            } else if unsafe { libc::kill(target, sig) } == 0 {
                sent += 1;
            } else {
                last_err = d::err(errno());
            }
        }
        if sent == 0 && last_err != 0 {
            return Sys::fail(last_err);
        }
        return Sys::ok(0);
    }
    if sig == libc::SIGKILL {
        return send_kill(gpid, None, KillRequest::signal()).map_or_else(Sys::fail, |_| Sys::ok(0));
    }
    let hpid: libc::pid_t = unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, gpid);
        if p.is_null() || (*p).host_pid <= 0 {
            return Sys::fail(d::ESRCH_);
        }
        (*p).host_pid
    };
    if sig == 0 {
        return Sys::ok(0);
    }
    if sig == libc::SIGCONT {
        // Also releases a child held by POSIX_SPAWN_START_SUSPENDED.
        // SAFETY: lock guards lookup; suspend_count/suspend_seq are atomic in shared memory.
        unsafe {
            let p = {
                let _h = shm::Hold::new(&(*t).lock);
                by_pid(t, gpid)
            };
            if !p.is_null() && (*p).suspend_count.load(Ordering::Acquire) > 0 {
                (*p).suspend_count.store(0, Ordering::Release);
                shm::wake_all(&(*p).suspend_seq);
            }
        }
    }
    if gpid == self_pid() && sig != libc::SIGSTOP && sig != libc::SIGCONT && !guest_signal_is_caught(a[1] as c_int) {
        ilog!(kMissing, "kill(self, %d): guest signal has no handler", a[1] as c_int);
        return Sys::ok(0);
    }
    // SAFETY: plain kill(2) to guest host_pid.
    if unsafe { libc::kill(hpid, sig) } != 0 {
        return Sys::fail(d::err(errno()));
    }
    Sys::ok(0)
}

/// The guest path of a process's executable (false: no such process). out.len() is the C++ cap.
pub fn path_of(pid: i32, out: &mut [u8]) -> bool {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if p.is_null() {
            return false;
        }
        if !out.is_empty() {
            copy_cstr(out, cbuf(&(*p).path).to_bytes());
        }
        true
    }
}

pub fn ppid_of(pid: i32) -> i32 {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if !p.is_null() {
            (*p).ppid
        } else {
            -1
        }
    }
}

pub fn info_of_pid(pid: i32, out: &mut Info) -> bool {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if p.is_null() {
            return false;
        }
        out.comm = (*p).comm;
        out.ppid = (*p).ppid;
        out.cred = (*p).cred;
        out.exited = (*p).exited;
        true
    }
}

pub fn getppid() -> Sys {
    // SAFETY: self_ptr() is this process's live Proc slot.
    Sys::ok(unsafe { (*self_ptr()).ppid } as u64)
}

pub fn suspend_resume(pid: i32, suspend: bool) -> Sys {
    let t = table_ptr();
    // SAFETY: lock guards procs.
    unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let p = by_pid(t, pid);
        if p.is_null() {
            return Sys::fail(d::ESRCH_);
        }
        if suspend {
            (*p).suspend_count.fetch_add(1, Ordering::Release);
        } else if (*p).suspend_count.load(Ordering::Acquire) > 0 {
            (*p).suspend_count.fetch_sub(1, Ordering::Release);
            shm::wake_all(&(*p).suspend_seq);
        }
        Sys::ok(0)
    }
}

/// task_suspend/task_resume on a task port (MIG), by task index.
pub fn task_suspend_resume(task: c_int, suspend: bool) -> c_int {
    let t = table_ptr();
    let pid = unsafe {
        let _h = shm::Hold::new(&(*t).lock);
        let mut found: i32 = -1;
        for k in 0..kMaxProcs {
            let p = addr_of!((*t).procs[k]);
            if (*p).used && !(*p).exited && (*p).task == task {
                found = (*p).pid;
            }
        }
        found
    };
    if pid < 0 {
        return 4;
    }
    let r = suspend_resume(pid, suspend);
    if r.err != 0 {
        4
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_start_only_for_stock_clients_with_independent_first_launches() {
        let chrono =
            display_client_index(c"/System/Library/PrivateFrameworks/ChronoCore.framework/Support/chronod").unwrap();
        let calls =
            display_client_index(c"/System/Library/PrivateFrameworks/TelephonyUtilities.framework/callservicesd")
                .unwrap();
        assert_eq!(DISPLAY_CLIENTS[chrono].timeout_ns, 18_000_000_000);
        assert_eq!(DISPLAY_CLIENTS[calls].timeout_ns, 12_000_000_000);
        let starts: [DisplayStart; DISPLAY_CLIENTS.len()] = Default::default();
        assert_eq!(starts[chrono].wait_once(0), Some(false));
        assert_eq!(starts[calls].wait_once(0), Some(false));
        assert_eq!(starts[chrono].wait_once(0), None);
        assert_eq!(starts[calls].wait_once(0), None);
        for other in [
            c"/usr/libexec/backboardd",
            c"/sbin/launchd",
            c"/System/Library/Frameworks/CoreTelephony.framework/Support/CommCenter",
            c"/System/Library/Frameworks/CoreTelephony.framework/Support/CommCenterMobileHelper",
            c"/Applications/Other.app/chronod",
            c"/Applications/Other.app/callservicesd",
        ] {
            assert_eq!(display_client_index(other), None);
        }
    }

    #[test]
    fn display_start_skips_ready_display_and_never_retries_a_timeout() {
        let ready = DisplayStart::default();
        ready.ready();
        assert_eq!(ready.wait_once(0), None);
        let headless = DisplayStart::default();
        assert_eq!(headless.wait_once(0), Some(false));
        assert_eq!(headless.wait_once(0), None);
        headless.ready();
        assert_eq!(headless.wait_once(0), None);
    }

    #[test]
    fn display_start_handles_worker_racing_the_first_client() {
        let start = DisplayStart::default();
        std::thread::scope(|scope| {
            let client = scope.spawn(|| start.wait_once(1_000_000_000));
            start.ready();
            assert_ne!(client.join().unwrap(), Some(false));
        });
        assert_eq!(start.wait_once(0), None);
    }

    #[test]
    fn native_sapd_only_supplies_the_mescal_client_to_catalog_programs() {
        for target in [
            b"/Applications/AppStore.app/AppStore".as_slice(),
            b"/Applications/Stocks.app/Stocks",
            b"/private/preboot/Cryptexes/OS/Applications/Stocks.app/Stocks",
            b"/System/Cryptexes/OS/Applications/Stocks.app/Stocks",
            b"/System/Cryptexes/OS/Applications/Weather.app/Weather",
            b"/System/Library/PrivateFrameworks/AppStoreDaemon.framework/Support/appstored",
        ] {
            assert!(mescal_client(target, true));
            assert!(!mescal_client(target, false));
        }
        for other in [
            b"/usr/libexec/akd".as_slice(),
            b"/usr/libexec/mobileactivationd",
            b"/usr/libexec/fairplayd.H2",
            b"/tmp/appstored",
            b"/var/mobile/Containers/Bundle/Application/foo/AppStore.app/AppStore",
            b"/var/mobile/Containers/Bundle/Application/foo/Stocks.app/Stocks",
            b"/Applications/Stocks.app/Stocks.old",
            b"/Applications/Stocks.app/PlugIns/StocksDiagnosticExtension.appex/StocksDiagnosticExtension",
            b"/Applications/Music.app/Music.old",
            b"/usr/libexec/locationd",
        ] {
            assert!(!mescal_client(other, true));
        }
        let entry = merge_dyld_insert_entry(b"/a.dylib", MESCAL);
        let value = &entry[kDyldInsertPrefix.len()..entry.len() - 1];
        assert!(value.starts_with(b"/a.dylib:"));
        assert_eq!(merge_dyld_insert_entry(value, MESCAL), entry);
    }

    // set_root changes process-wide state. Keep each fixture that replaces it
    // in a fresh process so it cannot invalidate the path tests' shared root.
    fn isolated_guest_root(name: &str) -> bool {
        const CHILD: &str = "IKERNEL_TEST_GUEST_ROOT";
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(CHILD, name)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        false
    }

    #[test]
    fn checked_exec_path_selects_the_installed_gnss_bridge() {
        use std::ffi::CString;
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        if !isolated_guest_root("proc::tests::checked_exec_path_selects_the_installed_gnss_bridge") {
            return;
        }

        use crate::gnss::{kGpsdPath, kIkernelGpsdPath};
        let base = std::env::temp_dir().join(format!("ikernel-gpsd-{}", std::process::id()));
        let root = base.join("root");
        let libexec = root.join("usr/libexec");
        fs::create_dir_all(&libexec).unwrap();
        path::set_root(&CString::new(root.as_os_str().as_encoded_bytes()).unwrap());
        let sock = base.join("gnss.sock");
        crate::gnss::set_socket(&CString::new(sock.as_os_str().as_encoded_bytes()).unwrap());

        let stock = libexec.join("gpsd");
        let bridge = libexec.join("ikernel-gpsd");
        for executable in [&stock, &bridge] {
            fs::write(executable, []).unwrap();
            fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(checked_exec_path(kGpsdPath), Ok(kGpsdPath));
        let _listener = UnixListener::bind(&sock).unwrap();
        assert_eq!(checked_exec_path(kGpsdPath), Ok(kIkernelGpsdPath));
        fs::remove_file(stock).unwrap();
        assert_eq!(checked_exec_path(kGpsdPath), Ok(kIkernelGpsdPath));
        fs::set_permissions(bridge, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(checked_exec_path(kGpsdPath), Err(d::ENOENT_));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn compositor_and_apps_get_ca_disable_apt_while_vsync_is_on() {
        assert!(wants_ca_disable_apt(b"/usr/libexec/backboardd", true));
        assert!(wants_ca_disable_apt(b"backboardd", true));
        assert!(!wants_ca_disable_apt(b"/usr/libexec/backboardd", false), "IKERNEL_VSYNC=0: the rollback");
        assert!(wants_ca_disable_apt(b"/System/Library/CoreServices/SpringBoard.app/SpringBoard", true));
        assert!(wants_ca_disable_apt(b"/Applications/Preferences.app/Preferences", true));
        assert!(!wants_ca_disable_apt(
            b"/System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex/MercuryPosterExtension",
            true
        ));
        assert!(!wants_ca_disable_apt(b"/sbin/launchd", true));
        assert!(!wants_ca_disable_apt(b"/usr/libexec/backboardd.old", true));
        assert_eq!(kCaDisableAptEnv.to_bytes(), b"CA_DISABLE_APT=1");
    }

    #[test]
    fn springboard_gets_ultra_island_dylib_merged_cleanly_when_present() {
        if !isolated_guest_root("proc::tests::springboard_gets_ultra_island_dylib_merged_cleanly_when_present") {
            return;
        }
        assert_eq!(
            wants_ultra_island_dylib(b"/System/Library/CoreServices/SpringBoard.app/SpringBoard", true),
            Some(kUltraIslandDylibPath.to_bytes())
        );
        assert_eq!(wants_ultra_island_dylib(b"/System/Library/CoreServices/SpringBoard.app/SpringBoard", false), None);
        assert_eq!(wants_ultra_island_dylib(b"/usr/libexec/backboardd", true), None);

        // Fresh injection when launchd stripped DYLD_INSERT_LIBRARIES.
        let guest_plain = [c"ONEIOS_ULTRA_MODEL=SM-S928B".as_ptr() as u64, 0];
        let extra = [c"CA_HEARTBEAT_RATE=120".as_ptr(), kCaDisableAptEnv.as_ptr()];
        unsafe {
            let envp = copy_env_strings(guest_plain.as_ptr() as u64, &extra, Some(kUltraIslandDylibPath.to_bytes()));
            let mut entries = Vec::new();
            let mut p = envp;
            while !(*p).is_null() {
                entries.push(CStr::from_ptr(*p).to_bytes().to_vec());
                p = p.add(1);
            }
            assert_eq!(
                entries,
                vec![
                    b"ONEIOS_ULTRA_MODEL=SM-S928B".to_vec(),
                    b"CA_HEARTBEAT_RATE=120".to_vec(),
                    b"CA_DISABLE_APT=1".to_vec(),
                    b"DYLD_INSERT_LIBRARIES=/usr/local/lib/liboneios-ultra-island.dylib".to_vec(),
                ]
            );
            assert_eq!(
                find_env_value(envp, b"ONEIOS_ULTRA_MODEL=").map(|v| CStr::from_ptr(v).to_bytes()),
                Some(&b"SM-S928B"[..])
            );
            free_strings(envp);
        }

        // Merges into an existing DYLD_INSERT_LIBRARIES without duplicating or shadowing,
        // and preserves an explicit guest CA_DISABLE_APT=0 override.
        let guest_existing =
            [c"DYLD_INSERT_LIBRARIES=/usr/lib/libfoo.dylib".as_ptr() as u64, c"CA_DISABLE_APT=0".as_ptr() as u64, 0];
        unsafe {
            let envp = copy_env_strings(guest_existing.as_ptr() as u64, &extra, Some(kUltraIslandDylibPath.to_bytes()));
            let mut entries = Vec::new();
            let mut p = envp;
            while !(*p).is_null() {
                entries.push(CStr::from_ptr(*p).to_bytes().to_vec());
                p = p.add(1);
            }
            assert_eq!(
                entries,
                vec![
                    b"DYLD_INSERT_LIBRARIES=/usr/lib/libfoo.dylib:/usr/local/lib/liboneios-ultra-island.dylib".to_vec(),
                    b"CA_DISABLE_APT=0".to_vec(),
                    b"CA_HEARTBEAT_RATE=120".to_vec(),
                ]
            );
            free_strings(envp);
        }

        // Idempotent when already listed.
        assert_eq!(
            merge_dyld_insert_entry(
                b"/a.dylib:/usr/local/lib/liboneios-ultra-island.dylib",
                kUltraIslandDylibPath.to_bytes()
            ),
            b"DYLD_INSERT_LIBRARIES=/a.dylib:/usr/local/lib/liboneios-ultra-island.dylib\0"
        );

        // Guest-root existence probe resolves /usr/local/lib/liboneios-ultra-island.dylib under the root.
        let base = std::env::temp_dir().join(format!("oneios-ultra-island-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("usr/local/lib")).unwrap();
        let root_c = std::ffi::CString::new(base.to_string_lossy().as_bytes()).unwrap();
        path::set_root(&root_c);
        assert!(!ultra_island_dylib_exists(), "absent dylib must not be injected");
        std::fs::write(base.join("usr/local/lib/liboneios-ultra-island.dylib"), b"dylib").unwrap();
        assert!(ultra_island_dylib_exists(), "readable regular dylib in guest root triggers injection");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ui_sched_mismatch_ignores_uclamp_where_it_is_refused() {
        let tier = UiSchedTier::CompositorOrShell;
        let other = crate::sys::SCHED_OTHER as u32;
        let nice_only = SchedReadback { policy: other, nice: -8, util_min: 0 };
        assert!(!ui_sched_mismatch(nice_only, tier, false), "no CAP_SYS_NICE: nice took, xnuhost mirrors uclamp");
        assert!(ui_sched_mismatch(nice_only, tier, true));
        assert!(!ui_sched_mismatch(SchedReadback { policy: other, nice: -8, util_min: 768 }, tier, true));
        assert!(ui_sched_mismatch(SchedReadback { policy: other, nice: 0, util_min: 0 }, tier, false), "nice failed");
        assert!(ui_sched_mismatch(SchedReadback { policy: 1, nice: -8, util_min: 0 }, tier, false), "never realtime");
    }

    #[test]
    fn signal_mapping_and_wait_status() {
        assert_eq!(darwin_signal_to_linux(7), 0);
        assert_eq!(darwin_signal_to_linux(29), 0);
        assert_eq!(darwin_signal_to_linux(10), libc::SIGBUS);
        assert_eq!(darwin_signal_to_linux(17), libc::SIGSTOP);
        assert_eq!(darwin_signal_to_linux(19), libc::SIGCONT);
        assert_eq!(darwin_signal_to_linux(20), libc::SIGCHLD);
        assert_eq!(darwin_signal_to_linux(30), libc::SIGUSR1);
        assert_eq!(darwin_signal_to_linux(31), libc::SIGUSR2);
        assert_eq!(darwin_signal_to_linux(libc::SIGKILL), libc::SIGKILL);

        assert_eq!(linux_signal_to_darwin(libc::SIGBUS), 10);
        assert_eq!(linux_signal_to_darwin(libc::SIGSTOP), 17);
        assert_eq!(linux_signal_to_darwin(libc::SIGCONT), 19);
        assert_eq!(linux_signal_to_darwin(libc::SIGCHLD), 20);
        assert_eq!(linux_signal_to_darwin(libc::SIGUSR1), 30);
        assert_eq!(linux_signal_to_darwin(libc::SIGUSR2), 31);
        assert_eq!(linux_signal_to_darwin(0), 0);
        assert_eq!(linux_signal_to_darwin(libc::SIGKILL), libc::SIGKILL);

        // WIFEXITED(0x2a00) unchanged
        assert_eq!(wait_status_to_darwin(0x2a00), 0x2a00);
        // WIFSIGNALED(SIGUSR1) -> Darwin 30, preserving core-dump bit 0x80
        assert_eq!(wait_status_to_darwin(libc::SIGUSR1 | 0x80), 30 | 0x80);
        // WIFSTOPPED(SIGSTOP) -> (17 << 8) | 0x7f
        assert_eq!(wait_status_to_darwin((libc::SIGSTOP << 8) | 0x7f), (17 << 8) | 0x7f);
    }

    #[test]
    fn protected_and_meminfo_helpers() {
        assert!(protected_daemon(b"/usr/libexec/idroid-installd"));
        assert!(protected_daemon(b"/usr/libexec/cameracaptured"));
        assert!(protected_daemon(b"/System/Library/CoreServices/SpringBoard.app/SpringBoard"));
        assert!(protected_daemon(b"/usr/libexec/containermanagerd"));
        assert!(!protected_daemon(b"/usr/libexec/some-other-daemon"));

        assert_eq!(parse_meminfo_kb(b"MemTotal:       11738624 kB\n", b"MemTotal:"), Some(11738624));
        assert_eq!(parse_meminfo_kb(b"MemAvailable:    4123456 kB\n", b"MemAvailable:"), Some(4123456));
        assert_eq!(parse_meminfo_kb(b"MemFree:          100000 kB\n", b"MemAvailable:"), None);
    }

    #[test]
    fn guest_kills_preserve_parent_reason_and_external_kills_stay_unattributed() {
        use std::process::{Command, Stdio};

        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        shm::init();
        init_first(42);
        let mut ctx = Ctx { uc: null_mut(), th: null_mut() };
        let mut status = 0i32;
        let code = 0x123456788badf00du64;
        assert_eq!(terminate_with_payload(0, 15, code, 0), Sys::fail(d::EINVAL_));
        assert_eq!(terminate_with_payload(-2, 15, code, 0), Sys::fail(d::EINVAL_));
        assert_eq!(child_exit_reason(42), Err(d::EACCES_));
        // SAFETY: isolated fixture, fresh table. Use a guest-range mapping
        // without MAP_FIXED so an occupied address is never overwritten.
        let buf = unsafe {
            libc::mmap(
                vm::kGuestLo as *mut c_void,
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert!(vm::range_in_guest(buf as u64, 4096));
        for (idx, expected) in
            [Some((15, code)), Some((2, 9)), Some((1, 1)), Some((2, 9)), None].into_iter().enumerate()
        {
            let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
            let host = child.id() as i32;
            // SAFETY: fresh slot or one reaped in the previous iteration.
            unsafe {
                let p = addr_of_mut!((*table_ptr()).procs[1]);
                ptr::write_bytes(p, 0, 1);
                (*p).used = true;
                (*p).pid = 133;
                (*p).ppid = 42;
                (*p).pgid = 133;
                (*p).task_gone = true;
                (*p).host_pid = host;
                set_comm(self_ptr(), c"/usr/libexec/runningboardd");
            }
            assert_eq!(child_exit_reason(133), Err(d::ENOENT_));
            assert_eq!(send_kill(133, Some(host + 1), KillRequest::jetsam()), Err(d::ESRCH_));
            match idx {
                0 => assert_eq!(
                    crate::bsd::bsd(&mut ctx, crate::gen::B_terminate_with_payload, &[133, 15, code, 0, 0, 0, 0x201]),
                    Sys::ok(0)
                ),
                1 => assert_eq!(kill(&mut ctx, &[(-133i32) as u64, 9, 0]), Sys::ok(0)),
                2 => send_kill(133, Some(host), KillRequest::jetsam()).unwrap(),
                3 => assert_eq!(kill(&mut ctx, &[133, 9, 0]), Sys::ok(0)),
                _ => child.kill().unwrap(),
            }
            // SAFETY: wait for this test child, leaving it for the guest reaper.
            unsafe {
                let mut si = core::mem::zeroed();
                assert_eq!(libc::waitid(libc::P_PID, host as _, &mut si, libc::WEXITED | libc::WNOWAIT), 0);
            }
            assert!(!poll_children());
            assert!(take_child_exited());
            assert!(!poll_children());
            assert!(!take_child_exited());
            assert_eq!(child_exit_reason(133).ok().map(|r| (r.namespace, r.code)), expected);
            if idx == 0 {
                let reason = child_exit_reason(133).unwrap();
                assert_eq!(reason.sender, 42);
                assert_eq!(cbuf(&reason.comm), c"runningboardd");
                assert_eq!(reason.flags, 5);
                let query =
                    |ctx: &mut Ctx, flavor, cap| crate::bsd_proc::proc_info(ctx, &[2, 133, flavor, 0, buf as u64, cap]);
                assert_eq!(query(&mut ctx, 25, 23), Sys::fail(d::ENOMEM_));
                assert_eq!(query(&mut ctx, 25, 24), Sys::ok(24));
                assert_eq!(query(&mut ctx, 24, 32), Sys::fail(d::ENOMEM_));
                // SAFETY: the mapping is writable and covers the packed 32-byte structure.
                unsafe {
                    let b = buf.cast::<u8>();
                    assert_eq!(b.cast::<u32>().read_unaligned(), 15);
                    assert_eq!(b.add(4).cast::<u64>().read_unaligned(), code);
                    assert_eq!(b.add(12).cast::<u64>().read_unaligned(), 5);
                    b.add(24).cast::<u64>().write_unaligned(buf as u64 + 32);
                    assert_eq!(query(&mut ctx, 24, 32), Sys::ok(32));
                    assert_eq!(b.add(20).cast::<u32>().read_unaligned(), 0);
                    assert_eq!(b.add(24).cast::<u64>().read_unaligned(), buf as u64 + 32);
                }
            }
            assert_eq!(wait4(&mut ctx, &[133, ptr::addr_of_mut!(status) as u64, 0, 0]), Sys::ok(133));
            assert_eq!(status, libc::SIGKILL);
            assert_eq!(child_exit_reason(133), Err(d::ESRCH_));
        }
        // SAFETY: release the mapping acquired above.
        unsafe { libc::munmap(buf, 4096) };
    }

    #[test]
    fn process_table_lifecycle() {
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        shm::init();
        init_first(1);

        assert_eq!(self_pid(), 1);
        assert_eq!(ppid_of(1), 0);
        assert_eq!(getppid(), Sys::ok(0));
        assert_eq!(task_of_pid(1), 0);
        assert_eq!(task_of_pid(999), -1);
        assert_eq!(memorystatus_level(), 80);

        let hp = unsafe { libc::getpid() };
        assert_eq!(host_pid_of(1), hp);
        assert_eq!(guest_pid_of(hp), 1);
        assert_eq!(guest_pid_of(-99), -1);
        assert_eq!(guest_pid_of_signal_safe(hp), 1);
        assert_eq!(guest_pid_of_signal_safe(-99), -1);
        assert!(!take_child_exited());
        unsafe { (*self_ptr()).child_exited.store(1, Ordering::Release) };
        assert!(take_child_exited());
        assert!(!take_child_exited());

        let mut pids = [0i32; 8];
        assert_eq!(host_pids(&mut pids), 1);
        assert_eq!(pids[0], hp);

        // shared_slot returns stable non-null pointers for known names, null for unknown
        let p1 = shared_slot(c"personas", 32 * 1024);
        assert!(!p1.is_null());
        assert_eq!(shared_slot(c"personas", 32 * 1024), p1);
        assert!(!shared_slot(c"fileports", 64 * 1024).is_null());
        assert!(!shared_slot(c"audit", 16 * 1024).is_null());
        assert!(shared_slot(c"unknown", 64).is_null());

        // asid, sandboxed, container, persona
        assert_eq!(asid(), 100000);
        set_asid(100042);
        assert_eq!(asid(), 100042);
        assert_eq!(asid_of_pid(1), 100042);
        set_asid(0);
        assert_eq!(asid(), 100000);

        assert!(!sandboxed(1));
        set_sandboxed();
        assert!(sandboxed(1));

        let mut cbuf_out = [0u8; 64];
        assert!(!container_of_pid(1, &mut cbuf_out));
        set_container(0, c"/var/mobile/Containers/Data/Application/TEST");
        assert!(container_of_pid(0, &mut cbuf_out));
        assert_eq!(cbuf(&cbuf_out), c"/var/mobile/Containers/Data/Application/TEST");
        set_container(1, c"");
        assert!(!container_of_pid(1, &mut cbuf_out));

        // issue_container + consume_container: only matching path promotes pending_container -> container
        issue_container(1, c"relative/path"); // ignored (must start with '/')
        consume_container(c"relative/path");
        assert!(!container_of_pid(1, &mut cbuf_out));
        issue_container(1, c"/Users/test/Library/Containers/App/Data");
        assert!(!container_of_pid(1, &mut cbuf_out));
        consume_container(c"/Users/test/Library/Containers/Other/Data");
        assert!(!container_of_pid(1, &mut cbuf_out));
        consume_container(c"/Users/test/Library/Containers/App/Data");
        assert!(container_of_pid(1, &mut cbuf_out));
        assert_eq!(cbuf(&cbuf_out), c"/Users/test/Library/Containers/App/Data");
        set_container(1, c"");
        assert!(!container_of_pid(1, &mut cbuf_out));

        assert_eq!(persona_of_pid(999), kNoPersona);

        // credentials & assume_identity
        assert!(!assumed_identity());
        assert_eq!(assume_identity(501, 501), 0);
        assert!(assumed_identity());
        unsafe {
            assert_eq!((*cred()).euid, 501);
            assert_eq!((*cred()).egid, 501);
        }
        assert_eq!(assume_identity(502, 502), d::EPERM_);
        assert_eq!(assume_identity(kAuthIdNone, 0), 0);
        assert!(!assumed_identity());
        assert_eq!(assume_identity(kAuthIdNone, 0), d::EPERM_);

        let mut cr = Cred::default();
        assert!(cred_of_pid(1, &mut cr));
        assert_eq!(cr.euid, 0);

        // events_word & event_state & note_exec
        let w = events_word();
        let before = w.load(Ordering::SeqCst);
        note_exec();
        assert_eq!(w.load(Ordering::SeqCst), before + 1);
        let (mut execs, mut forks, mut exited, mut status) = (0, 0, true, 99);
        assert!(event_state(1, &mut execs, &mut forks, &mut exited, &mut status));
        assert_eq!(execs, 1);
        assert_eq!(forks, 0);
        assert!(!exited);
        assert_eq!(status, 0);

        // pgid / sid queries
        assert_eq!(getpgid(0), Sys::ok(1));
        assert_eq!(getsid(0), Sys::ok(1));
        assert_eq!(pgid_of(1), 1);
        assert_eq!(getpgid(-1), Sys::fail(d::EINVAL_));
        assert_eq!(getsid(999), Sys::fail(d::ESRCH_));

        // suspend_resume / task_suspend_resume
        assert_eq!(suspend_resume(1, true), Sys::ok(0));
        assert_eq!(suspend_resume(1, false), Sys::ok(0));
        assert_eq!(suspend_resume(999, true), Sys::fail(d::ESRCH_));
        assert_eq!(task_suspend_resume(0, true), 0);
        assert_eq!(task_suspend_resume(0, false), 0);
        assert_eq!(task_suspend_resume(42, true), 4);

        // info_of_pid & path_of
        unsafe {
            copy_cstr(&mut (*self_ptr()).path, b"/sbin/launchd");
            set_comm(self_ptr(), c"/sbin/launchd");
        }
        let mut pbuf = [0u8; 64];
        assert!(path_of(1, &mut pbuf));
        assert_eq!(cbuf(&pbuf), c"/sbin/launchd");
        assert!(path_of(1, &mut []));
        let mut info = Info::default();
        assert!(info_of_pid(1, &mut info));
        assert_eq!(cbuf(&info.comm), c"launchd");
        assert_eq!(info.ppid, 0);
        assert!(!info.exited);

        // guest_env deduplication
        let mut out_env: [*const c_char; kGuestEnvCap] = [null(); kGuestEnvCap];
        unsafe {
            (*g_guest_env.get())[0] = c"FOO=1".as_ptr();
            (*g_guest_env.get())[1] = c"BAR=2".as_ptr();
            (*g_guest_env.get())[2] = c"FOO=3".as_ptr();
        }
        g_nguest_env.store(3, Ordering::Relaxed);
        g_panel_env.store(c"CA_HEARTBEAT_RATE=120".as_ptr() as *mut c_char, Ordering::Relaxed);
        let n = guest_env(c"/sbin/launchd", &mut out_env);
        assert_eq!(n, 3);
        unsafe {
            assert_eq!(CStr::from_ptr(out_env[0]), c"BAR=2");
            assert_eq!(CStr::from_ptr(out_env[1]), c"FOO=3");
            assert_eq!(CStr::from_ptr(out_env[2]), c"CA_HEARTBEAT_RATE=120");
        }
        g_nguest_env.store(0, Ordering::Relaxed);
        g_panel_env.store(null_mut(), Ordering::Relaxed);
    }

    #[test]
    fn ui_sched_tier_boosts_compositor_springboard_and_apps_only() {
        assert_eq!(classify_ui_sched_tier(b"/usr/libexec/backboardd"), UiSchedTier::CompositorOrShell);
        assert_eq!(
            classify_ui_sched_tier(b"/System/Library/CoreServices/SpringBoard.app/SpringBoard"),
            UiSchedTier::CompositorOrShell
        );
        assert_eq!(UiSchedTier::CompositorOrShell.nice(), -8);
        assert_eq!(UiSchedTier::CompositorOrShell.uclamp_min(), 768);

        assert_eq!(classify_ui_sched_tier(b"/Applications/MobileSafari.app/MobileSafari"), UiSchedTier::ForegroundApp);
        assert_eq!(
            classify_ui_sched_tier(b"/private/var/containers/Bundle/Application/UUID/Demo.app/Demo"),
            UiSchedTier::ForegroundApp
        );
        assert_eq!(UiSchedTier::ForegroundApp.nice(), -4);
        assert_eq!(UiSchedTier::ForegroundApp.uclamp_min(), 512);

        // Background poster/widget extensions must not inherit compositor/app boosts.
        assert_eq!(
            classify_ui_sched_tier(
                b"/System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex/MercuryPosterExtension"
            ),
            UiSchedTier::BackgroundPoster
        );
        assert_eq!(
            classify_ui_sched_tier(b"/Applications/Weather.app/PlugIns/WeatherWidget.appex/WeatherWidget"),
            UiSchedTier::Default
        );
        assert_eq!(classify_ui_sched_tier(b"/sbin/launchd"), UiSchedTier::Default);
        assert_eq!(UiSchedTier::Default.nice(), 0);
        assert_eq!(UiSchedTier::Default.uclamp_min(), 0);
    }

    #[test]
    fn ui_sched_readback_stays_sched_other_and_logs_once() {
        let flag = AtomicU32::new(0);
        assert!(sched_log_once(&flag));
        assert!(!sched_log_once(&flag));
        assert!(!sched_log_once(&flag));

        let before = read_current_sched().expect("SYS_sched_getattr must succeed on Linux");
        assert_eq!(before.policy, libc::SCHED_OTHER as u32, "test thread must run under normal CFS");

        // Default tier resets nice=0, uclamp.min=0 and must never switch to realtime.
        apply_ui_sched_tier(b"/sbin/launchd");
        let after = read_current_sched().expect("SYS_sched_getattr must succeed after apply_ui_sched_tier");
        assert_eq!(after.policy, libc::SCHED_OTHER as u32);
        assert_eq!(after.util_min, 0);
    }
}
