// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/shm.h, kernel/shm.cpp (G4). Kernel memory shared by every guest process: one memfd mapped by the first
//! ikernel process before anything else and inherited by fork at the same address, so pointers
//! into it are valid in every process. Holds the IPC tables, messages and the process
//! table. Locks and futexes in it are process-shared.

use core::ffi::{c_int, c_long, c_void};
use core::ptr;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::global::Global;
use crate::sys::errno;

// Arena: a header, then memory handed out in size classes (powers of two from 32 bytes to
// 1 MiB, each with a free list) and, above that, whole runs of pages from a bump pointer
// (large blocks are kept on their own free list by exact page count).
const kArenaSize: u64 = 8u64 << 30; // virtual; pages are allocated on touch
const kClasses: usize = 16; // 32 << 0 .. 32 << 15 (1 MiB)

/// Header in front of every allocation.
#[repr(C)]
struct Block {
    size: u64,        // class size or page-run size
    next: *mut Block, // free list link
}

#[repr(C)]
struct Header {
    lock: Lock,
    bump: u64, // offset of the first unused byte
    free_class: [*mut Block; kClasses],
    free_large: *mut Block,
}

static g_hdr: Global<*mut Header> = Global::new(ptr::null_mut());
static g_base: Global<*mut u8> = Global::new(ptr::null_mut());

fn class_of(n: usize) -> c_int {
    let mut c: usize = 32;
    for i in 0..kClasses as c_int {
        if n <= c {
            return i;
        }
        c <<= 1;
    }
    -1
}

const kWaiters: u32 = crate::sys::FUTEX_WAITERS;
const kTid: u32 = crate::sys::FUTEX_TID_MASK;
// How long a locker sleeps before it looks whether the owner still exists.
const kOwnerCheckNs: c_long = 100 * 1000 * 1000;
const kLookUs: u64 = 4; // brief spin for short critical sections without starving preempted holders

#[cfg(target_arch = "aarch64")]
#[inline]
fn ticks() -> u64 {
    let t: u64;
    // SAFETY: reads the virtual counter, which EL0 may read on Linux.
    unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) t, options(nomem, nostack)) };
    t
}
#[cfg(target_arch = "aarch64")]
#[inline]
fn tick_rate() -> u64 {
    let f: u64;
    // SAFETY: reads the counter frequency, which EL0 may read on Linux.
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack)) };
    f
}
#[cfg(target_arch = "aarch64")]
#[inline]
fn cpu_yield() {
    // SAFETY: a hint instruction.
    unsafe { core::arch::asm!("yield", options(nomem, nostack)) };
}

// Host (test) builds: the same counter from CLOCK_MONOTONIC in nanoseconds.
#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn ticks() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: plain system call into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}
#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn tick_rate() -> u64 {
    1_000_000_000
}
#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn cpu_yield() {
    core::hint::spin_loop();
}

/// Does thread `tid` (of any process) still run? /proc/<tid>/stat: "pid (comm) state ...";
/// a zombie (a main thread that ended, a process nobody has reaped yet) holds nothing.
fn thread_alive(tid: u32) -> bool {
    let mut path = [0u8; 40];
    let mut buf = [0u8; 256];
    // SAFETY: snprintf/open/read/close on local buffers of the stated sizes.
    unsafe {
        libc::snprintf(path.as_mut_ptr().cast(), path.len(), c"/proc/%u/stat".as_ptr(), tid);
        let fd = libc::open(path.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            let e = errno();
            return e != libc::ENOENT && e != libc::ESRCH; // cannot tell: assume it runs
        }
        let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len() - 1);
        libc::close(fd);
        if n <= 0 {
            return false;
        }
        let s = &buf[..n as usize];
        match s.iter().rposition(|&b| b == b')') {
            Some(i) => !(s.get(i + 1) == Some(&b' ') && matches!(s.get(i + 2), Some(b'Z') | Some(b'X'))),
            None => true,
        }
    }
}

