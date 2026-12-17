// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/vm.h, kernel/vm.cpp (G4). The guest's address space: the iOS user range, reserved in the host process at
//! start, at the addresses the guest knows. Guest pages are 16 KiB (iOS); the host may use 4 KiB.

use core::ffi::{c_int, c_ulonglong, c_void};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use crate::global::Global;
use crate::memobj;
use crate::shm;
use crate::sys::errno;

pub const kPage: u64 = 0x4000;
pub const VM_FLAGS_PURGABLE: u32 = 0x2;
pub const kGuestLo: u64 = 0x100000000; // 4 GiB: end of __PAGEZERO
                                       // WebKit needs a contiguous 32 GiB mmap for Gigacage. The fixed 34–50 GiB
                                       // reservation splits the address space below the commpages.
pub const kGuestHi: u64 = 0x1800000000; // 96 GiB
pub const kSharedRegionBase: u64 = 0x180000000;
pub const kCommpage: u64 = 0xFFFFFC000;
pub const kCommpageRo: u64 = 0xFFFFF4000;
pub const kNestingStart: u64 = 0xFC0000000;
pub const kNestingEnd: u64 = 0x1000000000;
// iOS user ranges (CONFIG_MAP_RANGES): allocations tagged with a heap VM tag
// (malloc's small/large/tiny/..., IOSurface, CoreGraphics, ...) go to the heap range;
// everything else to the default range. vm.malloc_ranges reports the holes.
pub const kDefaultRangeEnd: u64 = 0x400000000; // ~ARM64_MAX_OFFSET_DEVICE_LARGE
pub const kHeapRangeLo: u64 = 0x500000000; // 10 GiB data range, as XNU carves it
pub const kHeapRangeHi: u64 = 0x780000000;
pub const kAllocHint: u64 = 0x310000000; // default range, above the cache

#[inline]
pub fn round_up(v: u64) -> u64 {
    (v.wrapping_add(kPage - 1)) & !(kPage - 1)
}
#[inline]
pub fn round_down(v: u64) -> u64 {
    v & !(kPage - 1)
}
#[inline]
pub fn in_guest(a: u64) -> bool {
    (kGuestLo..kGuestHi).contains(&a)
}
#[inline]
pub fn range_in_guest(a: u64, len: u64) -> bool {
    a >= kGuestLo && a <= kGuestHi && len <= kGuestHi - a
}

/// Page-aligned [lo, hi).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Range {
    pub lo: u64,
    pub hi: u64,
}

// <linux/mman.h> values the libc crate does not export for every target.
const MAP_FIXED_NOREPLACE: c_int = 0x100000;
const MREMAP_MAYMOVE: c_int = 1;
const MREMAP_FIXED: c_int = 2;

const kPages: u64 = (kGuestHi - kGuestLo) / kPage;
const kWords: usize = (kPages / 64) as usize;
static g_bits: Global<[u64; kWords]> = Global::new([0; kWords]); // 1 = used
static g_lock: AtomicBool = AtomicBool::new(false);
static g_alloc_cur: AtomicU64 = AtomicU64::new(0); // next-fit page cursor for kAllocHint
static g_heap_cur: AtomicU64 = AtomicU64::new(0); // next-fit page cursor for kHeapRangeLo

const kMaxRoRanges: usize = 256;
static g_ro_ranges: Global<[Range; kMaxRoRanges]> = Global::new([Range { lo: 0, hi: 0 }; kMaxRoRanges]);
static g_nro_ranges: Global<usize> = Global::new(0);
static g_ro_lo: AtomicU64 = AtomicU64::new(0);
static g_ro_hi: AtomicU64 = AtomicU64::new(0);
static g_ro_dirty: AtomicBool = AtomicBool::new(false);

/// The allocator bitmap. Callers hold g_lock (Guard), or run where the C++ touches it without (reset, reserve_all).
#[inline]
fn bits() -> &'static mut [u64; kWords] {
    // SAFETY: as the C++ global: under g_lock, or single-threaded at start-up and exec.
    unsafe { &mut *g_bits.get() }
}

