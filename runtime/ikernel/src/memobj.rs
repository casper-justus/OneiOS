// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/memobj.h, kernel/memobj.cpp (G4). Mach memory entries (named memory objects) shared between processes:
//! each is a backing file in /.ikernel-shm/mem-<id> whose metadata sits in the shared arena.
//!
//! Mutable entries (MAP_MEM_VM_SHARE / NAMED_CREATE) are mapped MAP_SHARED so writes are
//! visible across processes. Immutable CoW snapshot entries (MAP_MEM_VM_COPY / large
//! mach_vm_copy) are always mapped MAP_PRIVATE, and write-protected in the local process
//! until a write occurs (on_write_fault / prepare_write), allowing repeated mach_vm_copy +
//! make_entry(VM_COPY) handoffs (e.g. lsd's 11.5 MiB CSStore) to run zero-copy.

use core::cell::{Cell, UnsafeCell};
use core::ffi::{c_char, c_int, c_ulonglong, c_void};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};

use crate::global::{find, Global};
use crate::ipc;
use crate::mig::Kobj;
use crate::path;
use crate::proc;
use crate::shm;
use crate::sys::{errno, set_errno};
use crate::vm;

const PROT_NONE: c_int = libc::PROT_NONE;
const PROT_READ: c_int = libc::PROT_READ;
const PROT_WRITE: c_int = libc::PROT_WRITE;
const PROT_EXEC: c_int = libc::PROT_EXEC;
// <asm-generic/mman-common.h>
const MADV_FREE: c_int = 8;

/// A tagged or purgeable named object, or a complete live purgeable allocation
/// exported for sharing. Copies and subranges cannot transfer an object's charge.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ledger {
    #[default]
    kNone = 0,
    kTagged = 1,
    kPurgeable = 2,
}

// An entry (a VM object, in XNU's terms) lives while a port names it or a process has it
// mapped. Ports are counted here; mappings are not (they end with munmap and with a
// process's death), so entries no port names are looked for in the processes' maps from
// time to time and the unmapped ones freed (collect()).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Entry {
    used: bool,
    immutable: bool, // true => CoW snapshot (VM_COPY / vm_copy); clients always map MAP_PRIVATE
    owner: i32,      // host pid of the process that made it
    ports: i32,      // kernel-object ports naming it (and 1 while it is being made)
    size: u64,
    ledger: Ledger, // what mach_memory_entry_ownership may give away (memobj.h)
    // One charge per object, independent of how many ports or mappings refer to
    // it. The guest pid is stable across reuse of an IPC task slot.
    charged_pid: i32,
    ledger_tag: i32,
    ledger_flags: i32,
}

const kEntries: usize = 4096;
// A subentry still maps the same backing file. Keep its right to charge the
// complete object separate from that of a full memory-entry port.
const PARTIAL_ENTRY: u64 = 1 << 63;
const kRemoteMaps: usize = 512;
const kRemoteLo: u64 = 0x410000000; // inside unused [kDefaultRangeEnd, kHeapRangeLo) gap
const kRemoteHi: u64 = 0x4f0000000;
const kCowMinSize: u64 = 64 * 1024; // minimum size for zero-copy CoW snapshots
const kHostPage: u64 = 4096;

#[repr(C)]
struct RemoteMap {
    // 0 = free, 1 = pending (holds +1 ref on entry_id), 2 = busy (realizing/cancelling/trimming),
    // 3 = initializing under g->lock.
    state: AtomicU32,
    target_task: AtomicI32,
    entry_id: i32,
    prot: i32,
    addr: AtomicU64,
    end: AtomicU64, // exclusive upper bound (addr + len); trim updates only one endpoint
    offset: u64,
    copy: bool,
    immutable: bool,
}

#[repr(C)]
struct Table {
    lock: shm::Lock,
    used: i32,       // entries in use
    collect_at: i32, // collect when `used` reaches this
    remote_cursor: u64,
    remote_hint: i32,
    entries: [Entry; kEntries],
    remote: [RemoteMap; kRemoteMaps],
}

static g: Global<*mut Table> = Global::new(ptr::null_mut());

#[inline]
fn g_ptr() -> *mut Table {
    // SAFETY: set once in the first process before any fork (ensure_table), then only read.
    unsafe { *g.get() }
}

/// The shared table lock.
#[inline]
fn table_lock() -> &'static shm::Lock {
    // SAFETY: callers check g (or ensure_table ran); the table lives in the shared arena for the process's life.
    unsafe { &(*g_ptr()).lock }
}

/// __atomic_* on entries[i].ports.
#[inline]
fn ports(i: usize) -> &'static AtomicI32 {
    // SAFETY: an aligned i32 in the shared table, accessed atomically as the C++ does.
    unsafe { AtomicI32::from_ptr(ptr::addr_of_mut!((*g_ptr()).entries[i].ports)) }
}

/// Raw pointer to remote slot `i` in the shared table (avoids aliasing `&mut Table` with concurrent atomics/lock).
#[inline]
fn remote_slot(i: usize) -> *mut RemoteMap {
    // SAFETY: callers check g (or ensure_table ran) and i < kRemoteMaps.
    unsafe { ptr::addr_of_mut!((*g_ptr()).remote[i]) }
}

// Per-process cache of memory-entry mappings and write-protected CoW snapshot ranges.
// Protected by an async-signal-safe spinlock that is NEVER held across guest memory
// dereferences, so on_write_fault() can safely acquire it from SIGSEGV context.
#[derive(Clone, Copy, Default)]
struct LocalMap {
    lo: u64,
    hi: u64,
    entry_id: c_int,  // > 0: mem-<entry_id>; 0: transient write guard; -1: anonymous purgeable allocation
    file_off: u64,    // offset into mem-<entry_id>, or the anonymous allocation generation
    orig_prot: c_int, // logical guest protection
    cow_ro: bool,     // true => host mapping is write-protected (orig_prot & ~PROT_WRITE)
    shared: bool,     // true => MAP_SHARED on mutable mem-<entry_id>
    immutable: bool,  // true => entry_id is an immutable CoW snapshot
}

#[allow(clippy::too_many_arguments)]
const fn lm(
    lo: u64,
    hi: u64,
    entry_id: c_int,
    file_off: u64,
    orig_prot: c_int,
    cow_ro: bool,
    shared: bool,
    immutable: bool,
) -> LocalMap {
    LocalMap { lo, hi, entry_id, file_off, orig_prot, cow_ro, shared, immutable }
}

const kLocalMaps: usize = 512;
const ANON_PURGEABLE: c_int = -1;
static PURGEABLE_GENERATION: AtomicU64 = AtomicU64::new(1);
const kEmptyLocal: LocalMap = lm(0, 0, 0, 0, 0, false, false, false);
static g_local: Global<[LocalMap; kLocalMaps]> = Global::new([kEmptyLocal; kLocalMaps]);
static g_local_used: Global<usize> = Global::new(0);
static g_local_lock: AtomicBool = AtomicBool::new(false);
static g_local_count: AtomicU32 = AtomicU32::new(0);
static g_cow_count: AtomicU32 = AtomicU32::new(0);

// Several image workers can fault on different bands of the same CoW snapshot before
// the first handler restores its permissions. Keep a bounded history under LocalGuard
// so each peer can replay that pending store once, even after the last guard is gone.
// These records never change permissions or participate in snapshot reuse.
const kRestored: usize = 8;
#[derive(Clone, Copy, Default)]
struct RestoredWrite {
    lo: u64,
    hi: u64,
    generation: u64,
}
const EMPTY_RESTORED: RestoredWrite = RestoredWrite { lo: 0, hi: 0, generation: 0 };
static g_restored: Global<[RestoredWrite; kRestored]> = Global::new([EMPTY_RESTORED; kRestored]);
static g_restored_generation: AtomicU64 = AtomicU64::new(0);
static g_has_restored: AtomicBool = AtomicBool::new(false);
thread_local! {
    static tls_restored: [Cell<u64>; kRestored] = const { [const { Cell::new(0) }; kRestored] };
}

struct LocalGuard;
impl LocalGuard {
    fn invalidate_restored(&mut self, lo: u64, hi: u64) {
        if !g_has_restored.load(Ordering::Relaxed) {
            return;
        }
        let mut any = false;
        // SAFETY: the same process-local lock protects mappings and their restorations.
        for r in unsafe { &mut *g_restored.get() } {
            if lo < r.hi && hi > r.lo {
                *r = EMPTY_RESTORED;
            }
            any |= r.generation != 0;
        }
        g_has_restored.store(any, Ordering::Relaxed);
    }

    fn restore_writes(&mut self, i: usize, faulting: bool) -> bool {
        let m = self.get(i);
        if !m.cow_ro || m.orig_prot & PROT_WRITE == 0 || mprotect(m.lo, m.hi - m.lo, m.orig_prot) != 0 {
            return false;
        }
        let generation = g_restored_generation.load(Ordering::Relaxed).wrapping_add(1).max(1);
        g_restored_generation.store(generation, Ordering::Relaxed);
        let slot = generation as usize % kRestored;
        // SAFETY: LocalGuard serializes faults, unmaps and protection changes.
        unsafe { (*g_restored.get())[slot] = RestoredWrite { lo: m.lo, hi: m.hi, generation } };
        g_has_restored.store(true, Ordering::Relaxed);
        if faulting {
            tls_restored.with(|seen| seen[slot].set(generation));
        }
        self.erase_slot_locked(i);
        true
    }

    fn retry_restored(&self, addr: u64) -> bool {
        // SAFETY: g_local_lock held; the permission was already restored successfully.
        let recent = unsafe { &*g_restored.get() };
        for (slot, r) in recent.iter().enumerate() {
            if r.lo <= addr && addr < r.hi {
                return tls_restored.with(|seen| seen[slot].replace(r.generation) != r.generation);
            }
        }
        false
    }

    fn new() -> Self {
        while g_local_lock.swap(true, Ordering::Acquire) {}
        LocalGuard
    }

    #[inline]
    fn used(&self) -> usize {
        // SAFETY: g_local_lock held.
        unsafe { *g_local_used.get() }
    }

    #[inline]
    fn maps(&self) -> &[LocalMap] {
        // SAFETY: g_local_lock held; borrow ends before any &mut self call.
        unsafe { &(&*g_local.get())[..*g_local_used.get()] }
    }

    #[inline]
    fn get(&self, i: usize) -> LocalMap {
        // SAFETY: g_local_lock held; caller bounds-checks i < self.used().
        unsafe { (*g_local.get())[i] }
    }

    #[inline]
    fn get_mut(&mut self, i: usize) -> &mut LocalMap {
        // SAFETY: g_local_lock held exclusively via &mut self.
        unsafe { &mut (*g_local.get())[i] }
    }

    fn erase_slot_locked(&mut self, i: usize) {
        // SAFETY: g_local_lock held exclusively via &mut self.
        unsafe {
            let l = &mut *g_local.get();
            let used = &mut *g_local_used.get();
            if i >= *used {
                return;
            }
            if l[i].cow_ro {
                g_cow_count.fetch_sub(1, Ordering::Relaxed);
            }
            *used -= 1;
            if i < *used {
                l[i] = l[*used];
            }
            l[*used] = LocalMap::default();
            g_local_count.store(*used as u32, Ordering::Relaxed);
        }
    }