fn futex(w: *const AtomicU32, op: c_int, val: u32, ts: *const libc::timespec) -> c_long {
    // SAFETY: futex(2) only reads the word at w and *ts.
    unsafe { libc::syscall(libc::SYS_futex, w, op, val, ts, ptr::null::<c_void>(), 0) }
}

/// A futex lock that works across processes (shared, not private, futexes). The word
/// holds the owner's thread id: if a process dies holding the lock (SIGKILL from launchd,
/// a crash inside the kernel), a locker that has waited a while finds the owner gone and
/// takes it. (Not Linux's robust futex list: Android's seccomp filter for app processes
/// rejects set_robust_list.) Lives in the arena: #[repr(C)], zero is unlocked.
#[repr(C)]
#[derive(Default)]
pub struct Lock {
    pub s_: AtomicU32,
}

static kLimit: AtomicU64 = AtomicU64::new(0);

impl Lock {
    pub const fn new() -> Self {
        Self { s_: AtomicU32::new(0) }
    }

    pub fn lock(&self) {
        // SAFETY: gettid has no precondition.
        let tid = unsafe { libc::gettid() } as u32;
        let mut waited = false;
        let mut looked = false;
        loop {
            let mut v = self.s_.load(Ordering::Relaxed);
            if (v & kTid) == 0 {
                // Free: take it. After a wait keep the waiters bit, others may still sleep on it.
                let nv = tid | if waited || (v & kWaiters) != 0 { kWaiters } else { 0 };
                if self.s_.compare_exchange_weak(v, nv, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                    return;
                }
                continue;
            }
            if !looked {
                // Short spin for uncontended-microsecond critical sections; sleep quickly if the
                // holder is preempted or doing heavier work.
                looked = true;
                let mut limit = kLimit.load(Ordering::Relaxed);
                if limit == 0 {
                    let l = tick_rate() * kLookUs / 1000000;
                    limit = if l != 0 { l } else { 1 };
                    kLimit.store(limit, Ordering::Relaxed);
                }
                let t0 = ticks();
                loop {
                    cpu_yield();
                    v = self.s_.load(Ordering::Relaxed);
                    if !((v & kTid) != 0 && ticks() - t0 < limit) {
                        break;
                    }
                }
                continue;
            }
            if (v & kWaiters) == 0 {
                if self.s_.compare_exchange_weak(v, v | kWaiters, Ordering::Relaxed, Ordering::Relaxed).is_err() {
                    continue;
                }
                v |= kWaiters;
            }
            let ts = libc::timespec { tv_sec: 0, tv_nsec: kOwnerCheckNs };
            let r = futex(&self.s_, libc::FUTEX_WAIT, v, &ts);
            waited = true;
            if r < 0 && errno() == libc::ETIMEDOUT && !thread_alive(v & kTid) {
                // The owner died holding it (SIGKILL from launchd, a crash inside the kernel):
                // whoever replaces the dead owner's word has the lock.
                if self.s_.compare_exchange(v, tid | kWaiters, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                    logf!("ikernel: recovered a lock whose owner (thread %u) died", v & kTid);
                    return;
                }
            }
        }
    }

    pub fn unlock(&self) {
        let v = self.s_.swap(0, Ordering::Release);
        if (v & kWaiters) != 0 {
            futex(&self.s_, libc::FUTEX_WAKE, 1, ptr::null());
        }
    }
}

/// struct Hold: holds the shared lock for its scope.
pub struct Hold<'a> {
    pub l_: &'a Lock,
}

impl<'a> Hold<'a> {
    pub fn new(l: &'a Lock) -> Self {
        l.lock();
        Self { l_: l }
    }
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        self.l_.unlock();
    }
}

// Shared futex helpers.

/// Wakes waiters on *word without modifying *word (for unlock-before-wake after incrementing under lock).
pub fn futex_wake_one(w: &AtomicU32) {
    futex(w, libc::FUTEX_WAKE, 1, ptr::null());
}

pub fn futex_wake_all(w: &AtomicU32) {
    futex(w, libc::FUTEX_WAKE, c_int::MAX as u32, ptr::null());
}

