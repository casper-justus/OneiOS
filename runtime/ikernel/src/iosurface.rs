// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/iosurface.cpp, kernel/iosurface.h. G6 (docs/port-handoff/g6.md).
//!
//! IOSurface, as IOSurface.framework's client sees the kernel (IOSurfaceRootUserClient):
//! surfaces are files beside the guest root that every process maps by id, a table of them
//! sits in the shared arena. Each file starts with one page of state shared by all clients
//! (seed, use count, ...) followed by the pixels.
//!
//! With a GPU whose host has a surface RAM (kernel/gpu.h), a surface is a part of that one file
//! instead, laid out the same, so the GPU works on its pixels in place: the host's device keeps
//! its own copy of a surface it draws into, and a CPU's lock of the surface (the lock trap) is
//! where that copy reaches the pixels.
//!
//! Nothing here touches pixels: the frame path (hold, cpu_reads) only maps and hands out pages.

use core::ffi::{c_char, c_int, c_uint, c_ulonglong};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::collections::BTreeMap;

use crate::global::{cbuf, Global};
use crate::lock::{Hold, Lock};
use crate::mig::Kobj;
use crate::sys::errno;
use crate::{gpu, ipc, path, shm, vm};

/// struct Plane.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Plane {
    pub width: u64,
    pub height: u64,
    /// Start of the plane's allocation, including any extended pixels. None means it starts at offset.
    pub base: Option<u64>,
    pub offset: u64,
    pub bytes_per_row: u64,
    pub size: u64,
    pub bytes_per_element: u16,
    pub element_width: u8,
    pub element_height: u8,
}

impl Plane {
    fn backing_start(&self) -> u64 {
        self.base.unwrap_or(self.offset)
    }
}

/// struct Props: the creation properties that decide a surface's layout (0: derive it).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Props {
    pub width: u64,
    pub height: u64,
    pub bytes_per_row: u64,
    pub alloc_size: u64,
    /// Byte offset of the visible origin on a non-planar surface.
    pub offset: u64,
    pub pixel_format: u32,
    pub plane_count: u32,
    pub cache_mode: u32,
    pub bytes_per_element: u16,
    pub element_width: u8,
    pub element_height: u8,
    pub planes: [Plane; 4],
}

const kIOReturnBadArgument: i32 = 0xe00002c2_u32 as i32;
const kIOReturnNoMemory: i32 = 0xe00002bd_u32 as i32;
const kIOReturnNotFound: i32 = 0xe00002f0_u32 as i32;
const kIOReturnUnsupported: i32 = 0xe00002c7_u32 as i32;

const kMaxSurfaces: usize = 4096;
const kIdHashCap: usize = kMaxSurfaces * 2; // power of two; load factor <= 50%
const kIdHashMask: usize = kIdHashCap - 1;
const kStatePage: u64 = vm::kPage; // the shared state before the pixels
const kState2: u64 = 0x2000; // the second shared block (timestamps, ...)

// State every client reads through the pointer at reply + 8 (offsets from
// IOSurface.framework's accessors).
const kStRegistryId: u64 = 0x0;
const kStSeed: u64 = 0xc;
const kStUseCount: u64 = 0x18;
const kStDisplayable: u64 = 0x2d;
// IOSurfaceColorAndSpatialKeys (132 bytes) read directly from state_page + 0x34 by
// IOSurfaceClientGetBulkAttachments and updated/cleared via selector 27 / trap 9.
const kStBulkAttachments: u64 = 0x34;
const kBulkAttachmentsSize: usize = 132;
const kBulkSetStructMin: usize = 0x9c; // 156 bytes (iOS 27 sends 0xa0 = 160)
const kBulkSetSizeOff: usize = 0x88; // u64 payload size (<= 132)
const kBulkSetMaskOff: usize = 0x90; // u64 dirty bitmask
const kBulkSetIdOff: usize = 0x98; // u32 IOSurfaceID

// (offset, len) inside IOSurfaceColorAndSpatialKeys for dirty_mask bit 0..=21, matching
// IOSurface.framework _getDirtyMask (iOS 27.2.1 24B156). Bit 14 (offset 100) carries
// CAMetalLayer.premultiplied = NO; bits 6..7 (offsets 59..60) carry color primaries / transfer.
const kBulkAttachmentFields: [(usize, usize); 22] = [
    (0, 32),   // bit 0  (0x000001)
    (32, 16),  // bit 1  (0x000002)
    (48, 8),   // bit 2  (0x000004)
    (56, 1),   // bit 3  (0x000008)
    (57, 1),   // bit 4  (0x000010)
    (58, 1),   // bit 5  (0x000020)
    (59, 1),   // bit 6  (0x000040): color primaries
    (60, 1),   // bit 7  (0x000080): transfer function
    (61, 1),   // bit 8  (0x000100)
    (62, 1),   // bit 9  (0x000200)
    (63, 1),   // bit 10 (0x000400)
    (64, 24),  // bit 11 (0x000800)
    (88, 4),   // bit 12 (0x001000)
    (92, 8),   // bit 13 (0x002000)
    (100, 1),  // bit 14 (0x004000): non-premultiplied alpha
    (104, 8),  // bit 15 (0x008000)
    (112, 4),  // bit 16 (0x010000)
    (101, 1),  // bit 17 (0x020000)
    (102, 1),  // bit 18 (0x040000)
    (116, 12), // bit 19 (0x080000)
    (128, 2),  // bit 20 (0x100000)
    (130, 2),  // bit 21 (0x200000)
];
// ikernel's own word at the state page's end, which no client reads: nonzero once the GPU was
// asked to work on the surface in place, so its CPU locks go to the GPU's host.
const kStOnGpu: u64 = kStatePage - 8;

#[repr(C)]
#[derive(Clone, Copy)]
struct Surface {
    used: bool,
    id: u32,
    refs: i32, // client references in all processes (and one per port made for it)
    p: Props,
    // In the surface RAM: its state page and pixels are the `ram_len` bytes from `ram_at`.
    in_ram: bool,
    // No longer a surface (find passes it by): its part of the surface RAM is not given out
    // again until the GPU's host uses it no more.
    dying: bool,
    on_gpu: bool, // the GPU was asked to work on it in place
    ram_at: u64,
    ram_len: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct RamHole {
    start: u64,
    len: u64,
}

#[repr(C)]
struct TableData {
    next_id: u32,
    free_inited: bool,
    free_head: i32,
    ram_holes_len: u32,
    ram_total: u64,
    // O(1) open-addressed id -> (slot + 1) hash table with backward-shift deletion (0 = empty).
    // Covers both live and dying slots so find() and drop_global() never linearly scan ~1.1 MiB.
    id_hash: [u16; kIdHashCap],
    next_free: [i32; kMaxSurfaces],
    // Sorted, coalesced free extents in the shared surface RAM (lowest-address first-fit).
    ram_holes: [RamHole; kMaxSurfaces + 1],
    s: [Surface; kMaxSurfaces],
}

#[repr(C)]
struct Table {
    lock: shm::Lock,
    data: TableData,
}

static g: Global<*mut Table> = Global::new(core::ptr::null_mut());

fn table() -> &'static mut Table {
    // SAFETY: init() made it before the first fork; its fields are used under its shared lock, as in the C++.
    unsafe { &mut **g.get() }
}

// This process's mappings (g_local_lock: its threads make and drop them at the same time,
// the one that shows the display's swaps among them). Kept in a BTreeMap for O(log n) lookup
// when backboardd/SpringBoard hold hundreds of surfaces, and never locked across mmap/vm::release.
#[derive(Clone, Copy, Default)]
struct Local {
    id: u32,
    addr: u64,
    len: u64,
    refs: c_int,
    in_ram: bool,
    ram_at: u64,
}

/// `std::mutex g_local_lock`, which a fork's child constructs again.
static g_local_lock: Global<Lock> = Global::new(Lock::new());
static g_local: Global<BTreeMap<u32, Local>> = Global::new(BTreeMap::new());

fn local_hold() -> Hold<'static> {
    // SAFETY: the lock is only replaced in reset/reset_after_fork, with one thread.
    Hold::new(unsafe { &*g_local_lock.get() })
}

/// The mappings; only under g_local_lock.
fn locals() -> &'static mut BTreeMap<u32, Local> {
    // SAFETY: the caller holds g_local_lock (or is the only thread).
    unsafe { &mut *g_local.get() }
}

fn file_of(id: u32, out: &mut [u8]) {
    // SAFETY: a NUL-terminated format and C arguments, into out's bytes.
    unsafe {
        libc::snprintf(out.as_mut_ptr().cast(), out.len(), c"%s/ios-%u".as_ptr(), path::shm_dir().as_ptr(), id);
    }
}

#[inline]
fn id_hash_bucket(id: u32) -> usize {
    (id.wrapping_mul(0x9e37_79b1) >> 19) as usize & kIdHashMask
}

fn table_ensure_free_list(t: &mut TableData) {
    if t.free_inited {
        return;
    }
    t.free_head = -1;
    for i in (0..kMaxSurfaces).rev() {
        if !t.s[i].used {
            t.next_free[i] = t.free_head;
            t.free_head = i as i32;
        } else {
            t.next_free[i] = -1;
        }
    }
    t.free_inited = true;
}

fn hash_insert(t: &mut TableData, id: u32, slot: usize) {
    let mut idx = id_hash_bucket(id);
    loop {
        if t.id_hash[idx] == 0 {
            t.id_hash[idx] = (slot + 1) as u16;
            return;
        }
        idx = (idx + 1) & kIdHashMask;
    }
}

fn hash_find_slot(t: &TableData, id: u32) -> Option<usize> {
    let mut idx = id_hash_bucket(id);
    loop {
        let e = t.id_hash[idx];
        if e == 0 {
            return None;
        }
        let slot = (e - 1) as usize;
        if t.s[slot].used && t.s[slot].id == id {
            return Some(slot);
        }
        idx = (idx + 1) & kIdHashMask;
    }
}

fn hash_remove(t: &mut TableData, id: u32, slot: usize) {
    let mut idx = id_hash_bucket(id);
    loop {
        let e = t.id_hash[idx];
        if e == 0 {
            return;
        }
        if (e - 1) as usize == slot {
            break;
        }
        idx = (idx + 1) & kIdHashMask;
    }
    let mut hole = idx;
    let mut cur = (hole + 1) & kIdHashMask;
    loop {
        let e = t.id_hash[cur];
        if e == 0 {
            t.id_hash[hole] = 0;
            return;
        }
        let cur_slot = (e - 1) as usize;
        let nat = id_hash_bucket(t.s[cur_slot].id);
        if (hole.wrapping_sub(nat) & kIdHashMask) < (cur.wrapping_sub(nat) & kIdHashMask) {
            t.id_hash[hole] = e;
            hole = cur;
        }
        cur = (cur + 1) & kIdHashMask;
    }
}

