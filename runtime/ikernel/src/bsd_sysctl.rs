// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/bsd_sysctl.cpp (G1): sysctl, sysctlbyname, and copyin/copyout (namespace idroid::trap).
//!
//! sysctl: the values an iPhone 14 (iPhone14,7, D27AP, A15) on iOS 27.2.1 (24B156) reports,
//! with host counts for CPUs and memory, and the device and system of the root (identity.h).

use core::ffi::{c_int, c_void, CStr};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};

use crate::bsd_if::net_mib;
use crate::bsd_net::resolve4;
use crate::commpage;
use crate::darwin as d;
use crate::global::Global;
use crate::identity;
use crate::loader;
use crate::memobj;
use crate::proc;
use crate::trap::{Ctx, Sys};
use crate::vm;

/// enum class T plus struct Value: what a getter returns.
#[derive(Clone, Copy)]
enum Value {
    Str(&'static CStr),
    I32(i64),
    I64(i64),
    Timeval(timeval32x),
}

type Getter = fn() -> Value;

struct Entry {
    name: &'static str,
    oid: [c_int; 4], // CTL_* numbers for the classic MIBs; {0} -> synthetic OID from the index
    get: Getter,
}

pub(crate) fn ncpu() -> c_int {
    static CPUS: AtomicI32 = AtomicI32::new(0);
    let cached = CPUS.load(Ordering::Relaxed);
    if cached > 0 {
        return cached;
    }
    // SAFETY: sysconf has no precondition.
    let count = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) as c_int };
    if count > 0 {
        CPUS.store(count, Ordering::Relaxed);
    }
    count.max(1)
}
pub(crate) fn memsize() -> i64 {
    static RAM_BYTES: AtomicI64 = AtomicI64::new(0);
    let cached = RAM_BYTES.load(Ordering::Relaxed);
    if cached > 0 {
        return cached;
    }
    // SAFETY: sysinfo fills a valid stack allocation.
    let total = unsafe {
        let mut si: libc::sysinfo = core::mem::zeroed();
        libc::sysinfo(&mut si);
        si.totalram as i64 * si.mem_unit as i64
    };
    RAM_BYTES.store(total, Ordering::Relaxed);
    total
}

fn str(s: &'static CStr) -> Value {
    Value::Str(s)
}
fn i32(v: i64) -> Value {
    Value::I32(v)
}
fn i64(v: i64) -> Value {
    Value::I64(v)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct timeval32x {
    sec: i64,
    usec: i32,
    pad: i32,
}
static g_vmm_logged: AtomicBool = AtomicBool::new(false);
static kZeroTimeval: timeval32x = timeval32x { sec: 0, usec: 0, pad: 0 };

fn id() -> &'static identity::Identity {
    identity::get()
}

/// Per-process `kern.hv_vmm_present` policy for `ikernel` mode.
///
/// Native iKernel has no hosted owner-hide-vmm list. Only bluetoothd with a live bridge reads 1
/// (iOS 27 needs APPLE_VIRTUAL for Bluetooth). The other callers, including airplayd, read 0.
pub(crate) fn hv_vmm_present_for(exe: &CStr, bt_available: bool) -> i32 {
    i32::from(crate::bt::is_bluetoothd(exe) && bt_available)
}

fn should_log_vmm_query(exe: &CStr) -> bool {
    let base = exe.to_bytes().rsplit(|&c| c == b'/').next().unwrap_or(b"");
    matches!(
        base,
        b"bluetoothd"
            | b"airplayd"
            | b"AirPlayXPCHelper"
            | b"mediaremoted"
            | b"cameracaptured"
            | b"wifip2pd"
            | b"fairplayd.H2"
            | b"MobileGestaltHelper"
    )
}

fn trim_trailing_nul(mut s: &[u8]) -> &[u8] {
    while let Some(&0) = s.last() {
        s = &s[..s.len() - 1];
    }
    s
}

macro_rules! e {
    ($name:literal, [$($o:expr),*], $get:expr) => {
        Entry { name: $name, oid: oid(&[$($o),*]), get: $get }
    };
}

const fn oid(v: &[c_int]) -> [c_int; 4] {
    let mut o = [0; 4];
    let mut i = 0;
    while i < v.len() {
        o[i] = v[i];
        i += 1;
    }
    o
}