pub fn wake_all(w: &AtomicU32) {
    w.fetch_add(1, Ordering::Release);
    futex_wake_all(w);
}

/// Waits while *word == expect; timeout_ns < 0: forever. Returns false on timeout.
/// interrupted, when given, says a signal ended the wait (futex EINTR) rather than a
/// wake: the caller decides whether to re-enter or report it, as XNU's abortable waits do.
pub fn wait(w: &AtomicU32, expect: u32, timeout_ns: i64, interrupted: Option<&mut bool>) -> bool {
    let ts;
    let mut tp: *const libc::timespec = ptr::null();
    if timeout_ns >= 0 {
        ts = libc::timespec {
            tv_sec: (timeout_ns / 1000000000) as libc::time_t,
            tv_nsec: (timeout_ns % 1000000000) as c_long,
        };
        tp = &ts;
    }
    let r = futex(w, libc::FUTEX_WAIT, expect, tp);
    let e = errno();
    if let Some(i) = interrupted {
        *i = r < 0 && e == libc::EINTR;
    }
    !(r < 0 && e == libc::ETIMEDOUT)
}

/// Maps the arena (call once, in the first process).
pub fn init() {
    // SAFETY: memfd/ftruncate/mmap/close system calls; the header is written into fresh zeroed memfd pages.
    unsafe {
        let fd = libc::syscall(libc::SYS_memfd_create, c"ikernel-shared".as_ptr(), 1 /*MFD_CLOEXEC*/) as c_int;
        if fd < 0 || libc::ftruncate(fd, kArenaSize as libc::off_t) != 0 {
            fatal!("shared arena: memfd");
        }
        let p = libc::mmap(
            ptr::null_mut(),
            kArenaSize as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_NORESERVE,
            fd,
            0,
        );
        if p == libc::MAP_FAILED {
            fatal!("shared arena: mmap");
        }
        libc::close(fd);
        *g_base.get() = p.cast();
        let hdr = p.cast::<Header>();
        *g_hdr.get() = hdr;
        hdr.write(Header {
            lock: Lock::new(),
            bump: 0,
            free_class: [ptr::null_mut(); kClasses],
            free_large: ptr::null_mut(),
        });
        (*hdr).bump = (core::mem::size_of::<Header>() as u64 + 63) & !63u64;
    }
}

/// Allocation from the arena (zeroed). Thread- and process-safe.
pub fn alloc(n: usize) -> *mut c_void {
    let c = class_of(n + core::mem::size_of::<Block>());
    let b: *mut Block;
    let mut fresh = false; // fresh arena memory is already zero (memfd pages)

    // SAFETY: g_hdr/g_base are set by init before any allocation; the header's fields are
    // touched under its lock; the block is the caller's once it is off the free list.
    unsafe {
        let hdr = *g_hdr.get();
        let base = *g_base.get();
        {
            let _h = Hold::new(&(*hdr).lock);
            if c >= 0 {
                let size = 32u64 << c;
                let head = (*hdr).free_class[c as usize];
                if !head.is_null() {
                    b = head;
                    (*hdr).free_class[c as usize] = (*b).next;
                } else {
                    fresh = true;
                    if (*hdr).bump + size > kArenaSize {
                        fatal!("shared arena exhausted");
                    }
                    b = base.add((*hdr).bump as usize).cast();
                    (*hdr).bump += size;
                }
                (*b).size = size;
            } else {
                let size = (n as u64 + core::mem::size_of::<Block>() as u64 + 4095) & !4095u64;
                let mut prev: *mut *mut Block = &mut (*hdr).free_large;
                let mut it = (*hdr).free_large;
                while !it.is_null() {
                    if (*it).size == size {
                        *prev = (*it).next;
                        break;
                    }
                    prev = &mut (*it).next;
                    it = (*it).next;
                }
                if !it.is_null() {
                    b = it;
                } else {
                    fresh = true;
                    (*hdr).bump = ((*hdr).bump + 4095) & !4095u64;
                    if (*hdr).bump + size > kArenaSize {
                        fatal!("shared arena exhausted");
                    }
                    b = base.add((*hdr).bump as usize).cast();
                    (*hdr).bump += size;
                }
                (*b).size = size;
            }
        }
        // The block is the caller's alone by now: cleared without the arena's lock, which every
        // message of every process takes.
        (*b).next = ptr::null_mut();
        let r = b.add(1).cast::<c_void>();
        if !fresh {
            ptr::write_bytes(r.cast::<u8>(), 0, (*b).size as usize - core::mem::size_of::<Block>());
        }
        r
    }
}

