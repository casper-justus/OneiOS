// SPDX-License-Identifier: MIT
//! Buffers and heaps. In rt the consumer takes blocks (64 KiB granules of 16 MiB units) and places buffers in them, so:
//! a buffer of more than 32 KiB takes a block of its own; a smaller one a slot of a slab (a 256 KiB block of slots of one
//! power-of-two size from 256 B), given back through the retire gate (a released slot may still be read by a command buffer
//! made before the release); a no-copy buffer is an import of the caller's pages; a heap is one block and the bridge's own
//! placement in it.

use super::device::{device_of, DeviceRef, NmbDevice};
use super::{boxed, e, get, guard, release, Options};
use metal2vulkan_runtime as rt;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// The largest buffer a slab slot holds.
const SMALL_MAX: u64 = 32 << 10;
const SMALL_MIN: u64 = 256;
const SLAB: u64 = 256 << 10;
const SIZE_CLASSES: usize = 8; // 256 B .. 32 KiB

fn size_class(length: u64) -> usize {
    let size = length.max(SMALL_MIN).next_power_of_two();
    (size.trailing_zeros() - SMALL_MIN.trailing_zeros()) as usize
}

fn class_index(class: rt::MemoryClass) -> usize {
    match class {
        rt::MemoryClass::Private => 1,
        _ => 0,
    }
}

struct Slab {
    block: rt::Block,
    free: Vec<u32>,
    slots: u32,
    empty_since: Option<Instant>,
}

/// Whether an empty slab may be returned to `rt` for a trim asking `idle_ms` ms of idle time.
/// `idle_ms == 0` (memory pressure) frees every empty slab immediately; otherwise the slab must have
/// stayed wholly empty for at least `idle_ms` so active between-frame slabs are not thrashed every 2 s.
fn slab_is_idle_enough(empty_since: Option<Instant>, now: Instant, idle_ms: u32) -> bool {
    if idle_ms == 0 {
        return true;
    }
    empty_since.is_some_and(|since| now.saturating_duration_since(since) >= Duration::from_millis(idle_ms as u64))
}

/// The slabs of every (memory class, size class).
#[derive(Default)]
pub struct SmallPools {
    pools: Mutex<[[HashMap<u64, Slab>; SIZE_CLASSES]; 2]>,
}

impl SmallPools {
    fn take(&self, device: &rt::Device, class: rt::MemoryClass, length: u64) -> Result<(u64, u64, u64), String> {
        let sc = size_class(length);
        let size = SMALL_MIN << sc;
        let mut pools = self.pools.lock().unwrap_or_else(|p| p.into_inner());
        let pool = &mut pools[class_index(class)][sc];
        if let Some((&id, slab)) = pool.iter_mut().find(|(_, s)| !s.free.is_empty()) {
            let slot = slab.free.pop().expect("a free slot");
            slab.empty_since = None;
            return Ok((id, slot as u64 * size, size));
        }
        let block = device.take_block(class, SLAB).map_err(e("small buffer slab"))?;
        let slots = (SLAB / size) as u32;
        let id = block.id.get() as u64;
        let mut slab = Slab { block, free: (1..slots).rev().collect(), slots, empty_since: None };
        slab.free.shrink_to_fit();
        pool.insert(id, slab);
        Ok((id, 0, size))
    }

    fn block(&self, class: rt::MemoryClass, length: u64, id: u64) -> Option<rt::BlockId> {
        let pools = self.pools.lock().unwrap_or_else(|p| p.into_inner());
        pools[class_index(class)][size_class(length)].get(&id).map(|s| s.block.id)
    }

    /// Gives a slot back; a slab left empty goes back to rt where its pool has another with room.
    fn give(&self, class: rt::MemoryClass, length: u64, id: u64, offset: u64) {
        let sc = size_class(length);
        let size = SMALL_MIN << sc;
        let mut pools = self.pools.lock().unwrap_or_else(|p| p.into_inner());
        let pool = &mut pools[class_index(class)][sc];
        let empty = match pool.get_mut(&id) {
            Some(slab) => {
                slab.free.push((offset / size) as u32);
                let is_empty = slab.free.len() as u32 == slab.slots;
                if is_empty {
                    slab.empty_since = Some(Instant::now());
                }
                is_empty
            }
            None => false,
        };
        if empty && pool.iter().any(|(&other, s)| other != id && !s.free.is_empty()) {
            pool.remove(&id);
        }
    }

    /// Gives empty slabs that have been idle for at least `idle_ms` ms back to rt (`0`: every empty slab
    /// immediately, for memory pressure): how many went.
    pub fn trim_idle(&self, idle_ms: u32) -> usize {
        let now = Instant::now();
        let mut pools = self.pools.lock().unwrap_or_else(|p| p.into_inner());
        let mut n = 0;
        for class in pools.iter_mut() {
            for pool in class.iter_mut() {
                let before = pool.len();
                pool.retain(|_, s| s.free.len() as u32 != s.slots || !slab_is_idle_enough(s.empty_since, now, idle_ms));
                n += before - pool.len();
            }
        }
        n
    }

    /// Gives every empty slab back to rt immediately (memory pressure): how many went.
    pub fn trim(&self) -> usize {
        self.trim_idle(0)
    }
}