static kEntries: &[Entry] = &[
    e!("kern.ostype", [1, 1], || str(c"Darwin")),
    e!("kern.osrelease", [1, 2], || str(c"27.2.0")),
    e!("kern.osrevision", [1, 3], || i32(199506)),
    e!("kern.version", [1, 4], || {
        str(if loader::is_macos() {
            c"Darwin Kernel Version 27.2.0: Tue Oct 13 21:26:30 PDT 2026; root:xnu-13432.42.3~28/RELEASE_ARM64_T8103"
        } else {
            id().kern_version()
        })
    }),
    e!("kern.maxvnodes", [1, 5], || i32(150000)),
    e!("kern.maxproc", [1, 6], || i32(2000)),
    e!("kern.maxfiles", [1, 7], || i32(150000)),
    e!("kern.argmax", [1, 8], || i32(1048576)),
    e!("kern.securelevel", [1, 9], || i32(0)),
    e!("kern.hostname", [1, 10], || str(if loader::is_macos() { c"Mac" } else { id().hostname() })),
    e!("kern.hostid", [1, 11], || i32(0)),
    e!("kern.boottime", [1, 21], || {
        let us = crate::commpage::boot_wall_us();
        Value::Timeval(timeval32x { sec: (us / 1_000_000) as i64, usec: (us % 1_000_000) as i32, pad: 0 })
    }),
    e!("kern.waketime", [0], || Value::Timeval(kZeroTimeval)),
    e!("kern.maxfilesperproc", [1, 29], || i32(10240)),
    e!("kern.maxprocperuid", [1, 30], || i32(1000)),
    e!("kern.usrstack64", [1, 59], || i64(0x170000000)),
    e!("kern.osversion", [1, 65], || str(if loader::is_macos() { c"26B131" } else { id().os_build() })),
    e!("kern.osproductversion", [0], || str(id().os_version())),
    e!("kern.osproductversioncompat", [0], || str(id().os_version())),
    e!("kern.osreleasetype", [0], || str(c"User")),
    e!("kern.secure_kernel", [0], || i32(1)),
    e!("kern.hv_vmm_present", [0], || {
        // iOS 27 bluetoothd crashes with SIGSEGV at 0x350 outside VM mode; put only bluetoothd on APPLE_VIRTUAL.
        // Every other daemon (airplayd, mediaremoted, cameracaptured, fairplayd.H2, AppStore, Weather, ...) reads 0.
        let exe = crate::global::cbuf(unsafe { &*crate::g_exe_path.get() });
        let v = hv_vmm_present_for(exe, crate::bt::is_available());
        if should_log_vmm_query(exe) && !g_vmm_logged.swap(true, Ordering::Relaxed) {
            logf!("ikernel: sysctl: kern.hv_vmm_present -> %d (%s)", v, exe.as_ptr());
        }
        i32(i64::from(v))
    }),
    e!("kern.hv_support", [0], || i32(i64::from(loader::is_macos()))),
    e!("kern.safeboot", [0], || i32(0)),
    e!("kern.singleuser", [0], || i32(0)),
    e!("kern.willshutdown", [0], || i32(0)),
    e!("kern.development", [0], || i32(0)),
    e!("kern.num_tasks", [0], || i32(4096)),
    e!("kern.num_threads", [0], || i32(20480)),
    e!("kern.wq_max_threads", [0], || i32(512)),
    e!("kern.uuid", [0], || str(c"2E2AB47B-9C29-3D5B-9F11-2F6E6C2C1A27")),
    e!("kern.bootsessionuuid", [0], || str(crate::commpage::boot_session_uuid())),
    e!("kern.osvariant_status", [0], || i64(0)),
    e!("kern.dyld_system_flags", [0], || i64(0)),
    e!("kern.monotonicclock", [0], || i32(1)),
    // The RTC's clock, as CoreTime reads it: microseconds, and its resolution.
    e!("kern.monotonicclock_usecs", [0], || {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: fills ts.
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
        i64(ts.tv_sec as i64 * 1000000 + ts.tv_nsec as i64 / 1000)
    }),
    e!("kern.monotonicclock_rate_usecs", [0], || i32(1)),
    e!("kern.tcsm_available", [0], || i32(0)),
    e!("kern.exclaves_status", [0], || i32(0xFF)), // EXCLAVES_STATUS_NOT_SUPPORTED
    e!("kern.exclaves_relaxed_requirements", [0], || i32(1)),
    e!("kern.initproc_spawned", [0], || i32(1)),
    e!("kern.minimalboot", [0], || i32(0)),
    e!("kern.bootargs", [0], || str(c"")),
    e!("kern.osbuildconfig", [0], || str(c"user")),
    e!("kern.dyld_flags", [0], || i64(0)),
    e!("hw.osenvironment", [0], || str(c"")),
    e!("hw.target", [0], || str(if loader::is_macos() { c"J313AP" } else { id().board() })),
    e!("hw.jetsam_properties_product_type", [0], || {
        str(if loader::is_macos() { c"J313" } else { id().target_type() })
    }),
    e!("hw.ephemeral_storage", [0], || i32(0)),
    e!("hw.features.allows_security_research", [0], || i32(0)),
    e!("security.mac.lockdown_mode_state", [0], || i32(0)),
    e!("security.mac.lockdown_mode_state_public", [0], || i32(0)),
    e!("kern.prng.user_reseed_count", [0], || i64(0)),
    e!("vm.ecc.enabled", [0], || i32(0)),
    e!("kern.bootobjectspath", [0], || str(c"")),
    e!("kern.memorystatus_level", [0], || i32(proc::memorystatus_level() as i64)),
    e!("hw.machine", [6, 1], || str(if loader::is_macos() { c"arm64" } else { id().machine() })),
    e!("hw.model", [6, 2], || str(if loader::is_macos() { c"MacBookAir10,1" } else { id().board() })),
    e!("hw.ncpu", [6, 3], || i32(ncpu() as i64)),
    e!("hw.byteorder", [6, 4], || i32(1234)),
    e!("hw.physmem", [6, 5], || i32(memsize().min(0x7fffffff))),
    e!("hw.usermem", [6, 6], || i32(memsize().min(0x7fffffff))),
    e!("hw.pagesize", [6, 7], || i64(16384)),
    e!("hw.memsize", [6, 24], || i64(memsize())),
    e!("hw.availcpu", [6, 25], || i32(ncpu() as i64)),
    e!("hw.activecpu", [0], || i32(ncpu() as i64)),
    e!("hw.physicalcpu", [0], || i32(ncpu() as i64)),
    e!("hw.physicalcpu_max", [0], || i32(ncpu() as i64)),
    e!("hw.logicalcpu", [0], || i32(ncpu() as i64)),
    e!("hw.logicalcpu_max", [0], || i32(ncpu() as i64)),
    e!("hw.cputype", [0], || i32(0x0100000C)),
    e!("hw.cpusubtype", [0], || i32(2)),
    e!("hw.cpu64bit_capable", [0], || i32(1)),
    e!("hw.cpufamily", [0], || i32((if loader::is_macos() { 0x1b588bb3u32 } else { 0xda33d83du32 }) as i32 as i64)),
    e!("hw.cpusubfamily", [0], || i32(2)),
    e!("hw.cachelinesize", [0], || i64(128)),
    e!("hw.l1icachesize", [0], || i64(131072)),
    e!("hw.l1dcachesize", [0], || i64(65536)),
    e!("hw.l2cachesize", [0], || i64(4194304)),
    e!("hw.tbfrequency", [0], || i64(commpage::kFrequency as i64)),
    e!("hw.pagesize32", [0], || i64(16384)),
    e!("hw.targettype", [0], || str(if loader::is_macos() { c"J313" } else { id().target_type() })),
    e!("hw.product", [0], || str(if loader::is_macos() { c"MacBookAir10,1" } else { id().machine() })),
    e!("hw.nperflevels", [0], || i32(1)),
    e!("hw.perflevel0.physicalcpu", [0], || i32(ncpu() as i64)),
    e!("hw.perflevel0.logicalcpu", [0], || i32(ncpu() as i64)),
    e!("hw.perflevel0.physicalcpu_max", [0], || i32(ncpu() as i64)),
    e!("hw.perflevel0.logicalcpu_max", [0], || i32(ncpu() as i64)),
    e!("hw.optional.arm64", [0], || i32(1)),
    e!("hw.optional.neon", [0], || i32(1)),
    e!("hw.optional.floatingpoint", [0], || i32(1)),
    e!("hw.optional.armv8_crc32", [0], || i32(1)),
    e!("hw.optional.arm.FEAT_LSE", [0], || i32(1)),
    e!("hw.optional.arm.FEAT_SME", [0], || i32(0)),
    e!("hw.optional.arm.FEAT_SME2", [0], || i32(0)),
    e!("hw.optional.arm.FEAT_PAuth", [0], || i32(1)),
    e!("hw.optional.amx_version", [0], || i32(0)),
    e!("vm.memory_pressure", [0], || i32(0)),
    e!("vm.page_free_count", [0], || i32(100000)),
    e!("vm.vm_page_free_target", [0], || i32(4000)),
    e!("vm.shared_region_pager_reclaimed", [0], || i32(0)),
    e!("vm.malloc_ranges", [0], || str(c"0x400000000:0x500000000 0x780000000:0xfc0000000")),
    e!("machdep.wake_abstime", [0], || i64(0)),
    e!("machdep.wake_conttime", [0], || i64(0)),
    e!("machdep.cpu.brand_string", [0], || { str(if loader::is_macos() { c"Apple M1" } else { c"Apple A15 Bionic" }) }),
    e!("machdep.cpu.core_count", [0], || i32(ncpu() as i64)),
    e!("machdep.cpu.thread_count", [0], || i32(ncpu() as i64)),
    e!("security.mac.amfi.developer_mode_status", [0], || i32(1)),
    e!("security.mac.sandbox.sentinel", [0], || str(c".sb-00000000")),
];
const kCount: c_int = kEntries.len() as c_int;
const kSyntheticBase: c_int = 0x1000; // OIDs {kSyntheticBase + index}