    fn insert_slot_locked(&mut self, m: LocalMap) -> bool {
        if self.used() >= kLocalMaps {
            // Evict a non-write-protected entry (safe: only loses fast-path reuse hint).
            let victim = self.maps().iter().position(|x| !x.cow_ro);
            match victim {
                None => return false,
                Some(v) => self.erase_slot_locked(v),
            }
        }
        // SAFETY: g_local_lock held exclusively via &mut self; *used < kLocalMaps.
        unsafe {
            let l = &mut *g_local.get();
            let used = &mut *g_local_used.get();
            l[*used] = m;
            *used += 1;
            g_local_count.store(*used as u32, Ordering::Relaxed);
        }
        if m.cow_ro {
            g_cow_count.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    // Removes or splits any LocalMap overlapping [lo, hi). If splitting a cow_ro entry cannot
    // allocate a slot for the surviving right tail, unprotects that tail so no writable page
    // is ever left write-protected without a LocalMap entry.
    fn remove_overlap_locked(&mut self, lo: u64, hi: u64) {
        self.invalidate_restored(lo, hi);
        if hi <= lo || self.used() == 0 {
            return;
        }
        let mut i = self.used() as isize - 1;
        while i >= 0 {
            let iu = i as usize;
            i -= 1;
            if iu >= self.used() {
                continue;
            }
            let m = self.get(iu);
            if m.hi <= lo || m.lo >= hi {
                continue;
            }
            // Any hole invalidates whole-object ownership, including a trim
            // whose surviving prefix still starts at the original address.
            if m.entry_id == ANON_PURGEABLE || (lo <= m.lo && hi >= m.hi) {
                self.erase_slot_locked(iu);
            } else if lo <= m.lo {
                let delta = hi - m.lo;
                let slot = self.get_mut(iu);
                slot.lo = hi;
                slot.file_off += delta;
            } else if hi >= m.hi {
                self.get_mut(iu).hi = lo;
            } else {
                let mut right = m;
                right.lo = hi;
                right.file_off += hi - m.lo;
                self.get_mut(iu).hi = lo;
                if !self.insert_slot_locked(right) && right.cow_ro && (right.orig_prot & PROT_WRITE) != 0 {
                    mprotect(right.lo, right.hi - right.lo, right.orig_prot);
                }
            }
        }
    }

    fn find_guard_slot(&self, addr: u64, len: u64) -> Option<usize> {
        self.maps().iter().position(|m| m.lo == addr && m.hi == addr + len && m.entry_id == 0 && m.cow_ro)
    }
}
impl Drop for LocalGuard {
    fn drop(&mut self) {
        g_local_lock.store(false, Ordering::Release);
    }
}

// Per-process record of recently realized remote mappings. Allows a peer thread whose first-access
// SIGSEGV arrived before realization completed to retry once even after the pending slot is freed,
// while still letting genuine protection faults report SIGSEGV on the immediate second fault.
#[derive(Clone, Copy, Default)]
struct CompletedRemote {
    lo: u64,
    hi: u64,
    gen: u64, // 0 = empty
}

const kCompletedRemote: usize = 64;
static g_completed: Global<[CompletedRemote; kCompletedRemote]> =
    Global::new([CompletedRemote { lo: 0, hi: 0, gen: 0 }; kCompletedRemote]);
static g_completed_next: Global<u32> = Global::new(0);
static g_completed_gen: Global<u64> = Global::new(0);
static g_completed_lock: AtomicBool = AtomicBool::new(false);
static g_completed_count: AtomicU32 = AtomicU32::new(0);

struct CompletedGuard;
impl CompletedGuard {
    fn new() -> Self {
        while g_completed_lock.swap(true, Ordering::Acquire) {}
        CompletedGuard
    }
}
impl Drop for CompletedGuard {
    fn drop(&mut self) {
        g_completed_lock.store(false, Ordering::Release);
    }
}

/// (g_completed, g_completed_next, g_completed_gen), g_completed_lock held.
#[inline]
fn completed() -> (&'static mut [CompletedRemote; kCompletedRemote], &'static mut u32, &'static mut u64) {
    // SAFETY: under g_completed_lock, or single-threaded at exec and fork.
    unsafe { (&mut *g_completed.get(), &mut *g_completed_next.get(), &mut *g_completed_gen.get()) }
}

fn record_completed_remote(lo: u64, hi: u64) {
    let _cg = CompletedGuard::new();
    let (c, next, gen_) = completed();
    *gen_ = gen_.wrapping_add(1);
    let gen = *gen_;
    let idx = (*next % kCompletedRemote as u32) as usize;
    *next = next.wrapping_add(1);
    let slot = &mut c[idx];
    if slot.gen == 0 {
        g_completed_count.fetch_add(1, Ordering::Relaxed);
    }
    *slot = CompletedRemote { lo, hi, gen };
}

fn invalidate_completed_remote(u0: u64, u1: u64) {
    if g_completed_count.load(Ordering::Relaxed) == 0 {
        return;
    }
    let _cg = CompletedGuard::new();
    let (c, next, _) = completed();
    for i in 0..kCompletedRemote {
        let s = c[i];
        if s.gen == 0 || s.hi <= u0 || s.lo >= u1 {
            continue;
        }
        if u0 <= s.lo && u1 >= s.hi {
            c[i] = CompletedRemote::default();
            g_completed_count.fetch_sub(1, Ordering::Relaxed);
        } else if u0 <= s.lo {
            c[i].lo = u1;
        } else if u1 >= s.hi {
            c[i].hi = u0;
        } else {
            let right_hi = s.hi;
            let gen = s.gen;
            c[i].hi = u0;
            let mut idx = (*next % kCompletedRemote as u32) as usize;
            *next = next.wrapping_add(1);
            if idx == i {
                idx = (*next % kCompletedRemote as u32) as usize;
                *next = next.wrapping_add(1);
            }
            let right = &mut c[idx];
            if right.gen == 0 {
                g_completed_count.fetch_add(1, Ordering::Relaxed);
            }
            *right = CompletedRemote { lo: u1, hi: right_hi, gen };
        }
    }
}

thread_local! {
    static tls_retry_page: Cell<u64> = const { Cell::new(0) };
    static tls_retry_gen: Cell<u64> = const { Cell::new(0) };
}

fn retry_completed_remote(fault_addr: u64) -> bool {
    if g_completed_count.load(Ordering::Relaxed) == 0 {
        return false;
    }
    let mut best_gen = 0u64;
    {
        let _cg = CompletedGuard::new();
        let (c, _, _) = completed();
        for s in c.iter() {
            if s.gen > best_gen && fault_addr >= s.lo && fault_addr < s.hi {
                best_gen = s.gen;
            }
        }
    }
    if best_gen == 0 {
        return false;
    }
    let page = fault_addr & !(vm::kPage - 1);
    if tls_retry_page.get() == page && tls_retry_gen.get() == best_gen {
        return false;
    }
    tls_retry_page.set(page);
    tls_retry_gen.set(best_gen);
    true
}

/// Async-signal-safe bounded wait for a peer thread realizing or trimming a pending remote slot.
fn wait_remote_slot(state: &AtomicU32) -> bool {
    let ts = libc::timespec { tv_sec: 0, tv_nsec: 100000 }; // 100 us
    for _ in 0..2000 {
        if state.load(Ordering::Acquire) != 2 {
            return true;
        }
        // SAFETY: plain system call.
        unsafe { libc::nanosleep(&ts, ptr::null_mut()) };
    }
    state.load(Ordering::Acquire) != 2
}

fn mprotect(lo: u64, len: u64, prot: c_int) -> c_int {
    // SAFETY: changes the protection of guest range pages, as the C++ does.
    unsafe { libc::mprotect(lo as *mut c_void, len as usize, prot) }
}

static ensure_done: AtomicBool = AtomicBool::new(false);

fn ensure_table() {
    // The first use happens in the first process (launchd) before any fork that needs it;
    // creating it later in a child would not be seen by the others.
    if ensure_done.load(Ordering::Relaxed) {
        return;
    }
    ensure_done.store(true, Ordering::Relaxed);
    if g_ptr().is_null() {
        // SAFETY: first process, before any fork.
        unsafe { *g.get() = shm::make::<Table>(1) };
    }
}

type PathBuf = [u8; path::kMax + 64];

// Entries live in files beside the guest root, so every process can open them by name
// (another process's memfd cannot be reopened through /proc under Android's policy).
fn file_of(i: c_int, out: &mut PathBuf) {
    // SAFETY: snprintf into a buffer of the stated size.
    unsafe {
        libc::snprintf(out.as_mut_ptr().cast(), out.len(), c"%s/mem-%d".as_ptr(), path::shm_dir().as_ptr(), i);
    }
}

fn cstr(p: &[u8]) -> *const c_char {
    p.as_ptr().cast()
}

fn strerror() -> *const c_char {
    // SAFETY: strerror returns a static string.
    unsafe { libc::strerror(errno()) }
}

// An fd for entry i in this process.
fn fd_for(i: c_int, rdonly: bool) -> c_int {
    let e = {
        let _h = shm::Hold::new(table_lock());
        // SAFETY: g->lock held; i is a valid entry index.
        unsafe { (*g_ptr()).entries[i as usize] }
    };
    if !e.used {
        return -1;
    }
    let mut p: PathBuf = [0; path::kMax + 64];
    file_of(i, &mut p);
    // SAFETY: a NUL-terminated path.
    let fd = unsafe { libc::open(cstr(&p), (if rdonly { libc::O_RDONLY } else { libc::O_RDWR }) | libc::O_CLOEXEC) };
    if fd < 0 {
        logf!("ikernel: memory entry %d: open %s: %s", i, cstr(&p), strerror());
    }
    fd
}

// Frees entry i: its file goes; pages still mapped somewhere stay with those mappings.
// Lock held.
fn free_entry(i: usize) {
    let mut p: PathBuf = [0; path::kMax + 64];
    file_of(i as c_int, &mut p);
    // SAFETY: g->lock held; p is NUL-terminated.
    unsafe {
        libc::unlink(cstr(&p));
        let tb = g_ptr();
        (*tb).entries[i].used = false;
        (*tb).used -= 1;
    }
}

const kMemTag: &[u8] = b"/.ikernel-shm/mem-";

/// atoi of the digits at the start of s.
fn atoi(s: &[u8]) -> i64 {
    let mut neg = false;
    let mut i = 0;
    while i < s.len() && (s[i] == b' ' || s[i] == b'\t') {
        i += 1;
    }
    if i < s.len() && (s[i] == b'-' || s[i] == b'+') {
        neg = s[i] == b'-';
        i += 1;
    }
    let mut v: i64 = 0;
    while i < s.len() && s[i].is_ascii_digit() {
        v = v.wrapping_mul(10).wrapping_add((s[i] - b'0') as i64);
        i += 1;
    }
    if neg {
        -v
    } else {
        v
    }
}

static collect_mapped: Global<[bool; kEntries]> = Global::new([false; kEntries]);

thread_local! {
    static collect_chunk: UnsafeCell<[u8; 64 << 10]> = const { UnsafeCell::new([0; 64 << 10]) };
    static collect_line: UnsafeCell<[u8; 1024]> = const { UnsafeCell::new([0; 1024]) };
}

fn note_mapped_line(line: &[u8], mapped: &mut [bool; kEntries]) {
    if let Some(m) = find(line, kMemTag) {
        let id = atoi(&line[m + kMemTag.len()..]);
        if id > 0 && id < kEntries as i64 {
            mapped[id as usize] = true;
        }
    }
}

// Frees the entries that no port names and no process maps. Lock held.
fn collect() {
    // SAFETY: g->lock held (the C++ function-static array).
    let mapped = unsafe { &mut *collect_mapped.get() };
    mapped.fill(false);
    let mut pids = [0i32; 1024];
    let n = proc::host_pids(&mut pids);
    let mut complete = true;
    collect_chunk.with(|chunk| {
        collect_line.with(|line| {
            // SAFETY: this thread's buffers, used by this call only.
            let (chunk, line) = unsafe { (&mut *chunk.get(), &mut *line.get()) };
            let mut k = 0;
            while k < n && complete {
                let mut p = [0u8; 64];
                // SAFETY: snprintf/open/read/close on local buffers.
                unsafe {
                    libc::snprintf(p.as_mut_ptr().cast(), p.len(), c"/proc/%d/maps".as_ptr(), pids[k as usize]);
                    let fd = libc::open(cstr(&p), libc::O_RDONLY | libc::O_CLOEXEC);
                    k += 1;
                    if fd < 0 {
                        // Gone is fine; a process that cannot be looked at may map anything.
                        let e = errno();
                        if e != libc::ENOENT && e != libc::ESRCH {
                            complete = false;
                        }
                        continue;
                    }
                    let mut ll = 0usize;
                    loop {
                        let got = libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len());
                        if got <= 0 {
                            break;
                        }
                        for &ch in &chunk[..got as usize] {
                            if ch != b'\n' {
                                if ll < line.len() - 1 {
                                    line[ll] = ch;
                                    ll += 1;
                                }
                                continue;
                            }
                            note_mapped_line(&line[..ll], mapped);
                            ll = 0;
                        }
                    }
                    if ll > 0 {
                        note_mapped_line(&line[..ll], mapped);
                    }
                    libc::close(fd);
                }
            }
        })
    });
    let mut freed = 0;
    let tb = g_ptr();
    if complete {
        for i in 1..kEntries {
            // SAFETY: g->lock held; ports is accessed atomically.
            let used = unsafe { (*tb).entries[i].used };
            if used && ports(i).load(Ordering::Acquire) <= 0 && !mapped[i] {
                free_entry(i);
                freed += 1;
            }
        }
    }
    // Next time when as many again have been made (a scan reads every process's maps).
    // SAFETY: g->lock held.
    let used_now = unsafe {
        (*tb).collect_at = if (*tb).used * 2 < 1024 { 1024 } else { (*tb).used * 2 };
        if (*tb).collect_at > kEntries as i32 - 64 {
            (*tb).collect_at = kEntries as i32 - 64;
        }
        (*tb).used
    };
    ilog!(
        kVm,
        "memory entries: %d freed, %d in use%s",
        freed as c_int,
        used_now,
        if complete { c"".as_ptr() } else { c" (a process could not be read)".as_ptr() }
    );
}

// Validate a view and take its reference under one lock. Return the source
// object's size so its complete extent can be checked without locking twice.
fn retain_object(i: c_int, require_immutable: Option<bool>) -> Option<(bool, u64)> {
    let _h = shm::Hold::new(table_lock());
    let tb = g_ptr();
    // SAFETY: g->lock held.
    if i <= 0 || i >= kEntries as c_int || !unsafe { (*tb).entries[i as usize].used } {
        return None;
    }
    // SAFETY: g->lock held and index checked above.
    let immutable = unsafe { (*tb).entries[i as usize].immutable };
    if require_immutable.is_some_and(|required| required != immutable) {
        return None;
    }
    ports(i as usize).fetch_add(1, Ordering::AcqRel);
    Some((immutable, unsafe { (*tb).entries[i as usize].size }))
}

fn port_for(i: c_int) -> u32 {
    ipc::kobject_port(Kobj::kMemEntry, i as u64)
}

fn port_for_range(index: u64, offset: u64, len: u64, require_immutable: Option<bool>) -> Option<u32> {
    let id = index & !PARTIAL_ENTRY;
    let (_, size) = retain_object(c_int::try_from(id).ok()?, require_immutable)?;
    let full = index == id && offset == 0 && size == len;
    Some(ipc::kobject_port(Kobj::kMemEntry, if full { id } else { id | PARTIAL_ENTRY }))
}

fn reclaim_dead_remote() {
    if g_ptr().is_null() {
        return;
    }
    for i in 0..kRemoteMaps {
        let rm = remote_slot(i);
        // SAFETY: remote slots live in the shared table; atomics are accessed without &mut aliasing,
        // and plain fields (entry_id) are read only while we hold state == 2.
        unsafe {
            if (*rm).state.load(Ordering::Acquire) != 1 {
                continue;
            }
            let target = (*rm).target_task.load(Ordering::Relaxed);
            if ipc::pid_of_task(target) >= 0 {
                continue;
            }
            if (*rm).state.compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                if (*rm).target_task.load(Ordering::Relaxed) == target {
                    let eid = (*rm).entry_id;
                    (*rm).state.store(0, Ordering::Release);
                    if eid > 0 && (eid as usize) < kEntries {
                        ports(eid as usize).fetch_sub(1, Ordering::AcqRel);
                    }
                } else {
                    (*rm).state.store(1, Ordering::Release);
                }
            }
        }
    }
}

fn realize_remote_map(eid: i32, addr: u64, len: u64, offset: u64, prot: c_int, use_private: bool) -> bool {
    let mut p: PathBuf = [0; path::kMax + 64];
    file_of(eid, &mut p);
    // SAFETY: open/mmap/close of an entry file at a guest range address.
    unsafe {
        let mut fd = libc::open(
            cstr(&p),
            if use_private { libc::O_RDONLY | libc::O_CLOEXEC } else { libc::O_RDWR | libc::O_CLOEXEC },
        );
        if fd < 0 && !use_private {
            fd = libc::open(cstr(&p), libc::O_RDONLY | libc::O_CLOEXEC);
        }
        if fd < 0 {
            return false;
        }
        let r = libc::mmap(
            addr as *mut c_void,
            len as usize,
            prot,
            (if use_private { libc::MAP_PRIVATE } else { libc::MAP_SHARED }) | libc::MAP_FIXED,
            fd,
            offset as libc::off_t,
        );
        libc::close(fd);
        if r == libc::MAP_FAILED {
            return false;
        }
    }
    vm::mark(addr, len, true);
    true
}