fn table_alloc_slot(t: &mut TableData) -> Option<usize> {
    table_ensure_free_list(t);
    if t.free_head < 0 {
        return None;
    }
    let slot = t.free_head as usize;
    t.free_head = t.next_free[slot];
    t.next_free[slot] = -1;
    Some(slot)
}

fn table_free_slot(t: &mut TableData, slot: usize) {
    table_ensure_free_list(t);
    let id = t.s[slot].id;
    hash_remove(t, id, slot);
    t.s[slot].used = false;
    t.s[slot].dying = false;
    t.next_free[slot] = t.free_head;
    t.free_head = slot as i32;
}

fn find_slot(t: &TableData, id: u32) -> Option<usize> {
    let slot = hash_find_slot(t, id)?;
    if t.s[slot].used && !t.s[slot].dying && t.s[slot].id == id {
        Some(slot)
    } else {
        None
    }
}

fn find(t: &mut TableData, id: u32) -> Option<&mut Surface> {
    let slot = find_slot(t, id)?;
    Some(&mut t.s[slot])
}

/// Rebuilds the sorted free-extent list from active `in_ram` surfaces when `ram_total` is first
/// observed (or changes in tests). Runs once per session under normal operation.
fn ram_rebuild(t: &mut TableData, size: u64) {
    t.ram_total = size;
    t.ram_holes_len = 0;
    if size == 0 {
        return;
    }
    let mut taken: Vec<(u64, u64)> = Vec::new();
    for s in t.s.iter() {
        if s.used && s.in_ram && s.ram_len != 0 {
            taken.push((s.ram_at, s.ram_len));
        }
    }
    taken.sort_unstable();
    let mut from: u64 = 0;
    for &(start, bytes) in &taken {
        if start > from {
            let hole_end = start.min(size);
            if hole_end > from && (t.ram_holes_len as usize) < t.ram_holes.len() {
                t.ram_holes[t.ram_holes_len as usize] = RamHole { start: from, len: hole_end - from };
                t.ram_holes_len += 1;
            }
        }
        let end = start.saturating_add(bytes);
        if end > from {
            from = end;
        }
    }
    if from < size && (t.ram_holes_len as usize) < t.ram_holes.len() {
        t.ram_holes[t.ram_holes_len as usize] = RamHole { start: from, len: size - from };
        t.ram_holes_len += 1;
    }
}

/// Room for `len` bytes in the surface RAM of `size` bytes (t.lock held): lowest-address first-fit
/// from the compact sorted free-extent list (no full-table scan or per-create sort).
fn ram_take(t: &mut TableData, len: u64, size: u64, at: &mut u64) -> bool {
    if len == 0 || size == 0 {
        return false;
    }
    if t.ram_total != size {
        ram_rebuild(t, size);
    }
    let n = t.ram_holes_len as usize;
    for i in 0..n {
        if t.ram_holes[i].len >= len {
            *at = t.ram_holes[i].start;
            if t.ram_holes[i].len == len {
                t.ram_holes.copy_within(i + 1..n, i);
                t.ram_holes_len -= 1;
            } else {
                t.ram_holes[i].start += len;
                t.ram_holes[i].len -= len;
            }
            return true;
        }
    }
    false
}

/// Returns `[start, start + len)` to the sorted free-extent list and coalesces adjacent holes.
fn ram_give(t: &mut TableData, start: u64, len: u64) {
    if len == 0 || t.ram_total == 0 || start > t.ram_total || len > t.ram_total - start {
        return;
    }
    let n = t.ram_holes_len as usize;
    let pos = t.ram_holes[..n].partition_point(|h| h.start < start);
    let merge_left = pos > 0 && t.ram_holes[pos - 1].start + t.ram_holes[pos - 1].len == start;
    let merge_right = pos < n && start + len == t.ram_holes[pos].start;
    match (merge_left, merge_right) {
        (true, true) => {
            t.ram_holes[pos - 1].len += len + t.ram_holes[pos].len;
            t.ram_holes.copy_within(pos + 1..n, pos);
            t.ram_holes_len -= 1;
        }
        (true, false) => {
            t.ram_holes[pos - 1].len += len;
        }
        (false, true) => {
            t.ram_holes[pos].start = start;
            t.ram_holes[pos].len += len;
        }
        (false, false) => {
            if n < t.ram_holes.len() {
                t.ram_holes.copy_within(pos..n, pos + 1);
                t.ram_holes[pos] = RamHole { start, len };
                t.ram_holes_len += 1;
            }
        }
    }
}

// This process's mapping of surface id, as it is now.
fn local(id: u32, out: &mut Local) -> bool {
    let _hold = local_hold();
    if let Some(&l) = locals().get(&id) {
        *out = l;
        return true;
    }
    false
}

fn align(v: u64, a: u64) -> u64 {
    v.wrapping_add(a - 1) / a * a
}

// IOSurface's own alignment of the rows and plane offsets it works out.
const kRowAlign: u64 = 64;

// IOSurface reports dimensions in pixels, even when one element stores a tile. A stride left out
// is the row's bytes rounded up to `row_align`. `bytes_known`: the element's bytes are the
// creator's or its format's, not a guess. `extent` is what full rows of the stride take, which a
// size the creator gave may stop short of.
#[allow(clippy::too_many_arguments)]
fn layout_rows(
    width: u64,
    height: u64,
    ew: u64,
    eh: u64,
    bytes: u64,
    row_align: u64,
    bytes_known: bool,
    lead: u64,
    stride: &mut u64,
    size: &mut u64,
    extent: &mut u64,
) -> bool {
    let columns = width / ew + (width % ew != 0) as u64;
    let rows = height / eh + (height % eh != 0) as u64;
    let mut row_bytes = match columns.checked_mul(bytes) {
        Some(v) => v,
        None => return false,
    };
    if *stride == 0 {
        if row_bytes > u64::MAX - (row_align - 1) {
            return false;
        }
        *stride = align(row_bytes, row_align);
    } else if !bytes_known {
        // A row's elements of a guessed size say nothing of the creator's stride: hold it to full rows.
        row_bytes = *stride;
    } else if rows != 0 && *stride < row_bytes {
        return false;
    }
    *extent = match rows.checked_mul(*stride) {
        Some(v) => v,
        None => return false,
    };
    if *size == 0 {
        let Some(length) = lead.checked_add(*extent) else { return false };
        *size = length;
        return true;
    }
    // A caller may size the buffer to the last row's elements without trailing stride padding
    // (e.g. (rows - 1) * stride + row_bytes, or row_bytes for a single row).
    let min_extent = if rows != 0 { (rows - 1) * *stride + row_bytes } else { 0 };
    lead <= *size && min_extent <= *size - lead
}

// layout() with the strides and plane offsets it derives aligned to `row_align`.
fn layout_at(p: &mut Props, row_align: u64) -> bool {
    if p.pixel_format == 0 && p.bytes_per_element == 0 && p.plane_count == 0 && p.alloc_size == 0 {
        p.pixel_format = 0x42475241; // BGRA
    }
    if p.element_width == 0 {
        p.element_width = 1;
    }
    if p.element_height == 0 {
        p.element_height = 1;
    }
    let ten_bit = matches!(&p.pixel_format.to_be_bytes(), b"x420" | b"xf20");
    let biplanar = ten_bit || matches!(&p.pixel_format.to_be_bytes(), b"420v" | b"420f");
    if biplanar && p.plane_count == 0 {
        p.plane_count = 2;
        p.planes[0] = Plane {
            width: p.width,
            height: p.height,
            bytes_per_element: if ten_bit { 2 } else { 1 },
            ..Default::default()
        };
        p.planes[1] = Plane {
            width: p.width.div_ceil(2),
            height: p.height.div_ceil(2),
            bytes_per_element: if ten_bit { 4 } else { 2 },
            ..Default::default()
        };
    }
    if p.plane_count > 4 || (ten_bit && p.plane_count != 2) {
        return false;
    }
    // The bytes full rows of every plane take: the GPU's copy of a surface (the Metal bundle's
    // upload and write-back) moves each plane's rows at their stride, the last one's padding too.
    let mut backed: u64 = 0;
    if p.plane_count != 0 {
        p.offset = 0; // planar surfaces define an offset per plane
        let mut at: u64 = 0;
        for i in 0..p.plane_count as usize {
            let pl = &mut p.planes[i];
            if pl.element_width == 0 {
                pl.element_width = 1;
            }
            if pl.element_height == 0 {
                pl.element_height = 1;
            }
            if ten_bit {
                let (width, height, bytes) =
                    if i == 0 { (p.width, p.height, 2) } else { (p.width.div_ceil(2), p.height.div_ceil(2), 4) };
                if pl.width != width
                    || pl.height != height
                    || width == 0
                    || height == 0
                    || pl.element_width != 1
                    || pl.element_height != 1
                    || (pl.bytes_per_element != 0 && pl.bytes_per_element != bytes)
                {
                    return false;
                }
                pl.bytes_per_element = bytes;
            }
            let bytes_known = pl.bytes_per_element != 0;
            if pl.bytes_per_element == 0 {
                pl.bytes_per_element = 1;
            }
            if pl.base.is_none() && pl.offset == 0 && i != 0 {
                pl.offset = align(at, row_align);
            }
            let base = pl.backing_start();
            let Some(lead) = pl.offset.checked_sub(base) else { return false };
            let mut extent: u64 = 0;
            if !layout_rows(
                pl.width,
                pl.height,
                pl.element_width as u64,
                pl.element_height as u64,
                pl.bytes_per_element as u64,
                row_align,
                bytes_known,
                lead,
                &mut pl.bytes_per_row,
                &mut pl.size,
                &mut extent,
            ) {
                return false;
            }
            if base > (1u64 << 31) || pl.size > (1u64 << 31) - base {
                return false;
            }
            if pl.offset > (1u64 << 31) || extent > (1u64 << 31) - pl.offset {
                return false;
            }
            at = at.max(base + pl.size);
            backed = backed.max(pl.offset + extent);
        }
        if p.alloc_size == 0 {
            p.alloc_size = at;
        }
        if p.alloc_size < at {
            return false;
        }
        if p.bytes_per_row == 0 {
            p.bytes_per_row = p.planes[0].bytes_per_row;
        }
        if p.bytes_per_element == 0 {
            p.bytes_per_element = p.planes[0].bytes_per_element;
        }
    } else {
        let mut bytes_known = true;
        if p.bytes_per_element == 0 {
            p.bytes_per_element = match p.pixel_format {
                0x4c303038 | 0x41303038 => 1,              // L008 A008
                0x4c303068 | 0x4c303136 | 0x32433038 => 2, // L00h L016 2C08
                0x32433066 | 0x52476841 => 8,              // 2C0f RGhA
                0x52476641 => 16,                          // RGfA
                0x42475241 | 0x52474241 | 0x77333072 => 4, // BGRA RGBA w30r
                _ => {
                    bytes_known = false;
                    4
                }
            };
        }
        if !layout_rows(
            p.width,
            p.height,
            p.element_width as u64,
            p.element_height as u64,
            p.bytes_per_element as u64,
            row_align,
            bytes_known,
            p.offset,
            &mut p.bytes_per_row,
            &mut p.alloc_size,
            &mut backed,
        ) {
            return false;
        }
        if p.offset > (1u64 << 31) || backed > (1u64 << 31) - p.offset {
            return false;
        }
        backed += p.offset;
    }
    // A size the creator gave that stops short of the last row's padding is backed to the end of
    // that padding, so that no copy of whole rows passes the surface's memory.
    if p.alloc_size != 0 && p.alloc_size < backed {
        p.alloc_size = backed;
    }
    if p.alloc_size == 0 {
        p.alloc_size = vm::kPage;
    }
    if p.alloc_size > (1u64 << 31) {
        return false;
    }
    p.alloc_size = vm::round_up(p.alloc_size);
    true
}