fn by_name(n: &[u8]) -> Option<usize> {
    kEntries.iter().position(|e| e.name.as_bytes() == n)
}

fn by_oid(oid: &[c_int]) -> Option<usize> {
    let n = oid.len();
    if n == 1 && oid[0] >= kSyntheticBase && oid[0] < kSyntheticBase + kCount {
        return Some((oid[0] - kSyntheticBase) as usize);
    }
    if n != 2 {
        return None;
    }
    kEntries.iter().position(|e| e.oid[0] == oid[0] && e.oid[1] == oid[1])
}

/// A plain guest store (the C++ memcpys to guest pointers without copy_out here).
unsafe fn put_raw<T: Copy>(addr: u64, v: T) {
    // SAFETY: the caller's: as the C++, addr is the guest's pointer.
    unsafe { (addr as usize as *mut T).write_unaligned(v) }
}
unsafe fn get_raw<T: Copy>(addr: u64) -> T {
    // SAFETY: the caller's.
    unsafe { (addr as usize as *const T).read_unaligned() }
}

fn table_request(e: &Entry, a: &[u64]) -> Sys {
    if a[4] != 0 {
        // XNU hvg_sysctl.c registers this integer without CTLFLAG_WR. Boot policy is read-only.
        return if e.name == "kern.hv_vmm_present" { Sys::fail(d::EPERM_) } else { Sys::ok(0) };
    }
    let (oldp, oldlenp) = (a[2], a[3]);
    let v = (e.get)();
    let iv = match v {
        Value::I32(i) | Value::I64(i) => i,
        _ => 0,
    };
    let i32v = iv as i32;
    let i32b = i32v.to_ne_bytes();
    let i64b = iv.to_ne_bytes();
    let is_str = matches!(v, Value::Str(_));
    let mut src: *const u8;
    let mut len: usize;
    match v {
        Value::Str(s) => {
            src = s.as_ptr().cast();
            len = s.to_bytes().len() + 1;
        }
        Value::I32(_) => {
            src = i32b.as_ptr();
            len = 4;
        }
        Value::I64(_) => {
            src = i64b.as_ptr();
            len = 8;
        }
        Value::Timeval(ref tv) => {
            src = (tv as *const timeval32x).cast();
            len = core::mem::size_of::<timeval32x>();
        }
    }
    if oldlenp == 0 {
        return Sys::ok(0);
    }
    // SAFETY: as the C++: oldlenp, oldp are the guest's pointers; src is len readable bytes.
    unsafe {
        let cap: u64 = if oldp == 0 { 0 } else { get_raw(oldlenp) };
        // XNU's sysctl_io_number: a 64-bit number read into an int when it fits in one
        // (getpagesize reads hw.pagesize that way).
        if matches!(v, Value::I64(_)) && oldp != 0 && cap == 4 && iv == i32v as i64 {
            src = i32b.as_ptr();
            len = 4;
        }
        if oldp != 0 {
            if cap < len as u64 && !is_str {
                return Sys::fail(d::ENOMEM_);
            }
            let n = if cap < len as u64 { cap as usize } else { len };
            core::ptr::copy_nonoverlapping(src, oldp as usize as *mut u8, n);
            if cap < len as u64 {
                put_raw::<u64>(oldlenp, n as u64);
                return Sys::fail(d::ENOMEM_);
            }
        }
        put_raw::<u64>(oldlenp, len as u64);
    }
    Sys::ok(0)
}