/// Underlying memory identity of a buffer or texture so `nmb_command_buffer_uses_{buffer,texture}` catches
/// IOSurface aliases, texture views, textures over buffers, and overlapping heap placements (not just C pointer identity).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MemoryKey {
    /// Standalone texture (and any views created from it).
    Root(u64),
    /// Host-mapped / IOSurface virtual address range `[start, end)` in this process.
    Host { start: u64, end: u64 },
    /// Backing Vulkan memory block range `[start, end)` (normal/slab buffers, textures over them, and heap allocations).
    Block { block: u64, start: u64, end: u64 },
}

static NEXT_ROOT_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_root_key() -> MemoryKey {
    MemoryKey::Root(NEXT_ROOT_ID.fetch_add(1, Relaxed))
}

/// What a buffer gives back at its release.
pub(crate) enum Hold {
    /// A block of its own (rt gives it back once no command buffer uses it).
    Block(#[allow(dead_code)] rt::Block),
    /// A slab's slot, given back through the retire gate.
    Slot { class: rt::MemoryClass, length: u64, slab: u64, offset: u64 },
    /// A heap's resource, given back through the gate (`HeapInner::gone`), with the range the bridge placed it at
    /// (automatic heaps); `None` for a placement heap's.
    Heap(Arc<HeapInner>, Option<(u64, u64)>),
}

pub struct NmbBuffer {
    pub(crate) buffer: rt::Buffer,
    pub(crate) device: DeviceRef,
    pub(crate) key: MemoryKey,
    hold: Option<Hold>,
    /// The options word it was made with (the frontend keeps its own copy for resourceOptions).
    #[allow(dead_code)]
    pub(crate) options: u64,
    purgeable: AtomicU64,
    /// The IOSurface ID of a surface's import, 0 for any other buffer (`nmb_buffer_set_surface_id`): the identity of the
    /// surface under a two-plane texture's converted image (rt patch 0049's share key, rt 0050's census).
    pub(crate) surface_id: AtomicU32,
    /// The mark of a surface import's bytes at the frontend's last look (`nmb_buffer_host_bytes_moved`); 0 before
    /// the first.
    bytes_mark: AtomicU64,
}

/// A mark of `len` bytes at `bytes`: the same bytes give the same mark; bytes that differ in one 8-byte word give
/// another (each step is one-to-one in the word it takes and in the mark so far), and any other difference does
/// but once in 2^64. Never 0. Four lanes of a multiply and a turn, 32 bytes a round: memory speed.
///
/// # Safety
/// `bytes` is readable for `len` bytes. Another process may write them meanwhile (a surface's): each is read once.
pub(crate) unsafe fn bytes_mark(bytes: *const u8, len: usize) -> u64 {
    const K: [u64; 4] = [0x9E37_79B9_7F4A_7C15, 0xC2B2_AE3D_27D4_EB4F, 0x1656_67B1_9E37_79F9, 0x27D4_EB2F_1656_67C5];
    let mut lanes = [K[0] ^ len as u64, K[1], K[2], K[3]];
    let mut at = 0;
    while at + 32 <= len {
        for (i, lane) in lanes.iter_mut().enumerate() {
            // SAFETY: at + 8 * i + 8 <= at + 32 <= len.
            let word = unsafe { bytes.add(at + 8 * i).cast::<u64>().read_unaligned() };
            *lane = (*lane ^ word).wrapping_mul(K[i]).rotate_left(29);
        }
        at += 32;
    }
    while at < len {
        // SAFETY: at < len.
        let byte = unsafe { bytes.add(at).read() };
        lanes[0] = (lanes[0] ^ u64::from(byte)).wrapping_mul(K[1]).rotate_left(23);
        at += 1;
    }
    let mut mark = lanes[0];
    for lane in &lanes[1..] {
        mark = (mark ^ lane).wrapping_mul(K[0]).rotate_left(31);
    }
    mark ^= mark >> 32;
    mark.max(1)
}

impl Drop for NmbBuffer {
    fn drop(&mut self) {
        let d = device_of(self.device);
        match self.hold.take() {
            Some(Hold::Slot { class, length, slab, offset }) => {
                let pools = d.pools.clone();
                d.gate.after_retire(move || pools.give(class, length, slab, offset));
            }
            Some(Hold::Heap(heap, range)) => d.gate.after_retire(move || heap.gone(range)),
            _ => {}
        }
    }
}

impl NmbBuffer {
    pub(crate) fn new(buffer: rt::Buffer, device: DeviceRef, hold: Hold, options: u64) -> NmbBuffer {
        let start = buffer.offset();
        let key =
            MemoryKey::Block { block: buffer.block().get() as u64, start, end: start.saturating_add(buffer.length()) };
        NmbBuffer {
            buffer,
            device,
            key,
            hold: Some(hold),
            options,
            purgeable: AtomicU64::new(2),
            surface_id: AtomicU32::new(0),
            bytes_mark: AtomicU64::new(0),
        }
    }