/// Fills a free remote slot (g->lock held): state 3 while its fields are written, then 1.
#[allow(clippy::too_many_arguments)]
unsafe fn fill_remote(
    rm: *mut RemoteMap,
    target_task: c_int,
    eid: i32,
    prot: i32,
    addr: u64,
    len: u64,
    offset: u64,
    copy: bool,
    imm: bool,
) {
    // SAFETY: caller holds g->lock and verified state == 0; state 3 keeps readers away until release to 1.
    unsafe {
        (*rm).state.store(3, Ordering::Relaxed);
        (*rm).target_task.store(target_task, Ordering::Relaxed);
        (*rm).entry_id = eid;
        (*rm).prot = prot;
        (*rm).addr.store(addr, Ordering::Relaxed);
        (*rm).end.store(addr + len, Ordering::Relaxed);
        (*rm).offset = offset;
        (*rm).copy = copy;
        (*rm).immutable = imm;
        (*rm).state.store(1, Ordering::Release);
    }
}

// Publishes a new pending slot for the right surviving half of a split remote mapping, retaining
// +1 reference on eid under g->lock (caller holds state == 2 on the original slot so eid is live).
#[allow(clippy::too_many_arguments)]
fn publish_split_remote(
    target_task: c_int,
    eid: i32,
    prot: i32,
    addr: u64,
    len: u64,
    offset: u64,
    copy: bool,
    imm: bool,
) -> bool {
    let tb = g_ptr();
    for pass in 0..2 {
        if pass == 1 {
            reclaim_dead_remote();
        }
        let _h = shm::Hold::new(table_lock());
        // SAFETY: g->lock held.
        let mut start_idx = unsafe { (*tb).remote_hint } % kRemoteMaps as i32;
        if start_idx < 0 {
            start_idx = 0;
        }
        for j in 0..kRemoteMaps {
            let cand = (start_idx as usize + j) % kRemoteMaps;
            let rm = remote_slot(cand);
            // SAFETY: g->lock held; remote slot state read atomically.
            if unsafe { (*rm).state.load(Ordering::Acquire) } != 0 {
                continue;
            }
            // SAFETY: g->lock held; slot state == 0.
            unsafe {
                (*tb).remote_hint = ((cand + 1) % kRemoteMaps) as i32;
                ports(eid as usize).fetch_add(1, Ordering::AcqRel);
                fill_remote(rm, target_task, eid, prot, addr, len, offset, copy, imm);
            }
            return true;
        }
    }
    false
}

fn new_backing(len: u64, index: &mut c_int, immutable: bool, ledger: Ledger) -> c_int {
    // Resolve the creator before taking the memory-object lock. IPC can call
    // port_gone while holding its own lock.
    let charged_pid = if ledger == Ledger::kNone { 0 } else { ipc::pid_of_task(ipc::current_task()) };
    let tb = g_ptr();
    // SAFETY: unlocked hint check matching C++ `g->collect_at && g->used >= g->collect_at` (re-checked under lock).
    let maybe_collect = unsafe {
        let ca = ptr::addr_of!((*tb).collect_at).read();
        let u = ptr::addr_of!((*tb).used).read();
        ca != 0 && u >= ca
    };
    if maybe_collect {
        reclaim_dead_remote();
    }
    let mut idx: c_int = -1;
    {
        let _h = shm::Hold::new(table_lock());
        // SAFETY: g->lock held.
        unsafe {
            if (*tb).collect_at == 0 {
                (*tb).collect_at = 1024;
            }
            if (*tb).used >= (*tb).collect_at {
                collect();
            }
            let mut pass = 0;
            while pass < 2 && idx < 0 {
                for i in 1..kEntries {
                    if !(*tb).entries[i].used {
                        let owner = libc::getpid();
                        (*tb).entries[i] = Entry {
                            used: true,
                            immutable,
                            owner,
                            ports: 1,
                            size: len,
                            ledger,
                            charged_pid,
                            ledger_tag: i32::from(ledger == Ledger::kTagged),
                            ledger_flags: 0,
                        };
                        idx = i as c_int;
                        break;
                    }
                }
                if idx < 0 && pass == 0 {
                    collect();
                }
                pass += 1;
            }
            if idx >= 0 {
                (*tb).used += 1;
            }
        }
    }
    if idx < 0 {
        logf!("ikernel: out of memory entries");
        return -1;
    }
    let mut p: PathBuf = [0; path::kMax + 64];
    // SAFETY: mkdir on NUL-terminated path.
    unsafe { libc::mkdir(path::shm_dir().as_ptr(), 0o777) };
    file_of(idx, &mut p);
    // SAFETY: open/ftruncate on NUL-terminated path.
    let fd = unsafe { libc::open(cstr(&p), libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC, 0o600) };
    if fd < 0 || unsafe { libc::ftruncate(fd, len as libc::off_t) } != 0 {
        logf!("ikernel: memory entry %d of %llu bytes: %s", idx, len as c_ulonglong, strerror());
        if fd >= 0 {
            // SAFETY: our fd.
            unsafe { libc::close(fd) };
        }
        let _h = shm::Hold::new(table_lock());
        free_entry(idx as usize);
        return -1;
    }
    *index = idx;
    fd
}

fn process_vm_readv(pid: libc::pid_t, local: &libc::iovec, remote: &libc::iovec) -> isize {
    // SAFETY: process_vm_readv(2) on this process: reads remote into local without faulting.
    unsafe {
        libc::syscall(
            libc::SYS_process_vm_readv,
            pid as libc::c_long,
            local as *const libc::iovec,
            1 as libc::c_ulong,
            remote as *const libc::iovec,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
        ) as isize
    }
}

// Copy readable spans in bulk. The caller decides which faults leave zero-filled pages: the
// rest of the page src + off is in (src need not be page-aligned) is then zeros in dst.
fn read_guest_bytes<F: FnMut(u64, c_int) -> c_int>(dst: *mut c_void, src: u64, len: u64, mut fault: F) -> c_int {
    // SAFETY: getpid has no precondition.
    let self_pid = unsafe { libc::getpid() };
    let mut off = 0u64;
    while off < len {
        let rem = len - off;
        // SAFETY: dst has len bytes.
        let local =
            libc::iovec { iov_base: unsafe { dst.cast::<u8>().add(off as usize) }.cast(), iov_len: rem as usize };
        let remote = libc::iovec { iov_base: (src + off) as *mut c_void, iov_len: rem as usize };
        let got = process_vm_readv(self_pid, &local, &remote);
        if got > 0 {
            off += got as u64;
            continue;
        }
        let kr = fault(src + off, if got < 0 { errno() } else { libc::EFAULT });
        if kr != 0 {
            return kr;
        }
        let skip = (len - off).min(kHostPage - ((src + off) & (kHostPage - 1)));
        // SAFETY: within dst's len bytes.
        unsafe { ptr::write_bytes(dst.cast::<u8>().add(off as usize), 0, skip as usize) };
        off += skip;
    }
    0
}

fn safe_copy_from_guest(dst: *mut c_void, src: u64, len: u64, log_idx: c_int) {
    read_guest_bytes(dst, src, len, |addr, _| {
        ilog!(kVm, "memory entry %d: page %#llx unreadable, left zero", log_idx, addr as c_ulonglong);
        0
    });
}

// One line of /proc/self/maps: the host mapping containing an address.
struct MapInfo {
    lo: u64,
    hi: u64,
    offset: u64,
    prot: c_int,
    shared: bool,
    path: [u8; path::kMax],
}

impl MapInfo {
    fn new() -> Self {
        MapInfo { lo: 0, hi: 0, offset: 0, prot: 0, shared: false, path: [0; path::kMax] }
    }
}

thread_local! {
    static g_maps_chunk: UnsafeCell<[u8; 64 << 10]> = const { UnsafeCell::new([0; 64 << 10]) };
    static g_maps_line: UnsafeCell<[u8; 1024]> = const { UnsafeCell::new([0; 1024]) };
}

fn parse_hex(s: &[u8], i: &mut usize) -> Option<u64> {
    let start = *i;
    let mut v = 0u64;
    while *i < s.len() {
        let d = match s[*i] {
            c @ b'0'..=b'9' => c - b'0',
            c @ b'a'..=b'f' => c - b'a' + 10,
            c @ b'A'..=b'F' => c - b'A' + 10,
            _ => break,
        };
        v = v.wrapping_mul(16).wrapping_add(d as u64);
        *i += 1;
    }
    if *i > start {
        Some(v)
    } else {
        None
    }
}

fn skip_ws(s: &[u8], i: &mut usize) {
    while *i < s.len() && s[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

/// A word (%s / %*s): skips white space, then the non-space bytes.
fn word<'a>(s: &'a [u8], i: &mut usize) -> Option<&'a [u8]> {
    skip_ws(s, i);
    let start = *i;
    while *i < s.len() && !s[*i].is_ascii_whitespace() {
        *i += 1;
    }
    if *i > start {
        Some(&s[start..*i])
    } else {
        None
    }
}

/// sscanf(line, "%llx-%llx %7s %llx %*s %*s%n", ...): lo, hi, perms, offset and the rest of the line.
fn parse_maps_line(s: &[u8]) -> Option<(u64, u64, [u8; 8], u64, &[u8])> {
    let mut i = 0;
    skip_ws(s, &mut i);
    let lo = parse_hex(s, &mut i)?;
    if s.get(i) != Some(&b'-') {
        return None;
    }
    i += 1;
    let hi = parse_hex(s, &mut i)?;
    let pw = word(s, &mut i)?;
    let mut perms = [0u8; 8];
    let n = pw.len().min(7);
    perms[..n].copy_from_slice(&pw[..n]);
    skip_ws(s, &mut i);
    let off = parse_hex(s, &mut i)?;
    // %*s %*s: when they fail, %n is not reached, and pos stays 0 (the whole line).
    let save = i;
    if word(s, &mut i).is_none() || word(s, &mut i).is_none() {
        let _ = save;
        return Some((lo, hi, perms, off, s));
    }
    Some((lo, hi, perms, off, &s[i..]))
}

// Linux emits VMAs in address order. In a buffer of complete lines, discard
// everything through the last VMA ending at or before addr. Most reads before
// the requested mapping need just one address check. No VMA survives this read.
fn maps_suffix(lines: &[u8], addr: u64) -> &[u8] {
    let mut start = 0;
    let mut end = lines.len();
    let mut pivot = end;
    while start < end {
        // pivot is immediately after a newline. Find the start of its record.
        let before = &lines[start..pivot - 1];
        let row = before.iter().rposition(|&b| b == b'\n').map_or(start, |i| start + i + 1);
        let Some((_, hi, ..)) = parse_maps_line(&lines[row..pivot - 1]) else { break };
        if hi <= addr {
            start = pivot;
        } else {
            end = row;
        }
        if start == end {
            break;
        }
        let mid = start + (end - start) / 2;
        pivot = lines[mid..end].iter().position(|&b| b == b'\n').map_or(end, |i| mid + i + 1);
    }
    &lines[start..]
}

/// Streams host mappings from the first one intersecting or following addr.
/// Return false to stop. Callbacks can query logical_prot, but must not
/// recursively walk maps while the thread's read buffer is borrowed.
pub(crate) fn visit_maps<V: FnMut(u64, u64, u64, c_int, bool, &[u8]) -> bool>(addr: u64, mut visit: V) {
    // SAFETY: a NUL-terminated path.
    let fd = unsafe { libc::open(c"/proc/self/maps".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return;
    }
    g_maps_chunk.with(|chunk| {
        g_maps_line.with(|line| {
            // SAFETY: this thread's buffers; visit_maps does not nest.
            let (chunk, line) = unsafe { (&mut *chunk.get(), &mut *line.get()) };
            let mut ll = 0usize;
            let mut done = false;
            let mut parse_line = |line: &[u8], done: &mut bool| {
                let Some((lo, hi, perms, off, rest)) = parse_maps_line(line) else { return };
                if hi <= addr {
                    return;
                }
                let prot = (if perms[0] == b'r' { PROT_READ } else { 0 })
                    | (if perms[1] == b'w' { PROT_WRITE } else { 0 })
                    | (if perms[2] == b'x' { PROT_EXEC } else { 0 });
                *done = !visit(lo, hi, off, prot, perms[3] == b's', rest);
            };
            while !done {
                // SAFETY: read into this thread's chunk.
                let got = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
                if got <= 0 {
                    break;
                }
                let bytes = &chunk[..got as usize];
                if ll == 0 && bytes.ends_with(b"\n") {
                    // Parse whole records in place. Retain the original limit on long paths.
                    for row in maps_suffix(bytes, addr).split(|&b| b == b'\n') {
                        parse_line(&row[..row.len().min(line.len() - 1)], &mut done);
                        if done {
                            break;
                        }
                    }
                    continue;
                }
                // Short reads can split a record at any byte. Reassemble as before.
                for &ch in bytes {
                    if done {
                        break;
                    }
                    if ch != b'\n' {
                        if ll < line.len() - 1 {
                            line[ll] = ch;
                            ll += 1;
                        }
                        continue;
                    }
                    parse_line(&line[..ll], &mut done);
                    ll = 0;
                }
            }
            if !done && ll > 0 {
                parse_line(&line[..ll], &mut done);
            }
        })
    });
    // SAFETY: our fd.
    unsafe { libc::close(fd) };
}

fn trim_spaces(mut p: &[u8]) -> &[u8] {
    while let [b' ', rest @ ..] = p {
        p = rest;
    }
    p
}

fn map_info(addr: u64, out: &mut MapInfo) -> bool {
    let mut found = false;
    visit_maps(addr, |lo, hi, off, prot, shared, p| {
        if lo <= addr {
            out.lo = lo;
            out.hi = hi;
            out.offset = off;
            out.prot = prot;
            out.shared = shared;
            crate::global::copy_cstr(&mut out.path, trim_spaces(p));
            found = true;
        }
        false
    });
    found
}

// Fast lookup of a local memory-entry mapping covering [addr, addr + len).
fn find_local_covering(addr: u64, len: u64, out: &mut LocalMap) -> bool {
    if g_local_count.load(Ordering::Relaxed) == 0 {
        return false;
    }
    let lg = LocalGuard::new();
    for m in lg.maps() {
        if m.entry_id != 0 && m.lo <= addr && addr + len <= m.hi {
            *out = *m;
            return true;
        }
    }
    false
}

// A host VMA can cover multiple adjacent CoW records. Every byte must be logically writable.
fn writable_cow_range(mut addr: u64, end: u64) -> bool {
    if g_cow_count.load(Ordering::Relaxed) == 0 {
        return false;
    }
    let lg = LocalGuard::new();
    while addr < end {
        let mut next = addr;
        for m in lg.maps() {
            if m.cow_ro && (m.orig_prot & PROT_WRITE) != 0 && m.lo <= addr && m.hi > addr {
                next = m.hi;
                break;
            }
        }
        if next == addr {
            return false;
        }
        addr = next;
    }
    true
}

// What mach_vm_copy returns (kern_return_t).
const kKernInvalidAddress: c_int = 1;
const kKernProtectionFailure: c_int = 2;
const kKernResourceShortage: c_int = 6;
const kKernNoAccess: c_int = 8;

// kSnapshot: one private mapping, readable and writable, covers the destination, which a
// CoW snapshot may replace. kBytes: the bytes are copied into the mappings that are there.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyTarget {
    kBytes,
    kSnapshot,
}