/// Values the guest sets for names this table does not know (hw.mempath, ...): kept so
/// that a later read returns them.
#[repr(C)]
#[derive(Clone, Copy)]
struct Dyn {
    name: [u8; 96],
    val: [u8; 256],
    len: u32,
    set: bool,
}
const kDynBase: c_int = 0x2000; // OIDs {kDynBase + index} for these
const kIfCountName: &[u8] = b"net.link.generic.system.ifcount";
const kIfCountOid: [c_int; 5] = [4, 18, 0, 1, 1]; // Darwin net/if_mib.h
const kResolve4Oid: c_int = 0x1fff; // net.idroid.resolve4 (bypassing g_dyn)
const kResolve4Name: &[u8] = b"net.idroid.resolve4";
static g_dyn: Global<[Dyn; 64]> = Global::new([Dyn { name: [0; 96], val: [0; 256], len: 0, set: false }; 64]);
static g_ndyn: Global<c_int> = Global::new(0);

/// The table, as the C++ reaches its plain globals (no lock in the C++ either).
fn dyns() -> &'static mut [Dyn; 64] {
    // SAFETY: as the C++ global.
    unsafe { &mut *g_dyn.get() }
}
fn ndyn() -> &'static mut c_int {
    // SAFETY: as the C++ global.
    unsafe { &mut *g_ndyn.get() }
}

fn dyn_find(n: &[u8]) -> Option<usize> {
    let g = dyns();
    (0..*ndyn() as usize).find(|&i| crate::global::cbuf(&g[i].name).to_bytes() == n)
}

fn dyn_read(dv: &Dyn, oldp: u64, oldlenp: u64) -> Sys {
    if oldlenp == 0 {
        return Sys::ok(0);
    }
    // SAFETY: as the C++: the guest's pointers.
    unsafe {
        let cap: u64 = get_raw(oldlenp);
        if oldp != 0 {
            if cap < dv.len as u64 {
                return Sys::fail(d::ENOMEM_);
            }
            core::ptr::copy_nonoverlapping(dv.val.as_ptr(), oldp as usize as *mut u8, dv.len as usize);
        }
        put_raw::<u64>(oldlenp, dv.len as u64);
    }
    Sys::ok(0)
}