    pub(crate) fn new_with_key(
        buffer: rt::Buffer,
        device: DeviceRef,
        key: MemoryKey,
        hold: Hold,
        options: u64,
    ) -> NmbBuffer {
        NmbBuffer {
            buffer,
            device,
            key,
            hold: Some(hold),
            options,
            purgeable: AtomicU64::new(2),
            surface_id: AtomicU32::new(0),
            bytes_mark: AtomicU64::new(0),
        }
    }
}

/// A buffer of `length` bytes of `options`' class: zeroed, or `bytes` copied in (through Shared memory, which is the GPU's on this
/// unified device, where Private was asked with bytes).
pub(crate) fn new_buffer(d: &NmbDevice, length: u64, options: u64, bytes: Option<&[u8]>) -> Result<NmbBuffer, String> {
    let o = Options(options);
    let class = if bytes.is_some() { rt::MemoryClass::Shared } else { o.class() };
    let length = length.max(1);
    let zero = if bytes.is_some() { None } else { Some(0) };
    let (buffer, hold) = if length <= SMALL_MAX {
        let (slab, offset, _) = d.pools.take(&d.device, class, length)?;
        let block = d.pools.block(class, length, slab).ok_or("a slab gone")?;
        let buffer = d.device.new_buffer(block, offset, length, zero).map_err(e("buffer"))?;
        (buffer, Hold::Slot { class, length, slab, offset })
    } else {
        let block = d.device.take_block(class, length).map_err(e("buffer block"))?;
        let buffer = d.device.new_buffer(block.id, 0, length, zero).map_err(e("buffer"))?;
        (buffer, Hold::Block(block))
    };
    if let Some(bytes) = bytes {
        let contents = buffer.contents().ok_or("a Shared buffer without contents")?;
        // SAFETY: the buffer holds `length` >= bytes.len() bytes, and no command buffer uses it yet.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), contents.as_ptr(), bytes.len().min(length as usize)) };
    }
    Ok(NmbBuffer::new(buffer, d as *const NmbDevice, hold, options))
}

/// # Safety
/// `bytes` is null or holds `length` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_buffer_new(
    device: *mut NmbDevice,
    length: u64,
    options: u64,
    bytes: *const c_void,
) -> *mut NmbBuffer {
    guard(std::ptr::null_mut(), || {
        let d = get(device)?;
        // SAFETY: the caller's contract.
        let bytes =
            (!bytes.is_null()).then(|| unsafe { std::slice::from_raw_parts(bytes as *const u8, length as usize) });
        Ok(boxed(new_buffer(d, length, options, bytes)?))
    })
}

/// The C side of a no-copy deallocator: `release(context, pointer, length)`.
pub type NmbRelease = unsafe extern "C" fn(*mut c_void, *mut c_void, u64);

struct SendPtr(*mut c_void);
// SAFETY: the caller hands the context over for a call on any thread (Metal's deallocator contract).
unsafe impl Send for SendPtr {}

/// # Safety
/// `pointer` lies in mapped host pages holding `length` bytes that stay mapped until `release` runs (or the buffer is released,
/// without one). The Vulkan host-memory import rounds `[pointer, pointer + length)` out to 4096-byte boundaries, which divides
/// both Linux's 4 KiB and iOS's 16 KiB pages and stays strictly inside the OS pages `[pointer, pointer + length)` already touches.
unsafe fn no_copy(
    device: *mut NmbDevice,
    pointer: *mut c_void,
    length: u64,
    options: u64,
    release: Option<(NmbRelease, *mut c_void)>,
) -> *mut NmbBuffer {
    guard(std::ptr::null_mut(), || {
        let d = get(device)?;
        if pointer.is_null() {
            return Err("null memory".into());
        }
        if length == 0 {
            return Err("no-copy buffer: empty".into());
        }
        const ALIGN: u64 = 4096;
        let addr = pointer as u64;
        let start = addr & !(ALIGN - 1);
        let offset = addr - start;
        let import_len = offset
            .checked_add(length)
            .and_then(|end| end.checked_next_multiple_of(ALIGN))
            .ok_or("no-copy buffer: length overflow")?;
        let base = NonNull::new(start as *mut u8).ok_or("null memory")?;
        let release = release.map(|(f, context)| {
            let (context, pointer) = (SendPtr(context), SendPtr(pointer));
            Box::new(move || {
                let (context, pointer) = (context, pointer);
                // SAFETY: the caller's contract.
                unsafe { f(context.0, pointer.0, length) }
            }) as Box<dyn FnOnce() + Send>
        });
        // SAFETY: the caller's contract: the OS pages covering `[pointer, pointer + length)` are mapped readable and writable until `release` runs.
        let (block, _) =
            unsafe { d.device.import_host_memory(base, import_len, release) }.map_err(e("no-copy buffer"))?;
        let buffer = d.device.new_buffer(block.id, offset, length, None).map_err(e("no-copy buffer"))?;
        let key = MemoryKey::Host { start: addr, end: addr.saturating_add(length) };
        Ok(boxed(NmbBuffer::new_with_key(buffer, d as *const NmbDevice, key, Hold::Block(block), options)))
    })
}