fn mapping_access_failure(addr: u64, prot: c_int) -> c_int {
    // Free guest pages appear in the host's reserved range as PROT_NONE.
    if prot == PROT_NONE && vm::is_free(vm::round_down(addr), vm::kPage) {
        return kKernInvalidAddress;
    }
    kKernProtectionFailure
}

// A snapshot is a read-only private mapping of a memory entry's file until it is written:
// not for memory that cannot be read, nor code (a file in the app's data cannot be mapped
// executable there).
fn snapshot_prot(prot: c_int) -> bool {
    (prot & PROT_READ) != 0 && (prot & PROT_EXEC) == 0
}

// Checks that every byte of the destination is mapped and writable (as XNU does before it
// overwrites any of it), and picks how a large aligned copy takes the bytes. *prot is the
// guest's protection of a kSnapshot destination.
fn classify_copy_target(dst: u64, size: u64, target: &mut CopyTarget, prot: &mut c_int) -> c_int {
    let mut local_ = LocalMap::default();
    if find_local_covering(dst, size, &mut local_) {
        if (local_.orig_prot & PROT_WRITE) == 0 {
            return kKernProtectionFailure;
        }
        *target =
            if local_.shared || !snapshot_prot(local_.orig_prot) { CopyTarget::kBytes } else { CopyTarget::kSnapshot };
        *prot = local_.orig_prot;
        return 0;
    }

    let end = dst + size;
    let mut attempt = 0;
    loop {
        let mut addr = dst;
        let mut denied = 0u64;
        let mut kr = kKernInvalidAddress; // if no mapping covers the next byte
        visit_maps(dst, |lo, hi, _, host_prot, shared, _| {
            if lo > addr {
                return false;
            }
            let next = hi.min(end);
            // A CoW snapshot keeps its pages read-only until they are written.
            let writable = (host_prot & PROT_WRITE) != 0 || writable_cow_range(addr, next);
            if !writable {
                denied = addr;
                kr = mapping_access_failure(addr, host_prot);
                return false;
            }
            if next < end {
                addr = next;
                return true;
            }
            // Only a whole private mapping, with its protection on the host, takes a snapshot.
            let whole = addr == dst && !shared && (host_prot & PROT_WRITE) != 0 && snapshot_prot(host_prot);
            *target = if whole { CopyTarget::kSnapshot } else { CopyTarget::kBytes };
            *prot = host_prot;
            kr = 0;
            false
        });
        // make_shareable holds its range read-only while it moves the bytes: wait, then look again.
        if kr == kKernProtectionFailure && attempt < 2 && vm::write_held(denied) {
            attempt += 1;
            continue;
        }
        return kr;
    }
}

// Reads the guest's [src, src + size) into bytes. Pages of a readable file mapping that lie
// past the file's end read as zeros; any other fault fails the copy.
fn stage_source(bytes: *mut c_void, src: u64, size: u64) -> c_int {
    // Reuse the mapping lookup for repeated page faults in the same file-backed VMA.
    let mut file_end = 0u64;
    read_guest_bytes(bytes, src, size, |addr, error| {
        if error != libc::EFAULT {
            return if error == libc::ENOMEM { kKernResourceShortage } else { kKernInvalidAddress };
        }
        if addr < file_end {
            return 0;
        }
        let mut mi = MapInfo::new();
        if !map_info(addr, &mut mi) {
            return kKernInvalidAddress;
        }
        if (mi.prot & PROT_READ) == 0 {
            return mapping_access_failure(addr, mi.prot);
        }
        // Retain the existing zero-fill for faults within readable file mappings, including EOF.
        if mi.path[0] != b'/' {
            return kKernInvalidAddress;
        }
        file_end = mi.hi;
        0
    })
}

// Why a write at addr faulted, as mach_vm_copy reports it.
fn write_fault_reason(addr: u64) -> c_int {
    let mut mi = MapInfo::new();
    if !map_info(addr, &mut mi) || mi.lo > addr {
        return kKernInvalidAddress;
    }
    // A writable mapping faults where its file no longer covers it.
    if (logical_prot(addr, mi.prot) & PROT_WRITE) != 0 {
        return kKernInvalidAddress;
    }
    mapping_access_failure(addr, mi.prot)
}

// Writes [from, from + size) of ikernel's memory at the guest's dst, without faulting the
// host: a page that cannot be written ends it with the reason.
fn write_guest_bytes(dst: u64, from: *const c_void, size: u64) -> c_int {
    // SAFETY: getpid has no precondition.
    let self_pid = unsafe { libc::getpid() };
    let mut off = 0u64;
    let mut retries = 0;
    while off < size {
        let target = libc::iovec { iov_base: (dst + off) as *mut c_void, iov_len: (size - off) as usize };
        // SAFETY: from has size bytes.
        let source = libc::iovec {
            iov_base: unsafe { from.cast::<u8>().add(off as usize) } as *mut c_void,
            iov_len: (size - off) as usize,
        };
        let got = process_vm_readv(self_pid, &target, &source);
        if got > 0 {
            off += got as u64;
            retries = 0;
            continue;
        }
        if got < 0 && errno() == libc::ENOMEM {
            return kKernResourceShortage;
        }
        // Where a guest store would have faulted into on_write_fault or make_shareable's wait:
        // a CoW guard taken since prepare_write, or a range make_shareable holds read-only.
        if retries < 3 && (prepare_write(dst + off, size - off) || vm::write_held(dst + off)) {
            retries += 1;
            continue;
        }
        return write_fault_reason(dst + off);
    }
    0
}

// Whether a store to every page of [addr, addr + len) would succeed now, asked of the host
// without storing anything: it faults the pages in for writing (Linux 5.14), which changes
// no byte and needs no read access. False where the host cannot say (an older kernel), or a
// page cannot be written: the mappings then tell which, and why.
fn writable_now(addr: u64, len: u64) -> bool {
    const kMadvPopulateWrite: c_int = 23;
    let lo = addr & !(kHostPage - 1);
    let hi = (addr + len + kHostPage - 1) & !(kHostPage - 1);
    let saved_errno = errno();
    // SAFETY: madvise on a guest range; errno is put back as it was.
    let ok = unsafe { libc::madvise(lo as *mut c_void, (hi - lo) as usize, kMadvPopulateWrite) == 0 };
    set_errno(saved_errno);
    ok
}

#[cfg(target_arch = "aarch64")]
unsafe fn guest_cas32(word: *mut u32, expected: *mut u32, desired: u32) -> c_int {
    // SAFETY: the fault-contained CAS of entry.S: a fault returns -1 instead of a signal.
    unsafe { crate::signals::idroid_guest_cas32(word, expected, desired) }
}

#[cfg(not(target_arch = "aarch64"))]
unsafe fn guest_cas32(word: *mut u32, expected: *mut u32, desired: u32) -> c_int {
    let _ = (expected, desired);
    // Host-only fallback (entry.S is aarch64-only): probe writability without modifying memory or faulting.
    if writable_now(word as u64, 4) {
        1
    } else {
        -1
    }
}

// Whether a store at addr would succeed now: the word there is put back as it is, in one step
// with reading it, so no byte changes and another thread's store is not undone. A write that
// on_write_fault or make_shareable's wait answers is one that succeeds.
fn can_store(addr: u64) -> bool {
    let word = addr as *mut u32;
    let mut seen: u32 = 0;
    let mut faults = 0;
    loop {
        // SAFETY: the fault-contained CAS of entry.S: a fault returns -1 instead of a signal.
        let r = unsafe { guest_cas32(word, &mut seen, seen) };
        if r > 0 {
            return true;
        }
        // Once more: another thread may have made it writable right before our fault was looked at.
        if r < 0 {
            faults += 1;
            if faults >= 2 {
                return false;
            }
        }
    }
}

// The first byte of [lo, hi) that is in a copy nobody has written to yet; hi if none is.
fn unwritten_copy(lo: u64, mut hi: u64) -> u64 {
    if g_cow_count.load(Ordering::Relaxed) == 0 {
        return hi;
    }
    let lg = LocalGuard::new();
    for m in lg.maps() {
        if m.cow_ro && (m.orig_prot & PROT_WRITE) != 0 && m.lo < hi && m.hi > lo {
            hi = m.lo.max(lo);
        }
    }
    hi
}

// Why XNU does not zero the mapping at addr (a kern_return_t), or 0 if it does: it leaves a
// file as it is, whether the mapping is shared with it or private.
fn zero_refusal(addr: u64, prot: c_int, shared: bool, path: &[u8]) -> c_int {
    if (logical_prot(addr, prot) & PROT_WRITE) == 0 {
        return mapping_access_failure(addr, prot);
    }
    let path = trim_spaces(path);
    let path = &path[..crate::global::cstrlen(path)];
    if path.first() != Some(&b'/') {
        return 0; // anonymous
    }
    // What is a file on the host only: shared anonymous memory, memory mapped twice, surfaces,
    // shared memory objects and memory entries (a copy too, once it is written to).
    if path.starts_with(b"/dev/")
        || path.starts_with(b"/memfd:")
        || path.starts_with(b"/dmabuf")
        || find(path, b"/.ikernel-shm/").is_some()
    {
        return 0;
    }
    if shared {
        kKernProtectionFailure
    } else {
        kKernNoAccess
    }
}

fn zero_refused_at(addr: u64) -> c_int {
    let mut mi = MapInfo::new();
    if !map_info(addr, &mut mi) {
        return kKernInvalidAddress;
    }
    let kr = zero_refusal(addr, mi.prot, mi.shared, &mi.path);
    if kr != 0 {
        kr
    } else {
        kKernInvalidAddress // writable, and past the end of what it maps
    }
}

static zeroes: [u8; vm::kPage as usize] = [0; vm::kPage as usize];

// zero() for the writable pages [lo, hi) of whatever mappings are there, in order: each is
// written over, up to the first that is not to be zeroed.
fn zero_mappings(lo: u64, hi: u64) -> c_int {
    let mut at = lo;
    let mut kr = kKernInvalidAddress;
    visit_maps(lo, |map_lo, map_hi, _, prot, shared, path| {
        kr = if map_lo > at { kKernInvalidAddress } else { zero_refusal(at, prot, shared, path) };
        let end = map_hi.min(hi);
        while kr == 0 && at < end {
            let n = (vm::round_down(at) + vm::kPage).min(end) - at;
            // All of the guest page or none of it: what it maps may end inside.
            let mut o = 0;
            while kr == 0 && o < n {
                if !can_store(at + o) {
                    kr = kKernInvalidAddress;
                }
                o += kHostPage;
            }
            if kr == 0 {
                kr = write_guest_bytes(at, zeroes.as_ptr().cast(), n);
            }
            at += n;
        }
        kr == 0 && at < hi
    });
    kr
}

// Copies through a staging buffer: the whole source is read before any destination byte is
// written, since it may overlap or alias the destination, or fault. A destination the caller
// has not checked is checked here once the source is known to be good, unless it lies in one
// host page: a write there is whole or not at all. So a copy that cannot finish writes nothing.
fn copy_bytes(src: u64, size: u64, dst: u64, dst_checked: bool) -> c_int {
    // A small copy stages on the stack: a mapping made and unmade per call costs more than it.
    const kStackStage: u64 = 16 << 10;
    #[repr(C, align(16))]
    struct Stage([u8; kStackStage as usize]);
    let mut on_stack = Stage([0; kStackStage as usize]);
    let mut bytes: *mut u8 = on_stack.0.as_mut_ptr();
    if size > kStackStage {
        // SAFETY: a fresh private mapping.
        let m = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if m == libc::MAP_FAILED {
            return kKernResourceShortage;
        }
        bytes = m.cast();
    }
    let mut kr = stage_source(bytes.cast(), src, size);
    let one_page = ((dst ^ (dst + size - 1)) & !(kHostPage - 1)) == 0;
    if kr == 0 {
        prepare_write(dst, size);
    }
    if kr == 0 && !dst_checked && !one_page && !writable_now(dst, size) {
        let mut target = CopyTarget::kBytes;
        let mut prot = 0;
        kr = classify_copy_target(dst, size, &mut target, &mut prot);
    }
    if kr == 0 {
        kr = write_guest_bytes(dst, bytes.cast(), size);
    }
    if bytes != on_stack.0.as_mut_ptr() {
        // SAFETY: the mapping made above.
        unsafe { libc::munmap(bytes.cast(), size as usize) };
    }
    kr
}

// Atomically registers a transient write-guard for [addr, addr + len) so any concurrent
// write while snapshotting flips the guard off (via on_write_fault). Returns true if the
// guard was installed and the range is now read-only.
fn begin_cow_guard(addr: u64, len: u64, orig_prot: c_int) -> bool {
    let mut lg = LocalGuard::new();
    lg.remove_overlap_locked(addr, addr + len);
    let m = lm(addr, addr + len, 0, 0, orig_prot, true, false, true);
    if !lg.insert_slot_locked(m) {
        return false;
    }
    if (orig_prot & PROT_WRITE) != 0 && mprotect(addr, len, orig_prot & !PROT_WRITE) != 0 {
        lg.remove_overlap_locked(addr, addr + len);
        return false;
    }
    true
}

// Finalizes a cow_guard into a real MAP_PRIVATE | PROT_READ mapping on mem-<idx> if no
// concurrent write invalidated the guard during the snapshot copy.
fn commit_cow_guard(addr: u64, len: u64, idx: c_int, fd: c_int, orig_prot: c_int) {
    let mut lg = LocalGuard::new();
    let Some(slot) = lg.find_guard_slot(addr, len) else {
        return; // Concurrent writer already dirtied and unprotected the range.
    };
    let ro_prot = orig_prot & !PROT_WRITE;
    // SAFETY: maps the entry file over the guarded guest range.
    let r =
        unsafe { libc::mmap(addr as *mut c_void, len as usize, ro_prot, libc::MAP_PRIVATE | libc::MAP_FIXED, fd, 0) };
    if r == libc::MAP_FAILED {
        if !lg.restore_writes(slot, false) {
            lg.erase_slot_locked(slot);
        }
        return;
    }
    let entry = lg.get_mut(slot);
    entry.entry_id = idx;
    entry.file_off = 0;
    entry.immutable = true;
}

fn abort_cow_guard(addr: u64, len: u64) {
    let mut lg = LocalGuard::new();
    if let Some(i) = lg.find_guard_slot(addr, len) {
        if !lg.restore_writes(i, false) {
            lg.erase_slot_locked(i);
        }
    }
}