/// Adds a dynamic entry named n (n.len() < sizeof name), or None if the table is full.
fn dyn_add(n: &[u8]) -> Option<usize> {
    let cnt = ndyn();
    if *cnt >= 64 {
        return None;
    }
    let i = *cnt as usize;
    *cnt += 1;
    let dv = &mut dyns()[i];
    dv.name[..n.len()].copy_from_slice(n);
    dv.name[n.len()] = 0;
    Some(i)
}

/// The guest's memory as XNU's copyin/copyout reach it: an address not mapped (writable, for
/// a write) is EFAULT for the caller, not a fault in ikernel. A copy-on-write snapshot is
/// write-protected until written (memobj::prepare_write).
/// Only the guest's range counts: ikernel's own memory is mapped in the same process.
pub fn copy_in(dst: *mut c_void, src: u64, n: usize) -> bool {
    if !vm::range_in_guest(src, n as u64) {
        return false;
    }
    let local = libc::iovec { iov_base: dst, iov_len: n };
    let remote = libc::iovec { iov_base: src as usize as *mut c_void, iov_len: n };
    // SAFETY: process_vm_readv on this process: a fault is an error return, not a signal.
    unsafe { libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0) == n as isize }
}

pub fn copy_out(dst: u64, src: *const c_void, n: usize) -> bool {
    if !vm::range_in_guest(dst, n as u64) {
        return false;
    }
    let local = libc::iovec { iov_base: src as *mut c_void, iov_len: n };
    let remote = libc::iovec { iov_base: dst as usize as *mut c_void, iov_len: n };
    // SAFETY: as copy_in.
    let write = || unsafe { libc::process_vm_writev(libc::getpid(), &local, 1, &remote, 1, 0) == n as isize };
    write() || (memobj::prepare_write(dst, n as u64) && write())
}

fn copy_out_val<T>(dst: u64, v: &T) -> bool {
    copy_out(dst, v as *const T as *const c_void, core::mem::size_of::<T>())
}

/// Fixed-size sysctl replies, including size-only queries and short output buffers.
pub(crate) fn read_blob(data: *const c_void, len: u64, oldp: u64, oldlenp: u64) -> Sys {
    if oldlenp == 0 {
        return if oldp != 0 { Sys::fail(d::EFAULT_) } else { Sys::ok(0) };
    }
    let mut cap: u64 = 0;
    if oldp != 0 && !copy_in(core::ptr::from_mut(&mut cap).cast(), oldlenp, size_of::<u64>()) {
        return Sys::fail(d::EFAULT_);
    }
    if !copy_out_val(oldlenp, &len) {
        return Sys::fail(d::EFAULT_);
    }
    if oldp != 0 && cap < len {
        return Sys::fail(d::ENOMEM_);
    }
    if oldp != 0 && len != 0 && !copy_out(oldp, data, len as usize) {
        return Sys::fail(d::EFAULT_);
    }
    Sys::ok(0)
}

/// KERN_PROC_PID: struct kinfo_proc (LP64, 648 bytes on arm64).
/// Layout: XNU bsd/sys/sysctl.h (kinfo_proc, eproc) and bsd/sys/proc.h (extern_proc),
/// as used by the Darwin 27.2 (xnu-13432.42.3) guest. Fill the fields programs read:
/// the pid, the name (powerlogd runs only if its parent's is launchd's), the parent, the ids.
/// A pid not in the table reads as no process: length 0.
fn kern_proc_pid(pid: i32, oldp: u64, oldlenp: u64) -> Sys {
    if oldlenp == 0 {
        return if oldp != 0 { Sys::fail(d::EFAULT_) } else { Sys::ok(0) };
    }
    const kSize: usize = 648;
    let mut info = proc::Info::default();
    let mut len: u64 = if proc::info_of_pid(pid, &mut info) { kSize as u64 } else { 0 };
    if oldp != 0 && len != 0 {
        let mut cap: u64 = 0;
        if !copy_in(&mut cap as *mut u64 as *mut c_void, oldlenp, 8) {
            return Sys::fail(d::EFAULT_);
        }
        if cap < kSize as u64 {
            len = 0;
            if !copy_out_val(oldlenp, &len) {
                return Sys::fail(d::EFAULT_);
            }
            return Sys::fail(d::ENOMEM_);
        }
        let mut b = [0u8; kSize];
        let mut put = |off: usize, v: u32| b[off..off + 4].copy_from_slice(&v.to_ne_bytes());
        put(32, 0x4); // p_flag: P_LP64
        put(40, pid as u32);
        let cr = info.cred;
        put(392, cr.ruid); // e_pcred
        put(396, cr.svuid);
        put(400, cr.rgid);
        put(404, cr.svgid);
        put(420, cr.euid); // e_ucred.cr_uid
        put(428, cr.egid); // e_ucred.cr_groups[0]
        put(560, info.ppid as u32); // e_ppid
        put(564, proc::pgid_of(pid) as u32); // e_pgid
        b[36] = if info.exited { 5 } else { 2 }; // p_stat: SZOMB until its parent reaps it, else SRUN
        b[243..243 + info.comm.len()].copy_from_slice(&info.comm); // p_comm
        let group_count: u16 = 1;
        b[424..426].copy_from_slice(&group_count.to_ne_bytes()); // e_ucred.cr_ngroups
        if !copy_out(oldp, b.as_ptr().cast(), kSize) {
            return Sys::fail(d::EFAULT_);
        }
    }
    if !copy_out_val(oldlenp, &len) {
        return Sys::fail(d::EFAULT_);
    }
    Sys::ok(0)
}