/// # Safety
/// `pointer` is page aligned, holds `length` bytes and stays mapped until the buffer is released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_buffer_new_no_copy(
    device: *mut NmbDevice,
    pointer: *mut c_void,
    length: u64,
    options: u64,
) -> *mut NmbBuffer {
    // SAFETY: the caller's contract.
    unsafe { no_copy(device, pointer, length, options, None) }
}

/// `nmb_buffer_new_no_copy` with Metal's deallocator: `release` runs once, on any thread, once rt frees its import of the pages
/// (the last buffer over them and every command buffer using them are gone). A refused call never runs it.
///
/// # Safety
/// `pointer` is page aligned, holds `length` bytes and stays mapped until `release` runs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_buffer_new_no_copy_releasing(
    device: *mut NmbDevice,
    pointer: *mut c_void,
    length: u64,
    options: u64,
    release: Option<NmbRelease>,
    context: *mut c_void,
) -> *mut NmbBuffer {
    // SAFETY: the caller's contract.
    unsafe { no_copy(device, pointer, length, options, release.map(|f| (f, context))) }
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_buffer_release(buffer: *mut NmbBuffer) {
    release(buffer)
}

/// Names a surface's import by its IOSurface ID (the frontend's `textureOnSurface`, at each texture over a two-plane surface;
/// zm51): textures over one surface share rt's converted image by this ID, not by the address its import is mapped at,
/// and rt counts the surfaces under the images by it (the GY row). 0 leaves the address as the identity.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_buffer_set_surface_id(buffer: *const NmbBuffer, id: u32) {
    guard((), || {
        get(buffer)?.surface_id.store(id, Relaxed);
        Ok(())
    })
}

/// The host wrote a surface import's bytes (rt 0053, `Buffer::host_writes_done`): the frontend calls it at a commit for each
/// surface whose IOSurface seed moved since the last one, so each two-plane texture over it decodes the planes again at the
/// next submission that reads them; with `METAL2VULKAN_SURFACE_COPIES_KEPT` unset rt does nothing.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_buffer_host_writes_done(buffer: *const NmbBuffer) {
    guard((), || {
        get(buffer)?.buffer.host_writes_done();
        Ok(())
    })
}