// Fallback /proc/self/maps check for a shared mem-* mapping (only needed if LocalMap
// missed, e.g. after eviction on an unusually huge process).
fn entry_backing_maps(addr: u64) -> c_int {
    let mut mi = MapInfo::new();
    if !map_info(addr, &mut mi) {
        return -1;
    }
    let p = &mi.path[..crate::global::cstrlen(&mi.path)];
    match find(p, kMemTag) {
        Some(m) if find(&p[m..], b"(deleted)").is_none() => atoi(&p[m + kMemTag.len()..]) as c_int,
        _ => -1,
    }
}

/// Creates the shared table (first process, before any fork).
pub fn init() {
    ensure_table();
}

/// A port naming entry `index` is gone (its last send right was released).
/// Called with the IPC lock held: takes no lock of its own (an entry a port names is not
/// freed under it, so the count is all that changes).
pub fn port_gone(index: u64) {
    let index = index & !PARTIAL_ENTRY;
    if g_ptr().is_null() || index == 0 || index >= kEntries as u64 {
        return;
    }
    ports(index as usize).fetch_sub(1, Ordering::AcqRel);
}

/// Keep anonymous pages private until they are actually shared. The local map
/// cache already invalidates on unmap, overwrite and exec. Losing a cache record
/// cannot grant ownership to a different allocation.
pub fn note_purgeable_allocation(addr: u64, len: u64, prot: c_int) {
    let mut lg = LocalGuard::new();
    let generation = PURGEABLE_GENERATION.fetch_add(1, Ordering::Relaxed);
    lg.insert_slot_locked(lm(addr, addr + len, ANON_PURGEABLE, generation, prot, false, false, false));
}

/// Async-signal-safe SIGSEGV (SEGV_ACCERR) handler hook: if `addr` lies in a write-protected
/// CoW snapshot range whose logical protection includes PROT_WRITE, restores writable
/// protection (letting Linux MAP_PRIVATE CoW duplicate only touched pages) and returns true.
pub fn on_write_fault(addr: u64) -> bool {
    let mut lg = LocalGuard::new();
    for i in 0..lg.used() {
        let m = lg.get(i);
        if m.cow_ro && addr >= m.lo && addr < m.hi {
            return lg.restore_writes(i, true);
        }
    }
    lg.retry_restored(addr)
}

/// Unprotects any write-protected CoW snapshot range overlapping [addr, addr + len) before
/// host kernel syscalls (read/pread/recv/madvise) write into it. Returns true if any range
/// was unprotected.
pub fn prepare_write(addr: u64, len: u64) -> bool {
    if len == 0 || g_cow_count.load(Ordering::Relaxed) == 0 {
        return false;
    }
    let hi = addr.wrapping_add(len);
    if hi < addr {
        return false;
    }
    let mut changed = false;
    let mut lg = LocalGuard::new();
    let mut i = lg.used() as isize - 1;
    while i >= 0 {
        let m = lg.get(i as usize);
        if m.cow_ro && (m.orig_prot & PROT_WRITE) != 0 && m.lo < hi && m.hi > addr {
            changed |= lg.restore_writes(i as usize, false);
        }
        i -= 1;
    }
    changed
}

/// Keeps the per-process VMA cache in sync with unmaps, overwrites, mprotect, fork, and exec.
pub fn on_unmap(addr: u64, len: u64) {
    if len == 0 {
        return;
    }
    let u0 = addr;
    let u1 = addr.wrapping_add(len);
    if !g_ptr().is_null() && u0 < kRemoteHi && u1 > kRemoteLo {
        let self_task = ipc::current_task();
        let mut waited_slot: isize = -1;
        let mut i: isize = 0;
        while (i as usize) < kRemoteMaps {
            let iu = i as usize;
            i += 1;
            let rm = remote_slot(iu);
            // SAFETY: remote slots live in the shared table; atomics are accessed without &mut aliasing,
            // and plain fields are touched only while we hold state == 2.
            unsafe {
                let st = (*rm).state.load(Ordering::Acquire);
                if st != 1 && st != 2 {
                    continue;
                }
                if (*rm).target_task.load(Ordering::Relaxed) != self_task {
                    continue;
                }
                let mut m0 = (*rm).addr.load(Ordering::Relaxed);
                let mut m1 = (*rm).end.load(Ordering::Relaxed);
                if m1 <= u0 || m0 >= u1 {
                    continue;
                }
                if st == 2 {
                    if wait_remote_slot(&(*rm).state) && waited_slot != iu as isize {
                        waited_slot = iu as isize;
                        i -= 1;
                    }
                    continue;
                }
                if let Err(exp) = (*rm).state.compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire) {
                    if exp == 2 && wait_remote_slot(&(*rm).state) && waited_slot != iu as isize {
                        waited_slot = iu as isize;
                        i -= 1;
                    }
                    continue;
                }
                m0 = (*rm).addr.load(Ordering::Relaxed);
                m1 = (*rm).end.load(Ordering::Relaxed);
                if (*rm).target_task.load(Ordering::Relaxed) != self_task || m1 <= u0 || m0 >= u1 {
                    (*rm).state.store(1, Ordering::Release);
                    continue;
                }
                let eid = (*rm).entry_id;
                let offset = (*rm).offset;
                let prot = (*rm).prot;
                let copy = (*rm).copy;
                let imm = (*rm).immutable;
                if u0 <= m0 && u1 >= m1 {
                    // Unmap covers the entire pending range.
                    (*rm).state.store(0, Ordering::Release);
                    port_gone(eid as u64);
                } else if u0 <= m0 {
                    // Prefix unmap: trim leading pages and advance backing offset (end stays constant).
                    (*rm).addr.store(u1, Ordering::Relaxed);
                    (*rm).offset = offset + (u1 - m0);
                    (*rm).state.store(1, Ordering::Release);
                } else if u1 >= m1 {
                    // Suffix unmap: shrink upper bound, keeping leading addr and offset unchanged.
                    (*rm).end.store(u0, Ordering::Relaxed);
                    (*rm).state.store(1, Ordering::Release);
                } else {
                    // Interior hole: split into [m0, u0) and [u1, m1) preserving both backing offsets.
                    // If the pending table is full, realize [m0, m1) now so the caller's subsequent
                    // PROT_NONE/MAP_FIXED overwrite leaves both surviving halves mapped at exact offsets.
                    if publish_split_remote(self_task, eid, prot, u1, m1 - u1, offset + (u1 - m0), copy, imm) {
                        (*rm).end.store(u0, Ordering::Relaxed);
                        (*rm).state.store(1, Ordering::Release);
                    } else {
                        if realize_remote_map(eid, m0, m1 - m0, offset, prot, copy || imm) {
                            record_completed_remote(m0, m1);
                        }
                        (*rm).state.store(0, Ordering::Release);
                        port_gone(eid as u64);
                    }
                }
            }
        }
        invalidate_completed_remote(u0, u1);
    }
    if g_local_count.load(Ordering::Relaxed) == 0 && !g_has_restored.load(Ordering::Relaxed) {
        return;
    }
    let mut lg = LocalGuard::new();
    lg.remove_overlap_locked(u0, u1);
}

pub fn on_protect(addr: u64, len: u64, new_prot: c_int) {
    if len == 0 {
        return;
    }
    let lo = addr;
    let hi = addr.wrapping_add(len);
    if (new_prot & PROT_READ) == 0 && lo < kRemoteHi && hi > kRemoteLo {
        invalidate_completed_remote(lo, hi);
    }
    if g_local_count.load(Ordering::Relaxed) == 0 && !g_has_restored.load(Ordering::Relaxed) {
        return;
    }
    let mut lg = LocalGuard::new();
    if (new_prot & PROT_WRITE) != 0 || (new_prot & PROT_READ) == 0 {
        // Becoming writable (may be dirtied without faulting) or unreadable: drop CoW/shared tracking.
        lg.remove_overlap_locked(lo, hi);
        return;
    }
    lg.invalidate_restored(lo, hi);
    // Remaining read-only (PROT_READ or PROT_READ|PROT_EXEC): keep cow_ro clean, update orig_prot.
    let mut i = lg.used() as isize - 1;
    while i >= 0 {
        let iu = i as usize;
        i -= 1;
        if iu >= lg.used() {
            continue;
        }
        let orig = lg.get(iu);
        if orig.hi <= lo || orig.lo >= hi {
            continue;
        }
        if orig.entry_id == ANON_PURGEABLE && (lo > orig.lo || hi < orig.hi) {
            lg.erase_slot_locked(iu);
            continue;
        }
        if lo <= orig.lo && hi >= orig.hi {
            lg.get_mut(iu).orig_prot = new_prot;
        } else {
            // Partial protect: remove and re-insert split pieces with updated orig_prot.
            lg.erase_slot_locked(iu);
            if orig.lo < lo {
                let mut left = orig;
                left.hi = lo;
                if !lg.insert_slot_locked(left) && left.cow_ro && (left.orig_prot & PROT_WRITE) != 0 {
                    mprotect(left.lo, left.hi - left.lo, left.orig_prot);
                }
            }
            let mut mid = orig;
            mid.lo = orig.lo.max(lo);
            mid.hi = orig.hi.min(hi);
            mid.file_off += mid.lo - orig.lo;
            mid.orig_prot = new_prot;
            lg.insert_slot_locked(mid);
            if hi < orig.hi {
                let mut right = orig;
                right.lo = hi;
                right.file_off += hi - orig.lo;
                if !lg.insert_slot_locked(right) && right.cow_ro && (right.orig_prot & PROT_WRITE) != 0 {
                    mprotect(right.lo, right.hi - right.lo, right.orig_prot);
                }
            }
        }
    }
}

fn clear_completed() {
    // SAFETY: single-threaded fork/exec. Keep the generation monotonic across TLS reuse.
    unsafe { (*g_restored.get()).fill(EMPTY_RESTORED) };
    g_has_restored.store(false, Ordering::Relaxed);
    let (c, next, gen) = completed();
    c.fill(CompletedRemote::default());
    *next = 0;
    *gen = 0;
    g_completed_count.store(0, Ordering::Relaxed);
}

pub fn reset_local() {
    // Called during exec (single-threaded after fork): clear the spinlocks directly in case
    // another parent thread held them at the moment of fork(), matching vm::reset().
    g_local_lock.store(false, Ordering::Relaxed);
    // SAFETY: single-threaded at exec (and tests).
    unsafe {
        (*g_local.get()).fill(LocalMap::default());
        *g_local_used.get() = 0;
    }
    g_local_count.store(0, Ordering::Relaxed);
    g_cow_count.store(0, Ordering::Relaxed);
    g_completed_lock.store(false, Ordering::Relaxed);
    clear_completed();
}

pub fn reset_lock_after_fork() {
    g_local_lock.store(false, Ordering::Relaxed);
    g_completed_lock.store(false, Ordering::Relaxed);
    clear_completed();
}

/// Returns the logical guest protection for `addr` (restoring PROT_WRITE if `addr` is
/// temporarily write-protected for CoW). O(1) fast exit when no CoW mappings exist.
pub fn logical_prot(addr: u64, host_prot: c_int) -> c_int {
    if g_cow_count.load(Ordering::Relaxed) == 0 {
        return host_prot;
    }
    let lg = LocalGuard::new();
    for m in lg.maps() {
        if m.cow_ro && addr >= m.lo && addr < m.hi {
            return m.orig_prot;
        }
    }
    host_prot
}

/// madvise(MADV_ZERO) within this task: the whole guest pages [addr, addr + size) read as zeroes
/// after. Whatever the memory is, ikernel does not fault on it. It ends at a page that XNU does
/// not zero, with the reason (a kern_return_t): one that cannot be written (1 if nothing is
/// mapped there, else 2), one of a file (2 if shared, 8 if private), or of a copy not written to
/// yet (8). The pages before it are zeroed, it and those after it are left as they were.
pub fn zero(addr: u64, size: u64) -> c_int {
    // In steps: can_store brings memory in that nobody touched yet, and the step gives it back.
    const kStep: u64 = 256 * vm::kPage;
    let end = addr + size;
    let mut at = addr;
    while at < end {
        let stop = end.min(at + kStep);
        let copy = unwritten_copy(at, stop);
        let mut good = at;
        while good < copy && can_store(good) {
            good += vm::kPage;
        }
        // Private anonymous memory gives its pages back and reads as zeroes. The host refuses
        // MADV_FREE on any other, changing nothing of it: what that is decides.
        if good > at {
            // SAFETY: madvise on a guest range.
            let refused = unsafe {
                libc::madvise(at as *mut c_void, (good - at) as usize, MADV_FREE) != 0
                    || libc::madvise(at as *mut c_void, (good - at) as usize, libc::MADV_DONTNEED) != 0
            };
            if refused {
                let kr = zero_mappings(at, good);
                if kr != 0 {
                    return kr;
                }
            }
        }
        if good < stop {
            return if good == copy { kKernNoAccess } else { zero_refused_at(good) };
        }
        at = good;
    }
    0
}

/// Maps entry `fd` over [dst, dst + size) as a write-protected CoW snapshot, tracked in LocalMap.
#[allow(clippy::too_many_arguments)]
fn map_snapshot_at(dst: u64, size: u64, idx: c_int, foff: u64, dst_prot: c_int, snap_prot: c_int, fd: c_int) -> bool {
    let mut lg = LocalGuard::new();
    lg.remove_overlap_locked(dst, dst + size);
    let dm = lm(dst, dst + size, idx, foff, dst_prot, true, false, true);
    if !lg.insert_slot_locked(dm) {
        return false;
    }
    vm::note_ro_cache_write(dst, size);
    // SAFETY: maps the entry file over the checked guest destination.
    let r = unsafe {
        libc::mmap(
            dst as *mut c_void,
            size as usize,
            snap_prot,
            libc::MAP_PRIVATE | libc::MAP_FIXED,
            fd,
            foff as libc::off_t,
        )
    };
    if r != libc::MAP_FAILED {
        true
    } else {
        lg.remove_overlap_locked(dst, dst + size);
        false
    }
}