/// sysctl(int* name, u_int namelen, void* oldp, size_t* oldlenp, void* newp, size_t newlen)
pub fn sysctl(_c: &mut Ctx, a: &[u64]) -> Sys {
    let namep = a[0] as usize as *const c_int;
    let n = a[1] as u32;
    // SAFETY: as the C++: name is the guest's array of n ints.
    let name = |i: usize| -> c_int { unsafe { namep.add(i).read_unaligned() } };
    if n >= 2 && name(0) == 0 && name(1) == 3 {
        // sysctl.name2oid: newp = name, oldp = int[]
        let nmp = a[4] as usize as *const u8;
        let nl = a[5] as usize;
        // SAFETY: as the C++: the guest's name of newlen bytes.
        let nm = trim_trailing_nul(if nl == 0 { &[] } else { unsafe { core::slice::from_raw_parts(nmp, nl) } });
        let nl = nm.len();
        let reply = |oid: &[c_int]| read_blob(oid.as_ptr().cast(), core::mem::size_of_val(oid) as u64, a[2], a[3]);
        if nm == kIfCountName {
            return reply(&kIfCountOid);
        }
        if nm == kResolve4Name {
            return reply(&[kResolve4Oid]);
        }
        let e = by_name(nm);
        ilog!(kTrap, "  name2oid %.*s", nl as c_int, nmp);
        if e.is_none() && nl < 96 {
            // Unknown: an OID that reads ENOENT until the guest writes a value.
            let dv = dyn_find(nm).or_else(|| dyn_add(nm));
            if let Some(dv) = dv {
                ilog!(kMissing, "sysctl name2oid %.*s (unknown: settable)", nl as c_int, nmp);
                return reply(&[kDynBase + dv as c_int]);
            }
        }
        let Some(e) = e else {
            ilog!(kMissing, "sysctl name2oid %.*s", nl as c_int, nmp);
            return Sys::fail(d::ENOENT_);
        };
        let oid = &kEntries[e].oid;
        return if oid[0] != 0 { reply(&oid[..2]) } else { reply(&[kSyntheticBase + e as c_int]) };
    }
    if n == 1 && name(0) == kResolve4Oid {
        return resolve4(a);
    }
    if n == 1 && name(0) >= kDynBase && name(0) < kDynBase + *ndyn() {
        let dv = &mut dyns()[(name(0) - kDynBase) as usize];
        if a[4] != 0 {
            dv.len = (if a[5] < dv.val.len() as u64 { a[5] } else { dv.val.len() as u64 }) as u32;
            // SAFETY: as the C++: the guest's new value.
            unsafe { core::ptr::copy_nonoverlapping(a[4] as usize as *const u8, dv.val.as_mut_ptr(), dv.len as usize) };
            dv.set = true;
            return Sys::ok(0);
        }
        if !dv.set {
            return Sys::fail(d::ENOENT_);
        }
        return dyn_read(dv, a[2], a[3]);
    }
    // SAFETY: as the C++: the guest's array of n ints (by_oid only reads it for n <= 2).
    let oid_slice: &[c_int] =
        if n == 0 || n > 2 { &[] } else { unsafe { core::slice::from_raw_parts(namep, n as usize) } };
    let e = if n > 2 { None } else { by_oid(oid_slice) };
    let Some(e) = e else {
        if n >= 2 && name(0) == 4 && (name(1) == 17 || name(1) == 18) {
            // SAFETY: as above, n ints.
            let full = unsafe { core::slice::from_raw_parts(namep, n as usize) };
            return net_mib(full, a[2], a[3]);
        }
        if n == 4 && name(0) == 1 && name(1) == 14 && name(2) == 1 {
            // KERN_PROC, KERN_PROC_PID
            return kern_proc_pid(name(3), a[2], a[3]);
        }
        if n >= 2 && name(0) == 1 && name(1) == 14 {
            // KERN_PROC: no process list yet
            ilog!(kMissing, "sysctl kern.proc %d", if n > 2 { name(2) } else { -1 });
            if a[3] != 0 {
                // SAFETY: as the C++.
                unsafe { put_raw::<u64>(a[3], 0) };
            }
            return Sys::ok(0);
        }
        ilog!(kMissing, "sysctl oid %d.%d (%u)", if n > 0 { name(0) } else { -1 }, if n > 1 { name(1) } else { -1 }, n);
        return Sys::fail(d::ENOENT_);
    };
    table_request(&kEntries[e], a)
}