// Whether two of the planes laid out share bytes.
fn planes_overlap(p: &Props) -> bool {
    for i in 0..p.plane_count as usize {
        for j in (i + 1)..p.plane_count as usize {
            let a = &p.planes[i];
            let b = &p.planes[j];
            let start_a = a.backing_start();
            let start_b = b.backing_start();
            if a.size != 0 && b.size != 0 && start_a < start_b + b.size && start_b < start_a + a.size {
                return true;
            }
        }
    }
    false
}

// PhotosPosterProvider and WebKit can give up if creation fails. Advertise the actual
// linear backing to both producer and consumer (iDroid #1050). No pixel conversion.
fn linear_format(format: u32) -> Option<u32> {
    Some(match &format.to_be_bytes() {
        b"&BGA" => u32::from_be_bytes(*b"BGRA"),
        b"&RhA" => u32::from_be_bytes(*b"RGhA"),
        b"&w3r" => u32::from_be_bytes(*b"w30r"),
        b"&b38" => u32::from_be_bytes(*b"b3a8"),
        b"&8f0" => u32::from_be_bytes(*b"420f"),
        b"&8v0" => u32::from_be_bytes(*b"420v"),
        _ => return None,
    })
}

fn linearize_lossless(p: &mut Props) -> bool {
    let Some(pixel_format) = linear_format(p.pixel_format) else { return false };
    let alpha = pixel_format == u32::from_be_bytes(*b"b3a8");
    let nv12 = matches!(&pixel_format.to_be_bytes(), b"420f" | b"420v");
    if p.plane_count != 0 && p.plane_count != if alpha || nv12 { 2 } else { 1 } {
        return false;
    }
    let mut width = p.width;
    let mut height = p.height;
    for (i, plane) in p.planes[..p.plane_count as usize].iter().enumerate() {
        // The interleaved CbCr plane contains half as many samples along each axis.
        // Its dimensions cannot be used to infer the full size for odd extents.
        if nv12 && i == 1 {
            if (plane.width != 0 && plane.width != width.div_ceil(2))
                || (plane.height != 0 && plane.height != height.div_ceil(2))
            {
                return false;
            }
            continue;
        }
        if width == 0 {
            width = plane.width;
        }
        if height == 0 {
            height = plane.height;
        }
        if (plane.width != 0 && plane.width != width) || (plane.height != 0 && plane.height != height) {
            return false;
        }
    }
    if width == 0 || height == 0 || p.alloc_size > 1 << 31 {
        return false;
    }
    // Drop the compressed estimate, tile strides and offsets. layout_rows checks the
    // new linear extent, including host alignment, before any backing is allocated.
    // With no plane overrides layout_at builds both NV12 planes exactly as for 420f/v.
    *p = Props { width, height, pixel_format, cache_mode: p.cache_mode, ..Default::default() };
    if alpha {
        p.plane_count = 2;
        p.planes[0] = Plane { width, height, bytes_per_element: 4, ..Default::default() };
        p.planes[1] = Plane { width, height, bytes_per_element: 1, ..Default::default() };
    }
    true
}

/// Fills in what the creator left out, the way IOSurface derives it. Where the GPU's host takes
/// linear images in place only at rows wider than IOSurface's 64 bytes (gpu::surface_row_alignment),
/// the strides and plane offsets left out are aligned to that, so that the GPU can work on the
/// surface's own pages. A layout the wider rows no longer fit (a size the creator gave, or a plane
/// at an offset it gave) is laid out at 64 bytes, as it was without a host: the GPU then works on a
/// copy of the surface, and no surface that a 64-byte layout takes is refused.
pub fn layout(p: &mut Props) -> bool {
    if p.pixel_format >> 24 == b'&' as u32 && !linearize_lossless(p) {
        return false;
    }
    let host = gpu::surface_row_alignment() as u64;
    if host > kRowAlign {
        let mut wide = *p;
        if layout_at(&mut wide, host) && !planes_overlap(&wide) {
            *p = wide;
            return true;
        }
    }
    layout_at(p, kRowAlign) && !planes_overlap(p)
}

fn strerror_now() -> *const c_char {
    // SAFETY: strerror returns a static string.
    unsafe { libc::strerror(errno()) }
}

// Maps surface id here (or adds a reference to its mapping): its own file, or with `in_ram`
// its part of the surface RAM from `ram_at`. Heavy syscalls (open/ftruncate/vm::allocate/mmap)
// execute outside g_local_lock so display hold/unhold and IOSurface traps never stall behind them.
fn attach(id: u32, alloc_size: u64, create: bool, out: &mut Local, in_ram: bool, ram_at: u64) -> bool {
    {
        let _hold = local_hold();
        if let Some(l) = locals().get_mut(&id) {
            l.refs += 1;
            *out = *l;
            return true;
        }
    }
    let mut f = [0u8; path::kMax + 64];
    let len = kStatePage + alloc_size;
    let mut fd: c_int = -1;
    let mut ram_size: u64 = 0;
    if in_ram {
        if !gpu::surface_ram(&mut fd, &mut ram_size) || ram_at > ram_size || len > ram_size - ram_at {
            logf!(
                "ikernel: IOSurface %u: no surface RAM here for its %llu bytes at %#llx",
                id as c_uint,
                len as c_ulonglong,
                ram_at as c_ulonglong
            );
            return false;
        }
    } else {
        file_of(id, &mut f);
        // SAFETY: plain syscalls on NUL-terminated paths.
        let failed = unsafe {
            if create {
                libc::mkdir(path::shm_dir().as_ptr(), 0o777);
            }
            fd = libc::open(
                f.as_ptr().cast(),
                if create {
                    libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC
                } else {
                    libc::O_RDWR | libc::O_CLOEXEC
                },
                0o600 as c_uint,
            );
            fd < 0 || (create && libc::ftruncate(fd, len as libc::off_t) != 0)
        };
        if failed {
            logf!("ikernel: IOSurface %u: %s: %s", id as c_uint, f.as_ptr() as *const c_char, strerror_now());
            if fd >= 0 {
                // SAFETY: our own descriptor.
                unsafe { libc::close(fd) };
            }
            return false;
        }
    }
    let addr = vm::allocate(len, vm::kHeapRangeLo, vm::kPage);
    // SAFETY: MAP_FIXED over the range vm::allocate just reserved for this mapping.
    let r = if addr != 0 {
        unsafe {
            libc::mmap(
                addr as *mut libc::c_void,
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_FIXED,
                fd,
                (if in_ram { ram_at } else { 0 }) as libc::off_t,
            )
        }
    } else {
        libc::MAP_FAILED
    };
    if !in_ram {
        // SAFETY: our own descriptor (the surface RAM's file is the process's, kept).
        unsafe { libc::close(fd) };
    }
    if r == libc::MAP_FAILED {
        if addr != 0 {
            vm::release(addr, len);
        }
        return false;
    }
    let new_local = Local { id, addr, len, refs: 1, in_ram, ram_at };
    let duplicate = {
        let _hold = local_hold();
        if let Some(existing) = locals().get_mut(&id) {
            existing.refs += 1;
            *out = *existing;
            true
        } else {
            locals().insert(id, new_local);
            *out = new_local;
            false
        }
    };
    if duplicate {
        // Another thread in this process mapped the same id concurrently: release our spare VA outside g_local_lock.
        vm::release(addr, len);
    }
    true
}

fn detach(id: u32) {
    let release = {
        let _hold = local_hold();
        let map = locals();
        let Some(entry) = map.get_mut(&id) else {
            return;
        };
        entry.refs -= 1;
        if entry.refs > 0 {
            return;
        }
        let l = map.remove(&id).unwrap();
        (l.addr, l.len)
    };
    // Release VA / PROT_NONE outside g_local_lock so concurrent swaps and traps never block on TLB shootdown.
    vm::release(release.0, release.1);
}