/// Zeroes [p, p+len) of arena memory, giving whole pages back to the system.
pub fn zero(p: *mut c_void, len: usize) {
    let a = p as usize;
    let e = a + len;
    let pa = (a + 4095) & !4095usize;
    let pe = e & !4095usize;
    // SAFETY: [p, p+len) is arena memory the caller owns.
    unsafe {
        if pe <= pa {
            ptr::write_bytes(p.cast::<u8>(), 0, len);
            return;
        }
        ptr::write_bytes(p.cast::<u8>(), 0, pa - a);
        if libc::madvise(pa as *mut c_void, pe - pa, libc::MADV_REMOVE) != 0 {
            ptr::write_bytes(pa as *mut u8, 0, pe - pa);
        }
        ptr::write_bytes(pe as *mut u8, 0, e - pe);
    }
}

pub fn free(p: *mut c_void) {
    if p.is_null() {
        return;
    }
    // SAFETY: p came from alloc: a Block sits in front of it.
    unsafe {
        let b = p.cast::<Block>().sub(1);
        let c = class_of((*b).size as usize);
        let small = c >= 0 && (32u64 << c) == (*b).size;
        // Give a large block's pages back to the memfd (before the lock: it is still the
        // caller's alone); the block stays reusable.
        if !small {
            let sz = (*b).size;
            libc::madvise(
                b.cast::<u8>().add(4096).cast(),
                if sz > 4096 { (sz - 4096) as usize } else { 0 },
                libc::MADV_REMOVE,
            );
        }
        let hdr = *g_hdr.get();
        let _h = Hold::new(&(*hdr).lock);
        if small {
            (*b).next = (*hdr).free_class[c as usize];
            (*hdr).free_class[c as usize] = b;
        } else {
            (*b).next = (*hdr).free_large;
            (*hdr).free_large = b;
        }
    }
}

/// make<T>(count): count zeroed T in the arena (C++ default count 1).
pub fn make<T>(count: usize) -> *mut T {
    alloc(core::mem::size_of::<T>() * count).cast()
}

#[cfg(test)]
pub static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes() {
        assert_eq!(class_of(1), 0);
        assert_eq!(class_of(32), 0);
        assert_eq!(class_of(33), 1);
        assert_eq!(class_of(1 << 20), 15);
        assert_eq!(class_of((1 << 20) + 1), -1);
    }

    #[test]
    fn arena_alloc_free_reuse() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        init();
        let a = alloc(10).cast::<u8>();
        // SAFETY: 10 bytes of fresh arena memory.
        unsafe {
            assert_eq!(*a, 0);
            *a = 7;
        }
        free(a.cast());
        let b = alloc(10).cast::<u8>();
        assert_eq!(a, b);
        // SAFETY: reused block, cleared by alloc.
        unsafe { assert_eq!(*b, 0) };
        let big = alloc(3 << 20);
        assert_eq!(big as usize & 4095, 16);
        free(big);
        assert_eq!(alloc(3 << 20), big);
    }

    #[test]
    fn shared_lock_and_wait() {
        let l = Lock::new();
        {
            let _h = Hold::new(&l);
            assert_ne!(l.s_.load(Ordering::Relaxed) & kTid, 0);
        }
        assert_eq!(l.s_.load(Ordering::Relaxed), 0);
        let w = AtomicU32::new(1);
        assert!(!wait(&w, 1, 1_000_000, None));
        assert!(wait(&w, 2, 1_000_000, None));
    }
}