/// mach_vm_copy within this task: large aligned, non-overlapping copies use CoW for one
/// private destination mapping and stage the source before copying across writable mappings.
pub fn vm_copy(src: u64, size: u64, dst: u64) -> c_int {
    if size == 0 {
        return 0;
    }
    if !vm::range_in_guest(src, size) || !vm::range_in_guest(dst, size) {
        return kKernInvalidAddress;
    }

    // Small, unaligned, or overlapping copies take the bytes.
    if size < kCowMinSize || ((src | dst | size) & (vm::kPage - 1)) != 0 || (src < dst + size && dst < src + size) {
        return copy_bytes(src, size, dst, false);
    }

    let mut target = CopyTarget::kBytes;
    let mut dst_prot = 0;
    let kr = classify_copy_target(dst, size, &mut target, &mut dst_prot);
    if kr != 0 {
        return kr;
    }
    if target == CopyTarget::kBytes {
        return copy_bytes(src, size, dst, true);
    }
    // The snapshot keeps the destination's protection, write-protected until it is written.
    let snap_prot = dst_prot & !PROT_WRITE;

    ensure_table();

    // Fast path 1: src is already backed by a clean immutable CoW snapshot in LocalMap.
    let mut sm = LocalMap::default();
    if find_local_covering(src, size, &mut sm) && sm.cow_ro && sm.immutable {
        if retain_object(sm.entry_id, Some(true)).is_some() {
            let fd = fd_for(sm.entry_id, true);
            if fd >= 0 {
                let foff = sm.file_off + (src - sm.lo);
                let mapped_ok = map_snapshot_at(dst, size, sm.entry_id, foff, dst_prot, snap_prot, fd);
                // SAFETY: our fd.
                unsafe { libc::close(fd) };
                port_gone(sm.entry_id as u64);
                if mapped_ok {
                    ilog!(
                        kVm,
                        "vm_copy zero-copy %#llx+%#llx -> %#llx (entry %d)",
                        src as c_ulonglong,
                        size as c_ulonglong,
                        dst as c_ulonglong,
                        sm.entry_id
                    );
                    return 0;
                }
            } else {
                port_gone(sm.entry_id as u64);
            }
        }
    }

    // Fast path 2: first large copy of a private readable mapping -> create ONE immutable
    // snapshot entry, remap both src (if private) and dst as MAP_PRIVATE|PROT_READ CoW.
    let mut mi = MapInfo::new();
    if map_info(src, &mut mi) && mi.lo <= src && src + size <= mi.hi && (mi.prot & PROT_READ) != 0 {
        let mut idx: c_int = -1;
        let fd = new_backing(size, &mut idx, true, Ledger::kNone);
        if fd >= 0 {
            let guarded = !mi.shared && begin_cow_guard(src, size, mi.prot);
            // SAFETY: a shared mapping of the new entry file.
            let tmp = unsafe {
                libc::mmap(ptr::null_mut(), size as usize, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
            };
            if tmp != libc::MAP_FAILED {
                safe_copy_from_guest(tmp, src, size, idx);
                // SAFETY: the mapping made above.
                unsafe { libc::munmap(tmp, size as usize) };

                if guarded {
                    commit_cow_guard(src, size, idx, fd, mi.prot);
                }

                let dst_ok = map_snapshot_at(dst, size, idx, 0, dst_prot, snap_prot, fd);
                // SAFETY: our fd.
                unsafe { libc::close(fd) };
                port_gone(idx as u64);
                if dst_ok {
                    ilog!(
                        kVm,
                        "vm_copy snapshot %#llx+%#llx -> %#llx (new entry %d)",
                        src as c_ulonglong,
                        size as c_ulonglong,
                        dst as c_ulonglong,
                        idx
                    );
                    return 0;
                }
            } else {
                if guarded {
                    abort_cow_guard(src, size);
                }
                // SAFETY: our fd.
                unsafe { libc::close(fd) };
                port_gone(idx as u64);
            }
        }
    }

    copy_bytes(src, size, dst, true)
}

/// mach_make_memory_entry_64. *size in/out; returns a kern_return_t and the new entry's
/// send right name in *name.
pub fn make_entry(size: &mut u64, offset: u64, permission: u32, parent: u32, name: &mut u32) -> c_int {
    ensure_table();
    let len = vm::round_up(*size);
    if len == 0 {
        return 4;
    }
    if parent != 0 {
        let mut pidx = 0u64;
        if ipc::kobject_of(parent, Some(&mut pidx)) != Kobj::kMemEntry {
            return 4;
        }
        // A sub-range of an existing entry: share its object (offsets are applied at map).
        let Some(port) = port_for_range(pidx, offset, len, None) else { return 4 };
        *name = port;
        return 0;
    }

    let named_create = (permission & 0x020000/*NAMED_CREATE*/) != 0;
    let want_copy = (permission & 0x200000/*VM_COPY*/) != 0;
    let mut addr = 0u64;
    let mut purgeable = None;

    if !named_create {
        addr = vm::round_down(offset);
        if !vm::range_in_guest(addr, len) {
            return 1;
        }
        // Reuse a known local mapping without scanning /proc/self/maps.
        let mut l = LocalMap::default();
        let local = find_local_covering(addr, len, &mut l);
        if local && l.entry_id == ANON_PURGEABLE {
            // VM_SHARE must export the complete object. A share flag alone,
            // a prefix of a purgeable allocation or a VM_COPY cannot confer it.
            if !want_copy && permission & 0x400000 != 0 && offset == addr && l.lo == addr && l.hi == addr + len {
                if l.orig_prot & PROT_READ == 0 || (permission as c_int & 7) & !l.orig_prot != 0 {
                    return kKernProtectionFailure;
                }
                purgeable = Some(l);
            }
        } else if local && l.lo == addr && l.file_off == 0 {
            if want_copy && l.cow_ro && l.immutable {
                if let Some(port) = port_for_range(l.entry_id as u64, offset - addr, len, Some(true)) {
                    *size = len;
                    *name = port;
                    ilog!(
                        kVm,
                        "memory entry from %#llx: zero-copy shares immutable entry %d",
                        offset as c_ulonglong,
                        l.entry_id
                    );
                    return 0;
                }
            } else if !want_copy && l.shared && !l.immutable {
                if let Some(port) = port_for_range(l.entry_id as u64, offset - addr, len, Some(false)) {
                    *size = len;
                    *name = port;
                    ilog!(kVm, "memory entry from %#llx: shares entry %d", offset as c_ulonglong, l.entry_id);
                    return 0;
                }
            }
        }

        // Fallback check only when creating a shared entry from an existing shared entry not in LocalMap.
        if !want_copy && g_local_count.load(Ordering::Relaxed) as usize >= kLocalMaps {
            let shared_id = entry_backing_maps(addr);
            if shared_id > 0 {
                // No complete local record is available for this view.
                if let Some(port) = port_for_range(shared_id as u64 | PARTIAL_ENTRY, 0, len, Some(false)) {
                    *size = len;
                    *name = port;
                    ilog!(kVm, "memory entry from %#llx: shares entry %d", offset as c_ulonglong, shared_id);
                    return 0;
                }
            }
        }
    }

    let mut idx: c_int = -1;
    let ledger = if purgeable.is_some() {
        Ledger::kPurgeable
    } else if !named_create {
        Ledger::kNone
    } else if (permission & 0x040000/*PURGABLE*/) != 0 {
        Ledger::kPurgeable
    } else if (permission & 0x002000/*LEDGER_TAGGED*/) != 0 {
        Ledger::kTagged
    } else {
        Ledger::kNone
    };
    let fd = new_backing(len, &mut idx, !named_create && want_copy, ledger);
    if fd < 0 {
        return 6; // KERN_RESOURCE_SHORTAGE
    }

    if !named_create {
        // If making a large VM_COPY snapshot from a private mapping, also CoW-guard src so any
        // repeat VM_COPY on the same unmodified buffer hits zero-copy too.
        let mut guarded = false;
        let mut orig_prot = PROT_READ | PROT_WRITE;
        if want_copy && len >= kCowMinSize {
            let mut mi = MapInfo::new();
            if map_info(addr, &mut mi)
                && mi.lo <= addr
                && addr + len <= mi.hi
                && !mi.shared
                && (mi.prot & PROT_READ) != 0
            {
                orig_prot = mi.prot;
                guarded = begin_cow_guard(addr, len, orig_prot);
            }
        }

        // SAFETY: a shared mapping of the new entry file.
        let tmp = unsafe {
            libc::mmap(ptr::null_mut(), len as usize, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        if tmp == libc::MAP_FAILED {
            if guarded {
                abort_cow_guard(addr, len);
            }
            // SAFETY: our fd.
            unsafe { libc::close(fd) };
            port_gone(idx as u64);
            return 6;
        }
        let copy_error = if purgeable.is_some() {
            read_guest_bytes(tmp, addr, len, |_, _| kKernProtectionFailure)
        } else {
            safe_copy_from_guest(tmp, addr, len, idx);
            0
        };
        // SAFETY: the mapping made above.
        unsafe { libc::munmap(tmp, len as usize) };
        if copy_error != 0 {
            // SAFETY: the backing has not been published.
            unsafe { libc::close(fd) };
            port_gone(idx as u64);
            return copy_error;
        }

        if want_copy {
            if guarded {
                commit_cow_guard(addr, len, idx, fd, orig_prot);
            }
        } else {
            // Shared extract (VM_SHARE or plain named entry): replace owner's mapping with MAP_SHARED
            // so both sides see the same pages, and record it in LocalMap.
            let prot = purgeable.map_or(PROT_READ | PROT_WRITE, |source| source.orig_prot);
            vm::note_ro_cache_write(addr, len);
            {
                let mut lg = LocalGuard::new();
                // No lock was held across the guest copy. A concurrent unmap,
                // overwrite or protection change invalidates this extraction.
                if let Some(source) = purgeable {
                    if !lg.maps().iter().any(|m| {
                        m.entry_id == ANON_PURGEABLE && m.file_off == source.file_off && m.orig_prot == source.orig_prot
                    }) {
                        drop(lg);
                        // SAFETY: this call owns the unpublished file.
                        unsafe { libc::close(fd) };
                        port_gone(idx as u64);
                        return kKernInvalidAddress;
                    }
                }
                lg.remove_overlap_locked(addr, addr + len);
            }
            // SAFETY: maps the entry file over the guest range it was copied from.
            let r = unsafe {
                libc::mmap(addr as *mut c_void, len as usize, prot, libc::MAP_SHARED | libc::MAP_FIXED, fd, 0)
            };
            if r == libc::MAP_FAILED {
                // SAFETY: our fd.
                unsafe { libc::close(fd) };
                port_gone(idx as u64);
                return 1;
            }
            let mut lg = LocalGuard::new();
            lg.insert_slot_locked(lm(addr, addr + len, idx, 0, prot, false, true, false));
        }
    }

    // SAFETY: our fd.
    unsafe { libc::close(fd) };
    *size = len;
    *name = port_for(idx); // takes over the reference the entry was made with
    ilog!(
        kVm,
        "memory entry %d: %#llx bytes (flags %#x) from %#llx",
        idx,
        len as c_ulonglong,
        permission,
        offset as c_ulonglong
    );
    0
}

/// Assign the single object charge under the same lock that guards entry reuse.
/// Physical residency is still managed by the host.
pub fn assign_ownership(index: u64, target_pid: Option<i32>, tag: i32, flags: i32) -> bool {
    if index == 0 || index >= kEntries as u64 || !(-1..=5).contains(&tag) || flags & !3 != 0 {
        return false;
    }
    ensure_table();
    let _h = shm::Hold::new(table_lock());
    if ports(index as usize).load(Ordering::Acquire) <= 0 {
        return false;
    }
    // SAFETY: index checked, object metadata protected by the shared lock.
    let entry = unsafe { &mut (*g_ptr()).entries[index as usize] };
    if !entry.used
        || entry.immutable
        || entry.ledger == Ledger::kNone
        || (tag == 0 && entry.ledger != Ledger::kPurgeable)
    {
        return false;
    }
    if let Some(pid) = target_pid {
        entry.charged_pid = pid;
    }
    if tag != -1 {
        entry.ledger_tag = tag;
    }
    entry.ledger_flags = flags;
    true
}

#[cfg(test)]
pub(crate) fn charge_for_test(index: u64) -> (i32, i32, i32, u64) {
    let _h = shm::Hold::new(table_lock());
    // SAFETY: tests pass a live, full entry id.
    let entry = unsafe { (*g_ptr()).entries[index as usize] };
    (entry.charged_pid, entry.ledger_tag, entry.ledger_flags, entry.size)
}

#[cfg(test)]
pub fn ledger_of(index: u64) -> Ledger {
    ensure_table();
    let _h = shm::Hold::new(table_lock());
    let tb = g_ptr();
    if index == 0 || index >= kEntries as u64 {
        return Ledger::kNone;
    }
    // SAFETY: g->lock held and index in 1..kEntries.
    unsafe {
        if !(*tb).entries[index as usize].used {
            return Ledger::kNone;
        }
        (*tb).entries[index as usize].ledger
    }
}

#[cfg(test)]
pub(crate) fn set_entry_ledger_for_test(index: usize, used: bool, ledger: Ledger) {
    ensure_table();
    let _h = shm::Hold::new(table_lock());
    // SAFETY: g->lock held; caller passes index in 1..kEntries.
    unsafe {
        let tb = g_ptr();
        (*tb).entries[index] = Entry { used, ports: i32::from(used), ledger, ..Default::default() };
    }
}

/// Grows an entry's file so a mapping that reaches past the object's end reads zeros there instead of raising SIGBUS.
fn grow_file(fd: c_int, want: u64) {
    // SAFETY: fstat/ftruncate on our fd.
    unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        if libc::fstat(fd, &mut st) == 0 && (st.st_size as u64) < want {
            let _ = libc::ftruncate(fd, want as libc::off_t);
        }
    }
}

/// mach_vm_map of a memory entry (by its index, the kobject data). Returns a kern_return_t.
#[allow(clippy::too_many_arguments)]
pub fn map_entry(
    index: u64,
    addr_io: &mut u64,
    mut size: u64,
    mask: u64,
    flags: u32,
    offset: u64,
    copy: bool,
    cur_prot: c_int,
) -> c_int {
    let index = index & !PARTIAL_ENTRY;
    ensure_table();
    let e = {
        let _h = shm::Hold::new(table_lock());
        if index == 0 || index >= kEntries as u64 {
            return 4;
        }
        // SAFETY: g->lock held; index in 1..kEntries.
        unsafe { (*g_ptr()).entries[index as usize] }
    };
    if !e.used {
        return 4;
    }
    if size == 0 {
        size = if e.size > offset { e.size - offset } else { 0 };
    }
    let len = vm::round_up(size);
    if len == 0 {
        return 4;
    }

    let use_private = copy || e.immutable;
    let need_grow = offset + len > e.size;
    let fd = fd_for(index as c_int, use_private && !need_grow);
    if fd < 0 {
        return 4;
    }
    // The mapping may reach past the object's end (rounded sizes, offsets into it): grow
    // the file so those pages read as zeros instead of raising SIGBUS.
    if need_grow {
        grow_file(fd, offset + len);
    }
    let mut addr = *addr_io;
    // Reserve the range like an anonymous allocation, then put the object there.
    let kr = vm::map_anon(&mut addr, len, mask, flags & !vm::VM_FLAGS_PURGABLE, PROT_NONE);
    if kr != 0 {
        // SAFETY: our fd.
        unsafe { libc::close(fd) };
        return kr;
    }
    let prot = if cur_prot != 0 { cur_prot } else { PROT_READ };
    // For immutable CoW snapshots >= kCowMinSize, map write-protected initially and track in
    // LocalMap so immediate client `mach_vm_copy` (e.g. CSStore moving into a tagged heap
    // range) stays zero-copy; any guest write transparently unprotects via on_write_fault().
    let track_cow = e.immutable && len >= kCowMinSize && (prot & PROT_READ) != 0;
    let mut map_prot = if track_cow { prot & !PROT_WRITE } else { prot };
    let mut tracked = false;
    if track_cow {
        let mut lg = LocalGuard::new();
        lg.remove_overlap_locked(addr, addr + len);
        tracked = lg.insert_slot_locked(lm(addr, addr + len, index as c_int, offset, prot, true, false, true));
        if !tracked {
            map_prot = prot;
        }
    }
    // SAFETY: maps the entry file over the range just reserved.
    let r = unsafe {
        let r = libc::mmap(
            addr as *mut c_void,
            len as usize,
            map_prot,
            (if use_private { libc::MAP_PRIVATE } else { libc::MAP_SHARED }) | libc::MAP_FIXED,
            fd,
            offset as libc::off_t,
        );
        libc::close(fd);
        r
    };
    if r == libc::MAP_FAILED {
        if tracked {
            on_unmap(addr, len);
        }
        vm::release(addr, len);
        return 3;
    }
    if !tracked {
        let mut lg = LocalGuard::new();
        lg.remove_overlap_locked(addr, addr + len);
        if !use_private {
            lg.insert_slot_locked(lm(addr, addr + len, index as c_int, offset, prot, false, true, false));
        } else if e.immutable && (prot & PROT_WRITE) == 0 {
            lg.insert_slot_locked(lm(addr, addr + len, index as c_int, offset, prot, true, false, true));
        }
    }
    *addr_io = addr;
    ilog!(kVm, "map memory entry %llu at %#llx+%#llx", index as c_ulonglong, addr as c_ulonglong, len as c_ulonglong);
    0
}

// mach_vm_remap without copy: the pages at [start, start + len) at dst too, so that a
// write at either address is read at the other (AttributeGraph grows its table so and keeps
// using pointers into the old one: with a copy, every SwiftUI program stopped at
// "attribute failed to set an initial value" once its table had grown). Shared memory is
// mapped again; private anonymous memory first becomes shared memory of this process. False,
// with dst to be filled another way, where part of the range is neither.
fn share_range(start: u64, len: u64, dst: u64, first_mi: Option<&MapInfo>) -> bool {
    let mut p = start;
    while p < start + len {
        let mut mi_own = MapInfo::new();
        let mi: &MapInfo = match first_mi {
            Some(f) if p == start => f,
            _ => {
                if !map_info(p, &mut mi_own) {
                    return false;
                }
                &mi_own
            }
        };
        let n = (if mi.hi < start + len { mi.hi } else { start + len }) - p;
        if !mi.shared {
            let anonymous = mi.path[0] == 0 || mi.path[0] == b'[';
            if !anonymous || (mi.prot & PROT_EXEC) != 0 || !vm::make_shareable(p, n, mi.prot) {
                return false;
            }
        }
        if !vm::share_at(p, n, dst + (p - start)) {
            return false;
        }
        p += n;
    }
    true
}

/// mach_vm_remap within this task: maps the pages at src again at *addr (file-backed
/// ranges map the same file; others are copied). Returns a kern_return_t.
#[allow(clippy::too_many_arguments)]
pub fn remap(
    addr_io: &mut u64,
    size: u64,
    mask: u64,
    flags: u32,
    src: u64,
    copy: bool,
    cur: &mut c_int,
    max: &mut c_int,
) -> c_int {
    let off_in_page = src & (vm::kPage - 1);
    let start = vm::round_down(src);
    let len = vm::round_up(size + off_in_page);
    if !vm::range_in_guest(start, len) {
        return 1;
    }
    // Unprotect CoW src before shared remap so share_range sees the real private/shared state,
    // and preserve logical guest protection for both copy and shared paths.
    if !copy {
        prepare_write(start, len);
    }
    let mut mi = MapInfo::new();
    if !map_info(start, &mut mi) {
        return 1;
    }
    mi.prot = logical_prot(start, mi.prot);
    let mut addr = *addr_io;
    let kr = vm::map_anon(&mut addr, len, mask, flags & !vm::VM_FLAGS_PURGABLE, PROT_NONE);
    if kr != 0 {
        return kr;
    }
    let whole = start + len <= mi.hi;
    let mut done = false;
    let shared = !copy && share_range(start, len, addr, Some(&mi));
    if shared {
        done = true;
    } else if whole && mi.path[0] == b'/' {
        // File-backed (shared cache, a memory entry): map the same file pages, shared for a
        // memory entry without copy, private otherwise; code stays executable.
        // SAFETY: open/mmap/close of the file behind the source mapping, over the range just reserved.
        unsafe {
            let fd = libc::open(
                cstr(&mi.path),
                if (mi.prot & PROT_WRITE) != 0 && mi.shared {
                    libc::O_RDWR | libc::O_CLOEXEC
                } else {
                    libc::O_RDONLY | libc::O_CLOEXEC
                },
            );
            if fd >= 0 {
                let mf = (if mi.shared && !copy { libc::MAP_SHARED } else { libc::MAP_PRIVATE }) | libc::MAP_FIXED;
                let mut prot = mi.prot;
                if !mi.shared {
                    prot |= mi.prot & PROT_WRITE;
                }
                let r = libc::mmap(
                    addr as *mut c_void,
                    len as usize,
                    prot,
                    mf,
                    fd,
                    (mi.offset + (start - mi.lo)) as libc::off_t,
                );
                libc::close(fd);
                done = r != libc::MAP_FAILED;
                // Private writable data may differ from the file: copy the current bytes.
                if done && !mi.shared && (mi.prot & PROT_WRITE) != 0 {
                    safe_copy_from_guest(addr as *mut c_void, start, len, -1);
                }
            }
        }
    }
    if !done {
        // Anonymous memory: a copy (sharing would need the source moved into a file).
        if !copy {
            ilog!(kMissing, "mach_vm_remap %#llx: shared remap of anonymous memory done as a copy", src as c_ulonglong);
        }
        // SAFETY: anonymous memory over the range just reserved.
        unsafe {
            libc::mmap(
                addr as *mut c_void,
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            );
        }
        safe_copy_from_guest(addr as *mut c_void, start, len, -1);
        mprotect(addr, len, mi.prot);
    }
    *addr_io = addr + off_in_page;
    *cur = mi.prot;
    *max = 7;
    ilog!(
        kVm,
        "remap %#llx+%#llx -> %#llx (%s)",
        src as c_ulonglong,
        size as c_ulonglong,
        *addr_io as c_ulonglong,
        if shared {
            c"the same pages".as_ptr()
        } else if done {
            cstr(&mi.path)
        } else {
            c"copy".as_ptr()
        }
    );
    0
}

/// Releases any pending cross-task mappings owned by a dying task.
pub fn task_gone(task: c_int) {
    if g_ptr().is_null() || task < 0 {
        return;
    }
    for i in 0..kRemoteMaps {
        let rm = remote_slot(i);
        // SAFETY: remote slots live in the shared table; atomics are accessed without &mut aliasing,
        // and plain fields (entry_id) are read only while we hold state == 2.
        unsafe {
            if (*rm).state.load(Ordering::Acquire) != 1 || (*rm).target_task.load(Ordering::Relaxed) != task {
                continue;
            }
            if (*rm).state.compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                if (*rm).target_task.load(Ordering::Relaxed) == task {
                    let eid = (*rm).entry_id;
                    (*rm).state.store(0, Ordering::Release);
                    port_gone(eid as u64);
                } else {
                    (*rm).state.store(1, Ordering::Release);
                }
            }
        }
    }
}

/// Cross-task mach_vm_map / mach_vm_remap into another guest task (mapped lazily on first access).
#[allow(clippy::too_many_arguments)]
pub fn map_entry_remote(
    target_task: c_int,
    index: u64,
    addr_io: &mut u64,
    mut size: u64,
    mask: u64,
    flags: u32,
    offset: u64,
    copy: bool,
    cur_prot: c_int,
) -> c_int {
    let index = index & !PARTIAL_ENTRY;
    ensure_table();
    if ipc::pid_of_task(target_task) < 0 {
        return 4;
    }
    if index == 0 || index >= kEntries as u64 {
        return 4;
    }
    let Some((imm, _)) = retain_object(index as c_int, None) else { return 4 };
    let e = {
        let _h = shm::Hold::new(table_lock());
        // SAFETY: g->lock held; index in 1..kEntries.
        unsafe { (*g_ptr()).entries[index as usize] }
    };
    if size == 0 {
        size = if e.size > offset { e.size - offset } else { 0 };
    }
    let len = vm::round_up(size);
    if len == 0 {
        port_gone(index);
        return 4;
    }
    if offset + len > e.size {
        let fd = fd_for(index as c_int, false);
        if fd >= 0 {
            grow_file(fd, offset + len);
            // SAFETY: our fd.
            unsafe { libc::close(fd) };
        }
    }
    let mut align = vm::kPage;
    let next_mask = mask.wrapping_add(1);
    if mask != 0 && (mask & next_mask) == 0 && next_mask > align {
        align = next_mask;
    }
    let mut addr = 0u64;
    let mut slot: isize = -1;
    let mut pass = 0;
    let tb = g_ptr();
    while pass < 2 && slot < 0 {
        if pass == 1 {
            reclaim_dead_remote();
        }
        pass += 1;
        let _h = shm::Hold::new(table_lock());
        // SAFETY: g->lock held.
        unsafe {
            let mut start_idx = (*tb).remote_hint % kRemoteMaps as i32;
            if start_idx < 0 {
                start_idx = 0;
            }
            for j in 0..kRemoteMaps {
                let cand = (start_idx as usize + j) % kRemoteMaps;
                if (*remote_slot(cand)).state.load(Ordering::Acquire) == 0 {
                    slot = cand as isize;
                    (*tb).remote_hint = ((cand + 1) % kRemoteMaps) as i32;
                    break;
                }
            }
            if slot < 0 {
                continue;
            }
            if (*tb).remote_cursor < kRemoteLo || (*tb).remote_cursor >= kRemoteHi {
                (*tb).remote_cursor = kRemoteLo;
            }
            let mut cur = ((*tb).remote_cursor + align - 1) & !(align - 1);
            if cur + len > kRemoteHi {
                cur = kRemoteLo;
            }
            addr = cur;
            (*tb).remote_cursor = cur + len;
            let prot = if cur_prot != 0 { cur_prot & 7 } else { PROT_READ | PROT_WRITE };
            fill_remote(remote_slot(slot as usize), target_task, index as i32, prot, addr, len, offset, copy, imm);
        }
    }
    if slot < 0 {
        port_gone(index);
        ilog!(kVm, "remote map entry %llu into task %d failed: pending table full", index as c_ulonglong, target_task);
        return 3; // KERN_NO_SPACE
    }
    // If the target exited while we were setting up the slot, cancel its pending mappings now.
    if ipc::pid_of_task(target_task) < 0 {
        task_gone(target_task);
        return 4;
    }
    let _ = flags;
    *addr_io = addr;
    ilog!(
        kVm,
        "remote map entry %llu into task %d -> %#llx+%#llx prot %d copy %d",
        index as c_ulonglong,
        target_task,
        addr as c_ulonglong,
        len as c_ulonglong,
        cur_prot,
        if copy { 1 } else { 0 } as c_int
    );
    0
}

#[allow(clippy::too_many_arguments)]
pub fn remap_remote(
    target_task: c_int,
    addr_io: &mut u64,
    size: u64,
    mask: u64,
    flags: u32,
    src: u64,
    copy: bool,
    cur: &mut c_int,
    max: &mut c_int,
) -> c_int {
    let off_in_page = src & (vm::kPage - 1);
    let start = vm::round_down(src);
    let len = vm::round_up(size + off_in_page);
    if !vm::range_in_guest(start, len) {
        return 1;
    }
    if !copy {
        prepare_write(start, len);
    }
    let mut mi = MapInfo::new();
    if !map_info(start, &mut mi) {
        return 1;
    }
    let prot = logical_prot(start, mi.prot);
    // Promote source range to a shared/copy memobj backing entry, then publish into target_task.
    let mut msz = len;
    let perm = (prot & 7) as u32
        | if copy {
            0x200000u32 /*VM_COPY*/
        } else {
            0
        };
    let mut mport = 0u32;
    let kr = make_entry(&mut msz, start, perm, 0, &mut mport);
    if kr != 0 {
        return kr;
    }
    let mut idx = 0u64;
    if ipc::kobject_of(mport, Some(&mut idx)) != Kobj::kMemEntry {
        ipc::port_deallocate(mport);
        return 4;
    }
    let mut addr = *addr_io;
    let kr = map_entry_remote(target_task, idx, &mut addr, len, mask, flags, 0, copy, prot);
    // Release our temporary port (map_entry_remote retained idx for the pending slot).
    ipc::port_deallocate(mport);
    if kr != 0 {
        return kr;
    }
    *addr_io = addr + off_in_page;
    *cur = prot;
    *max = 7;
    0
}

/// Async-signal-safe SIGSEGV hook for lazily realizing cross-task mappings.
pub fn on_remote_fault(fault_addr: u64) -> bool {
    if g_ptr().is_null() || !(kRemoteLo..kRemoteHi).contains(&fault_addr) {
        return false;
    }
    let self_task = ipc::current_task();
    for _pass in 0..2 {
        let mut waited = false;
        for i in 0..kRemoteMaps {
            let rm = remote_slot(i);
            // SAFETY: remote slots live in the shared table; atomics are accessed without &mut aliasing,
            // and plain fields are read only while we hold state == 2.
            unsafe {
                let st = (*rm).state.load(Ordering::Acquire);
                if st != 1 && st != 2 {
                    continue;
                }
                if (*rm).target_task.load(Ordering::Relaxed) != self_task {
                    continue;
                }
                let mut m0 = (*rm).addr.load(Ordering::Relaxed);
                let mut m1 = (*rm).end.load(Ordering::Relaxed);
                if fault_addr < m0 || fault_addr >= m1 {
                    continue;
                }
                if st == 2 {
                    // Another thread in this task is realizing or trimming this exact mapping.
                    if !wait_remote_slot(&(*rm).state) {
                        return false;
                    }
                    waited = true;
                    break;
                }
                if let Err(exp) = (*rm).state.compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire) {
                    if exp == 2 {
                        if !wait_remote_slot(&(*rm).state) {
                            return false;
                        }
                        waited = true;
                        break;
                    }
                    continue;
                }
                // Re-verify ownership and range after winning state == 2 (slot may have been trimmed
                // or reused between our initial load and the CAS).
                m0 = (*rm).addr.load(Ordering::Relaxed);
                m1 = (*rm).end.load(Ordering::Relaxed);
                if (*rm).target_task.load(Ordering::Relaxed) != self_task || fault_addr < m0 || fault_addr >= m1 {
                    (*rm).state.store(1, Ordering::Release);
                    continue;
                }
                let eid = (*rm).entry_id;
                let len = m1 - m0;
                let offset = (*rm).offset;
                let prot = (*rm).prot;
                let use_private = (*rm).copy || (*rm).immutable;
                let ok = realize_remote_map(eid, m0, len, offset, prot, use_private);
                if ok {
                    record_completed_remote(m0, m1);
                }
                // Release the pending slot's reference now that the live VMA (or failure) owns the outcome.
                (*rm).state.store(0, Ordering::Release);
                port_gone(eid as u64);
                return ok;
            }
        }
        if !waited {
            break;
        }
    }
    // A peer thread may have finished realizing the mapping and cleared its pending slot before
    // we entered this handler. Allow a single retry for that completed mapping generation; a second
    // fault on the same page and generation is a genuine protection fault and returns false.
    retry_completed_remote(fault_addr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Tests share the process-global LocalMap and CompletedRemote tables; serialize them under default `cargo test`.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn maps_suffix_boundaries_and_holes() {
        let mut bytes = Vec::new();
        let mut ends = Vec::new();
        for i in 1..=350 {
            let lo = 0x100000000u64 + i * 8192;
            let hi = lo + 4096;
            bytes.extend_from_slice(
                format!("{lo:x}-{hi:x} r--p 00000000 00:00 0  /{}\n", "x".repeat(i as usize % 71)).as_bytes(),
            );
            ends.push((hi, bytes.len()));
        }
        let mut offset = 0;
        for (hi, next) in ends {
            for addr in [hi - 4097, hi - 4096, hi - 1] {
                assert_eq!(maps_suffix(&bytes, addr).len(), bytes.len() - offset);
            }
            assert_eq!(maps_suffix(&bytes, hi).len(), bytes.len() - next);
            offset = next;
        }
        assert_eq!(maps_suffix(&bytes, u64::MAX), b"");
        bytes.extend_from_slice(b"malformed\n");
        assert_eq!(maps_suffix(&bytes, u64::MAX), &bytes);
    }

    #[test]
    fn maps_line() {
        let l = b"7f0000000-7f0004000 rw-s 00002000 00:05 1234     /data/x/.ikernel-shm/mem-42";
        let (lo, hi, perms, off, rest) = parse_maps_line(l).unwrap();
        assert_eq!((lo, hi, off), (0x7f0000000, 0x7f0004000, 0x2000));
        assert_eq!(&perms[..4], b"rw-s");
        assert_eq!(trim_spaces(rest), b"/data/x/.ikernel-shm/mem-42");
        let mut mapped = [false; kEntries];
        note_mapped_line(l, &mut mapped);
        assert!(mapped[42]);
        let (_, _, _, _, rest) = parse_maps_line(b"1000-2000 r--p 00000000 00:00 0").unwrap();
        assert!(rest.is_empty());
    }

    #[test]
    fn local_map_split() {
        let _t = TEST_LOCK.lock().unwrap();
        reset_local();
        let mut lg = LocalGuard::new();
        assert!(lg.insert_slot_locked(lm(0x10000, 0x20000, 3, 0, PROT_READ, false, true, false)));
        lg.remove_overlap_locked(0x14000, 0x18000);
        assert_eq!(lg.used(), 2);
        let mut v: Vec<(u64, u64, u64)> = lg.maps().iter().map(|m| (m.lo, m.hi, m.file_off)).collect();
        v.sort();
        assert_eq!(v, vec![(0x10000, 0x14000, 0), (0x18000, 0x20000, 0x8000)]);
    }

    #[test]
    fn local_map_eviction_and_cow() {
        let _t = TEST_LOCK.lock().unwrap();
        reset_local();
        let mut lg = LocalGuard::new();
        // Fill all kLocalMaps slots: half shared (non-cow_ro), half cow_ro.
        for i in 0..kLocalMaps {
            let base = 0x100000 + (i as u64) * 0x10000;
            let is_cow = i >= kLocalMaps / 2;
            assert!(lg.insert_slot_locked(lm(
                base,
                base + 0x10000,
                (i + 1) as c_int,
                0,
                PROT_READ | PROT_WRITE,
                is_cow,
                !is_cow,
                is_cow,
            )));
        }
        assert_eq!(lg.used(), kLocalMaps);
        assert_eq!(g_cow_count.load(Ordering::Relaxed) as usize, kLocalMaps / 2);
        // Inserting one more evicts a non-cow_ro slot and keeps every cow_ro slot.
        assert!(lg.insert_slot_locked(lm(0x9000000, 0x9010000, 999, 0, PROT_READ | PROT_WRITE, true, false, true)));
        assert_eq!(lg.used(), kLocalMaps);
        assert_eq!(g_cow_count.load(Ordering::Relaxed) as usize, kLocalMaps / 2 + 1);
        drop(lg);

        // logical_prot restores PROT_WRITE on cow_ro slots, leaves others unchanged.
        assert_eq!(logical_prot(0x9004000, PROT_READ), PROT_READ | PROT_WRITE);
        assert_eq!(logical_prot(0x1000, PROT_READ), PROT_READ);
        // unwritten_copy returns the first byte in a cow_ro slot.
        assert_eq!(unwritten_copy(0x8ff0000, 0x9020000), 0x9000000);
        assert_eq!(unwritten_copy(0x9004000, 0x9008000), 0x9004000);
        assert_eq!(unwritten_copy(0x1000, 0x8000), 0x8000);
        // writable_cow_range covers adjacent cow_ro slots and rejects gaps.
        assert!(writable_cow_range(0x9000000, 0x9010000));
        assert!(!writable_cow_range(0x8ff0000, 0x9010000));
    }

    #[test]
    fn on_protect_splits_and_drops() {
        let _t = TEST_LOCK.lock().unwrap();
        reset_local();
        {
            let mut lg = LocalGuard::new();
            assert!(lg.insert_slot_locked(lm(0x20000, 0x50000, 7, 0x1000, PROT_READ | PROT_WRITE, true, false, true)));
        }
        // Partial read-only protect splits into 3 pieces, updating middle orig_prot to PROT_READ.
        on_protect(0x30000, 0x10000, PROT_READ);
        assert_eq!(logical_prot(0x24000, PROT_READ), PROT_READ | PROT_WRITE);
        assert_eq!(logical_prot(0x34000, PROT_READ), PROT_READ);
        assert_eq!(logical_prot(0x44000, PROT_READ), PROT_READ | PROT_WRITE);
        // Making the right piece writable drops its CoW tracking.
        on_protect(0x40000, 0x10000, PROT_READ | PROT_WRITE);
        assert_eq!(logical_prot(0x44000, PROT_READ), PROT_READ);
        // Making the left piece PROT_NONE drops its tracking too.
        on_protect(0x20000, 0x10000, PROT_NONE);
        assert_eq!(g_local_count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn completed_retry_and_split() {
        let _t = TEST_LOCK.lock().unwrap();
        reset_local();
        record_completed_remote(0x410000000, 0x410030000);
        assert!(retry_completed_remote(0x410004000));
        assert!(!retry_completed_remote(0x410004000));
        // Interior invalidate splits [0x410000000, 0x410030000) into [..10000) and [20000..30000).
        invalidate_completed_remote(0x410010000, 0x410020000);
        assert_eq!(g_completed_count.load(Ordering::Relaxed), 2);
        assert!(!retry_completed_remote(0x410014000));
        assert!(retry_completed_remote(0x410024000));
        invalidate_completed_remote(0x410000000, 0x410030000);
        assert_eq!(g_completed_count.load(Ordering::Relaxed), 0);
        assert!(!retry_completed_remote(0x410028000));
    }

    #[test]
    fn zero_refusal_rules() {
        let _t = TEST_LOCK.lock().unwrap();
        reset_local();
        let rw = PROT_READ | PROT_WRITE;
        assert_eq!(zero_refusal(0x10000, rw, false, b""), 0);
        assert_eq!(zero_refusal(0x10000, rw, false, b"   [anon:foo]"), 0);
        assert_eq!(zero_refusal(0x10000, rw, true, b" /dev/zero"), 0);
        assert_eq!(zero_refusal(0x10000, rw, true, b" /memfd:ikernel"), 0);
        assert_eq!(zero_refusal(0x10000, rw, true, b" /dmabuf"), 0);
        assert_eq!(zero_refusal(0x10000, rw, true, b" /data/local/tmp/.ikernel-shm/mem-5"), 0);
        assert_eq!(zero_refusal(0x10000, rw, true, b" /usr/lib/foo.dylib"), kKernProtectionFailure);
        assert_eq!(zero_refusal(0x10000, rw, false, b" /usr/lib/foo.dylib"), kKernNoAccess);
        assert_eq!(zero_refusal(0x10000, PROT_READ, false, b""), kKernProtectionFailure);
    }

    #[test]
    fn simultaneous_image_writers_retry_an_already_restored_snapshot_once() {
        let _t = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_local();
        // vImage applies eight rows per worker on the S24 Ultra's 1440-wide wallpaper.
        let band = 8 * 1440 * 4;
        let len = vm::round_up(4 * band);
        let rw = PROT_READ | PROT_WRITE;
        // SAFETY: create and then release only this test's private scratch mapping.
        let p =
            unsafe { libc::mmap(ptr::null_mut(), len as usize, rw, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0) };
        assert_ne!(p, libc::MAP_FAILED);
        let addr = p as u64;
        assert!(begin_cow_guard(addr, len, rw));
        // The kernel has already delivered write faults to both workers. Run the
        // second handler after the first has returned and removed the guard.
        assert!(on_write_fault(addr));
        assert!(writable_now(addr, len));
        assert!(!on_write_fault(addr));
        std::thread::scope(|s| {
            s.spawn(|| {
                assert!(on_write_fault(addr + band));
                assert!(!on_write_fault(addr + band));
            });
        });
        assert!(!on_write_fault(addr + len));
        // A syscall can make the range writable before a waiting worker runs too.
        assert!(begin_cow_guard(addr, len, rw));
        assert!(prepare_write(addr, 1));
        assert!(on_write_fault(addr + 2 * band));
        assert!(!on_write_fault(addr + 2 * band));
        // A fresh guest protection or unmap must invalidate the previous completion.
        on_protect(addr, len, PROT_READ);
        assert_eq!(mprotect(addr, len, PROT_READ), 0);
        std::thread::scope(|s| {
            s.spawn(|| assert!(!on_write_fault(addr + band)));
        });
        assert!(!writable_now(addr, len));
        assert_eq!(mprotect(addr, len, rw), 0);
        assert!(begin_cow_guard(addr, len, rw));
        assert!(on_write_fault(addr));
        on_unmap(addr, len);
        std::thread::scope(|s| {
            s.spawn(|| assert!(!on_write_fault(addr)));
        });
        // SAFETY: p is the private scratch mapping allocated above.
        unsafe { libc::munmap(p, len as usize) };
    }

    #[test]
    fn map_info_and_writable_now() {
        let _t = TEST_LOCK.lock().unwrap();
        reset_local();
        // Map 2 anonymous pages, verify map_info, writable_now, read_guest_bytes, and write_guest_bytes.
        let len = 2 * vm::kPage;
        // SAFETY: private anonymous mapping for this test, unmapped before returning.
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len as usize,
                PROT_READ | PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        let addr = p as u64;
        let mut mi = MapInfo::new();
        assert!(map_info(addr, &mut mi));
        assert!(mi.lo <= addr && addr + len <= mi.hi);
        assert_eq!(mi.prot & (PROT_READ | PROT_WRITE), PROT_READ | PROT_WRITE);
        assert!(!mi.shared);
        assert!(writable_now(addr, len));
        let src_data = [0x5au8; 64];
        assert_eq!(write_guest_bytes(addr, src_data.as_ptr().cast(), src_data.len() as u64), 0);
        let mut dst_data = [0u8; 64];
        assert_eq!(read_guest_bytes(dst_data.as_mut_ptr().cast(), addr, dst_data.len() as u64, |_, _| 1), 0);
        assert_eq!(dst_data, src_data);
        // Zero the pages and verify they read back as zeros.
        assert_eq!(zero(addr, len), 0);
        assert_eq!(read_guest_bytes(dst_data.as_mut_ptr().cast(), addr, dst_data.len() as u64, |_, _| 1), 0);
        assert_eq!(dst_data, [0u8; 64]);
        // Protect read-only and verify zero() returns kKernProtectionFailure.
        assert_eq!(mprotect(addr, len, PROT_READ), 0);
        assert!(!writable_now(addr, len));
        assert_eq!(zero(addr, len), kKernProtectionFailure);
        // SAFETY: the mapping made above.
        unsafe { libc::munmap(p, len as usize) };
    }

    #[test]
    fn ledger_of_tracks_entry_ledger() {
        let _shm_guard = shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _t = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        shm::init();
        init();
        assert_eq!(ledger_of(0), Ledger::kNone);
        assert_eq!(ledger_of(kEntries as u64), Ledger::kNone);
        assert_eq!(ledger_of(1), Ledger::kNone);
        {
            let _h = shm::Hold::new(table_lock());
            // SAFETY: g->lock held; entries[1..=3] are in bounds.
            unsafe {
                let tb = g_ptr();
                (*tb).entries[1] = Entry { used: true, ledger: Ledger::kNone, ..Default::default() };
                (*tb).entries[2] = Entry { used: true, ledger: Ledger::kTagged, ..Default::default() };
                (*tb).entries[3] = Entry { used: true, ledger: Ledger::kPurgeable, ..Default::default() };
            }
        }
        assert_eq!(ledger_of(1), Ledger::kNone);
        assert_eq!(ledger_of(2), Ledger::kTagged);
        assert_eq!(ledger_of(3), Ledger::kPurgeable);
        {
            let _h = shm::Hold::new(table_lock());
            // SAFETY: g->lock held; clear test entries.
            unsafe {
                let tb = g_ptr();
                (*tb).entries[1].used = false;
                (*tb).entries[2].used = false;
                (*tb).entries[3].used = false;
            }
        }
        assert_eq!(ledger_of(2), Ledger::kNone);
    }
}