/// sysctlbyname(const char* name, size_t namelen, void* oldp, size_t* oldlenp, void* newp, size_t newlen)
pub fn sysctlbyname(_c: &mut Ctx, a: &[u64]) -> Sys {
    let nmp = a[0] as usize as *const u8;
    // SAFETY: as the C++: the guest's name of namelen bytes.
    let nm_all: &[u8] = if a[1] == 0 { &[] } else { unsafe { core::slice::from_raw_parts(nmp, a[1] as usize) } };
    let nm = trim_trailing_nul(nm_all);
    if nm == kIfCountName {
        return net_mib(&kIfCountOid, a[2], a[3]);
    }
    if nm == kResolve4Name {
        return resolve4(a);
    }
    let Some(e) = by_name(nm) else {
        let mut dv = dyn_find(nm);
        if a[4] != 0 && a[1] < 96 {
            // a write: remember it
            if dv.is_none() {
                dv = dyn_add(nm);
            }
            if let Some(i) = dv {
                let dv = &mut dyns()[i];
                dv.len = (if a[5] < dv.val.len() as u64 { a[5] } else { dv.val.len() as u64 }) as u32;
                // SAFETY: as the C++: the guest's new value.
                unsafe {
                    core::ptr::copy_nonoverlapping(a[4] as usize as *const u8, dv.val.as_mut_ptr(), dv.len as usize)
                };
                dv.set = true;
            }
            ilog!(kMissing, "sysctlbyname %.*s set (kept)", a[1] as c_int, nmp);
            return Sys::ok(0);
        }
        if let Some(i) = dv {
            let dv = &dyns()[i];
            if dv.set {
                return dyn_read(dv, a[2], a[3]);
            }
        }
        ilog!(kMissing, "sysctlbyname %.*s", a[1] as c_int, nmp);
        return Sys::fail(d::ENOENT_);
    };
    table_request(&kEntries[e], a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysctl_reads_the_shared_commpage_epoch_and_session_id() {
        let read = |name| (kEntries.iter().find(|e| e.name == name).unwrap().get)();
        let Value::Timeval(boot) = read("kern.boottime") else { panic!("missing boot epoch") };
        assert!((0..1_000_000).contains(&boot.usec));
        assert_eq!(boot.sec as u64 * 1_000_000 + boot.usec as u64, crate::commpage::boot_wall_us());
        let Value::Str(uuid) = read("kern.bootsessionuuid") else { panic!("missing boot uuid") };
        assert_eq!(uuid, crate::commpage::boot_session_uuid());
    }

    #[test]
    fn hv_vmm_present_hides_vmm_from_airplay_and_normal_daemons_keeping_bluetoothd_only() {
        // bluetoothd requires APPLE_VIRTUAL (1) when Bluetooth is available, and 0 if unavailable.
        assert_eq!(hv_vmm_present_for(c"/usr/sbin/bluetoothd", true), 1);
        assert_eq!(hv_vmm_present_for(c"bluetoothd", true), 1);
        assert_eq!(hv_vmm_present_for(c"/usr/sbin/bluetoothd", false), 0);

        // AirPlay, MediaRemote, FairPlay, Camera, AWDL, Sharing, Audio, and apps must see real hardware (0).
        for exe in [
            c"/usr/libexec/airplayd",
            c"/usr/libexec/AirPlayXPCHelper",
            c"/System/Library/PrivateFrameworks/MediaRemote.framework/Support/mediaremoted",
            c"/usr/libexec/mediaplaybackd",
            c"/usr/libexec/audiomxd",
            c"/usr/libexec/cameracaptured",
            c"/usr/libexec/wifip2pd",
            c"/usr/libexec/sharingd",
            c"/usr/libexec/rapportd",
            c"/usr/sbin/fairplayd.H2",
            c"/usr/libexec/MobileGestaltHelper",
            c"/Applications/AppStore.app/AppStore",
            c"/Applications/Weather.app/Weather",
            c"/System/Library/CoreServices/SpringBoard.app/SpringBoard",
            c"",
        ] {
            assert_eq!(hv_vmm_present_for(exe, true), 0, "expected VMM hidden for {:?}", exe);
            assert_eq!(hv_vmm_present_for(exe, false), 0, "expected VMM hidden for {:?}", exe);
        }
    }

    #[test]
    fn vmm_named_and_numeric_syscalls_agree_and_respect_output_sizes() {
        let mut ctx = Ctx { uc: core::ptr::null_mut(), th: core::ptr::null_mut() };
        let name = b"kern.hv_vmm_present\0";
        let lookup = [0i32, 3]; // CTL_SYSCTL, NAME2OID

        // SAFETY: private page in the guest range for Darwin's output buffers and size_t.
        unsafe {
            let page = libc::mmap(
                (vm::kGuestLo + 0x800000) as *mut c_void,
                vm::kPage as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            assert!(vm::range_in_guest(page as u64, vm::kPage));
            let oid = page.cast::<i32>();
            let size = oid.add(16).cast::<u64>();
            let value = oid.add(18);
            let key = oid.add(20).cast::<u8>();
            let mib = oid.add(32);
            core::ptr::copy_nonoverlapping(name.as_ptr(), key, name.len());
            core::ptr::copy_nonoverlapping(lookup.as_ptr(), mib, lookup.len());
            for len in [name.len() - 1, name.len()] {
                let mut args = [mib as u64, 2, oid as u64, size as u64, key as u64, len as u64];
                oid.write(-1);
                size.write(1);
                assert_eq!(crate::bsd::bsd(&mut ctx, 202, &args), Sys::fail(d::ENOMEM_));
                assert_eq!(oid.read(), -1);
                args[2] = 0;
                assert_eq!(crate::bsd::bsd(&mut ctx, 202, &args), Sys::ok(0));
                let oid_len = size.read();
                assert!((4..=64).contains(&oid_len) && oid_len % 4 == 0);
                args[2] = oid as u64;
                assert_eq!(crate::bsd::bsd(&mut ctx, 202, &args), Sys::ok(0));
                assert_eq!(size.read(), oid_len);
                for (call, input, n) in [(274, key as u64, len as u64), (202, oid as u64, oid_len / 4)] {
                    value.write(1);
                    let write = [input, n, 0, 0, value as u64, 4];
                    assert_eq!(crate::bsd::bsd(&mut ctx, call, &write), Sys::fail(d::EPERM_));
                    let mut query = [input, n, 0, size as u64, 0, 0];
                    size.write(0);
                    assert_eq!(crate::bsd::bsd(&mut ctx, call, &query), Sys::ok(0));
                    assert_eq!(size.read(), 4);
                    value.write(-1);
                    query[2] = value as u64;
                    size.write(1);
                    assert_eq!(crate::bsd::bsd(&mut ctx, call, &query), Sys::fail(d::ENOMEM_));
                    assert_eq!(value.read(), -1);
                    size.write(4);
                    assert_eq!(crate::bsd::bsd(&mut ctx, call, &query), Sys::ok(0));
                    assert_eq!((value.read(), size.read()), (0, 4));
                }
            }
            libc::munmap(page, vm::kPage as usize);
        }
    }

    #[test]
    fn virtualization_and_hardware_sysctls_report_real_iphone_identity() {
        let get_i32 = |name: &[u8]| -> i64 {
            let idx = by_name(name).expect("sysctl present");
            match (kEntries[idx].get)() {
                Value::I32(v) | Value::I64(v) => v,
                _ => panic!("expected integer sysctl"),
            }
        };
        let get_str = |name: &[u8]| -> &'static str {
            let idx = by_name(name).expect("sysctl present");
            match (kEntries[idx].get)() {
                Value::Str(s) => s.to_str().unwrap(),
                _ => panic!("expected string sysctl"),
            }
        };

        assert_eq!(get_i32(b"kern.hv_support"), 0);
        assert_eq!(get_i32(b"kern.development"), 0);
        assert_eq!(get_i32(b"kern.secure_kernel"), 1);
        assert_eq!(get_i32(b"kern.safeboot"), 0);
        assert_eq!(get_i32(b"kern.singleuser"), 0);
        assert_eq!(get_i32(b"hw.ephemeral_storage"), 0);
        assert_eq!(get_i32(b"hw.features.allows_security_research"), 0);
        assert!(get_i32(b"machdep.cpu.core_count") >= 1);
        assert!(get_i32(b"machdep.cpu.thread_count") >= 1);

        assert_eq!(get_str(b"kern.bootargs"), "");
        assert_eq!(get_str(b"kern.osreleasetype"), "User");
        assert_eq!(get_str(b"kern.osbuildconfig"), "user");
        assert_eq!(get_str(b"hw.osenvironment"), "");
        assert_eq!(get_str(b"hw.machine"), "iPhone14,7");
        assert_eq!(get_str(b"hw.model"), "D27AP");
        assert_eq!(get_str(b"hw.target"), "D27AP");
        assert_eq!(get_str(b"machdep.cpu.brand_string"), "Apple A15 Bionic");

        assert_eq!(trim_trailing_nul(b"kern.hv_vmm_present\0\0"), b"kern.hv_vmm_present");
        assert_eq!(trim_trailing_nul(b"kern.hv_vmm_present"), b"kern.hv_vmm_present");
        assert!(by_name(trim_trailing_nul(b"kern.hv_vmm_present\0")).is_some());
        assert!(should_log_vmm_query(c"/usr/libexec/airplayd"));
        assert!(should_log_vmm_query(c"/usr/sbin/bluetoothd"));
        assert!(!should_log_vmm_query(c"/Applications/Weather.app/Weather"));
    }
}