fn overlaps_ro_cache(addr: u64, len: u64) -> bool {
    // SAFETY: set at exec before guest threads run (set_ro_cache_ranges), read after.
    let n = unsafe { *g_nro_ranges.get() };
    if n == 0 || len == 0 {
        return false;
    }
    let end = addr + len;
    if end <= g_ro_lo.load(Ordering::Relaxed) || addr >= g_ro_hi.load(Ordering::Relaxed) {
        return false;
    }
    // SAFETY: as above.
    let r = unsafe { &*g_ro_ranges.get() };
    let mut lo = 0usize;
    let mut hi = n;
    while lo < hi {
        let mid = (lo + hi) >> 1;
        if r[mid].hi <= addr {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo < n && r[lo].lo < end
}

fn any_used(lo_addr: u64, hi_addr: u64) -> bool {
    if hi_addr <= lo_addr {
        return false;
    }
    let b = bits();
    let p = (lo_addr - kGuestLo) / kPage;
    let end = (hi_addr - kGuestLo) / kPage;
    let mut w = (p >> 6) as usize;
    let w_end = (end >> 6) as usize;
    if w == w_end {
        let mask = ((1u64 << (end - p)) - 1) << (p & 63);
        return (b[w] & mask) != 0;
    }
    if (p & 63) != 0 {
        if (b[w] & (!0u64 << (p & 63))) != 0 {
            return true;
        }
        w += 1;
    }
    while w < w_end {
        if b[w] != 0 {
            return true;
        }
        w += 1;
    }
    if (end & 63) != 0 && (b[w_end] & ((1u64 << (end & 63)) - 1)) != 0 {
        return true;
    }
    false
}

struct Guard;
impl Guard {
    fn new() -> Self {
        while g_lock.swap(true, Ordering::Acquire) {}
        Guard
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        g_lock.store(false, Ordering::Release);
    }
}

/// Returns the first used page index in [p, p + n), or u64::MAX if all n pages are free.
fn first_used_in_range(p: u64, n: u64) -> u64 {
    let b = bits();
    let end = p + n;
    let mut w = (p >> 6) as usize;
    let w_end = (end >> 6) as usize;
    if w == w_end {
        let mask = ((1u64 << n) - 1) << (p & 63);
        let v = b[w] & mask;
        return if v != 0 { ((w as u64) << 6) + v.trailing_zeros() as u64 } else { u64::MAX };
    }
    if (p & 63) != 0 {
        let mask = !0u64 << (p & 63);
        let v = b[w] & mask;
        if v != 0 {
            return ((w as u64) << 6) + v.trailing_zeros() as u64;
        }
        w += 1;
    }
    while w < w_end {
        if b[w] != 0 {
            return ((w as u64) << 6) + b[w].trailing_zeros() as u64;
        }
        w += 1;
    }
    if (end & 63) != 0 {
        let mask = (1u64 << (end & 63)) - 1;
        let v = b[w_end] & mask;
        if v != 0 {
            return ((w_end as u64) << 6) + v.trailing_zeros() as u64;
        }
    }
    u64::MAX
}

#[inline]
fn set_word(word: &mut u64, mask: u64, v: bool) {
    // Only written when it changes, so untouched bitmap pages stay shared with the parent after fork.
    if v {
        if (*word & mask) != mask {
            *word |= mask;
        }
    } else if (*word & mask) != 0 {
        *word &= !mask;
    }
}

fn set_range_bits(p: u64, n: u64, v: bool) {
    if n == 0 {
        return;
    }
    let b = bits();
    let end = p + n;
    let mut w = (p >> 6) as usize;
    let w_end = (end >> 6) as usize;
    if w == w_end {
        let mask = ((1u64 << (end - p)) - 1) << (p & 63);
        set_word(&mut b[w], mask, v);
        return;
    }
    if (p & 63) != 0 {
        let mask = !0u64 << (p & 63);
        set_word(&mut b[w], mask, v);
        w += 1;
    }
    let fill = if v { !0u64 } else { 0u64 };
    while w < w_end {
        if b[w] != fill {
            b[w] = fill;
        }
        w += 1;
    }
    if (end & 63) != 0 {
        let mask = (1u64 << (end & 63)) - 1;
        set_word(&mut b[w_end], mask, v);
    }
}

fn set_range(p: u64, n: u64, v: bool) {
    set_range_bits(p, n, v);
}

/// Clears allocator bits in [lo, hi) while leaving [kNestingStart, kNestingEnd) marked used,
/// keeping the nesting range's bitmap pages untouched and shared across forks.
fn clear_outside_nesting(lo: u64, hi: u64) {
    if lo < kNestingStart {
        let end = if hi < kNestingStart { hi } else { kNestingStart };
        set_range((lo - kGuestLo) / kPage, (end - lo) / kPage, false);
    }
    if hi > kNestingEnd {
        let start = if lo > kNestingEnd { lo } else { kNestingEnd };
        set_range((start - kGuestLo) / kPage, (hi - start) / kPage, false);
    }
}

fn map_none_fixed(addr: u64, len: u64) {
    // SAFETY: replaces guest range pages with a PROT_NONE reservation, as the C++ does.
    unsafe {
        libc::mmap(
            addr as *mut c_void,
            len as usize,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
            -1,
            0,
        );
    }
}

fn mremap_fixed(old: *mut c_void, old_len: usize, new_len: usize, flags: c_int, new_addr: *mut c_void) -> *mut c_void {
    // SAFETY: mremap(2) with MREMAP_FIXED, as the C++ calls it.
    unsafe { libc::syscall(libc::SYS_mremap, old, old_len, new_len, flags, new_addr) as *mut c_void }
}

/// Reserves the whole range PROT_NONE. Called once, before anything else maps.
pub fn reserve_all() {
    // SAFETY: reserves the fixed guest range; MAP_FIXED_NOREPLACE never replaces a host mapping.
    let r = unsafe {
        libc::mmap(
            kGuestLo as *mut c_void,
            (kGuestHi - kGuestLo) as usize,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | MAP_FIXED_NOREPLACE,
            -1,
            0,
        )
    };
    if r != kGuestLo as *mut c_void {
        fatal!(
            "cannot reserve the guest range %#llx..%#llx: %s",
            kGuestLo as c_ulonglong,
            kGuestHi as c_ulonglong,
            // SAFETY: strerror returns a static string.
            unsafe { libc::strerror(errno()) }
        );
    }
    // Keep the commpage nesting area out of the allocator.
    set_range((kNestingStart - kGuestLo) / kPage, (kNestingEnd - kNestingStart) / kPage, true);
}

/// Drops every guest mapping and starts over (exec).
pub fn reset() {
    memobj::reset_local();
    map_none_fixed(kGuestLo, kGuestHi - kGuestLo);
    // (Not memset: untouched pages of the map stay shared with the parent.)
    clear_outside_nesting(kGuestLo, kGuestHi);
    set_range((kNestingStart - kGuestLo) / kPage, (kNestingEnd - kNestingStart) / kPage, true);
    g_alloc_cur.store(0, Ordering::Relaxed);
    g_heap_cur.store(0, Ordering::Relaxed);
    g_lock.store(false, Ordering::Relaxed);
}

/// Drops every guest mapping except the sorted, non-overlapping `kept` ranges (inherited
/// read-only shared cache segments) and starts over.
pub fn reset_keeping(kept: &[Range]) {
    memobj::reset_local();
    let mut cur = kGuestLo;
    for k in kept {
        if k.lo > cur {
            if any_used(cur, k.lo) {
                map_none_fixed(cur, k.lo - cur);
            }
            clear_outside_nesting(cur, k.lo);
        }
        if k.hi > cur {
            cur = k.hi;
        }
    }
    if cur < kGuestHi {
        if any_used(cur, kGuestHi) {
            map_none_fixed(cur, kGuestHi - cur);
        }
        clear_outside_nesting(cur, kGuestHi);
    }
    g_alloc_cur.store(0, Ordering::Relaxed);
    g_heap_cur.store(0, Ordering::Relaxed);
    g_lock.store(false, Ordering::Relaxed);
    set_range((kNestingStart - kGuestLo) / kPage, (kNestingEnd - kNestingStart) / kPage, true);
    for k in kept {
        set_range((k.lo - kGuestLo) / kPage, (k.hi - k.lo) / kPage, true);
    }
}

/// Registers the immutable read-only shared cache ranges so any subsequent write/unmap
/// overlapping them forces a full remap on the next exec.
pub fn set_ro_cache_ranges(ranges: &[Range]) {
    let n = if ranges.len() > kMaxRoRanges { 0 } else { ranges.len() };
    // SAFETY: called at exec, before guest threads run.
    unsafe {
        *g_nro_ranges.get() = n;
        let r = &mut *g_ro_ranges.get();
        r[..n].copy_from_slice(&ranges[..n]);
        g_ro_lo.store(if n != 0 { r[0].lo } else { 0 }, Ordering::Relaxed);
        g_ro_hi.store(if n != 0 { r[n - 1].hi } else { 0 }, Ordering::Relaxed);
    }
    g_ro_dirty.store(false, Ordering::Relaxed);
}

pub fn note_ro_cache_write(addr: u64, len: u64) {
    if overlaps_ro_cache(addr, len) {
        g_ro_dirty.store(true, Ordering::Relaxed);
    }
}

pub fn ro_cache_dirty() -> bool {
    g_ro_dirty.load(Ordering::Relaxed)
}
pub fn clear_ro_cache_dirty() {
    g_ro_dirty.store(false, Ordering::Relaxed);
}

/// Marks [addr, addr+len) used or free in the allocator (no host mapping change).
pub fn mark(addr: u64, len: u64, v: bool) {
    let _g = Guard::new();
    let p = (addr - kGuestLo) / kPage;
    let n = round_up(len) / kPage;
    set_range(p, n, v);
    if !v {
        if g_alloc_cur.load(Ordering::Relaxed) == p + n {
            g_alloc_cur.store(p, Ordering::Relaxed);
        }
        if g_heap_cur.load(Ordering::Relaxed) == p + n {
            g_heap_cur.store(p, Ordering::Relaxed);
        }
    }
}

pub fn is_free(addr: u64, len: u64) -> bool {
    if !range_in_guest(addr, len) {
        return false;
    }
    let _g = Guard::new();
    let p = (addr - kGuestLo) / kPage;
    let n = round_up(len) / kPage;
    n == 0 || first_used_in_range(p, n) == u64::MAX
}

/// Finds a free, page-aligned range of len bytes at or above hint (first fit), marks it
/// used and returns it; 0 if none. align is a power of two >= kPage. (C++ defaults: hint
/// kAllocHint, align kPage.)
pub fn allocate(len: u64, hint: u64, align: u64) -> u64 {
    let n = round_up(len) / kPage;
    if n == 0 {
        return 0;
    }
    let step = align / kPage;
    let _g = Guard::new();
    let align_up = |p: u64| if step == 1 { p } else { p.div_ceil(step) * step };
    let search = |from: u64, to: u64| -> u64 {
        let b = bits();
        let mut p = align_up(from);
        while p + n <= to {
            let w = (p >> 6) as usize;
            let bit = p & 63;
            let rem = b[w] >> bit;
            if rem == (!0u64 >> bit) {
                let mut next_p = ((w as u64) + 1) << 6;
                while next_p + n <= to && b[(next_p >> 6) as usize] == !0u64 {
                    next_p += 64;
                }
                p = align_up(next_p);
                continue;
            }
            if (rem & 1) != 0 {
                let next_p = p + (!rem).trailing_zeros() as u64;
                p = align_up(next_p);
                continue;
            }
            let hit = first_used_in_range(p, n);
            if hit == u64::MAX {
                set_range(p, n, true);
                return kGuestLo + p * kPage;
            }
            p = align_up(hit + 1);
        }
        u64::MAX
    };
    let h = if hint < kGuestLo { 0 } else { (round_down(hint) - kGuestLo) / kPage };
    let top = kPages;
    let cur: Option<&AtomicU64> = if hint == kAllocHint {
        Some(&g_alloc_cur)
    } else if hint == kHeapRangeLo {
        Some(&g_heap_cur)
    } else {
        None
    };
    // Keep default-range allocations in [kAllocHint, kDefaultRangeEnd) before spilling above,
    // and heap-range allocations in [kHeapRangeLo, kHeapRangeHi) before spilling.
    let pref_hi = if hint == kAllocHint {
        (kDefaultRangeEnd - kGuestLo) / kPage
    } else if hint == kHeapRangeLo {
        (kHeapRangeHi - kGuestLo) / kPage
    } else {
        top
    };
    let mut r = match cur.map(|c| c.load(Ordering::Relaxed)) {
        Some(c) if c >= h && c < pref_hi => {
            let mut r = search(c, pref_hi);
            if r == u64::MAX && c > h {
                let wrap_hi = if c + n < pref_hi { c + n } else { pref_hi };
                r = search(h, wrap_hi);
            }
            r
        }
        _ => search(h, pref_hi),
    };
    if r == u64::MAX && pref_hi < top {
        r = search(pref_hi, top);
    }
    if r == u64::MAX && h != 0 {
        r = search(0, if h + n < top { h + n } else { top });
    }
    if r == u64::MAX {
        return 0;
    }
    if let Some(c) = cur {
        let end_p = (r - kGuestLo) / kPage + n;
        if end_p >= h && end_p <= pref_hi {
            c.store(end_p, Ordering::Relaxed);
        }
    }
    r
}

/// Returns a range to PROT_NONE reservation and marks it free.
pub fn release(addr: u64, len: u64) {
    let len = round_up(len);
    memobj::on_unmap(addr, len);
    note_ro_cache_write(addr, len);
    ilog!(kVm, "release %#llx+%#llx", addr as c_ulonglong, len as c_ulonglong);
    map_none_fixed(addr, len);
    mark(addr, len, false);
}

pub fn is_heap_tag(tag: u32) -> bool {
    matches!(tag, 2 | 3 | 4 | 7 | 9 | 12 | 13 | 42 | 43 | 45 | 51 | 53 | 70 | 88 | 89 | 100)
}

/// mach_vm_allocate / mach_vm_map of anonymous memory. *addr in/out; flags are VM_FLAGS_*
/// (ANYWHERE 0x1, PURGABLE 0x2, OVERWRITE 0x4000); mask is the alignment mask. Returns a kern_return_t.
pub fn map_anon(addr_io: &mut u64, size: u64, mask: u64, flags: u32, prot: c_int) -> c_int {
    let len = round_up(size);
    if len == 0 {
        return 4; // KERN_INVALID_ARGUMENT
    }
    let mut addr = *addr_io;
    let mut align = kPage;
    if mask >= kPage {
        align = mask + 1;
    }
    if (flags & 1) != 0 {
        // VM_FLAGS_ANYWHERE
        let heap = is_heap_tag(flags >> 24);
        let lo = if heap { kHeapRangeLo } else { kGuestLo };
        let hi = if heap { kHeapRangeHi } else { kDefaultRangeEnd };
        let hint = if addr >= lo && addr < hi {
            addr
        } else if heap {
            kHeapRangeLo
        } else {
            kAllocHint
        };
        addr = allocate(len, hint, align);
        if addr != 0 && (addr < lo || addr + len > hi) {
            // spilled out of its range
            mark(addr, len, false);
            addr = 0;
        }
        if addr == 0 {
            return 3; // KERN_NO_SPACE
        }
    } else if addr < kGuestLo || (addr & (kPage - 1)) != 0 {
        return 1; // KERN_INVALID_ADDRESS
    } else if !range_in_guest(addr, len) {
        return 3; // KERN_NO_SPACE (e.g. macOS libmalloc 40-bit fixed pointer-range probe)
    } else if (flags & 0x4000) == 0 && !is_free(addr, len) {
        return 3;
    }
    if (flags & 1) == 0 {
        note_ro_cache_write(addr, len);
    }
    memobj::on_unmap(addr, len);
    // SAFETY: maps anonymous memory over guest range pages the allocator gave or the caller named.
    let m = unsafe {
        libc::mmap(
            addr as *mut c_void,
            len as usize,
            prot,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    if m == libc::MAP_FAILED {
        return 3;
    }
    mark(addr, len, true);
    if flags & VM_FLAGS_PURGABLE != 0 {
        // VM_FLAGS_PURGABLE belongs to this allocation, not to an arbitrary
        // memory-entry request that might later mention the same address.
        memobj::note_purgeable_allocation(addr, len, prot);
    }
    *addr_io = addr;
    ilog!(kVm, "vm_map anon %#llx+%#llx flags %#x prot %d", addr as c_ulonglong, len as c_ulonglong, flags, prot);
    0
}

pub fn protect(a: u64, size: u64, prot: c_int) -> c_int {
    let addr = round_down(a);
    let len = round_up(a.wrapping_add(size).wrapping_sub(addr));
    if len == 0 {
        return 0;
    }
    if !range_in_guest(addr, len) {
        return 1;
    }
    if (prot & libc::PROT_WRITE) != 0 {
        note_ro_cache_write(addr, len);
    }
    memobj::on_protect(addr, len, prot);
    // SAFETY: a guest range.
    if unsafe { libc::mprotect(addr as *mut c_void, len as usize, prot) } == 0 {
        0
    } else {
        2 // KERN_PROTECTION_FAILURE
    }
}

pub fn deallocate(a: u64, size: u64) -> c_int {
    let addr = round_down(a);
    let len = round_up(a.wrapping_add(size).wrapping_sub(addr));
    if len != 0 && range_in_guest(addr, len) {
        release(addr, len);
    }
    0
}

/// __builtin___clear_cache on arm64: cleans the data cache to the point of unification and invalidates the
/// instruction cache over [beg, end), as compiler-rt's __clear_cache does.
#[cfg(target_arch = "aarch64")]
fn clear_cache(beg: u64, end: u64) {
    let ctr: u64;
    // SAFETY: CTR_EL0 is readable at EL0 on Linux; dc cvau / ic ivau on mapped user addresses.
    unsafe {
        core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack));
        let dline = 4u64 << ((ctr >> 16) & 15);
        let iline = 4u64 << (ctr & 15);
        if (ctr >> 28) & 1 == 0 {
            // CTR_EL0.IDC clear: clean the data cache.
            let mut a = beg & !(dline - 1);
            while a < end {
                core::arch::asm!("dc cvau, {}", in(reg) a, options(nostack));
                a += dline;
            }
        }
        core::arch::asm!("dsb ish", options(nostack));
        if (ctr >> 29) & 1 == 0 {
            // CTR_EL0.DIC clear: invalidate the instruction cache.
            let mut a = beg & !(iline - 1);
            while a < end {
                core::arch::asm!("ic ivau, {}", in(reg) a, options(nostack));
                a += iline;
            }
            core::arch::asm!("dsb ish", options(nostack));
        }
        core::arch::asm!("isb", options(nostack));
    }
}
#[cfg(not(target_arch = "aarch64"))]
fn clear_cache(_beg: u64, _end: u64) {}

/// Writes n bytes over executable guest code and leaves the pages readable and executable.
/// In place where the host lets a mapping be writable and executable at once; else the
/// pages become memory of the process's own with the same bytes, put there in one step
/// (other threads may be running in them). False if neither can be done.
pub fn write_code(addr: u64, bytes: *const c_void, n: usize) -> bool {
    let page = round_down(addr);
    let len = round_up(addr + n as u64) - page;
    memobj::prepare_write(page, len);
    note_ro_cache_write(page, len);
    let at = page as *mut c_void;
    // SAFETY: guest code pages; the copy is a fresh private mapping of len bytes.
    unsafe {
        if libc::mprotect(at, len as usize, libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC) == 0 {
            ptr::copy_nonoverlapping(bytes.cast::<u8>(), addr as *mut u8, n);
            libc::mprotect(at, len as usize, libc::PROT_READ | libc::PROT_EXEC);
        } else {
            let copy = libc::mmap(
                ptr::null_mut(),
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if copy == libc::MAP_FAILED {
                return false;
            }
            ptr::copy_nonoverlapping(at.cast::<u8>(), copy.cast::<u8>(), len as usize);
            ptr::copy_nonoverlapping(bytes.cast::<u8>(), copy.cast::<u8>().add((addr - page) as usize), n);
            if libc::mprotect(copy, len as usize, libc::PROT_READ | libc::PROT_EXEC) != 0
                || mremap_fixed(copy, len as usize, len as usize, MREMAP_MAYMOVE | MREMAP_FIXED, at) == libc::MAP_FAILED
            {
                libc::munmap(copy, len as usize);
                return false;
            }
        }
    }
    clear_cache(addr, addr + n as u64);
    true
}

// ---- memory mapped twice -------------------------------------------------------------------------

// The range whose writers make_shareable holds, and when it let them go: a write fault
// taken while it held may reach its handler after.
static g_share_lock: Mutex<()> = Mutex::new(()); // one make_shareable at a time
static g_held_lo: AtomicU64 = AtomicU64::new(0);
static g_held_hi: AtomicU64 = AtomicU64::new(0);
static g_holding: AtomicU32 = AtomicU32::new(0); // 1 while the range is held
static g_released_ns: AtomicI64 = AtomicI64::new(0);

fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: plain system call into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as i64 * 1000000000 + ts.tv_nsec as i64
}

/// Makes the private anonymous memory [addr, addr + len) memory that can be mapped a second
/// time (share_at): its bytes go into a memory file, which takes their place at the same
/// addresses with protection `prot`. Threads that write there meanwhile wait (their write
/// faults are held: write_held), so no write is lost. False if the host refuses.
pub fn make_shareable(addr: u64, len: u64, prot: c_int) -> bool {
    memobj::prepare_write(addr, len);
    note_ro_cache_write(addr, len);
    // SAFETY: memfd/ftruncate/pwrite/mmap/mprotect/close on a fresh fd and the caller's guest range.
    unsafe {
        let fd = libc::syscall(libc::SYS_memfd_create, c"ikernel-twice".as_ptr(), 1 /*MFD_CLOEXEC*/) as c_int;
        if fd < 0 {
            return false;
        }
        if libc::ftruncate(fd, len as libc::off_t) != 0 {
            libc::close(fd);
            return false;
        }
        let at = addr as *mut c_void;
        let _hold = g_share_lock.lock().unwrap_or_else(|e| e.into_inner());
        g_held_lo.store(addr, Ordering::SeqCst);
        g_held_hi.store(addr + len, Ordering::SeqCst);
        g_holding.store(1, Ordering::SeqCst);
        // Read-only while its bytes move, so they are the same in the file as in the memory it
        // replaces.
        libc::mprotect(at, len as usize, libc::PROT_READ);
        if libc::pwrite(fd, at, len as usize, 0) != len as isize {
            // Some of it cannot be read: page by page, and such a page stays zero.
            let mut o = 0u64;
            while o < len {
                let _ = libc::pwrite(fd, (addr + o) as *const c_void, kPage as usize, o as libc::off_t);
                o += kPage;
            }
        }
        let ok = libc::mmap(at, len as usize, prot, libc::MAP_SHARED | libc::MAP_FIXED, fd, 0) != libc::MAP_FAILED;
        if !ok {
            libc::mprotect(at, len as usize, prot);
        }
        libc::close(fd);
        g_released_ns.store(monotonic_ns(), Ordering::SeqCst);
        g_holding.store(0, Ordering::SeqCst);
        shm::futex_wake_all(&g_holding);
        ok
    }
}

/// Maps the shared memory at [src, src + len) (one host mapping) again at dst, over what is
/// there: the same pages at both. False if src is not shared memory.
pub fn share_at(src: u64, len: u64, dst: u64) -> bool {
    memobj::on_unmap(dst, len);
    note_ro_cache_write(dst, len);
    // An old size of 0 maps a shared mapping's pages again and leaves the mapping where it is.
    mremap_fixed(src as *mut c_void, 0, len as usize, MREMAP_MAYMOVE | MREMAP_FIXED, dst as *mut c_void)
        != libc::MAP_FAILED
}

/// In the fault handler: whether a write fault at `addr` is one make_shareable caused. It
/// returns once the memory is writable again, and the instruction is to be run again.
pub fn write_held(addr: u64) -> bool {
    if addr < g_held_lo.load(Ordering::SeqCst) || addr >= g_held_hi.load(Ordering::SeqCst) {
        return false;
    }
    while g_holding.load(Ordering::SeqCst) == 1 {
        shm::wait(&g_holding, 1, 100 * 1000000, None);
    }
    // One taken while the range was held; a fault there long after it is another matter.
    monotonic_ns() - g_released_ns.load(Ordering::SeqCst) < 2 * 1000000000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_tags() {
        assert!(is_heap_tag(2) && is_heap_tag(100) && !is_heap_tag(1) && !is_heap_tag(101));
    }

    #[test]
    fn bitmap_alloc_mark() {
        let a = allocate(3 * kPage, kHeapRangeLo, kPage);
        assert!(a >= kHeapRangeLo && a < kHeapRangeHi);
        assert!(!is_free(a, kPage));
        let b = allocate(kPage, kHeapRangeLo, 4 * kPage);
        assert_eq!(b & (4 * kPage - 1), 0);
        assert!(b >= a + 3 * kPage);
        mark(a, 3 * kPage, false);
        assert!(is_free(a, 3 * kPage));
        assert!(any_used(b, b + kPage));
        assert_eq!(first_used_in_range((b - kGuestLo) / kPage - 70, 140), (b - kGuestLo) / kPage);
        mark(b, kPage, false);
    }
}