fn punch_surface_hole(fd: c_int, ram_at: u64, ram_len: u64) {
    // Retry on EINTR so signal delivery never leaves stale state-page words or pixels behind.
    let rc = loop {
        // SAFETY: punching a hole inside this dead surface's own range in the surface RAM file.
        let r = unsafe {
            libc::fallocate(
                fd,
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                ram_at as libc::off_t,
                ram_len as libc::off_t,
            )
        };
        if r == 0 || errno() != libc::EINTR {
            break r;
        }
    };
    if rc != 0 {
        // Fallback when PUNCH_HOLE is unsupported: zero the state page so kStOnGpu/kStUseCount/kStSeed never leak.
        let zeros = [0u8; 4096];
        let mut off = 0usize;
        while off < kStatePage as usize {
            let chunk = (kStatePage as usize - off).min(zeros.len());
            // SAFETY: pwrite from valid local zero buffer into the dead surface's state page.
            let w = unsafe { libc::pwrite(fd, zeros.as_ptr().cast(), chunk, (ram_at + off as u64) as libc::off_t) };
            if w <= 0 {
                if w < 0 && errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            off += w as usize;
        }
    }
}

fn drop_global(id: u32) {
    let mut gone = false;
    let mut in_ram = false;
    let mut on_gpu = false;
    let mut ram_at: u64 = 0;
    let mut ram_len: u64 = 0;
    {
        let t = table();
        let _h = shm::Hold::new(&t.lock);
        if let Some(slot) = find_slot(&t.data, id) {
            let s = &mut t.data.s[slot];
            s.refs -= 1;
            if s.refs <= 0 {
                gone = true;
                in_ram = s.in_ram;
                on_gpu = s.on_gpu;
                ram_at = s.ram_at;
                ram_len = s.ram_len;
                if in_ram {
                    s.dying = true; // its part of the surface RAM stays its own for now
                } else {
                    table_free_slot(&mut t.data, slot);
                }
            }
        }
    }
    if !gone {
        return;
    }
    if !in_ram {
        let mut f = [0u8; path::kMax + 64];
        file_of(id, &mut f);
        // SAFETY: a NUL-terminated path.
        unsafe { libc::unlink(f.as_ptr().cast()) };
        return;
    }
    // The GPU's host writes its copy of a surface to the pixels as it lets go of them, after the
    // surface's last holder has: the part is given out again only once it has.
    if on_gpu && !gpu::surface_gone(id) {
        logf!(
            "ikernel: IOSurface %u is gone and the GPU's host still uses its pixels: their %llu bytes stay unused",
            id as c_uint,
            ram_len as c_ulonglong
        );
        return;
    }
    // Its memory back to the system, and zeros for the surface that takes the part next.
    let mut fd: c_int = -1;
    let mut ram_size: u64 = 0;
    if gpu::surface_ram(&mut fd, &mut ram_size) {
        punch_surface_hole(fd, ram_at, ram_len);
    }
    let t = table();
    let _h = shm::Hold::new(&t.lock);
    if let Some(slot) = hash_find_slot(&t.data, id) {
        if t.data.s[slot].used && t.data.s[slot].dying && t.data.s[slot].id == id {
            ram_give(&mut t.data, ram_at, ram_len);
            table_free_slot(&mut t.data, slot);
        }
    }
}

// The create/lookup reply ("lock result"): 0x88 bytes, then one 0x98-byte record per
// plane (at least one).
fn reply(p: &Props, id: u32, l: &Local, out: &mut Vec<u8>) {
    let n = if p.plane_count != 0 { p.plane_count } else { 1 };
    out.clear();
    out.resize(0x88 + n as usize * 0x98, 0);
    let b = out.as_mut_slice();
    fn u64_(b: &mut [u8], off: usize, v: u64) {
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
    fn u32_(b: &mut [u8], off: usize, v: u32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn u16_(b: &mut [u8], off: usize, v: u16) {
        b[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    u64_(b, 0x00, l.addr + kStatePage);
    u64_(b, 0x08, l.addr);
    u64_(b, 0x10, l.addr + kState2);
    u32_(b, 0x18, id);
    u64_(b, 0x20, p.alloc_size);
    u64_(b, 0x28, p.width);
    u64_(b, 0x30, p.height);
    u64_(b, 0x38, p.bytes_per_row);
    u64_(b, 0x40, p.offset);
    u32_(b, 0x48, p.pixel_format);
    u32_(b, 0x58, p.plane_count);
    u16_(b, 0x60, p.bytes_per_element);
    b[0x62] = p.element_width;
    b[0x63] = p.element_height;
    u32_(b, 0x64, p.cache_mode);
    u64_(b, 0x78, 0x100001000u64 + id as u64); // trace id
    for i in 0..p.plane_count as usize {
        let o = 0x88 + i * 0x98;
        let pl = &p.planes[i];
        u64_(b, o, pl.width);
        u64_(b, o + 0x08, pl.height);
        u64_(b, o + 0x10, pl.backing_start());
        u64_(b, o + 0x18, pl.offset);
        u64_(b, o + 0x20, pl.bytes_per_row);
        u64_(b, o + 0x28, pl.size);
        u16_(b, o + 0x30, pl.bytes_per_element);
        b[o + 0x32] = pl.element_width;
        b[o + 0x33] = pl.element_height;
    }
}

fn word(l: &Local, off: u64) -> &'static AtomicU32 {
    // SAFETY: off is inside the state page of a live mapping of this process.
    unsafe { &*((l.addr + off) as *const AtomicU32) }
}

fn apply_bulk_attachments(base: u64, src: Option<&[u8]>, size: usize, mask: u64) {
    // Serialize concurrent cross-process masked updates on the shared state page when the shm
    // table is initialized (unit tests may exercise synthetic state pages without shm::init).
    // SAFETY: g is set once before fork; reading the pointer is sound.
    let _h = unsafe { (!(*g.get()).is_null()).then(|| shm::Hold::new(&table().lock)) };
    // SAFETY: base + kStBulkAttachments..+kBulkAttachmentsSize lies inside the caller's live
    // 4 KiB state page, and every (off, len) entry satisfies off + len <= kBulkAttachmentsSize.
    unsafe {
        let dst = (base + kStBulkAttachments) as *mut u8;
        for (bit, &(off, len)) in kBulkAttachmentFields.iter().enumerate() {
            if (mask & (1u64 << bit)) == 0 {
                continue;
            }
            if let Some(bytes) = src {
                if off + len <= size && off + len <= bytes.len() {
                    core::ptr::copy_nonoverlapping(bytes.as_ptr().add(off), dst.add(off), len);
                }
            } else {
                core::ptr::write_bytes(dst.add(off), 0, len);
            }
        }
    }
    core::sync::atomic::fence(Ordering::Release);
}

fn lookup(id: u32, out: &mut Vec<u8>) -> i32 {
    let p;
    let in_ram;
    let ram_at;
    {
        let t = table();
        let _h = shm::Hold::new(&t.lock);
        let Some(s) = find(&mut t.data, id) else { return kIOReturnNotFound };
        s.refs += 1;
        p = s.p;
        in_ram = s.in_ram;
        ram_at = s.ram_at;
    }
    let mut l = Local::default();
    if !attach(id, p.alloc_size, false, &mut l, in_ram, ram_at) {
        drop_global(id);
        return kIOReturnNoMemory;
    }
    reply(&p, id, &l, out);
    0
}

pub fn port_gone(id: u32) {
    drop_global(id);
}

/// Creates the shared table (first process, before any fork).
pub fn init() {
    // SAFETY: start-up, one thread.
    unsafe {
        if (*g.get()).is_null() {
            *g.get() = shm::make::<Table>(1);
        }
    }
    let t = table();
    t.data.next_id = 1;
    table_ensure_free_list(&mut t.data);
}

// How many refused creates this process has logged: allocation failures, and the compressed
// formats WebKit is expected to retry as linear, each with a limit of its own. A new process
// (fork, spawn, exec) starts again at 0.
static g_fails_logged: AtomicU32 = AtomicU32::new(0);
static g_fallbacks_logged: AtomicU32 = AtomicU32::new(0);

/// Forgets this process's mappings (exec: the address space is gone).
pub fn reset() {
    // SAFETY: exec: one thread.
    unsafe {
        g_local_lock.get().write(Lock::new());
    }
    locals().clear();
    g_fails_logged.store(0, Ordering::Relaxed);
    g_fallbacks_logged.store(0, Ordering::Relaxed);
}

/// In a fork's child: a lock a thread of the parent's held is not held here.
pub fn reset_after_fork() {
    // Held, perhaps, by a thread of the parent's that is not here.
    // SAFETY: the child has one thread.
    unsafe {
        g_local_lock.get().write(Lock::new());
    }
    g_fails_logged.store(0, Ordering::Relaxed);
    g_fallbacks_logged.store(0, Ordering::Relaxed);
}

// A surface that could not be made: a picture that stays blank (a wallpaper, a widget, a
// folder icon) often starts as one. Said without --log, with the program and what was asked:
// at most 32 failures and 4 expected fallbacks in a process, so the fallbacks never use up
// the failures' room.
fn create_failed(why: &core::ffi::CStr, p: &Props, ret: i32, fallback: bool) {
    let limit: u32 = if fallback { 4 } else { 32 };
    let n = if fallback { &g_fallbacks_logged } else { &g_fails_logged }.fetch_add(1, Ordering::Relaxed) + 1;
    if n > limit {
        return;
    }
    // SAFETY: g_exe_path is set at exec, before the program's threads.
    let exe = cbuf(unsafe { &*crate::g_exe_path.get() });
    let exe_b = exe.to_bytes_with_nul();
    let base = match exe_b.iter().rposition(|&c| c == b'/') {
        Some(i) => exe_b[i + 1..].as_ptr(),
        None => exe_b.as_ptr(),
    };
    let mut fmt = [
        (p.pixel_format >> 24) as u8,
        (p.pixel_format >> 16) as u8,
        (p.pixel_format >> 8) as u8,
        p.pixel_format as u8,
        0,
    ];
    for c in fmt.iter_mut() {
        if *c != 0 && (*c < 0x20 || *c > 0x7e) {
            *c = b'?';
        }
    }
    let tail: &core::ffi::CStr = if n == limit { c" (no more of these from this process)" } else { c"" };
    logf!(
        "ikernel: %s: IOSurface create refused (%s): %llux%llu fmt %#x '%s' planes %u bpr %llu bpe %u size %#llx: %#x%s",
        base as *const c_char,
        why.as_ptr(),
        p.width as c_ulonglong,
        p.height as c_ulonglong,
        p.pixel_format as c_uint,
        fmt.as_ptr() as *const c_char,
        p.plane_count as c_uint,
        p.bytes_per_row as c_ulonglong,
        p.bytes_per_element as c_uint,
        p.alloc_size as c_ulonglong,
        ret as u32 as c_uint,
        tail.as_ptr()
    );
}

/// A user-client method (io_connect_method on IOSurfaceRoot). props is set for selector 0.
/// Returns an IOReturn; struct_out is resized to the bytes produced.
pub fn method(
    selector: u32,
    in_: &[u64],
    struct_in: &[u8],
    props: Option<&Props>,
    out: &mut Vec<u64>,
    struct_out: &mut Vec<u8>,
) -> i32 {
    match selector {
        0 => {
            // create(parent id; serialized properties) -> lock result
            let Some(props) = props else { return kIOReturnBadArgument };
            if props.pixel_format >> 24 == b'&' as u32 && linear_format(props.pixel_format).is_none() {
                create_failed(c"compressed format, retried linear", props, kIOReturnUnsupported, true);
                return kIOReturnUnsupported;
            }
            let mut p = *props;
            if !layout(&mut p) {
                create_failed(c"no layout", props, kIOReturnBadArgument, false);
                return kIOReturnBadArgument;
            }
            let mut id: u32 = 0;
            // In the surface RAM where the GPU's host has one with room; a file of its own otherwise.
            let mut ram_fd: c_int = -1;
            let mut ram_size: u64 = 0;
            let mut ram_at: u64 = 0;
            let ram_len = kStatePage + p.alloc_size;
            let mut in_ram = gpu::surface_ram(&mut ram_fd, &mut ram_size);
            {
                let t = table();
                let _h = shm::Hold::new(&t.lock);
                if let Some(slot) = table_alloc_slot(&mut t.data) {
                    in_ram = in_ram && ram_take(&mut t.data, ram_len, ram_size, &mut ram_at);
                    id = t.data.next_id;
                    t.data.next_id = t.data.next_id.wrapping_add(1);
                    if t.data.next_id == 0 {
                        t.data.next_id = 1;
                    }
                    t.data.s[slot] =
                        Surface { used: true, id, refs: 1, p, in_ram, dying: false, on_gpu: false, ram_at, ram_len };
                    hash_insert(&mut t.data, id, slot);
                }
            }
            if id == 0 {
                create_failed(c"surface table full", &p, kIOReturnNoMemory, false);
                return kIOReturnNoMemory;
            }
            let mut l = Local::default();
            if !attach(id, p.alloc_size, true, &mut l, in_ram, ram_at) {
                drop_global(id);
                create_failed(c"cannot map its memory", &p, kIOReturnNoMemory, false);
                return kIOReturnNoMemory;
            }
            let rid: u64 = 0x100001000u64 + id as u64;
            // SAFETY: the state page of the mapping just made. Explicitly reset use-count and on-gpu
            // before publishing seed=1 so reused RAM ranges can never carry stale state across launches.
            unsafe {
                core::ptr::write_unaligned((l.addr + kStRegistryId) as *mut u64, rid);
                (*((l.addr + kStUseCount) as *const AtomicU64)).store(0, Ordering::Release);
                word(&l, kStOnGpu).store(0, Ordering::Release);
                (*((l.addr + kStDisplayable) as *const AtomicU8)).store(1, Ordering::Release);
                core::ptr::write_bytes((l.addr + kStBulkAttachments) as *mut u8, 0, kBulkAttachmentsSize);
            }
            word(&l, kStSeed).store(1, Ordering::SeqCst);
            reply(&p, id, &l, struct_out);
            ilog!(
                kMissing,
                "IOSurface create id %u %llux%llu fmt %#x planes %u size %#llx at %#llx",
                id as c_uint,
                p.width as c_ulonglong,
                p.height as c_ulonglong,
                p.pixel_format as c_uint,
                p.plane_count as c_uint,
                p.alloc_size as c_ulonglong,
                l.addr as c_ulonglong
            );
            0
        }
        4 => {
            // lookup(id) -> lock result
            if in_.is_empty() {
                return kIOReturnBadArgument;
            }
            lookup(in_[0] as u32, struct_out)
        }
        13 => {
            // limits: offset/row alignment masks, max bytes per row, width, height; version 1 at 0x22
            struct_out.clear();
            struct_out.resize(40, 0);
            // The alignment masks of plane offsets and row strides, as layout() works them out: 64 bytes,
            // or the GPU host's linear images' alignment where it is more (gpu::surface_row_alignment),
            // as reims-vgpu's guest kext updates IOSurfaceRoot's limits with it.
            let mask = gpu::surface_row_alignment() - 1;
            struct_out[0..4].copy_from_slice(&mask.to_le_bytes());
            struct_out[4..8].copy_from_slice(&mask.to_le_bytes());
            let v: [u64; 3] = [16384 * 16, 16384, 16384];
            for (i, x) in v.iter().enumerate() {
                struct_out[8 + i * 8..16 + i * 8].copy_from_slice(&x.to_le_bytes());
            }
            struct_out[0x22..0x24].copy_from_slice(&1u16.to_le_bytes());
            0
        }
        34 => {
            // lookup from a mach port(name) -> lock result
            if in_.is_empty() {
                return kIOReturnBadArgument;
            }
            let mut id: u64 = 0;
            if ipc::kobject_of(in_[0] as u32, Some(&mut id)) != Kobj::kIoSurface {
                return kIOReturnBadArgument;
            }
            lookup(id as u32, struct_out)
        }
        35 => {
            // create a mach port(id, options) -> name
            if in_.is_empty() {
                return kIOReturnBadArgument;
            }
            {
                let t = table();
                let _h = shm::Hold::new(&t.lock);
                let Some(s) = find(&mut t.data, in_[0] as u32) else { return kIOReturnNotFound };
                s.refs += 1; // held until the last send right goes away
            }
            if out.is_empty() {
                out.resize(1, 0);
            }
            out[0] = ipc::kobject_port(Kobj::kIoSurface, in_[0]) as u64;
            0
        }
        27 => {
            // IOSurfaceClientSetBulkAttachments: masked write into state_page + 0x34 (132 bytes).
            if struct_in.len() < kBulkSetStructMin {
                return kIOReturnBadArgument;
            }
            let size = u64::from_le_bytes(struct_in[kBulkSetSizeOff..kBulkSetSizeOff + 8].try_into().unwrap()) as usize;
            let mask = u64::from_le_bytes(struct_in[kBulkSetMaskOff..kBulkSetMaskOff + 8].try_into().unwrap());
            let id = u32::from_le_bytes(struct_in[kBulkSetIdOff..kBulkSetIdOff + 4].try_into().unwrap());
            if size > kBulkAttachmentsSize {
                return kIOReturnBadArgument;
            }
            let mut l = Local::default();
            if !local(id, &mut l) {
                return kIOReturnNotFound;
            }
            apply_bulk_attachments(l.addr, Some(&struct_in[..size]), size, mask);
            0
        }
        // Properties and bookkeeping the kernel only stores: values, attachments, purgeable
        // state, ownership, timestamps, accelerator binding, notifications.
        5 | 9 | 11 | 12 | 17 | 18 | 19 | 20 | 21 | 22 | 24 | 31 | 33 | 43 | 44 | 50 | 52 | 54 => 0,
        _ => kIOReturnUnsupported,
    }
}

/// iokit_user_client_trap on IOSurfaceRoot: index and its arguments. Returns an IOReturn.
pub fn trap(index: u32, p: &[u64]) -> u64 {
    let id = p[0] as u32;
    let not_found = kIOReturnNotFound as u32 as u64;
    match index {
        0 | 1 => {
            // increment / decrement the global use count (id, category)
            let mut l = Local::default();
            if !local(id, &mut l) {
                return not_found;
            }
            // SAFETY: the state page of this process's mapping.
            let n = unsafe { &*((l.addr + kStUseCount) as *const AtomicU64) };
            if index == 0 {
                n.fetch_add(1, Ordering::SeqCst);
            } else {
                // Saturating atomic decrement: concurrent decrements across SpringBoard/backboardd
                // must never underflow kStUseCount to u64::MAX (which makes IOSurfaceIsInUse stuck true).
                let mut cur = n.load(Ordering::SeqCst);
                while cur != 0 {
                    match n.compare_exchange_weak(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst) {
                        Ok(_) => break,
                        Err(next) => cur = next,
                    }
                }
            }
            0
        }
        2 | 3 => {
            // lock / unlock (id, options, seed*): writers change the seed
            let mut l = Local::default();
            if !local(id, &mut l) {
                return not_found;
            }
            let read_only = p[1] & 1 != 0;
            // A surface the GPU works on in place:
            // - on Lock (index == 2): wait for pending GPU writes and download into surface RAM so
            //   the CPU sees what the GPU drew;
            // - on writable Unlock (index == 3 && !read_only): fence CPU pixel writes and notify
            //   the GPU host BEFORE bumping kStSeed so both mid-lock GPU samples and surfaces
            //   imported onto the GPU during a CPU write (e.g. Widget -> App handoff) re-upload
            //   the completed CPU pixels cleanly instead of showing blank/torn frames.
            if index == 3 && !read_only {
                core::sync::atomic::fence(Ordering::SeqCst);
            }
            if (index == 2 || !read_only) && word(&l, kStOnGpu).load(Ordering::SeqCst) != 0 {
                let status = gpu::surface_lock(id, read_only);
                if status != 0 {
                    // A failed download or outstanding writer cannot publish a CPU generation.
                    return status as u32 as u64;
                }
            }
            let seed = if index == 3 && !read_only {
                word(&l, kStSeed).fetch_add(1, Ordering::SeqCst) + 1
            } else {
                word(&l, kStSeed).load(Ordering::SeqCst)
            };
            if p[2] != 0 {
                // SAFETY: the guest's seed pointer, as the C++ writes it (memcpy of 4 bytes).
                unsafe { core::ptr::write_unaligned(p[2] as *mut u32, seed) };
            }
            0
        }
        4 => {
            // The client's end (id), which IOSurfaceClientRelease calls at its last reference,
            // before trap 5: it lets go of no reference. Counted as one, a lookup that another
            // thread made meanwhile lost its mapping at the trap 5 that followed.
            let mut l = Local::default();
            if local(id, &mut l) {
                0
            } else {
                not_found
            }
        }
        5 => {
            // Lets go of one reference (id): the one a create or a lookup gave. The framework
            // keeps one client a surface in a process, and calls this for each lookup that found
            // the client it already had, and once more as that client ends.
            let mut l = Local::default();
            if !local(id, &mut l) {
                return not_found;
            }
            detach(id);
            drop_global(id);
            0
        }
        8 => 0, // remove bridged values
        9 => {
            // IOSurfaceClientRemoveBulkAttachments(id, mask): masked zero in state_page + 0x34.
            if p.len() < 2 {
                return kIOReturnBadArgument as u32 as u64;
            }
            let mut l = Local::default();
            if !local(id, &mut l) {
                return not_found;
            }
            apply_bulk_attachments(l.addr, None, kBulkAttachmentsSize, p[1]);
            0
        }
        _ => {
            ilog!(kMissing, "IOSurface trap %u", index as c_uint);
            kIOReturnUnsupported as u32 as u64
        }
    }
}

/// For the framebuffer: takes a reference to the surface (as the display does to the
/// buffer it shows) and gives its layout and its pixels in this process, which stay mapped
/// until unhold. False if there is no such surface.
pub fn hold(id: u32, layout_out: &mut Props, base: &mut *mut libc::c_void) -> bool {
    hold_inner(id, layout_out, base, None)
}

/// Snapshot only the final swap's explicit RGB signal. Never infer a transfer
/// from video planes, a YCbCr matrix, XR bias or floating point storage.
fn rgb_transfer(p: &Props, primaries: u8, transfer: u8) -> u32 {
    if p.plane_count != 0
        || p.offset != 0
        || primaries != 9
        || !matches!((&p.pixel_format.to_be_bytes(), p.bytes_per_element), (b"l10r", 4) | (b"RGhA", 8))
    {
        return 0;
    }
    match transfer {
        16 => 2,
        18 => 4,
        _ => 0,
    }
}

pub fn hold_swap(id: u32, layout_out: &mut Props, base: &mut *mut libc::c_void, transfer: &mut u32) -> bool {
    hold_inner(id, layout_out, base, Some(transfer))
}

fn hold_inner(id: u32, layout_out: &mut Props, base: &mut *mut libc::c_void, transfer: Option<&mut u32>) -> bool {
    let p;
    let in_ram;
    let ram_at;
    {
        let t = table();
        let _h = shm::Hold::new(&t.lock);
        let Some(s) = find(&mut t.data, id) else { return false };
        p = s.p;
        s.refs += 1;
        in_ram = s.in_ram;
        ram_at = s.ram_at;
    }
    let mut l = Local::default();
    if !attach(id, p.alloc_size, false, &mut l, in_ram, ram_at) {
        drop_global(id);
        return false;
    }
    if let Some(out) = transfer.filter(|_| matches!(&p.pixel_format.to_be_bytes(), b"l10r" | b"RGhA")) {
        let _guard = shm::Hold::new(&table().lock);
        // SAFETY: attach pinned the state page. Selector 27 and trap 9 use this
        // same lock for masked writes, so both bytes belong to the same snapshot.
        let keys = (l.addr + kStBulkAttachments) as *const u8;
        *out = unsafe { rgb_transfer(&p, keys.add(59).read(), keys.add(60).read()) };
    }
    *layout_out = p;
    *base = (l.addr + kStatePage) as *mut libc::c_void;
    true
}

pub fn unhold(id: u32) {
    detach(id);
    drop_global(id);
}

/// For the GPU (the bundle's ask for a surface's block in place): where the pixels of surface
/// `id`, which this process maps at `base` and asks `length` bytes of, lie in the surface RAM,
/// as whole pages. False for a surface that lies in none, or is not that. The surface's CPU
/// locks go to the GPU's host from here on.
pub fn pages_for_gpu(id: u32, base: u64, length: u64, at: &mut u64, pages_length: &mut u64) -> bool {
    let mut l = Local::default();
    if !local(id, &mut l) || !l.in_ram || base != l.addr + kStatePage || length > l.len - kStatePage {
        return false;
    }
    {
        let t = table();
        let _h = shm::Hold::new(&t.lock);
        match find(&mut t.data, id) {
            Some(s) if s.in_ram => s.on_gpu = true,
            _ => return false,
        }
    }
    word(&l, kStOnGpu).store(1, Ordering::SeqCst);
    *at = l.ram_at + kStatePage;
    *pages_length = l.len - kStatePage;
    true
}

/// Before this process reads the pixels of surface `id` without a lock of the client's (the
/// panel link's scan of the front buffer): they hold what the GPU drew.
pub fn cpu_reads(id: u32) -> bool {
    let mut l = Local::default();
    local(id, &mut l) && (word(&l, kStOnGpu).load(Ordering::Acquire) == 0 || gpu::surface_lock(id, true) == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_tile_layouts() {
        let _guard = TEST_ROWS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for (source, target, width, height, bytes, estimate, alignment, stride) in [
            (*b"&BGA", *b"BGRA", 1088, 1984, 4, 0x85cf40, 64, 4352),
            (*b"&RhA", *b"RGhA", 576, 2048, 8, 0x910040, 64, 4608),
            (*b"&w3r", *b"w30r", 1536, 1536, 4, 9584640, 64, 6144),
            (*b"&w3r", *b"w30r", 1488, 2266, 4, 0xd25d28, 64, 5952),
            (*b"&w3r", *b"w30r", 1488, 2266, 4, 0xd25d28, 256, 6144),
        ] {
            gpu::set_surface_row_alignment_for_test(alignment);
            let mut p = Props {
                pixel_format: u32::from_be_bytes(source),
                plane_count: 1,
                alloc_size: estimate,
                bytes_per_row: width * 64,
                cache_mode: 3,
                ..Default::default()
            };
            p.planes[0] = Plane {
                width,
                height,
                bytes_per_row: width * 64,
                size: estimate,
                bytes_per_element: bytes * 256,
                element_width: 16,
                element_height: 16,
                offset: 0,
                ..Default::default()
            };
            assert!(layout(&mut p));
            assert_eq!(p.pixel_format.to_be_bytes(), target);
            assert_eq!((p.width, p.height, p.plane_count, p.cache_mode), (width, height, 0, 3));
            assert_eq!((p.element_width, p.element_height, p.bytes_per_element), (1, 1, bytes));
            assert_eq!((p.bytes_per_row, p.alloc_size), (stride, vm::round_up(stride * height)));
        }
        gpu::set_surface_row_alignment_for_test(64);
        let mut p = Props {
            width: 1170,
            height: 2097,
            pixel_format: u32::from_be_bytes(*b"&b38"),
            alloc_size: 0xc6e608,
            ..Default::default()
        };
        let mut tiled = p;
        tiled.plane_count = 2;
        tiled.planes[0] = Plane {
            width: 1170,
            height: 2097,
            size: 10264576,
            bytes_per_element: 1024,
            element_width: 16,
            element_height: 16,
            ..Default::default()
        };
        tiled.planes[1] = Plane { offset: 10264576, size: 2762752, bytes_per_element: 256, ..tiled.planes[0] };
        assert!(layout(&mut p) && layout(&mut tiled));
        assert_eq!(p, tiled);
        assert_eq!(p.pixel_format.to_be_bytes(), *b"b3a8");
        assert_eq!(p.plane_count, 2);
        assert_eq!((p.planes[0].bytes_per_row, p.planes[1].bytes_per_row), (4736, 1216));
        assert_eq!(p.planes[1].offset, 4736 * 2097);
        assert_eq!(p.alloc_size, vm::round_up((4736 + 1216) * 2097));
    }

    #[test]
    fn lossless_springboard_snapshots_reuse_linear_nv12_layout() {
        let _guard = TEST_ROWS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for (source, target) in [(*b"&8f0", *b"420f"), (*b"&8v0", *b"420v")] {
            for alignment in [64, 256] {
                gpu::set_surface_row_alignment_for_test(alignment);
                for (w, h) in [(1440u64, 3120u64), (1171, 2097)] {
                    let mut original = Props {
                        width: w,
                        height: h,
                        pixel_format: u32::from_be_bytes(source),
                        cache_mode: 3,
                        alloc_size: 0x6c8bc0,
                        ..Default::default()
                    };
                    let mut linear = Props { pixel_format: u32::from_be_bytes(target), alloc_size: 0, ..original };
                    assert!(layout(&mut linear));
                    let mut tiled = original;
                    tiled.plane_count = 2;
                    tiled.planes[0] = Plane {
                        width: w,
                        height: h,
                        bytes_per_element: 256,
                        element_width: 16,
                        element_height: 16,
                        size: w * h,
                        ..Default::default()
                    };
                    tiled.planes[1] = Plane {
                        width: w.div_ceil(2),
                        height: h.div_ceil(2),
                        bytes_per_element: 512,
                        offset: w * h,
                        ..tiled.planes[0]
                    };
                    let mut derived = Props { width: 0, height: 0, ..tiled };
                    for p in [&mut original, &mut tiled, &mut derived] {
                        assert!(layout(p));
                        assert_eq!(*p, linear);
                        assert_eq!(p.planes[1].bytes_per_element, 2);
                        assert_eq!(p.planes[1].width, w.div_ceil(2));
                        assert_eq!(p.planes[1].height, h.div_ceil(2));
                        assert!(p.planes[1].offset >= p.planes[0].size);
                        assert!(p.alloc_size >= p.planes[1].offset + p.planes[1].size);
                    }
                    let mut bad = Props { pixel_format: u32::from_be_bytes(source), ..linear };
                    bad.planes[1].width = w;
                    assert!(!layout(&mut bad));
                    bad.planes[1].width = w.div_ceil(2);
                    bad.plane_count = 1;
                    assert!(!layout(&mut bad));
                }
            }
        }
        gpu::set_surface_row_alignment_for_test(64);
    }

    #[test]
    fn lossless_rejects_unknown_formats_and_invalid_geometry() {
        let _guard = TEST_ROWS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let create = |p: Props| method(0, &[], &[], Some(&p), &mut Vec::new(), &mut Vec::new());
        let p = Props { width: 64, height: 64, pixel_format: u32::from_be_bytes(*b"&BGA"), ..Default::default() };
        assert_eq!(
            create(Props { pixel_format: u32::from_be_bytes(*b"&???"), alloc_size: 1, ..p }),
            kIOReturnUnsupported
        );
        for invalid in [
            Props { width: 0, ..p },
            Props { height: u64::MAX, ..p },
            Props { width: u64::MAX, ..p },
            Props { width: 1 << 24, ..p },
            Props { alloc_size: u64::MAX, ..p },
            Props { plane_count: 5, ..p },
            Props { plane_count: 1, pixel_format: u32::from_be_bytes(*b"&b38"), ..p },
            Props { plane_count: 1, planes: [Plane { width: 65, ..Default::default() }; 4], ..p },
        ] {
            assert_eq!(create(invalid), kIOReturnBadArgument);
        }
    }

    #[test]
    fn layout_bgra_and_biplanar() {
        let _guard = TEST_ROWS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        gpu::set_surface_row_alignment_for_test(64);

        let mut p = Props { width: 100, height: 10, ..Default::default() };
        assert!(layout(&mut p));
        assert_eq!(p.pixel_format, 0x42475241);
        assert_eq!(p.bytes_per_element, 4);
        assert_eq!(p.bytes_per_row, 448);
        assert_eq!(p.alloc_size, vm::kPage);

        let mut q = Props { width: 64, height: 64, pixel_format: 0x34323076, ..Default::default() };
        assert!(layout(&mut q));
        assert_eq!(q.plane_count, 2);
        assert_eq!(q.planes[0].size, 64 * 64);
        assert_eq!(q.planes[1].offset, 64 * 64);
        assert_eq!(q.planes[1].bytes_per_row, 64);
        assert_eq!(q.bytes_per_row, 64);

        let mut bad = Props { plane_count: 5, ..Default::default() };
        assert!(!layout(&mut bad));
    }

    static TEST_ROWS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn layout_tight_rows_and_host_alignment() {
        let _guard = TEST_ROWS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        gpu::set_surface_row_alignment_for_test(64);

        // 514x514 RGBA with 32-byte aligned stride (2080) and tight last-row alloc_size (513*2080 + 514*4).
        let mut p = Props {
            width: 514,
            height: 514,
            pixel_format: 0x52474241,
            bytes_per_row: 2080,
            alloc_size: 0x105028,
            ..Default::default()
        };
        assert!(layout(&mut p));
        assert_eq!(p.bytes_per_element, 4);
        assert_eq!(p.bytes_per_row, 2080);
        assert_eq!(p.alloc_size, vm::round_up(0x105028));

        let mut short = Props {
            width: 514,
            height: 514,
            pixel_format: 0x52474241,
            bytes_per_row: 2080,
            alloc_size: 0x105027,
            ..Default::default()
        };
        assert!(!layout(&mut short));

        // 360x1 A008 with omitted stride (derived 384) and exact single-row alloc_size 0x168 (360).
        let mut p = Props { width: 360, height: 1, pixel_format: 0x41303038, alloc_size: 0x168, ..Default::default() };
        assert!(layout(&mut p));
        assert_eq!(p.bytes_per_element, 1);
        assert_eq!(p.bytes_per_row, 384);
        assert_eq!(p.alloc_size, vm::kPage);

        let mut p = Props { width: 360, height: 1, pixel_format: 0x41303038, alloc_size: 0x167, ..Default::default() };
        assert!(!layout(&mut p));

        // Explicit stride narrower than a row's elements must be refused.
        let mut p = Props {
            width: 514,
            height: 514,
            pixel_format: 0x52474241,
            bytes_per_row: 2052,
            alloc_size: 0x200000,
            ..Default::default()
        };
        assert!(!layout(&mut p));

        // Omitted alloc_size still derives full rows * stride (including tiled elements).
        let mut p = Props { width: 35, height: 33, plane_count: 1, ..Default::default() };
        p.planes[0] = Plane {
            width: 35,
            height: 33,
            offset: 0,
            bytes_per_row: 0,
            size: 0,
            bytes_per_element: 2048,
            element_width: 16,
            element_height: 16,
            ..Default::default()
        };
        assert!(layout(&mut p));
        assert_eq!(p.planes[0].bytes_per_row, 3 * 2048);
        assert_eq!(p.planes[0].size, 3 * 3 * 2048);
        assert_eq!(p.alloc_size, vm::round_up(3 * 3 * 2048));

        // Multi-plane surface with tight last-row plane sizes keeps explicit offsets.
        let mut p = Props { width: 100, height: 2, plane_count: 2, alloc_size: 256 + 100, ..Default::default() };
        p.planes[0] = Plane {
            width: 100,
            height: 2,
            offset: 0,
            bytes_per_row: 128,
            size: 128 + 100,
            bytes_per_element: 1,
            element_width: 1,
            element_height: 1,
            ..Default::default()
        };
        p.planes[1] = Plane {
            width: 50,
            height: 1,
            offset: 256,
            bytes_per_row: 128,
            size: 100,
            bytes_per_element: 2,
            element_width: 1,
            element_height: 1,
            ..Default::default()
        };
        assert!(layout(&mut p));
        assert_eq!(p.alloc_size, vm::kPage);

        // Raw 1D alloc_size-only surface (0x0 dimensions).
        let mut p = Props { alloc_size: 4096, ..Default::default() };
        assert!(layout(&mut p));
        assert_eq!(p.alloc_size, vm::kPage);

        // Overflow in row_bytes or rows * stride must be refused.
        let mut p = Props { width: u64::MAX, height: 2, bytes_per_element: 4, ..Default::default() };
        assert!(!layout(&mut p));
        let mut p =
            Props { width: 16, height: u64::MAX, bytes_per_element: 4, bytes_per_row: 64, ..Default::default() };
        assert!(!layout(&mut p));

        // A tight size whose last row ends on a page boundary is backed to the end of that row's padding.
        let mut p = Props {
            width: 128,
            height: 43,
            pixel_format: 0x42475241,
            bytes_per_row: 768,
            alloc_size: 32768,
            ..Default::default()
        };
        assert!(layout(&mut p));
        assert!(p.alloc_size >= 43 * 768 && p.alloc_size == vm::round_up(43 * 768));

        let mut p = Props { plane_count: 1, alloc_size: 32768, ..Default::default() };
        p.planes[0] = Plane {
            width: 128,
            height: 43,
            offset: 0,
            bytes_per_row: 768,
            size: 32768,
            bytes_per_element: 4,
            element_width: 1,
            element_height: 1,
            ..Default::default()
        };
        assert!(layout(&mut p));
        assert_eq!(p.alloc_size, vm::round_up(43 * 768));

        // A format whose element size is a guess keeps the creator's stride, held to full rows.
        let mut p = Props {
            width: 640,
            height: 2,
            pixel_format: 0x00000018,
            bytes_per_row: 1920,
            alloc_size: 3840,
            ..Default::default()
        };
        assert!(layout(&mut p));
        assert_eq!(p.bytes_per_row, 1920);
        let mut p = Props {
            width: 640,
            height: 2,
            pixel_format: 0x00000018,
            bytes_per_row: 1920,
            alloc_size: 3839,
            ..Default::default()
        };
        assert!(!layout(&mut p));

        // GPU host linear alignment = 256 (Turnip, RADV).
        gpu::set_surface_row_alignment_for_test(256);

        let mut p = Props { width: 1179, height: 10, pixel_format: 0x42475241, ..Default::default() };
        assert!(layout(&mut p));
        assert_eq!(p.bytes_per_row, 4864);
        assert_eq!(p.alloc_size, vm::round_up(4864 * 10));

        let mut p = Props { width: 100, height: 3, pixel_format: 0x34323076, ..Default::default() };
        assert!(layout(&mut p));
        assert_eq!(p.planes[0].bytes_per_row, 256);
        assert_eq!(p.planes[1].bytes_per_row, 256);
        assert_eq!(p.planes[1].offset, 768);

        let mut p = Props {
            width: 514,
            height: 514,
            pixel_format: 0x52474241,
            bytes_per_row: 2080,
            alloc_size: 0x105028,
            ..Default::default()
        };
        assert!(layout(&mut p) && p.bytes_per_row == 2080);

        let mut p = Props { width: 360, height: 1, pixel_format: 0x41303038, alloc_size: 0x168, ..Default::default() };
        assert!(layout(&mut p) && p.bytes_per_row == 512);

        // Fallback to 64 bytes when 256-byte rows would overlap an explicit second plane offset.
        let mut p = Props { plane_count: 2, ..Default::default() };
        p.planes[0] = Plane {
            width: 128,
            height: 2,
            offset: 0,
            bytes_per_row: 0,
            size: 0,
            bytes_per_element: 1,
            element_width: 1,
            element_height: 1,
            ..Default::default()
        };
        p.planes[1] = Plane {
            width: 64,
            height: 1,
            offset: 256,
            bytes_per_row: 0,
            size: 0,
            bytes_per_element: 1,
            element_width: 1,
            element_height: 1,
            ..Default::default()
        };
        assert!(layout(&mut p));
        assert_eq!(p.planes[0].bytes_per_row, 128);
        assert_eq!(p.planes[0].size, 256);
        assert_eq!(p.planes[1].offset, 256);

        let mut p = Props { width: 100, height: 2, pixel_format: 0x41303038, alloc_size: 228, ..Default::default() };
        assert!(layout(&mut p) && p.bytes_per_row == 128);

        let mut p = Props { plane_count: 2, alloc_size: 384, ..Default::default() };
        p.planes[0] = Plane {
            width: 100,
            height: 2,
            offset: 0,
            bytes_per_row: 0,
            size: 0,
            bytes_per_element: 1,
            element_width: 1,
            element_height: 1,
            ..Default::default()
        };
        p.planes[1] = Plane {
            width: 50,
            height: 1,
            offset: 0,
            bytes_per_row: 0,
            size: 0,
            bytes_per_element: 2,
            element_width: 1,
            element_height: 1,
            ..Default::default()
        };
        assert!(layout(&mut p) && p.planes[0].bytes_per_row == 128 && p.planes[1].offset == 256);

        let mut p = Props { width: 128, height: 1, pixel_format: 0x41303038, alloc_size: 128, ..Default::default() };
        assert!(layout(&mut p) && p.bytes_per_row == 256);

        // Limits selector reports host alignment mask.
        let mut out_scalars = Vec::new();
        let mut struct_out = Vec::new();
        assert_eq!(method(13, &[], &[], None, &mut out_scalars, &mut struct_out), 0);
        assert_eq!(u32::from_le_bytes(struct_out[0..4].try_into().unwrap()), 255);
        assert_eq!(u32::from_le_bytes(struct_out[4..8].try_into().unwrap()), 255);

        gpu::set_surface_row_alignment_for_test(64);
    }

    #[test]
    fn main10_extended_borders_keep_backing_and_visible_offsets() {
        let _guard = TEST_ROWS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut props = Props {
            width: 3840,
            height: 2160,
            pixel_format: u32::from_be_bytes(*b"x420"),
            plane_count: 2,
            alloc_size: 0x19fae00,
            offset: u64::MAX, // only the per-plane offsets apply
            ..Default::default()
        };
        props.planes[0] = Plane {
            width: 3840,
            height: 2160,
            base: Some(0x200),
            offset: 0x7c280,
            bytes_per_row: 7936,
            size: 0x1151000,
            bytes_per_element: 2,
            ..Default::default()
        };
        props.planes[1] = Plane {
            width: 1920,
            height: 1080,
            base: Some(0x1151200),
            offset: 0x118f280,
            bytes_per_row: 7936,
            size: 0x8a8800,
            bytes_per_element: 4,
            ..Default::default()
        };
        fn u64_at(bytes: &[u8], offset: usize) -> u64 {
            u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
        }
        for (alignment, format) in [(64, *b"x420"), (256, *b"xf20")] {
            gpu::set_surface_row_alignment_for_test(alignment);
            let source = Props { pixel_format: u32::from_be_bytes(format), ..props };
            let mut p = source;
            assert!(layout(&mut p));
            assert_eq!(p.offset, 0);
            let mut out = Vec::new();
            reply(&p, 1, &Local::default(), &mut out);
            assert_eq!(u64_at(&out, 0x88 + 0x10), 0x200);
            assert_eq!(u64_at(&out, 0x88 + 0x18), 0x7c280);
            assert_eq!(u64_at(&out, 0x88 + 0x98 + 0x10), 0x1151200);
            assert_eq!(u64_at(&out, 0x88 + 0x98 + 0x18), 0x118f280);

            p = source;
            p.planes[1].base = Some(0); // the two backing ranges overlap even though their visible origins differ
            p.planes[1].offset = 0;
            assert!(!layout(&mut p));
            p = source;
            p.planes[0].base = Some(p.planes[0].offset + 1);
            assert!(!layout(&mut p));
            p = source;
            let luma = &mut p.planes[0];
            luma.size = (luma.offset - luma.backing_start()) + 2159 * luma.bytes_per_row + 3840 * 2 - 1;
            assert!(!layout(&mut p));
            p = source;
            p.planes[1].bytes_per_element = 2; // incompatible 8-bit or single-component chroma
            assert!(!layout(&mut p));
            p = source;
            p.planes[1].height -= 1;
            assert!(!layout(&mut p));
        }
        gpu::set_surface_row_alignment_for_test(64);
    }

    #[test]
    fn flat_surface_offset_counts_toward_visible_rows_and_is_published() {
        let _guard = TEST_ROWS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let source = Props {
            width: 640,
            height: 360,
            pixel_format: u32::from_be_bytes(*b"BGRA"),
            bytes_per_row: 3072,
            offset: 0x30100,
            ..Default::default()
        };
        let mut p = source;
        assert!(layout(&mut p));
        assert_eq!(p.alloc_size, vm::round_up(p.offset + p.height * p.bytes_per_row));
        let mut out = Vec::new();
        reply(&p, 1, &Local::default(), &mut out);
        assert_eq!(u64::from_le_bytes(out[0x40..0x48].try_into().unwrap()), source.offset);
        let mut short = Props { alloc_size: source.offset + 359 * 3072 + 640 * 4 - 1, ..source };
        assert!(!layout(&mut short));
        let mut overflow = Props { offset: u64::MAX, ..source };
        assert!(!layout(&mut overflow));
    }

    #[test]
    fn reply_layout() {
        let p = Props { width: 2, height: 3, plane_count: 0, alloc_size: 0x4000, ..Default::default() };
        let l = Local { id: 7, addr: 0x500000000, len: 0x8000, refs: 1, in_ram: false, ram_at: 0 };
        let mut out = Vec::new();
        reply(&p, 7, &l, &mut out);
        assert_eq!(out.len(), 0x88 + 0x98);
        assert_eq!(u64::from_le_bytes(out[0..8].try_into().unwrap()), 0x500004000);
        assert_eq!(u32::from_le_bytes(out[0x18..0x1c].try_into().unwrap()), 7);
        assert_eq!(u64::from_le_bytes(out[0x78..0x80].try_into().unwrap()), 0x100001007);
    }

    fn zeroed_test_table() -> Box<TableData> {
        // SAFETY: TableData is #[repr(C)] plain data (all-zero is a valid empty state).
        let layout = std::alloc::Layout::new::<TableData>();
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<TableData>();
        assert!(!ptr.is_null());
        unsafe { Box::from_raw(ptr) }
    }

    #[test]
    fn table_hash_and_free_list_round_trip() {
        let mut t = zeroed_test_table();
        t.next_id = 1;
        table_ensure_free_list(&mut t);

        // Insert 1000 surfaces, verify O(1) lookup, delete half (including hash collisions), verify remaining.
        let mut live = Vec::new();
        for i in 0..1000u32 {
            let slot = table_alloc_slot(&mut t).expect("slot");
            let id = i * 7 + 1;
            t.s[slot].used = true;
            t.s[slot].dying = false;
            t.s[slot].id = id;
            hash_insert(&mut t, id, slot);
            live.push((id, slot));
        }
        for &(id, slot) in &live {
            assert_eq!(find_slot(&t, id), Some(slot));
        }
        // Mark some dying: find_slot skips dying, hash_find_slot still finds them.
        t.s[live[0].1].dying = true;
        assert_eq!(find_slot(&t, live[0].0), None);
        assert_eq!(hash_find_slot(&t, live[0].0), Some(live[0].1));
        t.s[live[0].1].dying = false;

        // Remove every even index and verify backward-shift deletion keeps every odd index reachable.
        for &(id, slot) in live.iter().step_by(2) {
            table_free_slot(&mut t, slot);
            assert_eq!(hash_find_slot(&t, id), None);
        }
        for &(id, slot) in live.iter().skip(1).step_by(2) {
            assert_eq!(find_slot(&t, id), Some(slot));
        }
        // Reallocate the 500 freed slots and verify all 1000 slots work cleanly.
        for i in 0..500u32 {
            let slot = table_alloc_slot(&mut t).expect("reused slot");
            let id = 100_000 + i;
            t.s[slot].used = true;
            t.s[slot].dying = false;
            t.s[slot].id = id;
            hash_insert(&mut t, id, slot);
            assert_eq!(find_slot(&t, id), Some(slot));
        }
    }

    #[test]
    fn ram_free_list_allocates_lowest_fit_and_coalesces() {
        let mut t = zeroed_test_table();
        let ram_size = 16 * vm::kPage;
        let mut a = 0u64;
        let mut b = 0u64;
        let mut c = 0u64;
        assert!(ram_take(&mut t, 4 * vm::kPage, ram_size, &mut a));
        assert_eq!(a, 0);
        assert!(ram_take(&mut t, 4 * vm::kPage, ram_size, &mut b));
        assert_eq!(b, 4 * vm::kPage);
        assert!(ram_take(&mut t, 8 * vm::kPage, ram_size, &mut c));
        assert_eq!(c, 8 * vm::kPage);
        // Full now.
        let mut d = 0u64;
        assert!(!ram_take(&mut t, vm::kPage, ram_size, &mut d));

        // Free first and third -> two disjoint holes [0, 4p) and [8p, 16p).
        ram_give(&mut t, a, 4 * vm::kPage);
        ram_give(&mut t, c, 8 * vm::kPage);
        assert_eq!(t.ram_holes_len, 2);
        // Request 6p skips [0, 4p) and takes from [8p, 16p).
        assert!(ram_take(&mut t, 6 * vm::kPage, ram_size, &mut d));
        assert_eq!(d, 8 * vm::kPage);
        // Free middle [4p, 8p) and [8p, 14p) -> coalesces back into one [0, 16p) hole.
        ram_give(&mut t, b, 4 * vm::kPage);
        ram_give(&mut t, d, 6 * vm::kPage);
        assert_eq!(t.ram_holes_len, 1);
        assert_eq!(t.ram_holes[0], RamHole { start: 0, len: ram_size });
    }

    #[test]
    fn use_count_decrement_saturates_at_zero() {
        // Allocate a synthetic state page to exercise trap(0)/trap(1)/trap(2)/trap(3) directly.
        let mut page = vec![0u8; kStatePage as usize];
        let base = page.as_mut_ptr() as u64;
        let id = 0x7fff_ff01;
        {
            let _hold = local_hold();
            locals().insert(id, Local { id, addr: base, len: kStatePage, refs: 1, in_ram: false, ram_at: 0 });
        }
        // Decrement at 0 must saturate at 0 and never underflow to u64::MAX.
        assert_eq!(trap(1, &[id as u64, 0, 0]), 0);
        let uc = unsafe { &*((base + kStUseCount) as *const AtomicU64) };
        assert_eq!(uc.load(Ordering::SeqCst), 0);

        assert_eq!(trap(0, &[id as u64, 0, 0]), 0);
        assert_eq!(uc.load(Ordering::SeqCst), 1);
        assert_eq!(trap(1, &[id as u64, 0, 0]), 0);
        assert_eq!(uc.load(Ordering::SeqCst), 0);
        assert_eq!(trap(1, &[id as u64, 0, 0]), 0);
        assert_eq!(uc.load(Ordering::SeqCst), 0);

        // Writable unlock bumps seed; read-only unlock does not.
        let mut seed_out = 0u32;
        assert_eq!(trap(3, &[id as u64, 1 /* read_only */, &mut seed_out as *mut u32 as u64]), 0);
        assert_eq!(seed_out, 0);
        assert_eq!(trap(3, &[id as u64, 0 /* write */, &mut seed_out as *mut u32 as u64]), 0);
        assert_eq!(seed_out, 1);

        {
            let _hold = local_hold();
            locals().remove(&id);
        }
    }

    #[test]
    fn punch_surface_hole_zeroes_reused_memfd_range() {
        // SAFETY: memfd_create + ftruncate + pwrite/pread + close on a private test memfd.
        unsafe {
            let fd = libc::syscall(libc::SYS_memfd_create, c"ios-hole-test".as_ptr(), 1u32) as c_int;
            assert!(fd >= 0);
            let len = (kStatePage * 2) as usize;
            assert_eq!(libc::ftruncate(fd, len as libc::off_t), 0);
            let dirty = vec![0xA5u8; len];
            assert_eq!(libc::pwrite(fd, dirty.as_ptr().cast(), len, 0), len as isize);
            punch_surface_hole(fd, 0, len as u64);
            let mut after = vec![0xFFu8; len];
            assert_eq!(libc::pread(fd, after.as_mut_ptr().cast(), len, 0), len as isize);
            libc::close(fd);
            assert!(after.iter().all(|&b| b == 0), "punched surface range must read back all zeros");
        }
    }

    #[test]
    fn hdr_only_from_tagged_final_rgb() {
        let rgb = Props { pixel_format: u32::from_be_bytes(*b"l10r"), bytes_per_element: 4, ..Default::default() };
        assert_eq!(rgb_transfer(&rgb, 9, 16), 2);
        assert_eq!(
            rgb_transfer(&Props { pixel_format: u32::from_be_bytes(*b"RGhA"), bytes_per_element: 8, ..rgb }, 9, 18),
            4
        );
        for fmt in [*b"BGRA", *b"x420", *b"w30r", *b"b3a8"] {
            assert_eq!(rgb_transfer(&Props { pixel_format: u32::from_be_bytes(fmt), ..rgb }, 9, 16), 0);
        }
        assert_eq!(rgb_transfer(&Props { plane_count: 1, ..rgb }, 9, 16), 0);
        assert_eq!(rgb_transfer(&rgb, 9, 1), 0);
        assert_eq!(rgb_transfer(&rgb, 1, 16), 0);
        assert_eq!(rgb_transfer(&rgb, 0, 0), 0);
    }
    #[test]
    fn bulk_attachments_set_and_remove_update_state_page_fields() {
        let mut page = vec![0u8; kStatePage as usize];
        let base = page.as_mut_ptr() as u64;
        let id = 0x7fff_ff02u32;
        {
            let _hold = local_hold();
            locals().insert(id, Local { id, addr: base, len: kStatePage, refs: 1, in_ram: false, ram_at: 0 });
        }

        let make_req = |payload: &[u8; kBulkAttachmentsSize], size: u64, mask: u64, sid: u32| -> Vec<u8> {
            let mut buf = vec![0u8; 0xa0];
            buf[..kBulkAttachmentsSize].copy_from_slice(payload);
            buf[kBulkSetSizeOff..kBulkSetSizeOff + 8].copy_from_slice(&size.to_le_bytes());
            buf[kBulkSetMaskOff..kBulkSetMaskOff + 8].copy_from_slice(&mask.to_le_bytes());
            buf[kBulkSetIdOff..kBulkSetIdOff + 4].copy_from_slice(&sid.to_le_bytes());
            buf
        };

        let mut oscal = Vec::new();
        let mut sout = Vec::new();

        // CAMetalLayer.premultiplied = NO sets bit 14 (0x4000), byte 100 = 1.
        let mut keys = [0u8; kBulkAttachmentsSize];
        keys[100] = 1;
        keys[59] = 0xaa; // unmasked byte must not be copied
        let req = make_req(&keys, kBulkAttachmentsSize as u64, 0x4000, id);
        assert_eq!(method(27, &[], &req, None, &mut oscal, &mut sout), 0);
        assert_eq!(page[kStBulkAttachments as usize + 100], 1);
        assert_eq!(page[kStBulkAttachments as usize + 59], 0);

        // drawable_set_colorspace sets bits 6..7 (0xc0), bytes 59..60 = [2, 2], preserving byte 100.
        let mut cs_keys = [0u8; kBulkAttachmentsSize];
        cs_keys[59] = 2;
        cs_keys[60] = 2;
        let req_cs = make_req(&cs_keys, kBulkAttachmentsSize as u64, 0xc0, id);
        assert_eq!(method(27, &[], &req_cs, None, &mut oscal, &mut sout), 0);
        assert_eq!(page[kStBulkAttachments as usize + 59], 2);
        assert_eq!(page[kStBulkAttachments as usize + 60], 2);
        assert_eq!(page[kStBulkAttachments as usize + 100], 1);

        // Validation errors.
        assert_eq!(method(27, &[], &[0u8; 16], None, &mut oscal, &mut sout), kIOReturnBadArgument);
        let bad_size = make_req(&keys, 133, 0x4000, id);
        assert_eq!(method(27, &[], &bad_size, None, &mut oscal, &mut sout), kIOReturnBadArgument);
        let bad_id = make_req(&keys, kBulkAttachmentsSize as u64, 0x4000, id + 1);
        assert_eq!(method(27, &[], &bad_id, None, &mut oscal, &mut sout), kIOReturnNotFound);

        // Trap 9 clears only masked bit 14, preserving color space bits 6..7.
        assert_eq!(trap(9, &[id as u64, 0x4000]), 0);
        assert_eq!(page[kStBulkAttachments as usize + 100], 0);
        assert_eq!(page[kStBulkAttachments as usize + 59], 2);
        assert_eq!(page[kStBulkAttachments as usize + 60], 2);

        {
            let _hold = local_hold();
            locals().remove(&id);
        }
    }
}