/// Whether a surface import's bytes differ from those at the last call for it (OneiOS, 2026-12-11; zm124: backboardd
/// copied 3073-3325 textures over surfaces a 10 s, about 8 a frame, surfaces whose rows Turnip does not lay in place
/// and whose IOSurface seed was never seen to move, so nothing said they stood still). The frontend asks it at a
/// commit for a surface it would announce as written (`oneiosAnnounceSurfaceWrites`, with
/// `METAL2VULKAN_SURFACE_BYTES_COMPARED=1`), and does not announce one that answers 0: the images over it hold these
/// bytes already. 1: they differ, or it is the first call, or the import has no mapping here or more than `limit`
/// bytes (the seed alone decides for those). The mark is taken of the bytes as they are read, with no lock: a write
/// under way gives a mark of its own, and the next commit's differs again.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_buffer_host_bytes_moved(buffer: *const NmbBuffer, limit: u64) -> u32 {
    guard(1, || {
        let b = get(buffer)?;
        let (Some(bytes), len) = (b.buffer.contents(), b.buffer.length()) else { return Ok(1) };
        if len == 0 || len > limit {
            return Ok(1);
        }
        // SAFETY: the import's mapping, `len` bytes of it, alive with the buffer.
        let mark = unsafe { bytes_mark(bytes.as_ptr(), len as usize) };
        Ok(u32::from(b.bytes_mark.swap(mark, Relaxed) != mark))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_buffer_contents(buffer: *const NmbBuffer) -> *mut c_void {
    guard(std::ptr::null_mut(), || {
        Ok(get(buffer)?.buffer.contents().map_or(std::ptr::null_mut(), |p| p.as_ptr() as *mut c_void))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_buffer_length(buffer: *const NmbBuffer) -> u64 {
    guard(0, || Ok(get(buffer)?.buffer.length()))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_buffer_gpu_address(buffer: *const NmbBuffer) -> u64 {
    guard(0, || Ok(get(buffer)?.buffer.gpu_address()))
}

/// `setPurgeableState:`: rt makes nothing purgeable, so the state is kept and answered as Metal does (the earlier state;
/// KeepCurrent, 1, asks it).
pub(crate) fn purgeable(cell: &AtomicU64, state: u64) -> u64 {
    if state == 1 {
        cell.load(Relaxed)
    } else {
        cell.swap(state, Relaxed)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_buffer_set_purgeable_state(buffer: *const NmbBuffer, state: u64) -> u64 {
    guard(0, || Ok(purgeable(&get(buffer)?.purgeable, state)))
}

// ---- heaps ----

/// The process's live heaps, for the GPU memory row's heap census ([`heap_census`]) and the idle trim
/// ([`trim_idle_heaps`]): a heap takes its whole size from rt (one block), whatever is placed in it, at its making, or,
/// where heaps are lazy ([`lazy_heaps`]), at its first placement and until nothing is placed in it any more.
static HEAPS: Mutex<Vec<Weak<HeapInner>>> = Mutex::new(Vec::new());

/// Whether a heap takes its block at its first placement and gives it back once nothing has been placed in it for the
/// idle trim's time: `METAL2VULKAN_LAZY_HEAPS=1` (boot word oneios-heap-lazy=1, which the galaxy-s25-ultra host row adds;
/// `userland/metal/rt/RtSwitches.inc`), read once. Off, a heap takes its block at its making and keeps it to its release,
/// as before. zm113/zm115: cameracaptured made a 288 MiB heap at the camera's start or its first lens switch (and a
/// 384 MiB one later) and placed nothing in it at any 60 s sample (`GH heap 44/305M used 4M top 288/0`), 288-384 MiB of
/// wired GPU memory while the guest had 1 MiB free.
pub(crate) fn lazy_heaps() -> bool {
    static LAZY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LAZY.get_or_init(|| lazy_heaps_of(std::env::var("METAL2VULKAN_LAZY_HEAPS").ok().as_deref()))
}

/// [`lazy_heaps`] of the variable's value: on only for exactly `1`.
pub(crate) fn lazy_heaps_of(value: Option<&str>) -> bool {
    value == Some("1")
}

/// The live heaps: how many, the bytes they hold of rt (a lazy heap with nothing placed holds none), the bytes placed in
/// them, the three biggest (size, placed), biggest first, and of the biggest: whether it is a placement heap, the
/// resources made in it and not yet gone, and its reach ([`HeapInner::reach`]).
pub(crate) fn heap_census() -> (u64, u64, u64, [(u64, u64); 3], (bool, u64, u64)) {
    let mut heaps = HEAPS.lock().unwrap_or_else(|p| p.into_inner());
    heaps.retain(|heap| heap.strong_count() > 0);
    let mut live: Vec<(u64, u64, u64, (bool, u64, u64))> = (heaps.iter().filter_map(Weak::upgrade))
        .map(|heap| {
            let (backed, resources) = heap.held();
            let biggest = (heap.placement, resources, heap.reach.load(Relaxed));
            (heap.size, heap.used.load(Relaxed), if backed { heap.size } else { 0 }, biggest)
        })
        .collect();
    drop(heaps);
    live.sort_unstable_by(|a, b| b.cmp(a));
    let mut top = [(0, 0); 3];
    for (slot, heap) in top.iter_mut().zip(&live) {
        *slot = (heap.0, heap.1);
    }
    let biggest = live.first().map_or((false, 0, 0), |heap| heap.3);
    (live.len() as u64, live.iter().map(|h| h.2).sum(), live.iter().map(|h| h.1).sum(), top, biggest)
}

/// Gives back the block of each lazy heap nothing has been placed in for `idle_ms` ms (0, memory pressure: at once).
/// Returns how many went. Called with the slabs' trim (`nmb_device_trim_memory`, the frontend's 2 s idle timer).
pub(crate) fn trim_idle_heaps(idle_ms: u32) -> usize {
    let heaps: Vec<Arc<HeapInner>> = {
        let mut heaps = HEAPS.lock().unwrap_or_else(|p| p.into_inner());
        heaps.retain(|heap| heap.strong_count() > 0);
        heaps.iter().filter_map(Weak::upgrade).collect()
    };
    let now = Instant::now();
    heaps.iter().filter(|heap| heap.trim(now, idle_ms)).count()
}

/// A heap's block, with what holds it.
struct Backing {
    /// The block; `None` for a lazy heap nothing is placed in.
    block: Option<rt::Block>,
    /// The resources made in the heap and not yet given back (a released one goes through the retire gate).
    live: u64,
    /// When `live` last fell to 0.
    empty_since: Option<Instant>,
}

/// A heap's block and the bridge's placement in it.
pub struct HeapInner {
    backing: Mutex<Backing>,
    class: rt::MemoryClass,
    /// Whether the block is taken at the first placement and given back by the idle trim ([`lazy_heaps`]).
    lazy: bool,
    pub(crate) size: u64,
    /// Free ranges (start, length), in order.
    free: Mutex<Vec<(u64, u64)>>,
    used: AtomicU64,
    /// A placement heap (`MTLHeapTypePlacement`): the program names each resource's offset, and `used` counts none of
    /// them.
    placement: bool,
    /// The furthest end of any resource ever made in the heap, at an offset of the heap's or the program's choosing:
    /// how much of its size the heap has needed so far (the GH top row). zm122: cameracaptured's 260 MiB heap held its
    /// block through each photograph's 15-18 s with `used 0`, and no row said whether its resources lie at offsets of
    /// the program's (which `used` does not count) or how far into it they reach.
    reach: AtomicU64,
}

/// Whether a lazy heap whose last resource went at `empty_since` gives its block back to a trim asking `idle_ms` ms of
/// idle time: at once for 0 (memory pressure), else once it has held nothing that long (a heap that takes a resource for
/// each photograph or frame keeps its block between them).
fn heap_is_idle_enough(empty_since: Option<Instant>, now: Instant, idle_ms: u32) -> bool {
    idle_ms == 0
        || empty_since
            .is_some_and(|since| now.saturating_duration_since(since) >= Duration::from_millis(idle_ms as u64))
}

impl HeapInner {
    fn new(block: Option<rt::Block>, class: rt::MemoryClass, lazy: bool, size: u64) -> HeapInner {
        HeapInner {
            backing: Mutex::new(Backing { block, live: 0, empty_since: None }),
            class,
            lazy,
            size,
            free: Mutex::new(vec![(0, size)]),
            used: AtomicU64::new(0),
            placement: false,
            reach: AtomicU64::new(0),
        }
    }

    /// A resource was made in the heap's bytes up to `end`.
    pub(crate) fn reached(&self, end: u64) {
        self.reach.fetch_max(end.min(self.size), Relaxed);
    }

    /// Whether the heap holds a block, and the resources made in it and not yet gone.
    fn held(&self) -> (bool, u64) {
        let backing = self.backing.lock().unwrap_or_else(|p| p.into_inner());
        (backing.block.is_some(), backing.live)
    }

    /// Before a resource is made in the heap: the heap's range in its block, taken here where a lazy heap holds none.
    /// The resource counts as held from here; [`gone`](Self::gone) gives it back, also where its making fails.
    pub(crate) fn enter(&self, device: &rt::Device) -> Result<rt::HeapRange, String> {
        let mut backing = self.backing.lock().unwrap_or_else(|p| p.into_inner());
        if backing.block.is_none() {
            let block = device.take_block(self.class, self.size).map_err(e("heap"))?;
            if block.len < self.size {
                return Err(format!("heap: a block of {} bytes for a heap of {}", block.len, self.size));
            }
            backing.block = Some(block);
        }
        backing.live += 1;
        backing.empty_since = None;
        let block = backing.block.as_ref().map(|block| block.id).ok_or("heap: no block")?;
        Ok(rt::HeapRange { block, offset: 0, len: self.size })
    }

    /// A resource of the heap went (or was not made): its placed range is free again, and the heap holds one less.
    pub(crate) fn gone(&self, range: Option<(u64, u64)>) {
        if let Some(range) = range {
            self.free(range);
        }
        let mut backing = self.backing.lock().unwrap_or_else(|p| p.into_inner());
        backing.live = backing.live.saturating_sub(1);
        if backing.live == 0 {
            backing.empty_since = Some(Instant::now());
        }
    }

    /// The heap's block, where it holds one.
    pub(crate) fn block_id(&self) -> Option<rt::BlockId> {
        self.backing.lock().unwrap_or_else(|p| p.into_inner()).block.as_ref().map(|block| block.id)
    }

    #[cfg(test)]
    fn backed(&self) -> bool {
        self.backing.lock().unwrap_or_else(|p| p.into_inner()).block.is_some()
    }

    /// Gives the block of a lazy heap that holds nothing back to rt, where it has been empty long enough
    /// ([`heap_is_idle_enough`]). Returns whether it went.
    fn trim(&self, now: Instant, idle_ms: u32) -> bool {
        if !self.lazy {
            return false;
        }
        let block = {
            let mut backing = self.backing.lock().unwrap_or_else(|p| p.into_inner());
            if backing.live != 0 || !heap_is_idle_enough(backing.empty_since, now, idle_ms) {
                return false;
            }
            backing.block.take()
        };
        // Dropped outside the lock: rt frees the memory once no command buffer uses it.
        block.is_some()
    }

    /// The first free range that holds `size` bytes at a multiple of `align`.
    pub(crate) fn place(&self, size: u64, align: u64) -> Option<u64> {
        let align = align.max(1);
        let mut free = self.free.lock().unwrap_or_else(|p| p.into_inner());
        for i in 0..free.len() {
            let (start, len) = free[i];
            let at = start.div_ceil(align) * align;
            if at + size <= start + len {
                free.remove(i);
                if at > start {
                    free.insert(i, (start, at - start));
                }
                let end = at + size;
                if end < start + len {
                    let j = if at > start { i + 1 } else { i };
                    free.insert(j, (end, start + len - end));
                }
                self.used.fetch_add(size, Relaxed);
                return Some(at);
            }
        }
        None
    }

    /// A placement that made no resource: its range is free again.
    pub(crate) fn unplace(&self, range: Option<(u64, u64)>) {
        if let Some(range) = range {
            self.free(range);
        }
    }

    fn free(&self, (at, size): (u64, u64)) {
        let mut free = self.free.lock().unwrap_or_else(|p| p.into_inner());
        let i = free.partition_point(|&(s, _)| s < at);
        free.insert(i, (at, size));
        // Merge with the neighbours.
        if i + 1 < free.len() && free[i].0 + free[i].1 == free[i + 1].0 {
            free[i].1 += free[i + 1].1;
            free.remove(i + 1);
        }
        if i > 0 && free[i - 1].0 + free[i - 1].1 == free[i].0 {
            free[i - 1].1 += free[i].1;
            free.remove(i);
        }
        self.used.fetch_sub(size, Relaxed);
    }

    fn max_available(&self, align: u64) -> u64 {
        let align = align.max(1);
        let free = self.free.lock().unwrap_or_else(|p| p.into_inner());
        free.iter().map(|&(s, l)| (s + l).saturating_sub(s.div_ceil(align) * align)).max().unwrap_or(0)
    }
}

pub struct NmbHeap {
    pub(crate) inner: Arc<HeapInner>,
    pub(crate) device: DeviceRef,
    pub(crate) options: u64,
    purgeable: AtomicU64,
}

/// `newHeapWithDescriptor:`: type (0 automatic, 1 placement), size, resource options. Sparse heaps are not made.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_new(device: *mut NmbDevice, kind: u64, size: u64, options: u64) -> *mut NmbHeap {
    guard(std::ptr::null_mut(), || {
        let d = get(device)?;
        if kind > 1 {
            return Err(format!("heap type {kind}: only automatic and placement heaps are made"));
        }
        let class = Options(options).class();
        // A lazy heap takes its block at its first placement (`lazy_heaps`): its size is rt's block length for it, the
        // size rounded up to rt's 64 KiB granule.
        let lazy = lazy_heaps();
        let inner = if lazy {
            let size = size.max(1).checked_next_multiple_of(64 << 10).ok_or("heap: its size is past 64 bits")?;
            Arc::new(HeapInner { placement: kind == 1, ..HeapInner::new(None, class, true, size) })
        } else {
            let block = d.device.take_block(class, size.max(1)).map_err(e("heap"))?;
            let size = block.len;
            Arc::new(HeapInner { placement: kind == 1, ..HeapInner::new(Some(block), class, false, size) })
        };
        let mut heaps = HEAPS.lock().unwrap_or_else(|p| p.into_inner());
        if heaps.len() >= 64 {
            heaps.retain(|heap| heap.strong_count() > 0);
        }
        heaps.push(Arc::downgrade(&inner));
        drop(heaps);
        Ok(boxed(NmbHeap { inner, device: d as *const NmbDevice, options, purgeable: AtomicU64::new(2) }))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_release(heap: *mut NmbHeap) {
    release(heap)
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_size(heap: *const NmbHeap) -> u64 {
    guard(0, || Ok(get(heap)?.inner.size))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_used_size(heap: *const NmbHeap) -> u64 {
    guard(0, || Ok(get(heap)?.inner.used.load(Relaxed)))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_allocated_size(heap: *const NmbHeap) -> u64 {
    guard(0, || Ok(get(heap)?.inner.size))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_max_available_size(heap: *const NmbHeap, alignment: u64) -> u64 {
    guard(0, || Ok(get(heap)?.inner.max_available(alignment)))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_set_purgeable_state(heap: *const NmbHeap, state: u64) -> u64 {
    guard(0, || Ok(purgeable(&get(heap)?.purgeable, state)))
}

/// A buffer in the heap: an automatic heap places it, a placement heap takes `offset` (`u64::MAX`: automatic placement).
#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_new_buffer(heap: *const NmbHeap, length: u64, options: u64, offset: u64) -> *mut NmbBuffer {
    guard(std::ptr::null_mut(), || {
        let h = get(heap)?;
        let d = device_of(h.device);
        let length = length.max(1);
        let (at, placed) = if offset == u64::MAX {
            let sa = super::device::heap_buffer(d, length, options);
            let at = h.inner.place(sa.size, sa.align).ok_or("the heap has no room")?;
            (at, Some((at, sa.size)))
        } else {
            (offset, None)
        };
        // The heap's block, taken here where a lazy heap holds none (`HeapInner::enter`).
        let range = match h.inner.enter(&d.device) {
            Ok(range) => range,
            Err(why) => {
                h.inner.unplace(placed);
                return Err(why);
            }
        };
        match d.device.new_heap_buffer(range, at, length) {
            Ok(buffer) => {
                h.inner.reached(at.saturating_add(placed.map_or(length, |(_, size)| size)));
                let key =
                    MemoryKey::Block { block: range.block.get() as u64, start: at, end: at.saturating_add(length) };
                Ok(boxed(NmbBuffer::new_with_key(buffer, h.device, key, Hold::Heap(h.inner.clone(), placed), options)))
            }
            Err(why) => {
                h.inner.gone(placed);
                Err(format!("heap buffer: {why}"))
            }
        }
    })
}

/// `heapBufferSizeAndAlignWithLength:options:`.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_heap_buffer_size_and_align(
    device: *const NmbDevice,
    length: u64,
    options: u64,
    out: *mut u64,
) -> bool {
    guard(false, || {
        let sa = super::device::heap_buffer(get(device)?, length, options);
        let out = super::words(out as *const u64, 2, "answer")?.as_ptr() as *mut u64;
        // SAFETY: the header's two words.
        unsafe { (*out, *out.add(1)) = (sa.size, sa.align) };
        Ok(true)
    })
}

#[cfg(test)]
mod tests {
    use super::slab_is_idle_enough;
    use std::time::{Duration, Instant};

    #[test]
    fn slab_idle_trim_honors_idle_ms() {
        let now = Instant::now();
        let just_emptied = now - Duration::from_millis(50);
        let stale = now - Duration::from_millis(2500);
        // Memory-pressure trim (idle_ms == 0) frees any empty slab immediately.
        assert!(slab_is_idle_enough(None, now, 0));
        assert!(slab_is_idle_enough(Some(just_emptied), now, 0));
        // Periodic idle trim (watchIdleMemory, 2000 ms) keeps recently emptied slabs warm and frees stale ones.
        assert!(!slab_is_idle_enough(None, now, 2000));
        assert!(!slab_is_idle_enough(Some(just_emptied), now, 2000));
        assert!(slab_is_idle_enough(Some(stale), now, 2000));
    }

    /// METAL2VULKAN_LAZY_HEAPS: on only for exactly `1`.
    #[test]
    fn heaps_are_lazy_only_where_switched_on() {
        use super::lazy_heaps_of;
        for (value, lazy) in
            [(None, false), (Some(""), false), (Some("0"), false), (Some("01"), false), (Some("1"), true)]
        {
            assert_eq!(lazy_heaps_of(value), lazy, "{value:?}");
        }
    }

    /// A lazy heap's block goes at once under memory pressure and otherwise only once the heap has held nothing for the
    /// trim's idle time; a heap that never held a resource has no time to count from.
    #[test]
    fn an_empty_lazy_heap_gives_its_block_back_after_the_idle_time() {
        use super::heap_is_idle_enough;
        let now = Instant::now();
        assert!(heap_is_idle_enough(None, now, 0));
        assert!(heap_is_idle_enough(Some(now), now, 0));
        assert!(!heap_is_idle_enough(None, now, 2000));
        assert!(!heap_is_idle_enough(Some(now - Duration::from_millis(1500)), now, 2000));
        assert!(heap_is_idle_enough(Some(now - Duration::from_millis(2500)), now, 2000));
    }

    /// A lazy heap with no block: its placements are counted and given back, it answers its size and no block, the
    /// census counts no bytes of rt for it, and a trim has nothing to give back; a heap that is not lazy is never trimmed.
    #[test]
    fn a_lazy_heap_without_a_block_holds_no_memory() {
        use super::{heap_census, HeapInner, HEAPS};
        use std::sync::atomic::Ordering::Relaxed;
        use std::sync::Arc;
        let size = 288 << 20;
        let heap = Arc::new(HeapInner::new(None, metal2vulkan_runtime::MemoryClass::Private, true, size));
        HEAPS.lock().unwrap_or_else(|p| p.into_inner()).push(Arc::downgrade(&heap));
        assert_eq!(heap.block_id(), None);
        assert!(!heap.backed());
        let at = heap.place(4096, 4096).expect("room");
        assert_eq!(heap.used.load(Relaxed), 4096);
        heap.unplace(Some((at, 4096)));
        assert_eq!(heap.used.load(Relaxed), 0);
        assert_eq!(heap.max_available(1), size);
        let (count, bytes, used, top, _) = heap_census();
        assert!(count >= 1);
        assert_eq!((bytes, used), (0, 0), "an unbacked heap counts no bytes");
        assert_eq!(top[0], (size, 0), "and is still named among the biggest");
        let now = Instant::now();
        assert!(!heap.trim(now, 0), "nothing to give back");
        // A resource that went leaves the heap empty from then on.
        {
            let mut backing = heap.backing.lock().unwrap();
            backing.live = 1;
        }
        heap.gone(None);
        let backing = heap.backing.lock().unwrap();
        assert_eq!(backing.live, 0);
        assert!(backing.empty_since.is_some());
        drop(backing);
        let eager = HeapInner::new(None, metal2vulkan_runtime::MemoryClass::Private, false, size);
        assert!(!eager.trim(now, 0), "a heap that is not lazy keeps its block");
    }

    /// The bytes' mark: the same for the same bytes, another for one byte's change anywhere (a round's word, the
    /// tail), for another length, and never 0.
    #[test]
    fn a_mark_of_bytes_moves_with_any_byte() {
        use super::bytes_mark;
        let mut bytes: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        let mark = |bytes: &[u8]| unsafe { bytes_mark(bytes.as_ptr(), bytes.len()) };
        let first = mark(&bytes);
        assert_eq!(mark(&bytes.clone()), first);
        assert_ne!(first, 0);
        for at in [0, 7, 8, 31, 32, 500, 991, 992, 999] {
            bytes[at] ^= 0x40;
            assert_ne!(mark(&bytes), first, "byte {at}");
            bytes[at] ^= 0x40;
        }
        assert_eq!(mark(&bytes), first);
        assert_ne!(mark(&bytes[..999]), first);
        assert_ne!(mark(&[]), 0);
        assert_ne!(mark(&[0; 64]), mark(&[0; 96]));
    }

    /// A heap's reach is the furthest end of any resource made in it, never past its size, and stays once the
    /// resource went; with it the heap answers whether it holds a block and how many resources.
    #[test]
    fn a_heap_s_reach_is_the_furthest_end_placed_in_it() {
        use super::HeapInner;
        use std::sync::atomic::Ordering::Relaxed;
        let size = 260 << 20;
        let heap = HeapInner::new(None, metal2vulkan_runtime::MemoryClass::Private, true, size);
        assert_eq!((heap.reach.load(Relaxed), heap.placement), (0, false));
        heap.reached(40 << 20);
        heap.reached(8 << 20);
        assert_eq!(heap.reach.load(Relaxed), 40 << 20);
        heap.reached(u64::MAX);
        assert_eq!(heap.reach.load(Relaxed), size, "never past the heap");
        heap.backing.lock().unwrap().live = 3;
        assert_eq!(heap.held(), (false, 3));
    }
}
