// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest-side VideoToolbox paravirtualization IOKit driver (`AppleVideoToolboxParavirtualizationDriver` /
//! `AppleVideoToolboxParavirtualizationUserClient`) for `ikernel`.
//!
//! Ports OneiOS's proven hosted VideoToolbox paravirtualization stack (`DroidVMVTParavirt.cpp`,
//! `DroidVMVTHost.cpp`, `staged/codec.rs`, `staged/codec_decode.rs`, `staged/codec_paravirt.rs`, and commits
//! `3178358a` / `79c4921c`) directly into `ikernel`'s native Rust user-space kernel.
//!
//! Architecture:
//! - Guest processes (`com.apple.WebKit.GPU`, `videocodecd`, `cameracaptured`, `chronod`, etc.) discover
//!   `AppleVideoToolboxParavirtualizationDriver` under `IOResources` and open user client type `0`
//!   (`AppleVideoToolboxParavirtualizationUserClient`) via `VideoToolboxParavirtualizationSupport.framework`.
//! - Selectors `0..=4` and notification port type `0` provide the shared send buffer (16 KiB..64 MiB) and
//!   256 KiB `IOSharedDataQueue` ring for Apple's big-endian `vtpv` FigAtom / `bplist00` messages.
//! - Each user client connects over `<scratch>/codec.sock` (`OCDC` v1, same-UID `SO_PEERCRED` verified) to
//!   `xnuhost`'s `codec_link::CodecServer`, which drives OneiOS's existing `bin/oneios-encoder` NDK MediaCodec
//!   hardware helper lazily for both decode (`H.264`, `HEVC`, `VP9`, `AV1` -> `NV12`) and encode (`H.264`,
//!   `HEVC` from `NV12`/`P010` frames, packed BGRA streaming frames, and iOS 27 HEIC tiles).
//! - Decoded frames arrive in the client's isolated `O_RDONLY` shared memfd pool and are transferred into guest
//!   `420v` `IOSurface`s using a persistent multi-threaded `StripPool` (never single-threaded), wrapped with
//!   `iosurface::hold` + `iosurface::trap(2)` + `iosurface::trap(3)` + `iosurface::unhold` so `ikernel-gpuhost`
//!   invalidates GPU caches and bumps `kStSeed`. `Dpba`/`Epba`/`TEsa` align rows and planes to
//!   `gpu::surface_row_alignment().max(64)` (256 bytes on `reims-vgpu`) so `RgfxIOSurface::placeInPlace()` hits
//!   its zero-copy fast path for 360p/480p/720p/1080p/4K streams.
//! - Event-driven throughout (`poll(2)` + `eventfd` + `Condvar`, zero `sleep`, zero polling loops, zero
//!   realtime threads). Selector 3 never waits on a guest reply (`VideoToolboxParavirtualizationSupport` holds
//!   its transport lock across selector 3).

use core::ffi::{c_char, c_void, CStr};
use core::mem::{size_of, zeroed};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

// ---- Public IOKit Registry Metadata ------------------------------------------------------------------------

pub const SERVICE_NAME: &[u8] = b"AppleVideoToolboxParavirtualizationDriver";
pub const USER_CLIENT_CLASS: &[u8] = b"AppleVideoToolboxParavirtualizationUserClient";
/// Matches hosted edit 8 (`3178358a`): grants WebKit GPU/WebContent and `videocodecd` access.
pub const SANDBOX_GRANT: &[u8] = b"com.apple.WebKit*,videocodecd";

// ---- IOKit ABI Constants -----------------------------------------------------------------------------------

#[allow(non_upper_case_globals)]
pub const kIOReturnSuccess: i32 = 0;
#[allow(non_upper_case_globals)]
pub const kIOReturnError: i32 = 0xe000_02bc_u32 as i32;
#[allow(non_upper_case_globals)]
pub const kIOReturnNoMemory: i32 = 0xe000_02bd_u32 as i32;
#[allow(non_upper_case_globals)]
pub const kIOReturnNoDevice: i32 = 0xe000_02c0_u32 as i32;
#[allow(non_upper_case_globals)]
pub const kIOReturnBadArgument: i32 = 0xe000_02c2_u32 as i32;
#[allow(non_upper_case_globals)]
pub const kIOReturnUnsupported: i32 = 0xe000_02c7_u32 as i32;

// VideoToolbox OSStatus error codes (CoreMedia / VideoToolbox VTErrors.h).
const VT_PROPERTY_NOT_SUPPORTED: i32 = -12900;
const VT_PARAMETER_ERR: i32 = -12902;
const VT_INVALID_SESSION: i32 = -12903;
const VT_ALLOC_FAILED: i32 = -12904;
const VT_NO_DECODER: i32 = -12906;
const VT_NO_ENCODER: i32 = -12908;
const VT_BAD_DATA: i32 = -12909;
const VT_UNSUPPORTED_FORMAT: i32 = -12910;
const VT_MALFUNCTION: i32 = -12911;
const VT_ENCODER_MALFUNCTION: i32 = -12912;

// Transport sizing (matches `DroidVMVTParavirt.cpp`).
const PAGE_BYTES: u64 = 0x4000;
const FIRST_SEND_BYTES: u64 = 0x4000;
const MAX_SEND_BYTES: u64 = 64u64 << 20;
const QUEUE_CAPACITY: u32 = 256 * 1024;
const QUEUE_HEADER_BYTES: usize = 12;
const QUEUE_MAP_BYTES: u64 =
    ((QUEUE_HEADER_BYTES as u64 + QUEUE_CAPACITY as u64 + PAGE_BYTES - 1) / PAGE_BYTES) * PAGE_BYTES;
const MAX_SURFACES: usize = 5;
const MAX_GUEST_MESSAGE: usize = 16384;
const MIN_CODED_SIZE: u32 = 96;
const MAX_DECODABLE_DIM: u32 = 4096;
const MAX_ENCODABLE_DIM: u32 = 16384;
const HOST_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const MIN_PARALLEL_ROWS: usize = 32;

// ---- `OCDC` v1 Wire Constants (must match `runtime/xnuhost/src/ikernel_host/codec_link.rs`) ----------------

pub const OCDC_MAGIC: [u8; 4] = *b"OCDC";
pub const OCDC_VERSION: u32 = 1;
pub const OCDC_HEADER_LEN: usize = 16;
pub const OCDC_MAX_PAYLOAD: usize = 32 << 20;

pub const MSG_HELLO: u16 = 0x0001;
pub const MSG_OPEN: u16 = 0x0002;
pub const MSG_FEED: u16 = 0x0003;
pub const MSG_RELEASE: u16 = 0x0004;
pub const MSG_DRAIN: u16 = 0x0005;
pub const MSG_RESTART: u16 = 0x0006;
pub const MSG_CLOSE: u16 = 0x0007;
pub const MSG_HELLO_REPLY: u16 = 0x0081;
pub const MSG_OPENED: u16 = 0x0082;
pub const MSG_FRAME: u16 = 0x0083;
pub const MSG_EOS: u16 = 0x0084;

pub const MSG_ENC_OPEN: u16 = 0x0010;
pub const MSG_ENC_FEED: u16 = 0x0011;
pub const MSG_ENC_DRAIN: u16 = 0x0012;
pub const MSG_ENC_SET_BITRATE: u16 = 0x0013;
pub const MSG_ENC_CLOSE: u16 = 0x0014;
pub const MSG_ENC_OPENED: u16 = 0x0090;
pub const MSG_ENC_CODED: u16 = 0x0091;
pub const MSG_ENC_EOS: u16 = 0x0092;
pub const MSG_ENC_ERROR: u16 = 0x0093;

const MEDIA_PIXFMT_NV12: u32 = u32::from_le_bytes(*b"NV12");
const MEDIA_PIXFMT_P010: u32 = u32::from_le_bytes(*b"P010");
const PIXEL_FORMAT_BGRA: u32 = cc(b"BGRA");

// ---- `ikernel` IOKit Method Request / Response (matches `baseband.rs` idiom) -------------------------------

/// Request arguments passed from `iokit.rs` (`io_connect_method` / `io_connect_async_method`).
pub struct MethodRequest<'a> {
    pub selector: u32,
    pub scalars: &'a [u64],
    pub struct_in: &'a [u8],
    pub scalar_out_count: usize,
    pub struct_out_cap: usize,
    pub async_port: u32,
    pub async_ref: [u64; 8],
    pub async_ref_count: usize,
}

/// Output scalars / structure returned to `iokit.rs`.
#[derive(Default, Debug, Clone)]
pub struct MethodResponse {
    pub scalars: Vec<u64>,
    pub struct_out: Vec<u8>,
}

// ---- `ikernel` vs Standalone Host Test Bridge --------------------------------------------------------------

#[derive(Clone, Copy, Default, Debug)]
struct SurfacePlane {
    width: u64,
    height: u64,
    offset: u64,
    bytes_per_row: u64,
}

#[derive(Clone, Copy, Default, Debug)]
struct SurfaceLayout {
    alloc_size: u64,
    pixel_format: u32,
    plane_count: u32,
    /// Plane zero carries the visible layout for a packed BGRA surface.
    planes: [SurfacePlane; 2],
}

mod host_bridge {
    use super::*;

    pub fn log_line(msg: &str) {
        let mut buf = [0u8; 320];
        let prefix = b"ikernel: codec: ";
        let mut at = 0usize;
        buf[..prefix.len()].copy_from_slice(prefix);
        at += prefix.len();
        let copy = msg.len().min(buf.len() - at - 1);
        buf[at..at + copy].copy_from_slice(&msg.as_bytes()[..copy]);
        at += copy;
        buf[at] = b'\n';
        at += 1;
        // SAFETY: async-signal-safe write to stderr.
        unsafe {
            let _ = libc::write(2, buf.as_ptr().cast(), at);
        }
    }

    #[cfg(not(test))]
    pub fn surface_row_alignment() -> u32 {
        crate::gpu::surface_row_alignment().max(64)
    }

    #[cfg(test)]
    pub fn surface_row_alignment() -> u32 {
        // Matches `ikernel-gpuhost` / `reims-vgpu` 256-byte row alignment.
        256
    }

    #[cfg(not(test))]
    pub fn map_guest_anon(size: u64) -> Option<u64> {
        let mut addr = 0u64;
        let rc =
            crate::vm::map_anon(&mut addr, size, 0, 1 /* VM_FLAGS_ANYWHERE */, libc::PROT_READ | libc::PROT_WRITE);
        (rc == 0 && addr != 0).then_some(addr)
    }

    #[cfg(test)]
    pub fn map_guest_anon(size: u64) -> Option<u64> {
        // SAFETY: anonymous private RW mapping for unit tests.
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED || p.is_null() {
            None
        } else {
            Some(p as u64)
        }
    }

    #[cfg(not(test))]
    pub fn unmap_guest(addr: u64, size: u64) {
        if addr != 0 && size != 0 {
            let _ = crate::vm::deallocate(addr, size);
        }
    }

    #[cfg(test)]
    pub fn unmap_guest(addr: u64, size: u64) {
        if addr != 0 && size != 0 {
            // SAFETY: unmaps a mapping created by `map_guest_anon`.
            unsafe {
                libc::munmap(addr as *mut c_void, size as usize);
            }
        }
    }

    #[cfg(not(test))]
    pub fn notify_port(port: u32) {
        if port == 0 {
            return;
        }
        let msg: [u32; 6] = [20 /* MAKE_SEND */, 24, port, 0, 0, 0];
        // SAFETY: `[u32; 6]` is POD with 24 initialized bytes.
        let bytes = unsafe { core::slice::from_raw_parts(msg.as_ptr().cast::<u8>(), 24) };
        let _ = crate::ipc::kernel_send(port, 20, bytes, 0);
    }

    #[cfg(test)]
    pub fn notify_port(port: u32) {
        if port == 0 {
            return;
        }
        let state = test_notify_state();
        let mut count = state.0.lock().unwrap_or_else(PoisonError::into_inner);
        *count = count.wrapping_add(1);
        state.1.notify_all();
    }

    #[cfg(test)]
    pub fn test_notify_state() -> &'static (Mutex<u64>, Condvar) {
        static STATE: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();
        STATE.get_or_init(|| (Mutex::new(0), Condvar::new()))
    }

    #[cfg(not(test))]
    pub fn spawn_host_thread(
        main: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> Option<libc::pthread_t> {
        let mut tid: libc::pthread_t = 0;
        if crate::signals::create_host_thread(&mut tid, ptr::null(), main, arg) == 0 {
            Some(tid)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub fn spawn_host_thread(
        main: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> Option<libc::pthread_t> {
        let mut tid: libc::pthread_t = 0;
        // SAFETY: spawns a standard non-realtime pthread running `main(arg)`.
        if unsafe { libc::pthread_create(&mut tid, ptr::null(), main, arg) } == 0 {
            Some(tid)
        } else {
            None
        }
    }

    pub fn join_host_thread(tid: libc::pthread_t) {
        // SAFETY: joins a non-detached thread created by `spawn_host_thread`.
        unsafe {
            libc::pthread_join(tid, ptr::null_mut());
        }
    }

    // Dispatch only needs the format. Leave GPU writeback and the CPU lock to the encoder worker.
    #[cfg(not(test))]
    pub fn surface_format(id: u32) -> u32 {
        let mut props = crate::iosurface::Props::default();
        let mut base = ptr::null_mut();
        if !crate::iosurface::hold(id, &mut props, &mut base) {
            return 0;
        }
        crate::iosurface::unhold(id);
        props.pixel_format
    }

    #[cfg(test)]
    pub fn surface_format(id: u32) -> u32 {
        test_surfaces().lock().unwrap_or_else(PoisonError::into_inner).get(&id).map_or(0, |s| s.layout.pixel_format)
    }

    /// Holds a guest `IOSurface` by ID, locks it for CPU write or read, runs `f(layout, ptr)`,
    /// unlocks it (bumping `kStSeed` and notifying `ikernel-gpuhost` on writable unlock), and unholds it.
    #[cfg(not(test))]
    pub fn with_surface<R>(id: u32, read_only: bool, f: impl FnOnce(&SurfaceLayout, *mut u8) -> R) -> Option<R> {
        let mut props = crate::iosurface::Props::default();
        let mut base: *mut c_void = ptr::null_mut();
        if !crate::iosurface::hold(id, &mut props, &mut base) {
            return None;
        }
        if base.is_null() {
            crate::iosurface::unhold(id);
            return None;
        }
        let flags = if read_only { 1u64 } else { 0u64 };
        let lock_rc = crate::iosurface::trap(2, &[u64::from(id), flags, 0]);
        let res = if lock_rc == 0 {
            let plane_zero = if props.plane_count == 0
                && props.pixel_format == PIXEL_FORMAT_BGRA
                && props.bytes_per_element == 4
                && props.element_width == 1
                && props.element_height == 1
            {
                SurfacePlane {
                    width: props.width,
                    height: props.height,
                    offset: props.offset,
                    bytes_per_row: props.bytes_per_row,
                }
            } else if props.plane_count != 0 {
                SurfacePlane {
                    width: props.planes[0].width,
                    height: props.planes[0].height,
                    offset: props.planes[0].offset,
                    bytes_per_row: props.planes[0].bytes_per_row,
                }
            } else {
                SurfacePlane::default()
            };
            let layout = SurfaceLayout {
                alloc_size: props.alloc_size,
                pixel_format: props.pixel_format,
                plane_count: props.plane_count,
                planes: [
                    plane_zero,
                    SurfacePlane {
                        width: props.planes[1].width,
                        height: props.planes[1].height,
                        offset: props.planes[1].offset,
                        bytes_per_row: props.planes[1].bytes_per_row,
                    },
                ],
            };
            Some(f(&layout, base.cast::<u8>()))
        } else {
            None
        };
        if lock_rc == 0 {
            let _ = crate::iosurface::trap(3, &[u64::from(id), flags, 0]);
        }
        crate::iosurface::unhold(id);
        res
    }

    #[cfg(test)]
    pub struct TestSurface {
        pub layout: SurfaceLayout,
        pub pixels: Vec<u8>,
        pub seed: u32,
        pub locks: u32,
        pub unlocks: u32,
    }

    #[cfg(test)]
    pub fn test_surfaces() -> &'static Mutex<HashMap<u32, TestSurface>> {
        static SURFACES: OnceLock<Mutex<HashMap<u32, TestSurface>>> = OnceLock::new();
        SURFACES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    #[cfg(test)]
    pub fn with_surface<R>(id: u32, read_only: bool, f: impl FnOnce(&SurfaceLayout, *mut u8) -> R) -> Option<R> {
        let mut map = test_surfaces().lock().unwrap_or_else(PoisonError::into_inner);
        let surf = map.get_mut(&id)?;
        surf.locks += 1;
        let layout = surf.layout;
        let out = f(&layout, surf.pixels.as_mut_ptr());
        surf.unlocks += 1;
        if !read_only {
            surf.seed += 1;
        }
        Some(out)
    }
}

// ---- Persistent Multi-Threaded Row-Strip Pool (no single-threaded frame copies, no sleep) ------------------

struct StripJob {
    func: fn(usize, usize, usize),
    ctx: usize,
    total_rows: usize,
    workers: usize,
}

struct StripState {
    gen: u64,
    remaining: usize,
    job: Option<StripJob>,
    stop: bool,
}

struct StripPool {
    state: Arc<(Mutex<StripState>, Condvar)>,
    threads: Vec<libc::pthread_t>,
}

struct StripWorkerArg {
    state: Arc<(Mutex<StripState>, Condvar)>,
    slot: usize,
}

extern "C" fn strip_worker_entry(arg: *mut c_void) -> *mut c_void {
    // SAFETY: boxed in `StripPool::new` and owned exclusively by this worker thread.
    let arg = unsafe { Box::from_raw(arg.cast::<StripWorkerArg>()) };
    let (lock, cv) = &*arg.state;
    let mut seen_gen = 0u64;
    loop {
        let job = {
            let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while !g.stop && g.gen == seen_gen {
                g = cv.wait(g).unwrap_or_else(PoisonError::into_inner);
            }
            if g.stop {
                break;
            }
            seen_gen = g.gen;
            g.job.as_ref().map(|j| (j.func, j.ctx, j.total_rows, j.workers))
        };
        if let Some((func, ctx, total_rows, workers)) = job {
            let start = total_rows * arg.slot / workers;
            let end = total_rows * (arg.slot + 1) / workers;
            if start < end {
                func(ctx, start, end);
            }
            let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
            g.remaining = g.remaining.saturating_sub(1);
            if g.remaining == 0 {
                cv.notify_all();
            }
        }
    }
    ptr::null_mut()
}

impl StripPool {
    fn new(worker_count: usize) -> Self {
        let count = worker_count.clamp(1, 4);
        let state = Arc::new((Mutex::new(StripState { gen: 0, remaining: 0, job: None, stop: false }), Condvar::new()));
        let mut threads = Vec::new();
        // Worker 0 executes on the calling thread; spawn `1..count` helper threads.
        for slot in 1..count {
            let arg = Box::into_raw(Box::new(StripWorkerArg { state: state.clone(), slot }));
            if let Some(tid) = host_bridge::spawn_host_thread(strip_worker_entry, arg.cast()) {
                threads.push(tid);
            } else {
                // SAFETY: thread failed to spawn; reclaim boxed argument.
                unsafe {
                    drop(Box::from_raw(arg));
                }
            }
        }
        Self { state, threads }
    }

    fn run_rows(&self, total_rows: usize, ctx: usize, func: fn(usize, usize, usize)) {
        if total_rows == 0 {
            return;
        }
        let workers = self.threads.len() + 1;
        if workers <= 1 || total_rows < MIN_PARALLEL_ROWS {
            func(ctx, 0, total_rows);
            return;
        }
        let (lock, cv) = &*self.state;
        {
            let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
            g.gen = g.gen.wrapping_add(1);
            g.remaining = workers - 1;
            g.job = Some(StripJob { func, ctx, total_rows, workers });
            cv.notify_all();
        }
        let end0 = total_rows / workers;
        if end0 > 0 {
            func(ctx, 0, end0);
        }
        let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while g.remaining > 0 {
            g = cv.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
        g.job = None;
    }
}

impl Drop for StripPool {
    fn drop(&mut self) {
        let (lock, cv) = &*self.state;
        {
            let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
            g.stop = true;
            cv.notify_all();
        }
        for tid in self.threads.drain(..) {
            host_bridge::join_host_thread(tid);
        }
    }
}

static STRIP_POOL: Mutex<Option<Arc<StripPool>>> = Mutex::new(None);
static STRIP_POOL_LOCK: Mutex<()> = Mutex::new(());

fn strip_pool() -> Arc<StripPool> {
    let mut g = STRIP_POOL.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(pool) = g.as_ref() {
        return pool.clone();
    }
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    let pool = Arc::new(StripPool::new(cpus.clamp(2, 4)));
    *g = Some(pool.clone());
    pool
}

fn with_strip_pool_rows(total_rows: usize, ctx: usize, func: fn(usize, usize, usize)) {
    let _serial = STRIP_POOL_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    strip_pool().run_rows(total_rows, ctx, func);
}

// ---- Parallel Frame Copy and Conversion Helpers ------------------------------------------------------------

struct PlaneCopyCtx {
    src: *const u8,
    src_stride: usize,
    dst: *mut u8,
    dst_stride: usize,
    row_bytes: usize,
}

fn copy_plane_rows(ctx: usize, start: usize, end: usize) {
    // SAFETY: `ctx` points to a stack-pinned `PlaneCopyCtx` alive for the entire `run_rows` barrier;
    // disjoint `[start, end)` row ranges never alias across worker threads.
    let c = unsafe { &*(ctx as *const PlaneCopyCtx) };
    for y in start..end {
        unsafe {
            ptr::copy_nonoverlapping(c.src.add(y * c.src_stride), c.dst.add(y * c.dst_stride), c.row_bytes);
        }
    }
}

/// Copies a decoded NV12 frame from the `O_RDONLY` host pool into a guest `420v` `IOSurface` using
/// parallel row strips across both luma and chroma planes.
fn copy_nv12_to_surface(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: u32,
    surface: &SurfaceLayout,
    surface_base: *mut u8,
) -> bool {
    if surface.plane_count < 2 || src_w == 0 || src_h == 0 || src_stride < src_w {
        return false;
    }
    let p0 = surface.planes[0];
    let p1 = surface.planes[1];
    let copy_w = (src_w as usize).min(p0.width as usize).min(p0.bytes_per_row as usize);
    let copy_h = (src_h as usize).min(p0.height as usize);
    let chroma_h = copy_h.div_ceil(2).min(p1.height as usize);
    let chroma_w = copy_w.min(p1.bytes_per_row as usize);
    let src_stride = src_stride as usize;
    let src_luma_bytes = src_stride.saturating_mul(src_h as usize);
    let src_chroma_bytes = src_stride.saturating_mul(chroma_h);
    if src_luma_bytes.saturating_add(src_chroma_bytes) > src.len() {
        return false;
    }
    let dst_p0_end = (p0.offset as usize).saturating_add((p0.bytes_per_row as usize).saturating_mul(copy_h));
    let dst_p1_end = (p1.offset as usize).saturating_add((p1.bytes_per_row as usize).saturating_mul(chroma_h));
    if dst_p0_end > surface.alloc_size as usize || dst_p1_end > surface.alloc_size as usize {
        return false;
    }

    let y_ctx = PlaneCopyCtx {
        src: src.as_ptr(),
        src_stride,
        dst: unsafe { surface_base.add(p0.offset as usize) },
        dst_stride: p0.bytes_per_row as usize,
        row_bytes: copy_w,
    };
    with_strip_pool_rows(copy_h, (&y_ctx as *const PlaneCopyCtx) as usize, copy_plane_rows);

    let uv_ctx = PlaneCopyCtx {
        src: unsafe { src.as_ptr().add(src_luma_bytes) },
        src_stride,
        dst: unsafe { surface_base.add(p1.offset as usize) },
        dst_stride: p1.bytes_per_row as usize,
        row_bytes: chroma_w,
    };
    with_strip_pool_rows(chroma_h, (&uv_ctx as *const PlaneCopyCtx) as usize, copy_plane_rows);
    true
}

/// Returns sample size in bytes for supported encoder input `IOSurface` formats:
/// `1` for 8-bit (`420v`/`420f`), `2` for 10-bit P010 (`x420`/`xf20`), `0` otherwise.
fn surface_sample_bytes(pixel_format: u32) -> usize {
    if pixel_format == cc(b"420v") || pixel_format == cc(b"420f") {
        1
    } else if pixel_format == cc(b"x420") || pixel_format == cc(b"xf20") {
        2
    } else {
        0
    }
}

struct EncPackCtx {
    src_base: *const u8,
    src_offset: usize,
    src_stride: usize,
    src_sample_bytes: usize,
    src_limit_rows: usize,
    src_limit_cols: usize,
    origin_x: usize,
    origin_y: usize,
    dst: *mut u8,
    dst_w: usize,
    dst_sample_bytes: usize,
    is_chroma: bool,
}

fn pack_encoder_rows(ctx: usize, start: usize, end: usize) {
    // SAFETY: `ctx` is stack-pinned for the duration of `run_rows`; rows `[start, end)` are disjoint.
    let c = unsafe { &*(ctx as *const EncPackCtx) };
    let src_plane = unsafe { c.src_base.add(c.src_offset) };
    let dst_row_bytes = c.dst_w * c.dst_sample_bytes;
    let valid_cols = c.src_limit_cols.min(c.dst_w);
    let cols_samples = if c.is_chroma { valid_cols & !1usize } else { valid_cols };
    for y in start..end {
        let sy = c.origin_y + y.min(c.src_limit_rows.saturating_sub(1));
        let src_row = unsafe { src_plane.add(sy * c.src_stride + c.origin_x * c.src_sample_bytes) };
        let dst_row = unsafe { c.dst.add(y * dst_row_bytes) };
        if c.src_sample_bytes == c.dst_sample_bytes {
            let copy_bytes = cols_samples * c.dst_sample_bytes;
            unsafe {
                ptr::copy_nonoverlapping(src_row, dst_row, copy_bytes);
            }
            if cols_samples < c.dst_w && cols_samples > 0 {
                let unit = if c.is_chroma { 2 * c.dst_sample_bytes } else { c.dst_sample_bytes };
                let last_at = copy_bytes - unit;
                let mut at = copy_bytes;
                while at + unit <= dst_row_bytes {
                    unsafe {
                        ptr::copy_nonoverlapping(dst_row.add(last_at), dst_row.add(at), unit);
                    }
                    at += unit;
                }
            }
        } else if c.src_sample_bytes == 2 && c.dst_sample_bytes == 1 {
            // 10-bit P010 (`x420`/`xf20`) -> 8-bit NV12: take high byte of each little-endian u16.
            for x in 0..cols_samples {
                let hi = unsafe { *src_row.add(x * 2 + 1) };
                unsafe {
                    *dst_row.add(x) = hi;
                }
            }
            if cols_samples < c.dst_w && cols_samples > 0 {
                let step = if c.is_chroma { 2 } else { 1 };
                for x in cols_samples..c.dst_w {
                    let ref_x = cols_samples - step + (x - cols_samples) % step;
                    unsafe {
                        *dst_row.add(x) = *dst_row.add(ref_x);
                    }
                }
            }
        } else {
            // 8-bit (`420v`/`420f`) -> 10-bit P010: replicate byte (`v * 257`).
            for x in 0..cols_samples {
                let v = unsafe { *src_row.add(x) };
                unsafe {
                    *dst_row.add(x * 2) = v;
                    *dst_row.add(x * 2 + 1) = v;
                }
            }
            if cols_samples < c.dst_w && cols_samples > 0 {
                let step = if c.is_chroma { 2 } else { 1 };
                for x in cols_samples..c.dst_w {
                    let ref_x = cols_samples - step + (x - cols_samples) % step;
                    unsafe {
                        let a = *dst_row.add(ref_x * 2);
                        let b = *dst_row.add(ref_x * 2 + 1);
                        *dst_row.add(x * 2) = a;
                        *dst_row.add(x * 2 + 1) = b;
                    }
                }
            }
        }
    }
}

struct BgraPackCtx {
    src: *const u8,
    src_stride: usize,
    width: usize,
    height: usize,
    dst_y: *mut u8,
    dst_uv: *mut u8,
    coded_width: usize,
    coefficients: [[i32; 3]; 3],
}

fn pack_bgra_row_pairs(ctx: usize, start: usize, end: usize) {
    // SAFETY: the source crop is checked and immutable. Workers own disjoint luma and chroma rows.
    let ctx = unsafe { &*(ctx as *const BgraPackCtx) };
    let [y_coeff, cb_coeff, cr_coeff] = ctx.coefficients;
    let weight = |rgb: [i32; 3], c: [i32; 3]| rgb[0] * c[0] + rgb[1] * c[1] + rgb[2] * c[2];
    for pair in start..end {
        let rows = [pair * 2, pair * 2 + 1];
        let input = rows.map(|y| unsafe {
            let row = ctx.src.add(y.min(ctx.height - 1) * ctx.src_stride);
            core::slice::from_raw_parts(row, ctx.width * 4)
        });
        let mut luma = rows
            .map(|y| unsafe { core::slice::from_raw_parts_mut(ctx.dst_y.add(y * ctx.coded_width), ctx.coded_width) });
        let chroma =
            unsafe { core::slice::from_raw_parts_mut(ctx.dst_uv.add(pair * ctx.coded_width), ctx.coded_width) };
        for x in (0..ctx.coded_width).step_by(2) {
            let columns = [x, x + 1].map(|x| x.min(ctx.width - 1) * 4);
            let mut rgb_sum = [0; 3];
            for (src, dst) in input.iter().zip(luma.iter_mut()) {
                for (i, offset) in columns.into_iter().enumerate() {
                    let rgb = [i32::from(src[offset + 2]), i32::from(src[offset + 1]), i32::from(src[offset])];
                    dst[x + i] = (16 + ((weight(rgb, y_coeff) + 128) >> 8)) as u8;
                    for (sum, sample) in rgb_sum.iter_mut().zip(rgb) {
                        *sum += sample;
                    }
                }
            }
            chroma[x] = (128 + ((weight(rgb_sum, cb_coeff) + 512) >> 10)).clamp(16, 240) as u8;
            chroma[x + 1] = (128 + ((weight(rgb_sum, cr_coeff) + 512) >> 10)).clamp(16, 240) as u8;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_bgra_to_encoder(
    dst: &mut [u8],
    coded_w: u32,
    coded_h: u32,
    surface: &SurfaceLayout,
    surface_base: *const u8,
    origin_x: u32,
    origin_y: u32,
    area_w: u32,
    area_h: u32,
) -> bool {
    if surface.plane_count != 0 || coded_w & 1 != 0 || coded_h & 1 != 0 {
        return false;
    }
    let cw = coded_w as usize;
    let ch = coded_h as usize;
    let Some(y_bytes) = cw.checked_mul(ch) else { return false };
    if y_bytes == 0 || y_bytes > dst.len() || y_bytes / 2 > dst.len() - y_bytes {
        return false;
    }

    let src = surface.planes[0];
    let ox = u64::from(origin_x);
    let oy = u64::from(origin_y);
    let width = src.width.saturating_sub(ox).min(u64::from(area_w.min(coded_w)));
    let height = src.height.saturating_sub(oy).min(u64::from(area_h.min(coded_h)));
    if width == 0 || height == 0 || src.width.checked_mul(4).is_none_or(|row| row > src.bytes_per_row) {
        return false;
    }
    let Some(end) = (oy + height - 1)
        .checked_mul(src.bytes_per_row)
        .and_then(|row| row.checked_add(src.offset))
        .and_then(|row| row.checked_add((ox + width) * 4))
    else {
        return false;
    };
    if end > surface.alloc_size {
        return false;
    }
    let src_offset = (src.offset + oy * src.bytes_per_row + ox * 4) as usize;
    // Convert to limited-range NV12. Use BT.709 for HD mirroring and BT.601 for SD.
    let coefficients = if cw.max(ch) > 720 || cw.min(ch) > 576 {
        [[47, 157, 16], [-26, -87, 113], [113, -102, -11]]
    } else {
        [[66, 129, 25], [-38, -74, 112], [112, -94, -18]]
    };
    let (dst_y, dst_uv) = dst.split_at_mut(y_bytes);
    let ctx = BgraPackCtx {
        src: unsafe { surface_base.add(src_offset) },
        src_stride: src.bytes_per_row as usize,
        width: width as usize,
        height: height as usize,
        dst_y: dst_y.as_mut_ptr(),
        dst_uv: dst_uv.as_mut_ptr(),
        coded_width: cw,
        coefficients,
    };
    with_strip_pool_rows(ch / 2, (&ctx as *const BgraPackCtx) as usize, pack_bgra_row_pairs);
    true
}

/// Packs an area `(origin_x, origin_y, area_w, area_h)` of a guest 2-plane 4:2:0 `IOSurface` into tightly
/// packed NV12 (`dst_sample_bytes = 1`) or P010 (`dst_sample_bytes = 2`) of size `coded_w x coded_h` using
/// parallel row strips. Packed BGRA can also be converted to NV12. Any padding repeats edge pixels.
#[allow(clippy::too_many_arguments)]
fn copy_surface_to_encoder(
    dst: &mut [u8],
    dst_sample_bytes: usize,
    coded_w: u32,
    coded_h: u32,
    surface: &SurfaceLayout,
    surface_base: *const u8,
    origin_x: u32,
    origin_y: u32,
    area_w: u32,
    area_h: u32,
) -> bool {
    if surface.pixel_format == PIXEL_FORMAT_BGRA {
        return dst_sample_bytes == 1
            && copy_bgra_to_encoder(dst, coded_w, coded_h, surface, surface_base, origin_x, origin_y, area_w, area_h);
    }
    let src_sample_bytes = surface_sample_bytes(surface.pixel_format);
    if src_sample_bytes == 0 || (dst_sample_bytes != 1 && dst_sample_bytes != 2) || surface.plane_count < 2 {
        return false;
    }
    let cw = coded_w as usize;
    let ch = coded_h as usize;
    let need = cw.saturating_mul(ch).saturating_mul(3) / 2 * dst_sample_bytes;
    if need == 0 || dst.len() < need {
        return false;
    }
    let ox = (origin_x & !1) as usize;
    let oy = (origin_y & !1) as usize;
    let p0 = surface.planes[0];
    let p1 = surface.planes[1];
    if ox >= p0.width as usize || oy >= p0.height as usize {
        return false;
    }
    let avail_w = (p0.width as usize - ox).min(area_w as usize);
    let avail_h = (p0.height as usize - oy).min(area_h as usize);
    if avail_w == 0 || avail_h == 0 {
        return false;
    }
    let p0_need = (p0.offset as usize).saturating_add((oy + avail_h).saturating_mul(p0.bytes_per_row as usize));
    let chroma_oy = oy / 2;
    let chroma_avail_h = avail_h.div_ceil(2).min((p1.height as usize).saturating_sub(chroma_oy));
    let p1_need =
        (p1.offset as usize).saturating_add((chroma_oy + chroma_avail_h).saturating_mul(p1.bytes_per_row as usize));
    if p0_need > surface.alloc_size as usize || p1_need > surface.alloc_size as usize || chroma_avail_h == 0 {
        return false;
    }

    let y_ctx = EncPackCtx {
        src_base: surface_base,
        src_offset: p0.offset as usize,
        src_stride: p0.bytes_per_row as usize,
        src_sample_bytes,
        src_limit_rows: avail_h,
        src_limit_cols: avail_w,
        origin_x: ox,
        origin_y: oy,
        dst: dst.as_mut_ptr(),
        dst_w: cw,
        dst_sample_bytes,
        is_chroma: false,
    };
    with_strip_pool_rows(ch, (&y_ctx as *const EncPackCtx) as usize, pack_encoder_rows);

    let y_bytes = cw * ch * dst_sample_bytes;
    let uv_ctx = EncPackCtx {
        src_base: surface_base,
        src_offset: p1.offset as usize,
        src_stride: p1.bytes_per_row as usize,
        src_sample_bytes,
        src_limit_rows: chroma_avail_h,
        src_limit_cols: avail_w.max(2),
        origin_x: ox,
        origin_y: chroma_oy,
        dst: unsafe { dst.as_mut_ptr().add(y_bytes) },
        dst_w: cw,
        dst_sample_bytes,
        is_chroma: true,
    };
    with_strip_pool_rows(ch / 2, (&uv_ctx as *const EncPackCtx) as usize, pack_encoder_rows);
    true
}

// ---- Apple VideoToolbox Paravirtualization Wire (`vtpv` FigAtoms & `bplist00`) -----------------------------

pub const fn cc(s: &[u8; 4]) -> u32 {
    ((s[0] as u32) << 24) | ((s[1] as u32) << 16) | ((s[2] as u32) << 8) | (s[3] as u32)
}

const FLAG_REQUEST: u32 = 1;
const FLAG_HOST_REQUEST: u32 = 2;
const FLAG_REPLY: u32 = 4;
const FLAG_GUEST_REPLY: u32 = 8;
const FLAG_CONTINUATION: u32 = 0x10;
const VT_HEADER_BYTES: usize = 48;

#[inline]
fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}
#[inline]
fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}
#[inline]
fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

#[derive(Clone, Copy, Debug)]
struct Atom<'a> {
    kind: u32,
    body: &'a [u8],
}

fn next_atom<'a>(rest: &mut &'a [u8]) -> Option<Atom<'a>> {
    if rest.len() < 8 {
        return None;
    }
    let size = be32(rest) as usize;
    if size < 8 || size > rest.len() {
        return None;
    }
    let kind = be32(&rest[4..8]);
    let body = &rest[8..size];
    *rest = &rest[size..];
    Some(Atom { kind, body })
}

fn find_atom<'a>(mut data: &'a [u8], kind: u32) -> Option<Atom<'a>> {
    while let Some(a) = next_atom(&mut data) {
        if a.kind == kind {
            return Some(a);
        }
    }
    None
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VtHeader {
    pub msg_type: u32,
    pub flags: u32,
    pub uuid: [u8; 16],
    pub request: u64,
}

pub fn parse_vt_header(msg: &[u8]) -> Option<VtHeader> {
    if msg.len() < VT_HEADER_BYTES || be32(&msg[0..4]) as usize != VT_HEADER_BYTES || be32(&msg[4..8]) != cc(b"vtpv") {
        return None;
    }
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&msg[16..32]);
    Some(VtHeader { msg_type: be32(&msg[8..12]), flags: be32(&msg[12..16]), uuid, request: be64(&msg[32..40]) })
}

#[derive(Clone, Copy, Debug)]
struct VtParam<'a> {
    val_type: u32,
    value: &'a [u8],
}

fn find_param<'a>(mut msg: &'a [u8], key: u32) -> Option<VtParam<'a>> {
    while let Some(atom) = next_atom(&mut msg) {
        if atom.kind != cc(b"para") || atom.body.len() < 8 {
            continue;
        }
        if be32(&atom.body[0..4]) == key {
            return Some(VtParam { val_type: be32(&atom.body[4..8]), value: &atom.body[8..] });
        }
    }
    None
}

fn param_s32(msg: &[u8], key: u32) -> Option<i32> {
    let p = find_param(msg, key)?;
    if (p.val_type != cc(b"=s32") && p.val_type != cc(b"=u32")) || p.value.len() < 4 {
        return None;
    }
    Some(be32(p.value) as i32)
}

fn param_s64(msg: &[u8], key: u32) -> Option<i64> {
    let p = find_param(msg, key)?;
    if p.val_type != cc(b"=s64") || p.value.len() < 8 {
        return None;
    }
    Some(be64(p.value) as i64)
}

/// Borrow just the objects used by VideoToolbox. Bound every object by the offset table and
/// follow references only at the known nesting depths (dictionary, DataRateLimits array).
struct PropertyList<'a> {
    objects: &'a [u8],
    offsets: &'a [u8],
    offset_size: usize,
    ref_size: usize,
    top: usize,
}

fn unsigned(bytes: &[u8]) -> usize {
    bytes.iter().fold(0, |n, &b| n << 8 | usize::from(b))
}

impl<'a> PropertyList<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() < 40 || &bytes[..8] != b"bplist00" {
            return None;
        }
        let (body, trailer) = bytes.split_at(bytes.len() - 32);
        let offset_size = usize::from(trailer[6]);
        let ref_size = usize::from(trailer[7]);
        let count = unsigned(&trailer[8..16]);
        let top = unsigned(&trailer[16..24]);
        let table = unsigned(&trailer[24..]);
        if !(1..=8).contains(&offset_size) || !(1..=8).contains(&ref_size) || top >= count || table < 8 {
            return None;
        }
        let objects = body.get(..table)?;
        let offsets = body.get(table..)?.get(..count.checked_mul(offset_size)?)?;
        Some(Self { objects, offsets, offset_size, ref_size, top })
    }

    fn object(&self, index: usize) -> Option<(u8, &'a [u8])> {
        let entry = self.offsets.get(index.checked_mul(self.offset_size)?..)?.get(..self.offset_size)?;
        let offset = unsigned(entry);
        if offset < 8 {
            return None;
        }
        let (&marker, body) = self.objects.get(offset..)?.split_first()?;
        Some((marker, body))
    }

    fn collection(&self, index: usize, kind: u8, stride: usize) -> Option<&'a [u8]> {
        let (marker, mut body) = self.object(index)?;
        if marker >> 4 != kind {
            return None;
        }
        let mut len = usize::from(marker & 15);
        if len == 15 {
            let (&size, rest) = body.split_first()?;
            if !(0x10..=0x13).contains(&size) {
                return None;
            }
            let n = 1 << (size & 15);
            len = unsigned(rest.get(..n)?);
            body = &rest[n..];
        }
        body.get(..len.checked_mul(stride)?)
    }

    fn string(&self, index: usize) -> Option<&'a str> {
        let bytes = self.collection(index, 5, 1)?;
        // Only short ASCII property names and enumeration constants occur here.
        if bytes.len() > 128 {
            return None;
        }
        core::str::from_utf8(bytes).ok()
    }

    fn dictionary(&self) -> Option<impl Iterator<Item = (&'a str, usize)> + '_> {
        let refs = self.collection(self.top, 13, 2 * self.ref_size)?;
        let (keys, values) = refs.split_at(refs.len() / 2);
        Some(
            keys.chunks_exact(self.ref_size)
                .zip(values.chunks_exact(self.ref_size))
                .filter_map(|(key, val)| Some((self.string(unsigned(key))?, unsigned(val)))),
        )
    }

    fn number(&self, index: usize) -> Option<f64> {
        let (marker, body) = self.object(index)?;
        let n = match marker {
            0x10..=0x12 => unsigned(body.get(..1 << (marker & 15))?) as f64,
            0x13 => (be64(body.get(..8)?) as i64) as f64,
            0x22 => f64::from(f32::from_bits(be32(body.get(..4)?))),
            0x23 => f64::from_bits(be64(body.get(..8)?)),
            _ => return None,
        };
        n.is_finite().then_some(n)
    }

    fn boolean(&self, index: usize) -> Option<bool> {
        match self.object(index)?.0 {
            8 => Some(false),
            9 => Some(true),
            _ => self.number(index).map(|v| v != 0.0),
        }
    }

    fn data_rate_limit(&self, index: usize) -> Option<u32> {
        let refs = self.collection(index, 10, self.ref_size)?;
        let mut limit = None;
        for pair in refs.chunks_exact(2 * self.ref_size) {
            let (bytes, seconds) = pair.split_at(self.ref_size);
            let bytes = self.number(unsigned(bytes))?;
            let seconds = self.number(unsigned(seconds))?;
            if bytes > 0.0 && seconds > 0.0 {
                let bps = (bytes * 8.0 / seconds) as u32;
                if bps > 0 {
                    limit = Some(bps.min(limit.unwrap_or(u32::MAX)));
                }
            }
        }
        Some(limit.unwrap_or(0))
    }
}

pub fn parse_plist_string(p: &[u8]) -> Option<String> {
    let list = PropertyList::parse(p)?;
    Some(list.string(list.top)?.to_owned())
}

// reims-vgpu-video 3c238910, paravirt/{names,encoder}.rs: this is a frame option,
// independent of the session's keyframe interval and of the surface attachments.
fn force_key_frame(msg: &[u8]) -> bool {
    let Some(list) = find_param(msg, cc(b",fpr")).and_then(|p| PropertyList::parse(p.value)) else {
        return false;
    };
    let Some(mut entries) = list.dictionary() else {
        return false;
    };
    entries.any(|(key, value)| key == "EncoderForceKeyframe" && list.boolean(value) == Some(true))
}

// Hosted edit 13 (OneiOSCodecProps.h). The same table drives esup, eset/emul and ecop.
// An array (DataRateLimits) has no PropertyType entry in the supported dictionary.
const ENCODER_PROPERTIES: &[(&str, &str)] = &[
    ("AverageBitRate", "Number"),
    ("ConstantBitRate", "Number"),
    ("DataRateLimits", ""),
    ("ExpectedFrameRate", "Number"),
    ("MaxKeyFrameInterval", "Number"),
    ("MaxKeyFrameIntervalDuration", "Number"),
    ("AllowTemporalCompression", "Boolean"),
    ("AllowFrameReordering", "Boolean"),
    ("RealTime", "Boolean"),
    ("MaximizePowerEfficiency", "Boolean"),
    ("PrioritizeEncodingSpeedOverQuality", "Boolean"),
    ("ProfileLevel", "Enumeration"),
    ("H264EntropyMode", "Enumeration"),
];

fn encoder_properties(codec: u32) -> impl Iterator<Item = (&'static str, &'static str)> {
    ENCODER_PROPERTIES.iter().copied().filter(move |(name, _)| *name != "H264EntropyMode" || !is_hevc(codec))
}

#[derive(Default)]
struct EncoderProperties {
    numbers: HashMap<&'static str, f64>,
    hints: HashMap<&'static str, String>,
    limit_bps: u32,
}

impl EncoderProperties {
    fn set(&mut self, codec: u32, name: &str, list: &PropertyList<'_>, index: usize) {
        let Some((key, kind)) = encoder_properties(codec).find(|&(key, _)| key == name) else {
            return;
        };
        match kind {
            "Number" => {
                if let Some(n) = list.number(index) {
                    self.numbers.insert(key, n);
                }
            }
            "Boolean" => {
                if let Some(v) = list.boolean(index) {
                    self.numbers.insert(key, f64::from(v));
                }
            }
            "Enumeration" => {
                if let Some(s) = list.string(index) {
                    self.hints.insert(key, s.to_owned());
                }
            }
            _ => {
                if let Some(limit) = list.data_rate_limit(index) {
                    self.limit_bps = limit;
                }
            }
        }
    }

    fn copy(&self, codec: u32, name: &str, p: &mut Plist) -> Option<usize> {
        let (key, kind) = encoder_properties(codec).find(|&(key, _)| key == name)?;
        Some(match kind {
            "Number" => p.integer(self.numbers.get(key).copied().unwrap_or_default().round() as i64),
            "Boolean" => p.boolean(
                key != "AllowFrameReordering"
                    && self
                        .numbers
                        .get(key)
                        .map_or(matches!(key, "RealTime" | "AllowTemporalCompression"), |&n| n != 0.0),
            ),
            "Enumeration" => p.string(self.hints.get(key).map(String::as_str).unwrap_or(if key == "H264EntropyMode" {
                "CABAC"
            } else if is_hevc(codec) {
                "HEVC_Main_AutoLevel"
            } else {
                "H264_High_AutoLevel"
            })),
            _ if self.limit_bps > 0 => {
                let bytes = p.integer(i64::from(self.limit_bps / 8));
                let sec = p.integer(1);
                p.array(&[bytes, sec])
            }
            _ => p.array(&[]),
        })
    }

    fn controls(&self) -> EncoderControls {
        let number = |key: &str| self.numbers.get(key).copied().unwrap_or_default();
        let rounded = |key: &str| number(key).round() as u32;
        let fps = rounded("ExpectedFrameRate").min(240);
        let constant = rounded("ConstantBitRate");
        let mut bitrate = if constant > 0 { constant } else { rounded("AverageBitRate") };
        if self.limit_bps > 0 && (bitrate == 0 || bitrate > self.limit_bps) {
            bitrate = self.limit_bps;
        }
        let mut gop = if number("MaxKeyFrameInterval") >= 1.0 {
            rounded("MaxKeyFrameInterval").min(i32::MAX as u32)
        } else {
            u32::MAX
        };
        let seconds = number("MaxKeyFrameIntervalDuration");
        if seconds > 0.0 {
            let frames = (seconds * f64::from(if fps == 0 { 30 } else { fps })).round() as u32;
            gop = gop.min(frames.clamp(1, i32::MAX as u32));
        }
        if self.numbers.get("AllowTemporalCompression") == Some(&0.0) {
            gop = 1;
        }
        EncoderControls { bitrate: bitrate.min(i32::MAX as u32), fps, gop, mode: if constant > 0 { 2 } else { 1 } }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EncoderControls {
    bitrate: u32,
    fps: u32,
    gop: u32,
    mode: u32,
}

impl EncoderControls {
    const TILE: Self = Self { bitrate: 0, fps: 0, gop: 1, mode: 0 };
}

/// Binary property list (`bplist00`) builder matching Apple's `CFPropertyListCreateData`.
#[derive(Default)]
pub struct Plist {
    nodes: Vec<PlistNode>,
}

enum PlistNode {
    Bool(bool),
    Int(i64),
    Str(String),
    Data(Vec<u8>),
    Array(Vec<usize>),
    Dict(Vec<(usize, usize)>),
}

impl Plist {
    pub fn boolean(&mut self, v: bool) -> usize {
        self.push(PlistNode::Bool(v))
    }

    pub fn integer(&mut self, v: i64) -> usize {
        self.push(PlistNode::Int(v))
    }

    pub fn string(&mut self, s: &str) -> usize {
        self.push(PlistNode::Str(s.to_owned()))
    }

    pub fn data(&mut self, d: &[u8]) -> usize {
        self.push(PlistNode::Data(d.to_vec()))
    }

    pub fn array(&mut self, items: &[usize]) -> usize {
        self.push(PlistNode::Array(items.to_vec()))
    }

    pub fn dict(&mut self, pairs: &[(usize, usize)]) -> usize {
        self.push(PlistNode::Dict(pairs.to_vec()))
    }

    fn push(&mut self, node: PlistNode) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(node);
        idx
    }

    pub fn encode(&self, top: usize) -> Option<Vec<u8>> {
        if top >= self.nodes.len() || self.nodes.len() > 65535 {
            return None;
        }
        let ref_size: u8 = if self.nodes.len() <= 255 { 1 } else { 2 };
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(b"bplist00");
        let mut offsets = Vec::with_capacity(self.nodes.len());
        let put_marker = |buf: &mut Vec<u8>, high: u8, count: usize| {
            if count < 15 {
                buf.push(high | (count as u8));
            } else {
                buf.push(high | 0x0f);
                if count < 256 {
                    buf.push(0x10);
                    buf.push(count as u8);
                } else if count < 65536 {
                    buf.push(0x11);
                    buf.extend_from_slice(&(count as u16).to_be_bytes());
                } else {
                    buf.push(0x12);
                    buf.extend_from_slice(&(count as u32).to_be_bytes());
                }
            }
        };
        let put_ref = |buf: &mut Vec<u8>, idx: usize| {
            if ref_size == 1 {
                buf.push(idx as u8);
            } else {
                buf.extend_from_slice(&(idx as u16).to_be_bytes());
            }
        };
        for node in &self.nodes {
            offsets.push(out.len());
            match node {
                PlistNode::Bool(false) => out.push(0x08),
                PlistNode::Bool(true) => out.push(0x09),
                PlistNode::Int(v) => {
                    out.push(0x13);
                    out.extend_from_slice(&(*v as u64).to_be_bytes());
                }
                PlistNode::Str(s) => {
                    put_marker(&mut out, 0x50, s.len());
                    out.extend_from_slice(s.as_bytes());
                }
                PlistNode::Data(d) => {
                    put_marker(&mut out, 0x40, d.len());
                    out.extend_from_slice(d);
                }
                PlistNode::Array(items) => {
                    put_marker(&mut out, 0xa0, items.len());
                    for &k in items {
                        put_ref(&mut out, k);
                    }
                }
                PlistNode::Dict(pairs) => {
                    put_marker(&mut out, 0xd0, pairs.len());
                    for &(k, _) in pairs {
                        put_ref(&mut out, k);
                    }
                    for &(_, v) in pairs {
                        put_ref(&mut out, v);
                    }
                }
            }
        }
        let table = out.len();
        let offset_size: u8 = if table <= 0xff {
            1
        } else if table <= 0xffff {
            2
        } else {
            4
        };
        for off in offsets {
            match offset_size {
                1 => out.push(off as u8),
                2 => out.extend_from_slice(&(off as u16).to_be_bytes()),
                _ => out.extend_from_slice(&(off as u32).to_be_bytes()),
            }
        }
        let mut trailer = [0u8; 32];
        trailer[6] = offset_size;
        trailer[7] = ref_size;
        trailer[8..16].copy_from_slice(&(self.nodes.len() as u64).to_be_bytes());
        trailer[16..24].copy_from_slice(&(top as u64).to_be_bytes());
        trailer[24..32].copy_from_slice(&(table as u64).to_be_bytes());
        out.extend_from_slice(&trailer);
        Some(out)
    }
}

/// Big-endian `vtpv` message writer.
pub struct VtWriter {
    buf: Vec<u8>,
}

impl VtWriter {
    pub fn new(msg_type: u32, flags: u32, uuid: &[u8; 16], request: u64) -> Self {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(&(VT_HEADER_BYTES as u32).to_be_bytes());
        buf.extend_from_slice(&cc(b"vtpv").to_be_bytes());
        buf.extend_from_slice(&msg_type.to_be_bytes());
        buf.extend_from_slice(&flags.to_be_bytes());
        buf.extend_from_slice(uuid);
        buf.extend_from_slice(&request.to_be_bytes());
        buf.extend_from_slice(&[0u8; 8]);
        Self { buf }
    }

    pub fn para(&mut self, key: u32, val_type: u32, val: &[u8]) {
        self.buf.extend_from_slice(&((16 + val.len()) as u32).to_be_bytes());
        self.buf.extend_from_slice(&cc(b"para").to_be_bytes());
        self.buf.extend_from_slice(&key.to_be_bytes());
        self.buf.extend_from_slice(&val_type.to_be_bytes());
        self.buf.extend_from_slice(val);
    }

    pub fn s32(&mut self, key: u32, v: i32) {
        self.para(key, cc(b"=s32"), &(v as u32).to_be_bytes());
    }

    pub fn u32(&mut self, key: u32, v: u32) {
        self.para(key, cc(b"=u32"), &v.to_be_bytes());
    }

    pub fn s64(&mut self, key: u32, v: i64) {
        self.para(key, cc(b"=s64"), &(v as u64).to_be_bytes());
    }

    pub fn uuid(&mut self, key: u32, u: &[u8; 16]) {
        self.para(key, cc(b"=uui"), u);
    }

    pub fn size32(&mut self, key: u32, w: u32, h: u32) {
        let mut b = [0u8; 8];
        b[0..4].copy_from_slice(&w.to_be_bytes());
        b[4..8].copy_from_slice(&h.to_be_bytes());
        self.para(key, cc(b"=32s"), &b);
    }

    pub fn plist(&mut self, key: u32, p: &Plist, top: usize) -> bool {
        let Some(encoded) = p.encode(top) else { return false };
        self.para(key, cc(b"=pls"), &encoded);
        true
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

/// FigAtom writer for `sbuf` / `fdsc` / `sary` encoder sample buffers.
struct AtomOut {
    buf: Vec<u8>,
}

impl AtomOut {
    fn new(cap: usize) -> Self {
        Self { buf: Vec::with_capacity(cap) }
    }

    fn begin(&mut self, kind: u32) -> usize {
        let at = self.buf.len();
        self.buf.extend_from_slice(&0u32.to_be_bytes());
        self.buf.extend_from_slice(&kind.to_be_bytes());
        at
    }

    fn end(&mut self, at: usize) {
        let len = (self.buf.len() - at) as u32;
        self.buf[at..at + 4].copy_from_slice(&len.to_be_bytes());
    }

    fn leaf(&mut self, kind: u32, data: &[u8]) {
        let at = self.begin(kind);
        self.buf.extend_from_slice(data);
        self.end(at);
    }

    fn plist_leaf(&mut self, kind: u32, p: &Plist, top: usize) {
        if let Some(bytes) = p.encode(top) {
            self.leaf(kind, &bytes);
        } else {
            self.leaf(kind, &[]);
        }
    }

    fn string_key(&mut self, key: &str) {
        let mut p = Plist::default();
        let top = p.string(key);
        self.plist_leaf(cc(b"strk"), &p, top);
    }
}

/// Numeric, non-negative CMTime from the big-endian VideoToolbox request.
fn cm_time_us(time: &[u8; 24]) -> Option<i64> {
    let value = be64(&time[..8]) as i64;
    let scale = be32(&time[8..12]) as i32;
    let flags = be32(&time[12..16]);
    // Valid, possibly rounded, and neither infinite nor indefinite.
    if flags & 0x1d != 1 || value < 0 || scale <= 0 {
        return None;
    }
    i64::try_from(i128::from(value) * 1_000_000 / i128::from(scale)).ok()
}

fn encoder_pts_us(last: Option<i64>, pts: &[u8; 24], duration: &[u8; 24], fps: u32) -> Option<i64> {
    if let Some(us) = cm_time_us(pts).filter(|&us| last.is_none_or(|prev| us > prev)) {
        return Some(us);
    }
    // The host echoes timestamps as correlation keys. Give missing, repeated or
    // regressing samples a unique timestamp at the supplied cadence (default 30 fps).
    let step = cm_time_us(duration)
        .filter(|&us| us > 0)
        .unwrap_or_else(|| 1_000_000 / i64::from(if fps == 0 { 30 } else { fps }));
    last.map_or(Some(0), |prev| prev.checked_add(step))
}

fn cm_time_little(big: &[u8; 24]) -> [u8; 24] {
    let value = be64(&big[0..8]);
    let scale = be32(&big[8..12]);
    let flags = be32(&big[12..16]);
    let epoch = be64(&big[16..24]);
    let mut out = [0u8; 24];
    out[0..8].copy_from_slice(&value.to_le_bytes());
    out[8..12].copy_from_slice(&scale.to_le_bytes());
    out[12..16].copy_from_slice(&flags.to_le_bytes());
    out[16..24].copy_from_slice(&epoch.to_le_bytes());
    out
}

/// QuickTime video `ImageDescription` (`=fds`).
#[derive(Clone, Copy, Debug)]
struct ImageDescription<'a> {
    codec: u32,
    width: u32,
    height: u32,
    extensions: &'a [u8],
}

fn parse_image_description(p: &[u8]) -> Option<ImageDescription<'_>> {
    if p.len() < 86 {
        return None;
    }
    let size = be32(&p[0..4]) as usize;
    if size < 86 || size > p.len() {
        return None;
    }
    Some(ImageDescription {
        codec: be32(&p[4..8]),
        width: u32::from(be16(&p[32..34])),
        height: u32::from(be16(&p[34..36])),
        extensions: &p[86..size],
    })
}

/// YCbCr matrix / color primaries inferred from a `colr`/`nclc` atom (or HD/SD default).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMatrix {
    Rec709,
    Rec601,
    Rec2020,
}

impl ColorMatrix {
    pub fn iosurface_value(self) -> &'static str {
        match self {
            ColorMatrix::Rec709 => "ITU_R_709_2",
            ColorMatrix::Rec601 => "ITU_R_601_4",
            ColorMatrix::Rec2020 => "ITU_R_2020",
        }
    }
}

fn color_matrix_from_description(d: &ImageDescription<'_>) -> ColorMatrix {
    if let Some(colr) = find_atom(d.extensions, cc(b"colr")) {
        if colr.body.len() >= 10 && (&colr.body[0..4] == b"nclc" || &colr.body[0..4] == b"nclx") {
            let matrix = be16(&colr.body[8..10]);
            return match matrix {
                1 => ColorMatrix::Rec709,
                9 | 10 => ColorMatrix::Rec2020,
                5 | 6 => ColorMatrix::Rec601,
                _ => {
                    if d.width >= 1280 || d.height >= 720 {
                        ColorMatrix::Rec709
                    } else {
                        ColorMatrix::Rec601
                    }
                }
            };
        }
    }
    if d.width >= 1280 || d.height >= 720 {
        ColorMatrix::Rec709
    } else {
        ColorMatrix::Rec601
    }
}

fn codec_index(codec: u32) -> Option<usize> {
    if codec == cc(b"avc1") {
        Some(0)
    } else if codec == cc(b"hvc1") || codec == cc(b"hev1") {
        Some(1)
    } else if codec == cc(b"vp09") {
        Some(2)
    } else if codec == cc(b"av01") {
        Some(3)
    } else {
        None
    }
}

fn raw_stream_codec(codec: u32) -> bool {
    matches!(codec_index(codec), Some(2 | 3))
}

fn is_hevc(codec: u32) -> bool {
    codec == cc(b"hvc1") || codec == cc(b"hev1")
}

fn configuration_atom<'a>(d: &ImageDescription<'a>) -> Option<Atom<'a>> {
    find_atom(d.extensions, cc(b"avcC"))
        .or_else(|| find_atom(d.extensions, cc(b"hvcC")))
        .or_else(|| find_atom(d.extensions, cc(b"vpcC")))
        .or_else(|| find_atom(d.extensions, cc(b"av1C")))
}

/// Validates that the stream is 4:2:0 decodable into `420v` NV12 by Qualcomm MediaCodec
/// (matching hosted `DroidVMVTHost.cpp:1528` + `staged/codec_decode.rs:241-256`).
fn decodable_format(d: &ImageDescription<'_>) -> bool {
    if let Some(rec) = find_atom(d.extensions, cc(b"avcC")) {
        if rec.body.len() < 4 {
            return false;
        }
        let profile = rec.body[1];
        return matches!(profile, 66 | 77 | 100); // Baseline, Main, High
    }
    if let Some(rec) = find_atom(d.extensions, cc(b"hvcC")) {
        if rec.body.len() < 23 {
            return false;
        }
        let chroma = rec.body[16] & 3;
        let luma_depth = (rec.body[17] & 7) + 8;
        let chroma_depth = (rec.body[18] & 7) + 8;
        return chroma == 1 && luma_depth <= 10 && chroma_depth <= 10;
    }
    if let Some(rec) = find_atom(d.extensions, cc(b"vpcC")) {
        if rec.body.len() < 12 {
            return false;
        }
        let profile = rec.body[4];
        let depth = rec.body[6] >> 4;
        let chroma = (rec.body[6] >> 1) & 7;
        return profile == 0 && depth == 8 && chroma <= 1;
    }
    if let Some(rec) = find_atom(d.extensions, cc(b"av1C")) {
        if rec.body.len() < 4 || rec.body[0] != 0x81 {
            return false;
        }
        let profile = rec.body[1] >> 5;
        let flags = rec.body[2];
        let high = (flags & 0x40) != 0;
        let mono = (flags & 0x10) != 0;
        let x = (flags & 0x08) != 0;
        let y = (flags & 0x04) != 0;
        return profile == 0 && !high && !mono && x && y;
    }
    false
}

/// Extracts Annex-B parameter sets and `nal_length` from `avcC` or `hvcC`.
fn extract_parameter_sets(d: &ImageDescription<'_>) -> Option<(usize, Vec<u8>)> {
    let mut out = Vec::with_capacity(256);
    if let Some(ext) = find_atom(d.extensions, cc(b"avcC")) {
        let p = ext.body;
        if p.len() < 7 {
            return None;
        }
        let nal_len = ((p[4] & 3) + 1) as usize;
        let mut at = 6usize;
        let mut count = (p[5] & 0x1f) as usize;
        for set in 0..2 {
            for _ in 0..count {
                if at + 2 > p.len() {
                    return None;
                }
                let n = be16(&p[at..at + 2]) as usize;
                at += 2;
                if at + n > p.len() {
                    return None;
                }
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(&p[at..at + n]);
                at += n;
            }
            if set == 0 {
                if at >= p.len() {
                    return None;
                }
                count = p[at] as usize;
                at += 1;
            }
        }
        return Some((nal_len, out));
    }
    if let Some(ext) = find_atom(d.extensions, cc(b"hvcC")) {
        let p = ext.body;
        if p.len() < 23 {
            return None;
        }
        let nal_len = ((p[21] & 3) + 1) as usize;
        let arrays = p[22] as usize;
        let mut at = 23usize;
        for _ in 0..arrays {
            if at + 3 > p.len() {
                return None;
            }
            let count = be16(&p[at + 1..at + 3]) as usize;
            at += 3;
            for _ in 0..count {
                if at + 2 > p.len() {
                    return None;
                }
                let n = be16(&p[at..at + 2]) as usize;
                at += 2;
                if at + n > p.len() {
                    return None;
                }
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(&p[at..at + n]);
                at += n;
            }
        }
        return Some((nal_len, out));
    }
    None
}

/// Extracts VP9 (empty) or AV1 (`av1C` configOBUs after first 4 bytes) stream headers (`nal_length = 0`).
fn extract_raw_stream_headers(d: &ImageDescription<'_>) -> Option<(usize, Vec<u8>)> {
    if d.codec != cc(b"av01") {
        return Some((0, Vec::new()));
    }
    let rec = find_atom(d.extensions, cc(b"av1C"))?;
    if rec.body.len() < 4 {
        return None;
    }
    Some((0, rec.body[4..].to_vec()))
}

/// Builds an `avcC` or `hvcC` configuration record from Annex-B parameter sets.
/// For HEVC, strips emulation prevention bytes (`00 00 03 -> 00 00`) while reading the 12-byte
/// `profile_tier_level` from the SPS (hosted `staged/codec.rs` edit 1).
pub fn build_config_record(hevc: bool, vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if !hevc {
        if sps.len() < 4 || pps.is_empty() || sps.len() > 65535 || pps.len() > 65535 {
            return None;
        }
        let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
        out.push(1);
        out.push(sps[1]);
        out.push(sps[2]);
        out.push(sps[3]);
        out.push(0xff); // 4-byte NAL length
        out.push(0xe1); // 1 SPS
        out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        out.extend_from_slice(sps);
        out.push(1); // 1 PPS
        out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        out.extend_from_slice(pps);
        return Some(out);
    }
    if sps.len() < 15 || vps.is_empty() || pps.is_empty() {
        return None;
    }
    let mut ptl = [0u8; 12];
    let mut zeros = 0u32;
    let mut payload = 0usize;
    let mut taken = 0usize;
    for &byte in &sps[2..] {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        if payload >= 1 {
            ptl[taken] = byte;
            taken += 1;
            if taken == 12 {
                break;
            }
        }
        payload += 1;
    }
    if taken < 12 {
        return None;
    }
    let mut out = Vec::with_capacity(38 + vps.len() + sps.len() + pps.len());
    out.push(1);
    out.extend_from_slice(&ptl);
    out.extend_from_slice(&[0xf0, 0x00, 0xfc, 0xfd, 0xf8, 0xf8, 0x00, 0x00, 0x0f, 3]);
    for (nal_type, nal) in [(32u8, vps), (33u8, sps), (34u8, pps)] {
        out.push(0x80 | nal_type);
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        out.extend_from_slice(nal);
    }
    Some(out)
}

// ---- `OCDC` v1 Host Link Client (event-driven `poll(2)` + `eventfd`) ---------------------------------------

#[derive(Clone, Copy, Debug, Default)]
struct OcdcHeader {
    kind: u16,
    flags: u16,
    session: u32,
    len: u32,
}

impl OcdcHeader {
    fn encode(&self) -> [u8; OCDC_HEADER_LEN] {
        let mut b = [0u8; OCDC_HEADER_LEN];
        b[0..4].copy_from_slice(&OCDC_MAGIC);
        b[4..6].copy_from_slice(&self.kind.to_le_bytes());
        b[6..8].copy_from_slice(&self.flags.to_le_bytes());
        b[8..12].copy_from_slice(&self.session.to_le_bytes());
        b[12..16].copy_from_slice(&self.len.to_le_bytes());
        b
    }

    fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < OCDC_HEADER_LEN || b[0..4] != OCDC_MAGIC {
            return None;
        }
        let len = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);
        if len as usize > OCDC_MAX_PAYLOAD {
            return None;
        }
        Some(Self {
            kind: u16::from_le_bytes([b[4], b[5]]),
            flags: u16::from_le_bytes([b[6], b[7]]),
            session: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            len,
        })
    }
}

fn ocdc_message(kind: u16, session: u32, payload: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(OCDC_HEADER_LEN + payload.len());
    m.extend_from_slice(&OcdcHeader { kind, flags: 0, session, len: payload.len() as u32 }.encode());
    m.extend_from_slice(payload);
    m
}

#[derive(Clone, Copy, Debug, Default)]
struct HostFrame {
    index: u32,
    bytes: u32,
    pts: i64,
    offset: u64,
    error: u32,
    decode_us: u32,
    width: u32,
    height: u32,
    stride: u32,
}

impl HostFrame {
    fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < 44 {
            return None;
        }
        let u = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        let q = |at: usize| {
            u64::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3], b[at + 4], b[at + 5], b[at + 6], b[at + 7]])
        };
        Some(Self {
            index: u(0),
            bytes: u(4),
            pts: q(8) as i64,
            offset: q(16),
            error: u(24),
            decode_us: u(28),
            width: u(32),
            height: u(36),
            stride: u(40),
        })
    }
}

fn verify_peer_same_uid(fd: RawFd) -> bool {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: valid socket fd and ucred buffer.
    let rc = unsafe {
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len)
    };
    if rc != 0 {
        return false;
    }
    // SAFETY: `geteuid()` has no preconditions.
    cred.uid == unsafe { libc::geteuid() }
}

fn connect_unix_stream(path: &[u8]) -> Option<OwnedFd> {
    if path.is_empty() || path.len() >= 107 {
        return None;
    }
    // SAFETY: standard AF_UNIX SOCK_STREAM socket creation with CLOEXEC.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd >= 0` is a freshly created socket descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut addr: libc::sockaddr_un = unsafe { zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in addr.sun_path.iter_mut().zip(path.iter()) {
        *dst = src as c_char;
    }
    let sun_len = (size_of::<libc::sa_family_t>() + path.len() + 1) as libc::socklen_t;
    // SAFETY: `addr` holds a NUL-terminated Unix socket path of length `sun_len`.
    let rc = unsafe { libc::connect(fd.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), sun_len) };
    if rc != 0 || !verify_peer_same_uid(fd.as_raw_fd()) {
        return None;
    }
    Some(fd)
}

fn set_nonblocking(fd: RawFd) -> bool {
    // SAFETY: standard fcntl on an open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return false;
    }
    // SAFETY: preserve existing flags and set O_NONBLOCK.
    unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0 }
}

fn make_eventfd() -> Option<OwnedFd> {
    // SAFETY: standard nonblocking cloexec eventfd.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        None
    } else {
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn wake_eventfd(fd: RawFd) {
    let one = 1u64;
    // SAFETY: 8-byte write to a valid eventfd.
    unsafe {
        let _ = libc::write(fd, (&one as *const u64).cast(), 8);
    }
}

fn drain_eventfd(fd: RawFd) {
    let mut val = 0u64;
    // SAFETY: 8-byte read on a nonblocking eventfd.
    unsafe {
        let _ = libc::read(fd, (&mut val as *mut u64).cast(), 8);
    }
}

fn send_all_blocking(fd: RawFd, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        // SAFETY: valid blocking socket and slice.
        let n = unsafe { libc::send(fd, data.as_ptr().cast(), data.len(), libc::MSG_NOSIGNAL) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if n == 0 {
            return false;
        }
        data = &data[n as usize..];
    }
    true
}

fn recv_hello_reply(fd: RawFd) -> Option<(OcdcHeader, Vec<u8>, OwnedFd)> {
    let mut head = [0u8; OCDC_HEADER_LEN];
    let mut got = 0usize;
    let mut received_fd: Option<OwnedFd> = None;
    let mut cbuf = [0u8; 64];
    while got < head.len() {
        let mut iov = libc::iovec { iov_base: head[got..].as_mut_ptr().cast(), iov_len: head.len() - got };
        // SAFETY: zero-initialized msghdr receiving data + optional SCM_RIGHTS fd.
        let mut msg: libc::msghdr = unsafe { zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = cbuf.len() as _;
        let n = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if n == 0 {
            return None;
        }
        got += n as usize;
        // SAFETY: traverse control messages returned by kernel.
        unsafe {
            let mut cm = libc::CMSG_FIRSTHDR(&msg);
            while !cm.is_null() {
                if (*cm).cmsg_level == libc::SOL_SOCKET && (*cm).cmsg_type == libc::SCM_RIGHTS {
                    let mut raw: RawFd = -1;
                    ptr::copy_nonoverlapping(
                        libc::CMSG_DATA(cm),
                        (&mut raw as *mut RawFd).cast::<u8>(),
                        size_of::<RawFd>(),
                    );
                    if raw >= 0 && received_fd.is_none() {
                        received_fd = Some(OwnedFd::from_raw_fd(raw));
                    } else if raw >= 0 {
                        libc::close(raw);
                    }
                }
                cm = libc::CMSG_NXTHDR(&msg, cm);
            }
        }
    }
    let header = OcdcHeader::decode(&head)?;
    let mut payload = vec![0u8; header.len as usize];
    let mut pat = 0usize;
    while pat < payload.len() {
        // SAFETY: read remaining blocking payload bytes.
        let n = unsafe { libc::recv(fd, payload[pat..].as_mut_ptr().cast(), payload.len() - pat, 0) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if n == 0 {
            return None;
        }
        pat += n as usize;
    }
    Some((header, payload, received_fd?))
}

struct ReadonlyPool {
    base: *const u8,
    size: usize,
    _fd: OwnedFd,
}

// SAFETY: `ReadonlyPool` is an immutable `PROT_READ` `MAP_SHARED` mapping owned for the client's lifetime.
unsafe impl Send for ReadonlyPool {}
unsafe impl Sync for ReadonlyPool {}

impl ReadonlyPool {
    fn map(fd: OwnedFd, size: usize) -> Option<Self> {
        if size == 0 {
            return None;
        }
        // SAFETY: read-only shared mapping of the host-provided sealed pool memfd.
        let p = unsafe { libc::mmap(ptr::null_mut(), size, libc::PROT_READ, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED || p.is_null() {
            return None;
        }
        Some(Self { base: p.cast::<u8>(), size, _fd: fd })
    }

    fn slice(&self, offset: u64, len: usize) -> Option<&[u8]> {
        let off = usize::try_from(offset).ok()?;
        let end = off.checked_add(len)?;
        if end > self.size {
            return None;
        }
        // SAFETY: `[off, end)` lies within the `PROT_READ` mapping of `self.size` bytes.
        Some(unsafe { core::slice::from_raw_parts(self.base.add(off), len) })
    }
}

impl Drop for ReadonlyPool {
    fn drop(&mut self) {
        if !self.base.is_null() && self.size > 0 {
            // SAFETY: unmaps the mapping created in `ReadonlyPool::map`.
            unsafe {
                libc::munmap(self.base.cast_mut().cast(), self.size);
            }
        }
    }
}

// ---- `IOSharedDataQueue` Transport (matches `iokit.rs:3626` & `DroidVMVTParavirt.cpp`) ---------------------

struct GuestQueue {
    queue_addr: u64,
    notify_port: u32,
}

impl GuestQueue {
    fn enqueue(&self, data: &[u8]) -> bool {
        if self.queue_addr == 0 || self.notify_port == 0 || data.is_empty() || data.len() > MAX_GUEST_MESSAGE {
            return false;
        }
        let size = data.len() as u32;
        let entry = size + 4;
        // SAFETY: `queue_addr` is a `QUEUE_MAP_BYTES` mapping laid out as `IODataQueueMemory`:
        // `[queueSize: u32, head: AtomicU32, tail: AtomicU32, entries: [u8; QUEUE_CAPACITY]]`.
        let (head_slot, tail_slot, entries) = unsafe {
            let words = self.queue_addr as *mut u32;
            (&*(words.add(1) as *const AtomicU32), &*(words.add(2) as *const AtomicU32), words.add(3).cast::<u8>())
        };
        let head = head_slot.load(Ordering::Acquire);
        let tail = tail_slot.load(Ordering::Acquire);
        let new_tail = if tail >= head {
            if tail + entry <= QUEUE_CAPACITY {
                unsafe {
                    ptr::copy_nonoverlapping(size.to_le_bytes().as_ptr(), entries.add(tail as usize), 4);
                    ptr::copy_nonoverlapping(data.as_ptr(), entries.add(tail as usize + 4), size as usize);
                }
                tail + entry
            } else if head > entry {
                unsafe {
                    ptr::copy_nonoverlapping(size.to_le_bytes().as_ptr(), entries, 4);
                    if QUEUE_CAPACITY - tail >= 4 {
                        ptr::copy_nonoverlapping(size.to_le_bytes().as_ptr(), entries.add(tail as usize), 4);
                    }
                    ptr::copy_nonoverlapping(data.as_ptr(), entries.add(4), size as usize);
                }
                entry
            } else {
                return false;
            }
        } else if head - tail > entry {
            unsafe {
                ptr::copy_nonoverlapping(size.to_le_bytes().as_ptr(), entries.add(tail as usize), 4);
                ptr::copy_nonoverlapping(data.as_ptr(), entries.add(tail as usize + 4), size as usize);
            }
            tail + entry
        } else {
            return false;
        };
        tail_slot.store(new_tail, Ordering::SeqCst);
        if tail == head_slot.load(Ordering::SeqCst) {
            host_bridge::notify_port(self.notify_port);
        }
        true
    }
}

// ---- Session & Client Runtime State ------------------------------------------------------------------------

struct GuestReply {
    error: i32,
    uuid: [u8; 16],
    surface_id: Option<u32>,
}

enum SessionEvent {
    DecodedFrame(HostFrame),
    DecodeEos,
    DecodeFinish { request: u64, deadline: Instant },
    EncodeFrame(EncodeFrameItem),
    EncodedPacket { pts: i64, flags: u32, data: Vec<u8> },
    EncodeEos,
    EncodeError(i32),
    EncodeFinish { msg_type: u32, request: u64, deadline: Instant },
}

struct EncodeFrameItem {
    force_key: bool,
    bitrate: u32,
    frame_id: i64,
    host_pts_us: i64,
    uuid: [u8; 16],
    pts: [u8; 24],
    duration: [u8; 24],
    surface_id: u32,
    origin_x: u32,
    origin_y: u32,
    area_w: u32,
    area_h: u32,
}

struct SessionShared {
    stopping: bool,
    events: VecDeque<SessionEvent>,
    outstanding: Vec<i64>,
    given_at: HashMap<i64, Instant>,
    draining: bool,
    finish_req: Option<(u32, u64, Instant)>,
    // Guest reply rendezvous (Dbuf, Demt, Efds, Eemt, TEcd, TEem).
    awaited_request: u64,
    reply: Option<GuestReply>,
    // Match codec_link replies by their echoed timestamp, independently of the guest frame ID.
    enc_frames: VecDeque<EncodeFrameItem>,
}

impl SessionShared {
    fn can_queue_encode(&self) -> bool {
        !self.stopping
            && self.enc_frames.len() + self.events.iter().filter(|e| matches!(e, SessionEvent::EncodeFrame(_))).count()
                < 64
    }
}

struct Session {
    codec: u32,
    encoder: bool,
    tiles: bool,
    width: u32,
    height: u32,
    coded_w: u32,
    coded_h: u32,
    output_sample_bytes: usize,
    ten_bit: bool,
    encode_open_error: i32,
    properties: EncoderProperties,
    bitrate: u32,
    color_matrix: ColorMatrix,
    nal_length: usize,
    parameter_sets: Vec<u8>,
    parameters_sent: bool,
    config_record: Vec<u8>,
    host_session: u32,
    next_host_req: AtomicU64,
    shared: Arc<(Mutex<SessionShared>, Condvar)>,
    worker: Option<libc::pthread_t>,
}

impl Session {
    fn new(codec: u32, encoder: bool) -> Self {
        Self {
            codec,
            encoder,
            tiles: false,
            width: 0,
            height: 0,
            coded_w: 0,
            coded_h: 0,
            output_sample_bytes: 1,
            ten_bit: false,
            encode_open_error: 0,
            properties: EncoderProperties::default(),
            bitrate: 0,
            color_matrix: ColorMatrix::Rec709,
            nal_length: 4,
            parameter_sets: Vec::new(),
            parameters_sent: false,
            config_record: Vec::new(),
            host_session: 0,
            next_host_req: AtomicU64::new(100),
            shared: Arc::new((
                Mutex::new(SessionShared {
                    stopping: false,
                    events: VecDeque::new(),
                    outstanding: Vec::new(),
                    given_at: HashMap::new(),
                    draining: false,
                    finish_req: None,
                    awaited_request: 0,
                    reply: None,
                    enc_frames: VecDeque::new(),
                }),
                Condvar::new(),
            )),
            worker: None,
        }
    }

    fn alloc_host_req(&self) -> u64 {
        self.next_host_req.fetch_add(1, Ordering::Relaxed)
    }
}

struct PendingOpen {
    result: Option<(u32, i32, u32)>,
}

struct LinkIo {
    sock: OwnedFd,
    wake: OwnedFd,
    stop: AtomicBool,
    dead: AtomicBool,
    // Owned packets and their partial-write offsets. Keep raw frames in the
    // strip workers' original allocation all the way to send(2).
    tx: Mutex<VecDeque<(Arc<Vec<u8>>, usize)>>,
    next_tag: AtomicU32,
    pending_opens: Mutex<HashMap<u32, Arc<(Mutex<PendingOpen>, Condvar)>>>,
    session_routes: Mutex<HashMap<u32, (bool, Arc<(Mutex<SessionShared>, Condvar)>)>>,
}

impl LinkIo {
    fn send(&self, bytes: impl Into<Arc<Vec<u8>>>) -> bool {
        if self.dead.load(Ordering::Acquire) {
            return false;
        }
        {
            let mut tx = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            tx.push_back((bytes.into(), 0));
        }
        wake_eventfd(self.wake.as_raw_fd());
        true
    }

    fn open_decode_sync(&self, codec_idx: u32, width: u32, height: u32) -> (u32, i32) {
        let tag = self.next_tag.fetch_add(1, Ordering::Relaxed).max(1);
        let waiter = Arc::new((Mutex::new(PendingOpen { result: None }), Condvar::new()));
        self.pending_opens.lock().unwrap_or_else(PoisonError::into_inner).insert(tag, waiter.clone());
        let mut payload = [0u8; 12];
        payload[0..4].copy_from_slice(&codec_idx.to_le_bytes());
        payload[4..8].copy_from_slice(&width.to_le_bytes());
        payload[8..12].copy_from_slice(&height.to_le_bytes());
        if !self.send(ocdc_message(MSG_OPEN, tag, &payload)) {
            self.pending_opens.lock().unwrap_or_else(PoisonError::into_inner).remove(&tag);
            return (0, VT_MALFUNCTION);
        }
        let (lock, cv) = &*waiter;
        let deadline = Instant::now() + HOST_WAIT_TIMEOUT;
        let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while g.result.is_none() && !self.dead.load(Ordering::Acquire) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else { break };
            let (ng, _) = cv.wait_timeout(g, rem).unwrap_or_else(PoisonError::into_inner);
            g = ng;
        }
        self.pending_opens.lock().unwrap_or_else(PoisonError::into_inner).remove(&tag);
        match g.result {
            Some((sess, err, _)) => (sess, err),
            None => (0, VT_MALFUNCTION),
        }
    }

    fn open_encode_sync(
        &self,
        codec_idx: u32,
        fourcc: u32,
        width: u32,
        height: u32,
        controls: EncoderControls,
    ) -> (u32, i32, u32) {
        let tag = self.next_tag.fetch_add(1, Ordering::Relaxed).max(1);
        let waiter = Arc::new((Mutex::new(PendingOpen { result: None }), Condvar::new()));
        self.pending_opens.lock().unwrap_or_else(PoisonError::into_inner).insert(tag, waiter.clone());
        let mut payload = [0u8; 36];
        let EncoderControls { bitrate, fps, gop, mode } = controls;
        let fields = [codec_idx, fourcc, width, height, bitrate, gop, fps, mode, 2];
        for (i, v) in fields.into_iter().enumerate() {
            payload[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        if !self.send(ocdc_message(MSG_ENC_OPEN, tag, &payload)) {
            self.pending_opens.lock().unwrap_or_else(PoisonError::into_inner).remove(&tag);
            return (0, VT_ENCODER_MALFUNCTION, 1);
        }
        let (lock, cv) = &*waiter;
        let deadline = Instant::now() + HOST_WAIT_TIMEOUT;
        let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while g.result.is_none() && !self.dead.load(Ordering::Acquire) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else { break };
            let (ng, _) = cv.wait_timeout(g, rem).unwrap_or_else(PoisonError::into_inner);
            g = ng;
        }
        self.pending_opens.lock().unwrap_or_else(PoisonError::into_inner).remove(&tag);
        g.result.unwrap_or((0, VT_ENCODER_MALFUNCTION, 1))
    }

    fn wake_all_waiters(&self) {
        self.dead.store(true, Ordering::Release);
        let opens: Vec<_> =
            self.pending_opens.lock().unwrap_or_else(PoisonError::into_inner).values().cloned().collect();
        for w in opens {
            let (lock, cv) = &*w;
            let _g = lock.lock().unwrap_or_else(PoisonError::into_inner);
            cv.notify_all();
        }
        let routes: Vec<_> =
            self.session_routes.lock().unwrap_or_else(PoisonError::into_inner).values().cloned().collect();
        for (_, shared) in routes {
            let (lock, cv) = &*shared;
            let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
            g.stopping = true;
            cv.notify_all();
        }
    }
}

struct IoThreadArg {
    io: Arc<LinkIo>,
}

extern "C" fn io_thread_entry(arg: *mut c_void) -> *mut c_void {
    // SAFETY: boxed in `Client::open` and owned by this thread.
    let arg = unsafe { Box::from_raw(arg.cast::<IoThreadArg>()) };
    let io = arg.io;
    let sock_fd = io.sock.as_raw_fd();
    let wake_fd = io.wake.as_raw_fd();
    let mut rx: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut scratch = [0u8; 32 * 1024];

    while !io.stop.load(Ordering::Acquire) {
        let want_write = !io.tx.lock().unwrap_or_else(PoisonError::into_inner).is_empty();
        let mut fds = [
            libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: sock_fd, events: libc::POLLIN | if want_write { libc::POLLOUT } else { 0 }, revents: 0 },
        ];
        // SAFETY: polling two valid file descriptors indefinitely (zero sleep, event-driven).
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            drain_eventfd(wake_fd);
            if io.stop.load(Ordering::Acquire) {
                break;
            }
        }
        if fds[1].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            break;
        }
        if fds[1].revents & libc::POLLOUT != 0 {
            let mut tx = io.tx.lock().unwrap_or_else(PoisonError::into_inner);
            while let Some((packet, offset)) = tx.front_mut() {
                let slice = &packet[*offset..];
                // SAFETY: nonblocking send on valid socket.
                let n = unsafe { libc::send(sock_fd, slice.as_ptr().cast(), slice.len(), libc::MSG_NOSIGNAL) };
                if n < 0 {
                    let kind = std::io::Error::last_os_error().kind();
                    if matches!(kind, std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) {
                        break;
                    }
                    drop(tx);
                    io.wake_all_waiters();
                    return ptr::null_mut();
                }
                if n == 0 {
                    break;
                }
                *offset += n as usize;
                if *offset == packet.len() {
                    tx.pop_front();
                }
            }
        }
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            loop {
                // SAFETY: nonblocking recv into stack scratch buffer.
                let n = unsafe { libc::recv(sock_fd, scratch.as_mut_ptr().cast(), scratch.len(), 0) };
                if n < 0 {
                    let kind = std::io::Error::last_os_error().kind();
                    if matches!(kind, std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) {
                        break;
                    }
                    io.wake_all_waiters();
                    return ptr::null_mut();
                }
                if n == 0 {
                    io.wake_all_waiters();
                    return ptr::null_mut();
                }
                rx.extend_from_slice(&scratch[..n as usize]);
                while rx.len() >= OCDC_HEADER_LEN {
                    let Some(h) = OcdcHeader::decode(&rx) else {
                        io.wake_all_waiters();
                        return ptr::null_mut();
                    };
                    let total = OCDC_HEADER_LEN + h.len as usize;
                    if rx.len() < total {
                        break;
                    }
                    dispatch_host_message(&io, h, &rx[OCDC_HEADER_LEN..total]);
                    rx.drain(..total);
                }
            }
        }
    }
    io.wake_all_waiters();
    ptr::null_mut()
}

fn dispatch_host_message(io: &LinkIo, h: OcdcHeader, payload: &[u8]) {
    match h.kind {
        MSG_OPENED => {
            if payload.len() >= 8 {
                let tag = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let err = i32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                if let Some(w) = io.pending_opens.lock().unwrap_or_else(PoisonError::into_inner).get(&tag).cloned() {
                    let (lock, cv) = &*w;
                    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    g.result = Some((h.session, err, 1));
                    cv.notify_all();
                }
            }
        }
        MSG_ENC_OPENED => {
            if payload.len() >= 12 {
                let tag = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let err = i32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                let coding = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
                if let Some(w) = io.pending_opens.lock().unwrap_or_else(PoisonError::into_inner).get(&tag).cloned() {
                    let (lock, cv) = &*w;
                    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    g.result = Some((h.session, err, coding));
                    cv.notify_all();
                }
            }
        }
        MSG_FRAME => {
            if let Some(frame) = HostFrame::decode(payload) {
                if let Some((_, shared)) =
                    io.session_routes.lock().unwrap_or_else(PoisonError::into_inner).get(&h.session).cloned()
                {
                    let (lock, cv) = &*shared;
                    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    g.events.push_back(SessionEvent::DecodedFrame(frame));
                    cv.notify_all();
                }
            }
        }
        MSG_EOS => {
            if let Some((_, shared)) =
                io.session_routes.lock().unwrap_or_else(PoisonError::into_inner).get(&h.session).cloned()
            {
                let (lock, cv) = &*shared;
                let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                g.events.push_back(SessionEvent::DecodeEos);
                cv.notify_all();
            }
        }
        MSG_ENC_CODED => {
            if payload.len() >= 12 {
                let pts = i64::from_le_bytes([
                    payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6], payload[7],
                ]);
                let flags = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
                let data = payload[12..].to_vec();
                if let Some((_, shared)) =
                    io.session_routes.lock().unwrap_or_else(PoisonError::into_inner).get(&h.session).cloned()
                {
                    let (lock, cv) = &*shared;
                    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    g.events.push_back(SessionEvent::EncodedPacket { pts, flags, data });
                    cv.notify_all();
                }
            }
        }
        MSG_ENC_EOS => {
            if let Some((_, shared)) =
                io.session_routes.lock().unwrap_or_else(PoisonError::into_inner).get(&h.session).cloned()
            {
                let (lock, cv) = &*shared;
                let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                g.events.push_back(SessionEvent::EncodeEos);
                cv.notify_all();
            }
        }
        MSG_ENC_ERROR => {
            let err = if payload.len() >= 4 {
                i32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
            } else {
                VT_ENCODER_MALFUNCTION
            };
            if let Some((_, shared)) =
                io.session_routes.lock().unwrap_or_else(PoisonError::into_inner).get(&h.session).cloned()
            {
                let (lock, cv) = &*shared;
                let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                g.events.push_back(SessionEvent::EncodeError(err));
                cv.notify_all();
            }
        }
        _ => {}
    }
}

// ---- Per-Session Delivery Worker (Decode & Encode) ---------------------------------------------------------

struct DecodeWorkerArg {
    uuid: [u8; 16],
    codec_idx: usize,
    host_session: u32,
    shared: Arc<(Mutex<SessionShared>, Condvar)>,
    queue: Arc<Mutex<GuestQueue>>,
    io: Arc<LinkIo>,
    pool: Arc<ReadonlyPool>,
    next_req: Arc<AtomicU64>,
}

fn enqueue_guest(queue: &Arc<Mutex<GuestQueue>>, bytes: &[u8]) -> bool {
    queue.lock().unwrap_or_else(PoisonError::into_inner).enqueue(bytes)
}

fn wait_guest_reply(
    shared: &Arc<(Mutex<SessionShared>, Condvar)>,
    queue: &Arc<Mutex<GuestQueue>>,
    request_id: u64,
    msg: &[u8],
) -> Option<GuestReply> {
    let (lock, cv) = &**shared;
    {
        let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
        g.awaited_request = request_id;
        g.reply = None;
    }
    if !enqueue_guest(queue, msg) {
        let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
        g.awaited_request = 0;
        return None;
    }
    let deadline = Instant::now() + HOST_WAIT_TIMEOUT;
    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
    while g.reply.is_none() && !g.stopping {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else { break };
        let (ng, _) = cv.wait_timeout(g, rem).unwrap_or_else(PoisonError::into_inner);
        g = ng;
    }
    g.awaited_request = 0;
    g.reply.take()
}

fn send_reply_status(queue: &Arc<Mutex<GuestQueue>>, msg_type: u32, uuid: &[u8; 16], request: u64, err: i32) {
    let mut w = VtWriter::new(msg_type, FLAG_REPLY, uuid, request);
    w.s32(cc(b",err"), err);
    let _ = enqueue_guest(queue, &w.into_bytes());
}

fn emit_dropped_decode(arg: &DecodeWorkerArg, frame_id: i64) {
    let req = arg.next_req.fetch_add(1, Ordering::Relaxed);
    let mut w = VtWriter::new(cc(b"Demt"), FLAG_HOST_REQUEST, &arg.uuid, req);
    w.s64(cc(b",frm"), frame_id);
    w.s32(cc(b",err"), VT_MALFUNCTION);
    w.u32(cc(b",inf"), 2); // kVTDecodeInfo_FrameDropped
    let _ = wait_guest_reply(&arg.shared, &arg.queue, req, &w.into_bytes());
    COUNTERS.record_decode_drop(arg.codec_idx);
}

extern "C" fn decode_worker_entry(raw: *mut c_void) -> *mut c_void {
    // SAFETY: boxed in `start_decoder` and owned exclusively by this worker thread.
    let arg = unsafe { Box::from_raw(raw.cast::<DecodeWorkerArg>()) };
    let (lock, cv) = &*arg.shared;

    loop {
        let ev = {
            let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if g.stopping {
                    return ptr::null_mut();
                }
                if let Some(ev) = g.events.pop_front() {
                    break ev;
                }
                if let Some((msg_type, req_id, deadline)) = g.finish_req {
                    if g.outstanding.is_empty() || Instant::now() >= deadline {
                        let dropped: Vec<i64> = g.outstanding.drain(..).collect();
                        g.given_at.clear();
                        g.finish_req = None;
                        g.draining = false;
                        drop(g);
                        for f in dropped {
                            emit_dropped_decode(&arg, f);
                        }
                        send_reply_status(&arg.queue, msg_type, &arg.uuid, req_id, 0);
                        g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        continue;
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    let (ng, _) = cv.wait_timeout(g, rem).unwrap_or_else(PoisonError::into_inner);
                    g = ng;
                } else {
                    g = cv.wait(g).unwrap_or_else(PoisonError::into_inner);
                }
            }
        };

        match ev {
            SessionEvent::DecodedFrame(frame) => {
                let mut copied = false;
                let mut pixel_uuid = [0u8; 16];
                if frame.error == 0 && frame.bytes > 0 {
                    let req = arg.next_req.fetch_add(1, Ordering::Relaxed);
                    let mut w = VtWriter::new(cc(b"Dbuf"), FLAG_HOST_REQUEST, &arg.uuid, req);
                    w.s64(cc(b",frm"), frame.pts);
                    if let Some(reply) = wait_guest_reply(&arg.shared, &arg.queue, req, &w.into_bytes()) {
                        if reply.error == 0 {
                            if let Some(surf_id) = reply.surface_id {
                                pixel_uuid = reply.uuid;
                                if let Some(src) = arg.pool.slice(frame.offset, frame.bytes as usize) {
                                    copied = host_bridge::with_surface(surf_id, false, |layout, base| {
                                        copy_nv12_to_surface(src, frame.width, frame.height, frame.stride, layout, base)
                                    })
                                    .unwrap_or(false);
                                }
                            }
                        }
                    }
                    // Immediately release the client pool slot back to `codec_link`.
                    let _ = arg.io.send(ocdc_message(MSG_RELEASE, arg.host_session, &frame.index.to_le_bytes()));
                }

                let elapsed_us = {
                    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(pos) = g.outstanding.iter().position(|&f| f == frame.pts) {
                        g.outstanding.swap_remove(pos);
                    }
                    g.given_at
                        .remove(&frame.pts)
                        .map(|t| t.elapsed().as_micros().min(u32::MAX as u128) as u32)
                        .unwrap_or(0)
                };

                if copied {
                    let req = arg.next_req.fetch_add(1, Ordering::Relaxed);
                    let mut e = VtWriter::new(cc(b"Demt"), FLAG_HOST_REQUEST, &arg.uuid, req);
                    e.s64(cc(b",frm"), frame.pts);
                    e.s32(cc(b",err"), 0);
                    e.u32(cc(b",inf"), 1); // kVTDecodeInfo_Asynchronous
                    e.uuid(cc(b",uui"), &pixel_uuid);
                    let _ = wait_guest_reply(&arg.shared, &arg.queue, req, &e.into_bytes());
                    COUNTERS.record_decode_ok(arg.codec_idx, elapsed_us.max(frame.decode_us));
                } else {
                    emit_dropped_decode(&arg, frame.pts);
                }
            }
            SessionEvent::DecodeFinish { request, deadline } => {
                let need_drain = {
                    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    g.finish_req = Some((cc(b"dfin"), request, deadline));
                    if !g.outstanding.is_empty() && !g.draining {
                        g.draining = true;
                        true
                    } else {
                        false
                    }
                };
                if need_drain {
                    let _ = arg.io.send(ocdc_message(MSG_DRAIN, arg.host_session, &[]));
                }
            }
            SessionEvent::DecodeEos => {
                let was_draining = {
                    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    let was = g.draining;
                    g.draining = false;
                    was
                };
                if was_draining {
                    let _ = arg.io.send(ocdc_message(MSG_RESTART, arg.host_session, &[]));
                    let pending = {
                        let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        let dropped: Vec<i64> = g.outstanding.drain(..).collect();
                        g.given_at.clear();
                        let fin = g.finish_req.take();
                        (dropped, fin)
                    };
                    for f in pending.0 {
                        emit_dropped_decode(&arg, f);
                    }
                    if let Some((msg_type, req_id, _)) = pending.1 {
                        send_reply_status(&arg.queue, msg_type, &arg.uuid, req_id, 0);
                    }
                }
            }
            _ => {}
        }
    }
}

struct EncodeWorkerArg {
    controls: EncoderControls,
    uuid: [u8; 16],
    codec: u32,
    tiles: bool,
    width: u32,
    height: u32,
    coded_w: u32,
    coded_h: u32,
    output_sample_bytes: usize,
    host_session: u32,
    shared: Arc<(Mutex<SessionShared>, Condvar)>,
    queue: Arc<Mutex<GuestQueue>>,
    io: Arc<LinkIo>,
    next_req: Arc<AtomicU64>,
}

fn describe_encoded_to_guest(arg: &EncodeWorkerArg, vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<(), i32> {
    let hevc = is_hevc(arg.codec);
    let record = build_config_record(hevc, vps, sps, pps).ok_or(VT_ENCODER_MALFUNCTION)?;
    let mut p = Plist::default();
    let k_atom = p.string(if hevc { "hvcC" } else { "avcC" });
    let v_atom = p.data(&record);
    let atoms = p.dict(&[(k_atom, v_atom)]);
    let k_name = p.string("FormatName");
    let v_name = p.string(if hevc { "HEVC" } else { "H.264" });
    let k_ext = p.string("SampleDescriptionExtensionAtoms");
    let ext = p.dict(&[(k_name, v_name), (k_ext, atoms)]);

    let req = arg.next_req.fetch_add(1, Ordering::Relaxed);
    let msg_type = if arg.tiles { cc(b"TEcd") } else { cc(b"Efds") };
    let mut w = VtWriter::new(msg_type, FLAG_HOST_REQUEST, &arg.uuid, req);
    w.s32(cc(b",cod"), arg.codec as i32);
    w.s32(cc(b",wdt"), arg.width as i32);
    w.s32(cc(b",hgt"), arg.height as i32);
    if !w.plist(cc(b",ext"), &p, ext) {
        return Err(VT_ENCODER_MALFUNCTION);
    }
    let reply = wait_guest_reply(&arg.shared, &arg.queue, req, &w.into_bytes()).ok_or(VT_ENCODER_MALFUNCTION)?;
    if reply.error == 0 {
        Ok(())
    } else {
        Err(reply.error)
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_encoded_frame(
    arg: &EncodeWorkerArg,
    frame: &EncodeFrameItem,
    avcc_data: Option<&[u8]>,
    key: bool,
    error: i32,
    vps: &[u8],
    sps: &[u8],
    pps: &[u8],
) -> bool {
    let hevc = is_hevc(arg.codec);
    let sbuf = if let Some(data) = avcc_data {
        let mut a = AtomOut::new(data.len() + 2048);
        let top = a.begin(cc(b"sbuf"));
        let pts = cm_time_little(&frame.pts);
        let dur = cm_time_little(&frame.duration);
        a.leaf(cc(b"opts"), &pts);
        let mut timing = [0u8; 72];
        timing[0..24].copy_from_slice(&dur);
        timing[24..48].copy_from_slice(&pts);
        a.leaf(cc(b"stia"), &timing);
        a.leaf(cc(b"sdat"), data);
        a.leaf(cc(b"nsmp"), &1u32.to_le_bytes());
        a.leaf(cc(b"ssiz"), &(data.len() as u32).to_le_bytes());

        let fdsc = a.begin(cc(b"fdsc"));
        a.leaf(cc(b"mdia"), &cc(b"vide").to_le_bytes());
        let mut vdim = [0u8; 8];
        vdim[0..4].copy_from_slice(&(arg.width as i32).to_le_bytes());
        vdim[4..8].copy_from_slice(&(arg.height as i32).to_le_bytes());
        a.leaf(cc(b"vdim"), &vdim);
        a.leaf(cc(b"codc"), &arg.codec.to_le_bytes());
        if let Some(record) = build_config_record(hevc, vps, sps, pps) {
            let extn = a.begin(cc(b"extn"));
            let dict = a.begin(cc(b"dict"));
            let entry = a.begin(cc(b"keyv"));
            a.string_key("SampleDescriptionExtensionAtoms");
            let atoms = a.begin(cc(b"dict"));
            let atom_entry = a.begin(cc(b"keyv"));
            a.string_key(if hevc { "hvcC" } else { "avcC" });
            let mut p = Plist::default();
            let top_d = p.data(&record);
            a.plist_leaf(cc(b"datv"), &p, top_d);
            a.end(atom_entry);
            a.end(atoms);
            a.end(entry);
            a.end(dict);
            a.end(extn);
        }
        a.end(fdsc);

        let sary = a.begin(cc(b"sary"));
        let array = a.begin(cc(b"aray"));
        let attachments = a.begin(cc(b"dict"));
        if !key {
            let not_sync = a.begin(cc(b"keyv"));
            a.string_key("NotSync");
            let mut p = Plist::default();
            let t = p.boolean(true);
            a.plist_leaf(cc(b"bulv"), &p, t);
            a.end(not_sync);
        }
        let depends = a.begin(cc(b"keyv"));
        a.string_key("DependsOnOthers");
        let mut p = Plist::default();
        let dep = p.boolean(!key);
        a.plist_leaf(cc(b"bulv"), &p, dep);
        a.end(depends);
        a.end(attachments);
        a.end(array);
        a.end(sary);
        a.end(top);
        a.buf
    } else {
        Vec::new()
    };

    let req = arg.next_req.fetch_add(1, Ordering::Relaxed);
    let msg_type = if arg.tiles { cc(b"TEem") } else { cc(b"Eemt") };
    let id_key = if arg.tiles { cc(b",til") } else { cc(b",frm") };
    let mut sent = 0usize;
    let mut first = true;
    loop {
        let room = if first { MAX_GUEST_MESSAGE - 48 - 24 - 20 - 20 - 32 - 16 } else { MAX_GUEST_MESSAGE - 48 - 16 };
        let chunk = (sbuf.len() - sent).min(room);
        let last = sent + chunk == sbuf.len();
        let mut w = VtWriter::new(
            msg_type,
            if last { FLAG_HOST_REQUEST } else { FLAG_CONTINUATION },
            &arg.uuid,
            if last { req } else { 0 },
        );
        if first {
            w.s64(id_key, frame.frame_id);
            w.s32(cc(b",err"), error);
            w.u32(cc(b",efl"), if error != 0 { 3 } else { 1 });
            w.uuid(cc(b",uui"), &frame.uuid);
        }
        if chunk > 0 {
            w.para(cc(b",sbf"), cc(b"=sbf"), &sbuf[sent..sent + chunk]);
        }
        let msg = w.into_bytes();
        sent += chunk;
        first = false;
        if last {
            let reply = wait_guest_reply(&arg.shared, &arg.queue, req, &msg);
            if error == 0 && reply.is_some_and(|r| r.error == 0) {
                COUNTERS.record_encode_ok();
                return true;
            }
            return false;
        }
        if !enqueue_guest(&arg.queue, &msg) {
            return false;
        }
    }
}

extern "C" fn encode_worker_entry(raw: *mut c_void) -> *mut c_void {
    // SAFETY: boxed in `open_encoder_session` and owned exclusively by this worker thread.
    let arg = unsafe { Box::from_raw(raw.cast::<EncodeWorkerArg>()) };
    let (lock, cv) = &*arg.shared;
    let hevc = is_hevc(arg.codec);
    let mut vps = Vec::<u8>::new();
    let mut sps = Vec::<u8>::new();
    let mut pps = Vec::<u8>::new();
    let mut described = false;
    let raw_size = (arg.coded_w as usize) * (arg.coded_h as usize) * 3 / 2 * arg.output_sample_bytes;
    let header =
        OcdcHeader { kind: MSG_ENC_FEED, flags: 0, session: arg.host_session, len: (12 + raw_size) as u32 }.encode();
    let mut packet = Arc::new(vec![0; OCDC_HEADER_LEN + 12 + raw_size]);
    let mut last_pts_us = None;
    let mut bitrate = arg.controls.bitrate;
    let mut request_sync = true;
    // Count acknowledgements and IDR slices separately from helper output (which includes config packets).
    let (mut delivered, mut idrs, mut failed) = (0u64, 0u64, 0u64);

    loop {
        let ev = {
            let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if g.stopping {
                    drop(g);
                    host_bridge::log_line(&format!(
                        "encode session {} closed: delivered {delivered}, IDR {idrs}, failed {failed}",
                        arg.host_session
                    ));
                    return ptr::null_mut();
                }
                if let Some(ev) = g.events.pop_front() {
                    break ev;
                }
                if let Some((msg_type, req_id, deadline)) = g.finish_req {
                    if !g.draining || Instant::now() >= deadline {
                        let status = if g.draining { VT_ENCODER_MALFUNCTION } else { 0 };
                        request_sync |= g.draining;
                        let remaining: Vec<_> = g.enc_frames.drain(..).collect();
                        g.finish_req = None;
                        g.draining = false;
                        drop(g);
                        for f in &remaining {
                            failed += 1;
                            emit_encoded_frame(&arg, f, None, false, VT_ENCODER_MALFUNCTION, &vps, &sps, &pps);
                        }
                        send_reply_status(&arg.queue, msg_type, &arg.uuid, req_id, status);
                        g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        continue;
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    let (ng, _) = cv.wait_timeout(g, rem).unwrap_or_else(PoisonError::into_inner);
                    g = ng;
                } else {
                    g = cv.wait(g).unwrap_or_else(PoisonError::into_inner);
                }
            }
        };

        match ev {
            SessionEvent::EncodeFrame(mut item) => {
                if !arg.tiles {
                    let Some(pts) = encoder_pts_us(last_pts_us, &item.pts, &item.duration, arg.controls.fps) else {
                        failed += 1;
                        emit_encoded_frame(&arg, &item, None, false, VT_PARAMETER_ERR, &vps, &sps, &pps);
                        continue;
                    };
                    item.host_pts_us = pts;
                }
                // Reuse the previous packet once the nonblocking writer has finished.
                // If it is still in flight, allocate a fresh one without cloning its pixels.
                if Arc::get_mut(&mut packet).is_none() {
                    packet = Arc::new(vec![0; OCDC_HEADER_LEN + 12 + raw_size]);
                }
                let bytes = Arc::get_mut(&mut packet).unwrap();
                bytes[..OCDC_HEADER_LEN].copy_from_slice(&header);
                let pack_buf = &mut bytes[OCDC_HEADER_LEN..];
                pack_buf[0..8].copy_from_slice(&item.host_pts_us.to_le_bytes());
                let flags = u32::from(item.force_key || request_sync);
                pack_buf[8..12].copy_from_slice(&flags.to_le_bytes());
                let copied = host_bridge::with_surface(item.surface_id, true, |layout, base| {
                    copy_surface_to_encoder(
                        &mut pack_buf[12..],
                        arg.output_sample_bytes,
                        arg.coded_w,
                        arg.coded_h,
                        layout,
                        base.cast_const(),
                        item.origin_x,
                        item.origin_y,
                        item.area_w,
                        item.area_h,
                    )
                })
                .unwrap_or(false);
                if !copied {
                    failed += 1;
                    emit_encoded_frame(&arg, &item, None, false, VT_ENCODER_MALFUNCTION, &vps, &sps, &pps);
                    continue;
                }
                // Keep a live bitrate change behind frames queued with the previous rate.
                if item.bitrate != 0 && item.bitrate != bitrate {
                    if !arg.io.send(ocdc_message(MSG_ENC_SET_BITRATE, arg.host_session, &item.bitrate.to_le_bytes())) {
                        failed += 1;
                        emit_encoded_frame(&arg, &item, None, false, VT_ENCODER_MALFUNCTION, &vps, &sps, &pps);
                        continue;
                    }
                    bitrate = item.bitrate;
                }
                if arg.io.send(packet.clone()) {
                    last_pts_us = Some(item.host_pts_us);
                    request_sync = false;
                    // This worker consumes the reply event only after recording the frame.
                    lock.lock().unwrap_or_else(PoisonError::into_inner).enc_frames.push_back(item);
                } else {
                    failed += 1;
                    emit_encoded_frame(&arg, &item, None, false, VT_ENCODER_MALFUNCTION, &vps, &sps, &pps);
                }
            }
            SessionEvent::EncodedPacket { pts, flags, data } => {
                let mut avcc = Vec::with_capacity(data.len() + 64);
                let mut picture = false;
                let mut idr = false;
                let mut key = (flags & 1) != 0;
                let mut p = 0usize;
                while p < data.len() {
                    let mut start = p;
                    while start + 3 <= data.len() && !(data[start] == 0 && data[start + 1] == 0 && data[start + 2] == 1)
                    {
                        start += 1;
                    }
                    if start + 3 > data.len() {
                        break;
                    }
                    let nal_start = start + 3;
                    let mut next = nal_start;
                    while next + 3 <= data.len() {
                        if data[next] == 0
                            && data[next + 1] == 0
                            && (data[next + 2] == 1
                                || (data[next + 2] == 0 && next + 3 < data.len() && data[next + 3] == 1))
                        {
                            break;
                        }
                        next += 1;
                    }
                    if next + 3 > data.len() {
                        next = data.len();
                    }
                    let nal = &data[nal_start..next];
                    p = next;
                    if nal.is_empty() {
                        continue;
                    }
                    let nal_type = if hevc { (nal[0] >> 1) & 0x3f } else { nal[0] & 0x1f };
                    if hevc && nal_type == 32 {
                        if vps != nal {
                            vps = nal.to_vec();
                            described = false;
                        }
                        continue;
                    }
                    if (hevc && nal_type == 33) || (!hevc && nal_type == 7) {
                        if sps != nal {
                            sps = nal.to_vec();
                            described = false;
                        }
                        continue;
                    }
                    if (hevc && nal_type == 34) || (!hevc && nal_type == 8) {
                        if pps != nal {
                            pps = nal.to_vec();
                            described = false;
                        }
                        continue;
                    }
                    if (hevc && nal_type == 35) || (!hevc && nal_type == 9) {
                        continue; // AUD
                    }
                    let vcl = if hevc { nal_type < 32 } else { (1..=5).contains(&nal_type) };
                    if vcl {
                        picture = true;
                        idr |= if hevc { matches!(nal_type, 19 | 20) } else { nal_type == 5 };
                        if (hevc && (16..=21).contains(&nal_type)) || (!hevc && nal_type == 5) {
                            key = true;
                        }
                    }
                    avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
                if picture {
                    let matched = {
                        let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        g.enc_frames.iter().position(|f| f.host_pts_us == pts).and_then(|pos| g.enc_frames.remove(pos))
                    };
                    if let Some(frame) = matched {
                        if !described {
                            if let Err(err) = describe_encoded_to_guest(&arg, &vps, &sps, &pps) {
                                failed += 1;
                                emit_encoded_frame(&arg, &frame, None, false, err, &vps, &sps, &pps);
                                request_sync = true;
                                continue;
                            }
                            described = true;
                        }
                        if emit_encoded_frame(&arg, &frame, Some(&avcc), key, 0, &vps, &sps, &pps) {
                            delivered += 1;
                            idrs += u64::from(idr);
                        } else {
                            failed += 1;
                            request_sync = true;
                        }
                    }
                }
            }
            SessionEvent::EncodeFinish { msg_type, request, deadline } => {
                let need_drain = {
                    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    g.finish_req = Some((msg_type, request, deadline));
                    if !g.enc_frames.is_empty() && !g.draining {
                        g.draining = true;
                        true
                    } else {
                        false
                    }
                };
                if need_drain && !arg.io.send(ocdc_message(MSG_ENC_DRAIN, arg.host_session, &[])) {
                    lock.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .events
                        .push_front(SessionEvent::EncodeError(VT_ENCODER_MALFUNCTION));
                }
            }
            SessionEvent::EncodeEos | SessionEvent::EncodeError(_) => {
                request_sync = true;
                let status = match ev {
                    SessionEvent::EncodeError(0) => VT_ENCODER_MALFUNCTION,
                    SessionEvent::EncodeError(err) => err,
                    _ => 0,
                };
                let err_code = if status == 0 { VT_ENCODER_MALFUNCTION } else { status };
                let pending = {
                    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    g.draining = false;
                    let remaining: Vec<_> = g.enc_frames.drain(..).collect();
                    let fin = g.finish_req.take();
                    (remaining, fin)
                };
                for f in &pending.0 {
                    failed += 1;
                    emit_encoded_frame(&arg, f, None, false, err_code, &vps, &sps, &pps);
                }
                if let Some((msg_type, req_id, _)) = pending.1 {
                    send_reply_status(&arg.queue, msg_type, &arg.uuid, req_id, status);
                }
            }
            _ => {}
        }
    }
}

// ---- Per-Client State (`AppleVideoToolboxParavirtualizationUserClient`) ------------------------------------

struct Client {
    send_addr: u64,
    send_cap: u64,
    queue: Arc<Mutex<GuestQueue>>,
    decode_codecs: u32,
    encode_codecs: u32,
    backend_name: String,
    pool: Arc<ReadonlyPool>,
    io: Arc<LinkIo>,
    io_thread: Option<libc::pthread_t>,
    sessions: HashMap<[u8; 16], Session>,
    registered_uuids: usize,
}

impl Client {
    fn open(socket_path: &[u8]) -> Result<Self, i32> {
        let sock = connect_unix_stream(socket_path).ok_or(kIOReturnNoDevice)?;
        if !send_all_blocking(sock.as_raw_fd(), &ocdc_message(MSG_HELLO, 0, &OCDC_VERSION.to_le_bytes())) {
            return Err(kIOReturnError);
        }
        let Some((head, payload, pool_fd)) = recv_hello_reply(sock.as_raw_fd()) else {
            return Err(kIOReturnError);
        };
        if head.kind != MSG_HELLO_REPLY || payload.len() < 16 {
            return Err(kIOReturnError);
        }
        let ver = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let decode_codecs = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
        let pool_size = u64::from_le_bytes([
            payload[8],
            payload[9],
            payload[10],
            payload[11],
            payload[12],
            payload[13],
            payload[14],
            payload[15],
        ]) as usize;
        let encode_codecs = u32::from(head.flags & 0x03);
        let backend_name = String::from_utf8_lossy(&payload[16..]).into_owned();
        if ver != OCDC_VERSION || (decode_codecs == 0 && encode_codecs == 0) {
            return Err(kIOReturnNoDevice);
        }
        let pool = Arc::new(ReadonlyPool::map(pool_fd, pool_size).ok_or(kIOReturnNoMemory)?);
        if !set_nonblocking(sock.as_raw_fd()) {
            return Err(kIOReturnError);
        }
        let wake = make_eventfd().ok_or(kIOReturnNoMemory)?;
        let io = Arc::new(LinkIo {
            sock,
            wake,
            stop: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            tx: Mutex::new(VecDeque::new()),
            next_tag: AtomicU32::new(1),
            pending_opens: Mutex::new(HashMap::new()),
            session_routes: Mutex::new(HashMap::new()),
        });
        let arg = Box::into_raw(Box::new(IoThreadArg { io: io.clone() }));
        let Some(io_thread) = host_bridge::spawn_host_thread(io_thread_entry, arg.cast()) else {
            // SAFETY: thread failed to spawn; reclaim boxed argument.
            unsafe {
                drop(Box::from_raw(arg));
            }
            return Err(kIOReturnNoMemory);
        };
        Ok(Self {
            send_addr: 0,
            send_cap: 0,
            queue: Arc::new(Mutex::new(GuestQueue { queue_addr: 0, notify_port: 0 })),
            decode_codecs,
            encode_codecs,
            backend_name,
            pool,
            io,
            io_thread: Some(io_thread),
            sessions: HashMap::new(),
            registered_uuids: 0,
        })
    }

    fn ensure_buffers(&mut self, requested_size: u64) -> Result<[u64; 3], i32> {
        let size = if requested_size < FIRST_SEND_BYTES {
            FIRST_SEND_BYTES
        } else {
            (requested_size.saturating_add(PAGE_BYTES - 1)) & !(PAGE_BYTES - 1)
        };
        if size > MAX_SEND_BYTES {
            return Err(kIOReturnNoMemory);
        }
        let queue_addr = {
            let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if q.queue_addr == 0 {
                let addr = host_bridge::map_guest_anon(QUEUE_MAP_BYTES).ok_or(kIOReturnNoMemory)?;
                // SAFETY: newly allocated zeroed mapping of `QUEUE_MAP_BYTES` bytes.
                unsafe {
                    let words = addr as *mut u32;
                    words.write(QUEUE_CAPACITY);
                    words.add(1).write(0);
                    words.add(2).write(0);
                }
                q.queue_addr = addr;
            }
            q.queue_addr
        };
        if self.send_addr == 0 || size > self.send_cap {
            let new_addr = host_bridge::map_guest_anon(size).ok_or(kIOReturnNoMemory)?;
            if self.send_addr != 0 {
                host_bridge::unmap_guest(self.send_addr, self.send_cap);
            }
            self.send_addr = new_addr;
            self.send_cap = size;
        }
        Ok([self.send_cap, self.send_addr, queue_addr])
    }

    fn send_guest(&self, msg: &[u8]) -> bool {
        enqueue_guest(&self.queue, msg)
    }

    fn reply_status(&self, h: &VtHeader, err: i32) {
        let mut w = VtWriter::new(h.msg_type, FLAG_REPLY, &h.uuid, h.request);
        w.s32(cc(b",err"), err);
        let _ = self.send_guest(&w.into_bytes());
    }

    fn teardown_session(io: &Arc<LinkIo>, s: &mut Session) {
        if let Some(tid) = s.worker.take() {
            let (lock, cv) = &*s.shared;
            {
                let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                g.stopping = true;
                cv.notify_all();
            }
            host_bridge::join_host_thread(tid);
        }
        if s.host_session != 0 {
            let sid = s.host_session;
            s.host_session = 0;
            io.session_routes.lock().unwrap_or_else(PoisonError::into_inner).remove(&sid);
            let close_kind = if s.encoder { MSG_ENC_CLOSE } else { MSG_CLOSE };
            let _ = io.send(ocdc_message(close_kind, sid, &[]));
        }
        let (lock, _) = &*s.shared;
        let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
        g.stopping = false;
        g.events.clear();
        g.outstanding.clear();
        g.given_at.clear();
        g.enc_frames.clear();
        g.draining = false;
        g.finish_req = None;
        g.awaited_request = 0;
        g.reply = None;
    }

    fn shutdown(&mut self) {
        let mut sessions = std::mem::take(&mut self.sessions);
        for (_, mut s) in sessions.drain() {
            Self::teardown_session(&self.io, &mut s);
        }
        self.io.stop.store(true, Ordering::Release);
        wake_eventfd(self.io.wake.as_raw_fd());
        if let Some(tid) = self.io_thread.take() {
            host_bridge::join_host_thread(tid);
        }
        if self.send_addr != 0 {
            host_bridge::unmap_guest(self.send_addr, self.send_cap);
            self.send_addr = 0;
            self.send_cap = 0;
        }
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if q.queue_addr != 0 {
            host_bridge::unmap_guest(q.queue_addr, QUEUE_MAP_BYTES);
            q.queue_addr = 0;
        }
        q.notify_port = 0;
    }

    fn handle_message(&mut self, msg: &[u8], surfaces: &[u32]) {
        let Some(h) = parse_vt_header(msg) else { return };

        // Guest reply to a host-initiated request (Dbuf, Demt, Efds, Eemt, TEcd, TEem).
        if h.flags & FLAG_GUEST_REPLY != 0 {
            if let Some(s) = self.sessions.get(&h.uuid) {
                let err = param_s32(msg, cc(b",err")).unwrap_or(0);
                let mut reply_uuid = [0u8; 16];
                let mut surf = None;
                if h.msg_type == cc(b"Dbuf") && err == 0 && !surfaces.is_empty() {
                    if let Some(p) = find_param(msg, cc(b",uui")) {
                        if p.value.len() >= 16 {
                            reply_uuid.copy_from_slice(&p.value[..16]);
                            surf = Some(surfaces[0]);
                        }
                    }
                }
                let (lock, cv) = &*s.shared;
                let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                if g.awaited_request == h.request {
                    g.reply = Some(GuestReply { error: err, uuid: reply_uuid, surface_id: surf });
                    cv.notify_all();
                }
            }
            return;
        }

        match h.msg_type {
            x if x == cc(b"decs") => self.handle_decs(&h),
            x if x == cc(b"encs") => self.handle_encs(&h),
            x if x == cc(b"dcap") => self.handle_dcap(&h, msg),
            x if x == cc(b"dcan") => self.handle_dcan(&h, msg),
            x if x == cc(b"+dec") || x == cc(b"+enc") => self.handle_create(&h, msg, x == cc(b"+enc")),
            x if x == cc(b"eset") || x == cc(b"emul") => {
                let Some(s) = self.sessions.get_mut(&h.uuid).filter(|s| s.encoder) else {
                    self.reply_status(&h, VT_INVALID_SESSION);
                    return;
                };
                if x == cc(b"eset") {
                    if let (Some(key), Some(value)) = (
                        find_param(msg, cc(b",key")).and_then(|p| parse_plist_string(p.value)),
                        find_param(msg, cc(b",val")).and_then(|p| PropertyList::parse(p.value)),
                    ) {
                        s.properties.set(s.codec, &key, &value, value.top);
                    }
                } else if let Some(list) = find_param(msg, cc(b",pro")).and_then(|p| PropertyList::parse(p.value)) {
                    if let Some(entries) = list.dictionary() {
                        for (key, value) in entries {
                            s.properties.set(s.codec, key, &list, value);
                        }
                    }
                }
                s.bitrate = s.properties.controls().bitrate;
                self.reply_status(&h, 0);
            }
            x if x == cc(b"dset") || x == cc(b"dmul") || x == cc(b"epfr") => {
                self.reply_status(&h, 0);
            }
            x if x == cc(b"dsup") || x == cc(b"esup") => self.handle_supported_props(&h, x == cc(b"esup")),
            x if x == cc(b"dcop") || x == cc(b"ecop") => self.handle_copy_prop(&h, msg, x == cc(b"ecop")),
            x if x == cc(b"dsta") => {
                let err = self.handle_dsta(&h.uuid, msg);
                self.reply_status(&h, err);
            }
            x if x == cc(b"dfrm") => {
                let err = self.handle_dfrm(&h.uuid, msg);
                let mut w = VtWriter::new(h.msg_type, FLAG_REPLY, &h.uuid, h.request);
                w.s32(cc(b",err"), err);
                w.u32(cc(b",inf"), 1); // kVTDecodeInfo_Asynchronous
                let _ = self.send_guest(&w.into_bytes());
            }
            x if x == cc(b"dfin") => {
                if let Some(s) = self.sessions.get(&h.uuid).filter(|s| s.worker.is_some()) {
                    let (lock, cv) = &*s.shared;
                    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    g.events.push_back(SessionEvent::DecodeFinish {
                        request: h.request,
                        deadline: Instant::now() + HOST_WAIT_TIMEOUT,
                    });
                    cv.notify_all();
                } else {
                    self.reply_status(&h, 0);
                }
            }
            x if x == cc(b"dinv") || x == cc(b"einv") => {
                if let Some(s) = self.sessions.get_mut(&h.uuid) {
                    Self::teardown_session(&self.io, s);
                    if s.encoder {
                        s.width = 0;
                        s.height = 0;
                    }
                }
                self.reply_status(&h, 0);
            }
            x if x == cc(b"-dec") || x == cc(b"-enc") => {
                if let Some(mut s) = self.sessions.remove(&h.uuid) {
                    Self::teardown_session(&self.io, &mut s);
                }
            }
            x if x == cc(b"esta") => {
                let err = self.start_encoder(&h.uuid, msg, false);
                self.reply_status(&h, err);
            }
            x if x == cc(b"ests") => {
                let err = self.start_encoder(&h.uuid, msg, true);
                self.reply_status(&h, err);
            }
            x if x == cc(b"epti") => {
                let ok = self.sessions.get(&h.uuid).is_some_and(|s| s.encoder && s.tiles);
                self.reply_status(&h, if ok { 0 } else { VT_INVALID_SESSION });
            }
            x if x == cc(b"efrm") => {
                let err = self.handle_efrm(&h.uuid, msg, surfaces);
                let mut w = VtWriter::new(h.msg_type, FLAG_REPLY, &h.uuid, h.request);
                w.s32(cc(b",err"), err);
                w.u32(cc(b",inf"), u32::from(err == 0));
                let _ = self.send_guest(&w.into_bytes());
            }
            x if x == cc(b"etil") => {
                let err = self.handle_etil(&h.uuid, msg, surfaces);
                let mut w = VtWriter::new(h.msg_type, FLAG_REPLY, &h.uuid, h.request);
                w.s32(cc(b",err"), err);
                w.u32(cc(b",efl"), if err != 0 { 0 } else { 1 });
                let _ = self.send_guest(&w.into_bytes());
            }
            x if x == cc(b"ecfr") || x == cc(b"ecti") => {
                if let Some(s) = self.sessions.get(&h.uuid).filter(|s| s.worker.is_some()) {
                    let (lock, cv) = &*s.shared;
                    let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    g.events.push_back(SessionEvent::EncodeFinish {
                        msg_type: h.msg_type,
                        request: h.request,
                        deadline: Instant::now() + HOST_WAIT_TIMEOUT,
                    });
                    cv.notify_all();
                } else {
                    self.reply_status(&h, 0);
                }
            }
            x if x == cc(b"jcap") => self.reply_status(&h, VT_NO_ENCODER),
            _ => {
                if h.flags & FLAG_REQUEST != 0 {
                    self.reply_status(&h, VT_PROPERTY_NOT_SUPPORTED);
                }
            }
        }
    }

    fn handle_decs(&self, h: &VtHeader) {
        const CODECS: [(&str, &str, &str); 4] = [
            ("avc1", "com.oneios.videodecoder.ikernel.avc", "OneiOS Video Decoder - AVC (ikernel)"),
            ("hvc1", "com.oneios.videodecoder.ikernel.hevc", "OneiOS Video Decoder - HEVC (ikernel)"),
            ("vp09", "com.oneios.videodecoder.ikernel.vp9", "OneiOS Video Decoder - VP9 (ikernel)"),
            ("av01", "com.oneios.videodecoder.ikernel.av1", "OneiOS Video Decoder - AV1 (ikernel)"),
        ];
        let mut p = Plist::default();
        let mut entries = Vec::with_capacity(4);
        for (i, (fourcc, id, name)) in CODECS.iter().enumerate() {
            if self.decode_codecs & (1u32 << i) == 0 {
                continue;
            }
            let fc = p.string(fourcc);
            let types = p.array(&[fc]);
            let k0 = p.string("VTCodecType");
            let k1 = p.string("CMClassImplementationName");
            let v1 = p.string(name);
            let k2 = p.string("IsPreferredInternalPlugin");
            let v2 = p.boolean(false);
            let k3 = p.string("VTRating");
            let v3 = p.integer(400);
            let k4 = p.string("CMClassImplementationID");
            let v4 = p.string(id);
            entries.push(p.dict(&[(k0, types), (k1, v1), (k2, v2), (k3, v3), (k4, v4)]));
        }
        let list = p.array(&entries);
        let mut w = VtWriter::new(h.msg_type, FLAG_REPLY, &h.uuid, h.request);
        w.plist(cc(b",dec"), &p, list);
        w.u32(cc(b",ver"), 6);
        let _ = self.send_guest(&w.into_bytes());
    }

    fn handle_encs(&self, h: &VtHeader) {
        const CODECS: [(u32, &str, &str, &str); 2] = [
            (cc(b"avc1"), "H.264", "com.oneios.videoencoder.ikernel.avc", "OneiOS Video Encoder - AVC (ikernel)"),
            (cc(b"hvc1"), "HEVC", "com.oneios.videoencoder.ikernel.hevc", "OneiOS Video Encoder - HEVC (ikernel)"),
        ];
        let mut p = Plist::default();
        let mut entries = Vec::with_capacity(2);
        for (i, (fourcc, short, id, desc)) in CODECS.iter().enumerate() {
            if self.encode_codecs & (1u32 << i) == 0 {
                continue;
            }
            let k0 = p.string("VTCodecType");
            let v0 = p.integer(i64::from(*fourcc));
            let k1 = p.string("VTCodecName");
            let v1 = p.string(short);
            let k2 = p.string("CMClassImplementationName");
            let v2 = p.string(desc);
            let k3 = p.string("VTRating");
            let v3 = p.integer(400);
            let k4 = p.string("CMClassImplementationID");
            let v4 = p.string(id);
            entries.push(p.dict(&[(k0, v0), (k1, v1), (k2, v2), (k3, v3), (k4, v4)]));
        }
        let list = p.array(&entries);
        let mut w = VtWriter::new(h.msg_type, FLAG_REPLY, &h.uuid, h.request);
        w.plist(cc(b",enc"), &p, list);
        w.u32(cc(b",ver"), 6);
        let _ = self.send_guest(&w.into_bytes());
    }

    fn handle_dcap(&self, h: &VtHeader, msg: &[u8]) {
        let codec = param_s32(msg, cc(b",cod")).unwrap_or(0) as u32;
        let Some(idx) = codec_index(codec) else {
            self.reply_status(h, VT_NO_DECODER);
            return;
        };
        if self.decode_codecs & (1u32 << idx) == 0 {
            self.reply_status(h, VT_NO_DECODER);
            return;
        }
        let (profiles, names, level): (&[i64], &[&str], i64) = match idx {
            0 => (&[66, 77, 100], &["66", "77", "100"], 51),
            1 => (&[1, 2], &["1", "2"], 153),
            2 => (&[0], &["0"], 51),
            _ => (&[0], &["0"], 13),
        };
        let mut p = Plist::default();
        let mut prof_nodes = Vec::with_capacity(profiles.len());
        let mut per_prof = Vec::with_capacity(profiles.len());
        for (&prof, &name) in profiles.iter().zip(names.iter()) {
            prof_nodes.push(p.integer(prof));
            let kn = p.string(name);
            let k_hw = p.string("VTIsHardwareAccelerated");
            let v_hw = p.boolean(true);
            let k_dec = p.string("VTMaxDecodeLevel");
            let v_dec = p.integer(level);
            let k_play = p.string("VTMaxPlaybackLevel");
            let v_play = p.integer(level);
            let entry = p.dict(&[(k_hw, v_hw), (k_dec, v_dec), (k_play, v_play)]);
            per_prof.push((kn, entry));
        }
        let k_sup = p.string("VTSupportedProfiles");
        let v_sup = p.array(&prof_nodes);
        let k_per = p.string("VTPerProfileSupport");
        let v_per = p.dict(&per_prof);
        let caps = p.dict(&[(k_sup, v_sup), (k_per, v_per)]);
        let mut w = VtWriter::new(h.msg_type, FLAG_REPLY, &h.uuid, h.request);
        w.s32(cc(b",err"), 0);
        w.plist(cc(b",cda"), &p, caps);
        let _ = self.send_guest(&w.into_bytes());
    }

    fn handle_dcan(&mut self, h: &VtHeader, msg: &[u8]) {
        let can = self.accept_format(&h.uuid, msg);
        let mut w = VtWriter::new(h.msg_type, FLAG_REPLY, &h.uuid, h.request);
        w.s32(cc(b",err"), 0);
        w.s32(cc(b",can"), if can { 1 } else { 0 });
        let _ = self.send_guest(&w.into_bytes());
    }

    fn accept_format(&mut self, uuid: &[u8; 16], msg: &[u8]) -> bool {
        let Some(s) = self.sessions.get_mut(uuid) else { return false };
        if s.encoder || s.host_session == 0 {
            return false;
        }
        let Some(fds) = find_param(msg, cc(b",fds")) else { return false };
        let Some(d) = parse_image_description(fds.value) else { return false };
        if codec_index(d.codec) != codec_index(s.codec) || d.width != s.width || d.height != s.height {
            return false;
        }
        if !decodable_format(&d) {
            return false;
        }
        let Some(rec) = configuration_atom(&d) else { return false };
        if rec.body.len() > 512 {
            return false;
        }
        if rec.body == s.config_record.as_slice() {
            return true;
        }
        let parsed =
            if raw_stream_codec(d.codec) { extract_raw_stream_headers(&d) } else { extract_parameter_sets(&d) };
        let Some((nal_len, params)) = parsed else { return false };
        s.nal_length = nal_len;
        s.parameter_sets = params;
        s.config_record = rec.body.to_vec();
        s.parameters_sent = false;
        s.color_matrix = color_matrix_from_description(&d);
        true
    }

    fn handle_create(&mut self, h: &VtHeader, msg: &[u8], encoder: bool) {
        let codec = param_s32(msg, cc(b",cod")).unwrap_or(0) as u32;
        let s = self.sessions.entry(h.uuid).or_insert_with(|| Session::new(codec, encoder));
        s.codec = codec;
        s.encoder = encoder;
        let mut p = Plist::default();
        let k = p.string("VTHostBuildVersion");
        let label = format!("OneiOS ikernel ({})", self.backend_name);
        let v = p.string(&label);
        let info = p.dict(&[(k, v)]);
        let mut w = VtWriter::new(h.msg_type, FLAG_REPLY, &h.uuid, h.request);
        w.s32(cc(b",err"), 0);
        w.u32(cc(b",ver"), 6);
        w.plist(cc(b",hin"), &p, info);
        let _ = self.send_guest(&w.into_bytes());
    }

    fn handle_supported_props(&self, h: &VtHeader, encoder: bool) {
        let mut p = Plist::default();
        let k_pt = p.string("PropertyType");
        let v_pt = p.string("Boolean");
        let k_rw = p.string("ReadWriteStatus");
        let v_rw = p.string("ReadOnly");
        let desc = p.dict(&[(k_pt, v_pt), (k_rw, v_rw)]);
        let name = if encoder {
            p.string("UsingHardwareAcceleratedVideoEncoder")
        } else {
            p.string("UsingHardwareAcceleratedVideoDecoder")
        };
        let mut entries = vec![(name, desc)];
        if let Some(s) = self.sessions.get(&h.uuid).filter(|s| encoder && s.encoder) {
            let rw = p.string("ReadWrite");
            for (key, kind) in encoder_properties(s.codec) {
                let name = p.string(key);
                let desc = if kind.is_empty() {
                    p.dict(&[(k_rw, rw)])
                } else {
                    let ty = p.string(kind);
                    p.dict(&[(k_pt, ty), (k_rw, rw)])
                };
                entries.push((name, desc));
            }
        }
        let sup = p.dict(&entries);
        let mut w = VtWriter::new(h.msg_type, FLAG_REPLY, &h.uuid, h.request);
        w.s32(cc(b",err"), 0);
        w.plist(cc(b",sup"), &p, sup);
        let _ = self.send_guest(&w.into_bytes());
    }

    fn handle_copy_prop(&self, h: &VtHeader, msg: &[u8], encoder: bool) {
        let expected =
            if encoder { "UsingHardwareAcceleratedVideoEncoder" } else { "UsingHardwareAcceleratedVideoDecoder" };
        let key_name = find_param(msg, cc(b",key")).and_then(|p| parse_plist_string(p.value));
        let mut p = Plist::default();
        let value = if key_name.as_deref() == Some(expected) {
            Some(p.boolean(true))
        } else {
            self.sessions
                .get(&h.uuid)
                .filter(|s| encoder && s.encoder)
                .and_then(|s| s.properties.copy(s.codec, key_name.as_deref()?, &mut p))
        };
        if let Some(value) = value {
            let mut w = VtWriter::new(h.msg_type, FLAG_REPLY, &h.uuid, h.request);
            w.s32(cc(b",err"), 0);
            w.plist(cc(b",val"), &p, value);
            let _ = self.send_guest(&w.into_bytes());
        } else {
            self.reply_status(h, VT_PROPERTY_NOT_SUPPORTED);
        }
    }

    fn send_pixel_buffer_attrs(
        &self,
        uuid: &[u8; 16],
        msg_type: u32,
        flags: u32,
        req: u64,
        w: u32,
        h: u32,
        tiles: bool,
    ) {
        let row_align = i64::from(host_bridge::surface_row_alignment().max(64));
        let plane_align = row_align.max(256);
        let mut p = Plist::default();
        let fmt = p.integer(i64::from(cc(b"420v")));
        let fmts = p.array(&[fmt]);
        let empty = p.dict(&[]);
        let attrs = if tiles {
            let k0 = p.string("PixelFormatType");
            let k1 = p.string("BytesPerRowAlignment");
            let v1 = p.integer(row_align);
            let k2 = p.string("PlaneAlignment");
            let v2 = p.integer(plane_align);
            let k3 = p.string("IOSurfaceProperties");
            p.dict(&[(k0, fmts), (k1, v1), (k2, v2), (k3, empty)])
        } else {
            let k0 = p.string("Width");
            let v0 = p.integer(i64::from(w));
            let k1 = p.string("Height");
            let v1 = p.integer(i64::from(h));
            let k2 = p.string("PixelFormatType");
            let k3 = p.string("BytesPerRowAlignment");
            let v3 = p.integer(row_align);
            let k4 = p.string("PlaneAlignment");
            let v4 = p.integer(plane_align);
            let k5 = p.string("IOSurfaceProperties");
            p.dict(&[(k0, v0), (k1, v1), (k2, fmts), (k3, v3), (k4, v4), (k5, empty)])
        };
        let mut wr = VtWriter::new(msg_type, flags, uuid, req);
        wr.plist(cc(b",pba"), &p, attrs);
        if tiles {
            wr.size32(cc(b",twh"), w, h);
        }
        let _ = self.send_guest(&wr.into_bytes());
    }

    fn handle_dsta(&mut self, uuid: &[u8; 16], msg: &[u8]) -> i32 {
        let Some(fds) = find_param(msg, cc(b",fds")) else { return VT_PARAMETER_ERR };
        let Some(d) = parse_image_description(fds.value) else { return VT_PARAMETER_ERR };
        let Some(idx) = codec_index(d.codec) else { return VT_NO_DECODER };
        if self.decode_codecs & (1u32 << idx) == 0 {
            return VT_NO_DECODER;
        }
        if !decodable_format(&d) {
            return VT_UNSUPPORTED_FORMAT;
        }
        if d.width < MIN_CODED_SIZE
            || d.height < MIN_CODED_SIZE
            || d.width > MAX_DECODABLE_DIM
            || d.height > MAX_DECODABLE_DIM
            || (d.width & 1) != 0
            || (d.height & 1) != 0
        {
            return VT_UNSUPPORTED_FORMAT;
        }
        let parsed =
            if raw_stream_codec(d.codec) { extract_raw_stream_headers(&d) } else { extract_parameter_sets(&d) };
        let Some((nal_len, params)) = parsed else { return VT_BAD_DATA };
        let config_rec = configuration_atom(&d).map(|a| a.body.to_vec()).unwrap_or_default();
        let color_matrix = color_matrix_from_description(&d);

        let Some(s) = self.sessions.get_mut(uuid) else { return VT_INVALID_SESSION };
        Self::teardown_session(&self.io, s);
        let (host_session, err) = self.io.open_decode_sync(idx as u32, d.width, d.height);
        if err != 0 || host_session == 0 {
            return if err != 0 { err } else { VT_MALFUNCTION };
        }
        s.codec = d.codec;
        s.width = d.width;
        s.height = d.height;
        s.nal_length = nal_len;
        s.parameter_sets = params;
        s.parameters_sent = false;
        s.config_record = config_rec;
        s.color_matrix = color_matrix;
        s.host_session = host_session;

        self.io
            .session_routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(host_session, (false, s.shared.clone()));

        let next_req = Arc::new(AtomicU64::new(s.alloc_host_req()));
        let arg = Box::into_raw(Box::new(DecodeWorkerArg {
            uuid: *uuid,
            codec_idx: idx,
            host_session,
            shared: s.shared.clone(),
            queue: self.queue.clone(),
            io: self.io.clone(),
            pool: self.pool.clone(),
            next_req,
        }));
        let Some(tid) = host_bridge::spawn_host_thread(decode_worker_entry, arg.cast()) else {
            unsafe {
                drop(Box::from_raw(arg));
            }
            Self::teardown_session(&self.io, s);
            return VT_ALLOC_FAILED;
        };
        s.worker = Some(tid);
        self.send_pixel_buffer_attrs(uuid, cc(b"Dpba"), 0, 0, d.width, d.height, false);
        host_bridge::log_line(&format!(
            "decode session {} open: {} {}x{} matrix={}",
            host_session,
            ["avc1", "hvc1", "vp09", "av01"][idx],
            d.width,
            d.height,
            color_matrix.iosurface_value()
        ));
        0
    }

    fn handle_dfrm(&mut self, uuid: &[u8; 16], msg: &[u8]) -> i32 {
        let Some(s) = self.sessions.get_mut(uuid) else { return VT_INVALID_SESSION };
        if s.encoder || s.host_session == 0 {
            return VT_PARAMETER_ERR;
        }
        let frame_id = param_s64(msg, cc(b",frm")).unwrap_or(0);
        let Some(sbf) = find_param(msg, cc(b",sbf")) else { return VT_PARAMETER_ERR };
        let Some(sbuf) = find_atom(sbf.value, cc(b"sbuf")) else { return VT_PARAMETER_ERR };
        let Some(sdat) = find_atom(sbuf.body, cc(b"sdat")) else { return VT_PARAMETER_ERR };

        let mut payload =
            Vec::with_capacity(8 + sdat.body.len() + if s.parameters_sent { 0 } else { s.parameter_sets.len() } + 64);
        payload.extend_from_slice(&frame_id.to_le_bytes());
        if !s.parameters_sent {
            payload.extend_from_slice(&s.parameter_sets);
            s.parameters_sent = true;
        }
        if s.nal_length == 0 {
            payload.extend_from_slice(sdat.body);
        } else {
            let mut p = sdat.body;
            while p.len() > s.nal_length {
                let mut n = 0usize;
                for &b in &p[..s.nal_length] {
                    n = (n << 8) | (b as usize);
                }
                p = &p[s.nal_length..];
                if n > p.len() {
                    break;
                }
                payload.extend_from_slice(&[0, 0, 0, 1]);
                payload.extend_from_slice(&p[..n]);
                p = &p[n..];
            }
        }

        {
            let (lock, _) = &*s.shared;
            let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if g.outstanding.len() >= 128 {
                return VT_MALFUNCTION;
            }
            g.outstanding.push(frame_id);
            g.given_at.insert(frame_id, Instant::now());
        }
        if !self.io.send(ocdc_message(MSG_FEED, s.host_session, &payload)) {
            return VT_MALFUNCTION;
        }
        0
    }

    fn open_encoder_session(&mut self, uuid: &[u8; 16], ten_bit: bool) -> i32 {
        let Some(s) = self.sessions.get_mut(uuid) else {
            return VT_INVALID_SESSION;
        };
        let (codec, w, h, tiles) = (s.codec, s.width, s.height, s.tiles);
        let enc_idx = u32::from(is_hevc(codec));
        if self.encode_codecs & (1u32 << enc_idx) == 0 {
            return VT_NO_ENCODER;
        }
        let coded_w = if is_hevc(codec) { w.max(MIN_CODED_SIZE) } else { w };
        let coded_h = if is_hevc(codec) { h.max(MIN_CODED_SIZE) } else { h };
        let raw_size = u64::from(coded_w) * u64::from(coded_h) * 3 / 2 * if ten_bit { 2 } else { 1 };
        if raw_size + 12 > OCDC_MAX_PAYLOAD as u64 {
            return VT_PARAMETER_ERR;
        }
        let fourcc = if ten_bit { MEDIA_PIXFMT_P010 } else { MEDIA_PIXFMT_NV12 };

        Self::teardown_session(&self.io, s);
        let controls = if tiles { EncoderControls::TILE } else { s.properties.controls() };
        let (host_session, err, _) = self.io.open_encode_sync(enc_idx, fourcc, coded_w, coded_h, controls);
        if err != 0 || host_session == 0 {
            return if err != 0 { err } else { VT_ENCODER_MALFUNCTION };
        }
        s.coded_w = coded_w;
        s.coded_h = coded_h;
        s.ten_bit = ten_bit;
        // Both Main10 and TenAsEight consume P010. The latter converts inside the helper.
        s.output_sample_bytes = if ten_bit { 2 } else { 1 };
        s.host_session = host_session;

        self.io
            .session_routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(host_session, (true, s.shared.clone()));

        let next_req = Arc::new(AtomicU64::new(s.alloc_host_req()));
        let arg = Box::into_raw(Box::new(EncodeWorkerArg {
            controls,
            uuid: *uuid,
            codec,
            tiles,
            width: w,
            height: h,
            coded_w,
            coded_h,
            output_sample_bytes: s.output_sample_bytes,
            host_session,
            shared: s.shared.clone(),
            queue: self.queue.clone(),
            io: self.io.clone(),
            next_req,
        }));
        let Some(tid) = host_bridge::spawn_host_thread(encode_worker_entry, arg.cast()) else {
            unsafe {
                drop(Box::from_raw(arg));
            }
            Self::teardown_session(&self.io, s);
            return VT_ALLOC_FAILED;
        };
        s.worker = Some(tid);
        let sample_bytes = s.output_sample_bytes;

        host_bridge::log_line(&format!(
            "encode session {} open: {} {}x{} (coded {}x{}, {})",
            host_session,
            if is_hevc(codec) { "hvc1" } else { "avc1" },
            w,
            h,
            coded_w,
            coded_h,
            if sample_bytes == 2 { "P010" } else { "NV12" }
        ));
        0
    }

    // VideoToolbox sets the frame rate and GOP after esta. Announce source buffers now,
    // then open MediaCodec once, with the first surface's actual depth and all properties.
    fn start_encoder(&mut self, uuid: &[u8; 16], msg: &[u8], tiles: bool) -> i32 {
        let Some(size) = find_param(msg, if tiles { cc(b",twh") } else { cc(b",vdi") }) else {
            return VT_PARAMETER_ERR;
        };
        if size.value.len() < 8 {
            return VT_PARAMETER_ERR;
        }
        let w = be32(size.value);
        let h = be32(&size.value[4..]);
        if w == 0
            || h == 0
            || (w & 1) != 0
            || (h & 1) != 0
            || w > MAX_ENCODABLE_DIM
            || h > MAX_ENCODABLE_DIM
            || u64::from(w) * u64::from(h) * 3 / 2 + 12 > OCDC_MAX_PAYLOAD as u64
        {
            return VT_PARAMETER_ERR;
        }
        let Some(s) = self.sessions.get_mut(uuid).filter(|s| s.encoder) else {
            return VT_INVALID_SESSION;
        };
        if self.encode_codecs & (1 << u32::from(is_hevc(s.codec))) == 0 {
            return VT_NO_ENCODER;
        }
        Self::teardown_session(&self.io, s);
        s.width = w;
        s.height = h;
        s.tiles = tiles;
        s.ten_bit = false;
        s.output_sample_bytes = 1;
        s.encode_open_error = 0;
        let req = s.alloc_host_req();
        self.send_pixel_buffer_attrs(
            uuid,
            if tiles { cc(b"TEsa") } else { cc(b"Epba") },
            FLAG_HOST_REQUEST,
            req,
            w,
            h,
            tiles,
        );
        0
    }

    fn ensure_encoder(&mut self, uuid: &[u8; 16], ten_bit: bool) -> i32 {
        let Some(s) = self.sessions.get(uuid) else {
            return VT_INVALID_SESSION;
        };
        if s.encode_open_error != 0 {
            return s.encode_open_error;
        }
        if s.host_session != 0 && (!ten_bit || s.ten_bit || s.tiles) {
            return 0;
        }
        let err = self.open_encoder_session(uuid, ten_bit);
        if err != 0 {
            if let Some(s) = self.sessions.get_mut(uuid) {
                s.encode_open_error = err;
            }
        }
        err
    }

    fn handle_efrm(&mut self, uuid: &[u8; 16], msg: &[u8], surfaces: &[u32]) -> i32 {
        if surfaces.is_empty() {
            return VT_PARAMETER_ERR;
        }
        let Some(frame_id) = param_s64(msg, cc(b",frm")) else { return VT_PARAMETER_ERR };
        let Some(pts_p) = find_param(msg, cc(b",pts")) else { return VT_PARAMETER_ERR };
        let Some(uui_p) = find_param(msg, cc(b",uui")) else { return VT_PARAMETER_ERR };
        if pts_p.value.len() < 24 || uui_p.value.len() < 16 {
            return VT_PARAMETER_ERR;
        }
        let (w, h, ten_bit) = {
            let Some(s) = self.sessions.get(uuid) else { return VT_INVALID_SESSION };
            if !s.encoder || s.tiles || s.width == 0 {
                return VT_INVALID_SESSION;
            }
            let fmt = host_bridge::surface_format(surfaces[0]);
            let sample_bytes = surface_sample_bytes(fmt);
            if sample_bytes == 0 && (fmt != PIXEL_FORMAT_BGRA || s.output_sample_bytes != 1) {
                return VT_PARAMETER_ERR;
            }
            (s.width, s.height, sample_bytes == 2)
        };
        let err = self.ensure_encoder(uuid, ten_bit);
        if err != 0 {
            return err;
        }
        let mut frame_uuid = [0u8; 16];
        frame_uuid.copy_from_slice(&uui_p.value[..16]);
        let mut pts = [0u8; 24];
        pts.copy_from_slice(&pts_p.value[..24]);
        let mut dur = [0u8; 24];
        if let Some(d) = find_param(msg, cc(b",dur")) {
            if d.value.len() >= 24 {
                dur.copy_from_slice(&d.value[..24]);
            }
        }
        let Some(s) = self.sessions.get(uuid) else { return VT_INVALID_SESSION };
        let (lock, cv) = &*s.shared;
        let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !g.can_queue_encode() {
            return VT_ENCODER_MALFUNCTION;
        }
        g.events.push_back(SessionEvent::EncodeFrame(EncodeFrameItem {
            force_key: force_key_frame(msg),
            bitrate: s.bitrate,
            frame_id,
            host_pts_us: 0,
            uuid: frame_uuid,
            pts,
            duration: dur,
            surface_id: surfaces[0],
            origin_x: 0,
            origin_y: 0,
            area_w: w,
            area_h: h,
        }));
        cv.notify_all();
        0
    }

    fn handle_etil(&mut self, uuid: &[u8; 16], msg: &[u8], surfaces: &[u32]) -> i32 {
        if surfaces.is_empty() {
            return VT_PARAMETER_ERR;
        }
        let Some(tile_id) = param_s64(msg, cc(b",til")) else { return VT_PARAMETER_ERR };
        let Some(tio) = find_param(msg, cc(b",tio")) else { return VT_PARAMETER_ERR };
        let Some(tia) = find_param(msg, cc(b",tia")) else { return VT_PARAMETER_ERR };
        let Some(uui) = find_param(msg, cc(b",uui")) else { return VT_PARAMETER_ERR };
        if tio.value.len() < 8 || tia.value.len() < 8 || uui.value.len() < 16 {
            return VT_PARAMETER_ERR;
        }
        let ox = be32(&tio.value[0..4]) as i32;
        let oy = be32(&tio.value[4..8]) as i32;
        let aw = be32(&tia.value[0..4]) as i32;
        let ah = be32(&tia.value[4..8]) as i32;
        {
            let Some(s) = self.sessions.get(uuid) else { return VT_INVALID_SESSION };
            if !s.encoder || !s.tiles || s.width == 0 {
                return VT_INVALID_SESSION;
            }
            if ox < 0 || oy < 0 || aw < 1 || ah < 1 || aw as u32 > s.width || ah as u32 > s.height {
                return VT_PARAMETER_ERR;
            }
        }
        let fmt = host_bridge::surface_format(surfaces[0]);
        let sample_bytes = surface_sample_bytes(fmt);
        if sample_bytes == 0 {
            return VT_PARAMETER_ERR;
        }
        let err = self.ensure_encoder(uuid, sample_bytes == 2);
        if err != 0 {
            return err;
        }
        let mut tile_uuid = [0u8; 16];
        tile_uuid.copy_from_slice(&uui.value[..16]);
        let Some(s) = self.sessions.get(uuid) else { return VT_INVALID_SESSION };
        let (lock, cv) = &*s.shared;
        let mut g = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !g.can_queue_encode() {
            return VT_ENCODER_MALFUNCTION;
        }
        g.events.push_back(SessionEvent::EncodeFrame(EncodeFrameItem {
            force_key: true,
            bitrate: 0,
            frame_id: tile_id,
            host_pts_us: tile_id,
            uuid: tile_uuid,
            pts: [0u8; 24],
            duration: [0u8; 24],
            surface_id: surfaces[0],
            origin_x: ox as u32,
            origin_y: oy as u32,
            area_w: aw as u32,
            area_h: ah as u32,
        }));
        cv.notify_all();
        0
    }
}

// ---- Global Counters & Per-Process Handle Table ------------------------------------------------------------

pub struct CodecCounters {
    pub decode_frames: [AtomicU64; 4],
    pub decode_dropped: [AtomicU64; 4],
    pub decode_us_sum: AtomicU64,
    pub decode_us_count: AtomicU64,
    pub decode_us_max: AtomicU32,
    pub encode_frames: AtomicU64,
}

impl CodecCounters {
    const fn new() -> Self {
        Self {
            decode_frames: [const { AtomicU64::new(0) }; 4],
            decode_dropped: [const { AtomicU64::new(0) }; 4],
            decode_us_sum: AtomicU64::new(0),
            decode_us_count: AtomicU64::new(0),
            decode_us_max: AtomicU32::new(0),
            encode_frames: AtomicU64::new(0),
        }
    }

    fn record_decode_ok(&self, codec_idx: usize, us: u32) {
        if codec_idx < 4 {
            self.decode_frames[codec_idx].fetch_add(1, Ordering::Relaxed);
        }
        if us > 0 {
            self.decode_us_sum.fetch_add(u64::from(us), Ordering::Relaxed);
            self.decode_us_count.fetch_add(1, Ordering::Relaxed);
            let mut cur = self.decode_us_max.load(Ordering::Relaxed);
            while us > cur {
                match self.decode_us_max.compare_exchange_weak(cur, us, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => break,
                    Err(next) => cur = next,
                }
            }
        }
    }

    fn record_decode_drop(&self, codec_idx: usize) {
        if codec_idx < 4 {
            self.decode_dropped[codec_idx].fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_encode_ok(&self) {
        self.encode_frames.fetch_add(1, Ordering::Relaxed);
    }
}

pub static COUNTERS: CodecCounters = CodecCounters::new();

static SOCKET_PATH: Mutex<[u8; 256]> = Mutex::new([0u8; 256]);
static SOCKET_PATH_LEN: AtomicUsize = AtomicUsize::new(0);
static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);
static CLIENTS: OnceLock<Mutex<HashMap<u64, Arc<Mutex<Client>>>>> = OnceLock::new();

fn clients_table() -> &'static Mutex<HashMap<u64, Arc<Mutex<Client>>>> {
    CLIENTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn current_socket_path() -> Vec<u8> {
    let len = SOCKET_PATH_LEN.load(Ordering::Acquire);
    if len == 0 {
        return Vec::new();
    }
    let g = SOCKET_PATH.lock().unwrap_or_else(PoisonError::into_inner);
    g[..len].to_vec()
}

// ---- Public IOKit Entry Points (wired from `main.rs` and `iokit.rs`) ---------------------------------------

/// Sets the host `codec.sock` path (from `--codec-socket PATH` in `main.rs`, before the first fork).
pub fn set_socket(path: &CStr) {
    let bytes = path.to_bytes();
    let len = bytes.len().min(255);
    let mut g = SOCKET_PATH.lock().unwrap_or_else(PoisonError::into_inner);
    g[..len].copy_from_slice(&bytes[..len]);
    g[len] = 0;
    SOCKET_PATH_LEN.store(len, Ordering::Release);
}

/// Returns `true` iff `--codec-socket` was configured and the socket path currently exists on disk.
/// `iokit.rs` publishes `AppleVideoToolboxParavirtualizationDriver` only when this returns `true`.
pub fn is_available() -> bool {
    let path = current_socket_path();
    if path.is_empty() {
        return false;
    }
    let mut cpath = [0u8; 256];
    let n = path.len().min(255);
    cpath[..n].copy_from_slice(&path[..n]);
    cpath[n] = 0;
    // SAFETY: NUL-terminated path checked with `access(F_OK)`.
    unsafe { libc::access(cpath.as_ptr().cast(), libc::F_OK) == 0 }
}

/// Clears inherited per-process client handles and worker pools after `fork()` without disturbing the
/// parent's live host codec sessions.
pub fn reset_after_fork() {
    if let Some(table) = CLIENTS.get() {
        // Detach inherited handles without sending `MSG_CLOSE` on the parent's host socket.
        if let Ok(mut map) = table.try_lock() {
            for (_, client) in map.drain() {
                core::mem::forget(client);
            }
        }
    }
    if let Ok(mut pool) = STRIP_POOL.try_lock() {
        if let Some(old) = pool.take() {
            // Child process does not inherit parent worker threads; drop handle without joining dead TIDs.
            core::mem::forget(old);
        }
    }
}

/// Opens an `AppleVideoToolboxParavirtualizationUserClient` (`IOServiceOpen` type `0`).
pub fn open_user_client(connect_type: u32) -> Result<u64, i32> {
    if connect_type != 0 {
        return Err(kIOReturnBadArgument);
    }
    let path = current_socket_path();
    if path.is_empty() {
        return Err(kIOReturnNoDevice);
    }
    let client = Client::open(&path)?;
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    clients_table().lock().unwrap_or_else(PoisonError::into_inner).insert(handle, Arc::new(Mutex::new(client)));
    Ok(handle)
}

/// Closes an `AppleVideoToolboxParavirtualizationUserClient` (`io_service_close`).
pub fn close_user_client(handle: u64) -> i32 {
    let client = clients_table().lock().unwrap_or_else(PoisonError::into_inner).remove(&handle);
    if let Some(c) = client {
        c.lock().unwrap_or_else(PoisonError::into_inner).shutdown();
    }
    kIOReturnSuccess
}

/// Registers the `IOSharedDataQueue` Mach notification port (`io_connect_set_notification_port` type `0`).
pub fn register_notification_port(handle: u64, notify_type: u32, port: u32) -> i32 {
    if notify_type != 0 {
        return kIOReturnBadArgument;
    }
    let Some(client) = clients_table().lock().unwrap_or_else(PoisonError::into_inner).get(&handle).cloned() else {
        return kIOReturnBadArgument;
    };
    let mut c = client.lock().unwrap_or_else(PoisonError::into_inner);
    if c.queue.lock().unwrap_or_else(PoisonError::into_inner).queue_addr == 0 {
        if let Err(err) = c.ensure_buffers(FIRST_SEND_BYTES) {
            return err;
        }
    }
    c.queue.lock().unwrap_or_else(PoisonError::into_inner).notify_port = port;
    kIOReturnSuccess
}

/// Dispatches `IOConnectCallMethod` selectors `0..=4` on `AppleVideoToolboxParavirtualizationUserClient`.
pub fn external_method(handle: u64, req: &MethodRequest<'_>, resp: &mut MethodResponse) -> i32 {
    let Some(client) = clients_table().lock().unwrap_or_else(PoisonError::into_inner).get(&handle).cloned() else {
        return kIOReturnBadArgument;
    };
    let mut c = client.lock().unwrap_or_else(PoisonError::into_inner);
    match req.selector {
        0 => {
            // buffers(size) -> [capacity, send_addr, queue_addr]
            if req.scalars.len() != 1 || req.scalar_out_count < 3 {
                return kIOReturnBadArgument;
            }
            match c.ensure_buffers(req.scalars[0]) {
                Ok(out) => {
                    resp.scalars = out.to_vec();
                    kIOReturnSuccess
                }
                Err(err) => err,
            }
        }
        1 | 2 => {
            // register / deregister 16-byte session UUID
            if req.struct_in.len() != 16 {
                return kIOReturnBadArgument;
            }
            if req.selector == 1 {
                c.registered_uuids = c.registered_uuids.saturating_add(1);
            }
            kIOReturnSuccess
        }
        3 => {
            // message(length, surface_id[0..5]) -> [status = 0]
            if req.scalars.is_empty() || req.scalars.len() > 1 + MAX_SURFACES || req.scalar_out_count < 1 {
                return kIOReturnBadArgument;
            }
            let length = req.scalars[0];
            if c.send_addr == 0 || length < VT_HEADER_BYTES as u64 || length > c.send_cap {
                return kIOReturnBadArgument;
            }
            // SAFETY: `[c.send_addr, c.send_addr + length)` is our own mapped send buffer (`length <= c.send_cap`).
            let msg = unsafe { core::slice::from_raw_parts(c.send_addr as *const u8, length as usize) }.to_vec();
            let mut surfaces = [0u32; MAX_SURFACES];
            let mut nsurf = 0usize;
            for &id in &req.scalars[1..] {
                if id != 0 && nsurf < MAX_SURFACES {
                    surfaces[nsurf] = id as u32;
                    nsurf += 1;
                }
            }
            c.handle_message(&msg, &surfaces[..nsurf]);
            resp.scalars = vec![0];
            kIOReturnSuccess
        }
        4 => {
            // queue drained acknowledgement
            kIOReturnSuccess
        }
        _ => kIOReturnUnsupported,
    }
}

// ---- Unit Tests (runnable standalone via `--cfg codec_standalone_test` OR inside `cargo test`) -------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicUsize;

    static TEST_SOCK_SEQ: AtomicUsize = AtomicUsize::new(1);
    static TEST_SOCK_LOCK: Mutex<()> = Mutex::new(());

    fn temp_sock_path(tag: &str) -> String {
        let id = TEST_SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        format!("/tmp/oneios-ikernel-codec-test-{}-{}-{}.sock", unsafe { libc::getpid() }, tag, id)
    }

    fn make_memfd(size: usize) -> OwnedFd {
        let name = c"oneios-codec-test-pool";
        // SAFETY: memfd_create on Linux with CLOEXEC.
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        assert_eq!(unsafe { libc::ftruncate(fd, size as libc::off_t) }, 0);
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    fn send_with_fd(sock: RawFd, data: &[u8], fd: RawFd) {
        let mut iov = libc::iovec { iov_base: data.as_ptr().cast_mut().cast(), iov_len: data.len() };
        let mut cbuf = [0u8; 64];
        let mut msg: libc::msghdr = unsafe { zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _ };
        unsafe {
            let cm = libc::CMSG_FIRSTHDR(&msg);
            (*cm).cmsg_level = libc::SOL_SOCKET;
            (*cm).cmsg_type = libc::SCM_RIGHTS;
            (*cm).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
            ptr::copy_nonoverlapping((&fd as *const RawFd).cast::<u8>(), libc::CMSG_DATA(cm), size_of::<RawFd>());
            let n = libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL);
            assert_eq!(n as usize, data.len());
        }
    }

    fn recv_ocdc(sock: RawFd) -> Option<(OcdcHeader, Vec<u8>)> {
        let mut hbuf = [0u8; OCDC_HEADER_LEN];
        let mut got = 0;
        while got < hbuf.len() {
            let n = unsafe { libc::recv(sock, hbuf[got..].as_mut_ptr().cast(), hbuf.len() - got, 0) };
            if n <= 0 {
                return None;
            }
            got += n as usize;
        }
        let h = OcdcHeader::decode(&hbuf)?;
        let mut payload = vec![0u8; h.len as usize];
        let mut pat = 0;
        while pat < payload.len() {
            let n = unsafe { libc::recv(sock, payload[pat..].as_mut_ptr().cast(), payload.len() - pat, 0) };
            if n <= 0 {
                return None;
            }
            pat += n as usize;
        }
        Some((h, payload))
    }

    /// Reads one entry from the guest `IOSharedDataQueue` ring (waiting on test notify condvar).
    fn dequeue_guest(queue_addr: u64) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let words = queue_addr as *mut u32;
        let head_slot = unsafe { &*(words.add(1) as *const AtomicU32) };
        let tail_slot = unsafe { &*(words.add(2) as *const AtomicU32) };
        let entries = unsafe { words.add(3).cast::<u8>() };
        loop {
            let head = head_slot.load(Ordering::Acquire);
            let tail = tail_slot.load(Ordering::Acquire);
            if head != tail {
                let mut at = head as usize;
                let mut size_bytes = [0u8; 4];
                if QUEUE_CAPACITY as usize - at < 4 {
                    at = 0;
                }
                unsafe { ptr::copy_nonoverlapping(entries.add(at), size_bytes.as_mut_ptr(), 4) };
                let size = u32::from_le_bytes(size_bytes) as usize;
                if at + 4 + size > QUEUE_CAPACITY as usize {
                    at = 0;
                    unsafe { ptr::copy_nonoverlapping(entries, size_bytes.as_mut_ptr(), 4) };
                }
                let mut out = vec![0u8; size];
                unsafe { ptr::copy_nonoverlapping(entries.add(at + 4), out.as_mut_ptr(), size) };
                head_slot.store((at + 4 + size) as u32, Ordering::SeqCst);
                return out;
            }
            let (lock, cv) = host_bridge::test_notify_state();
            let g = lock.lock().unwrap();
            let rem =
                deadline.checked_duration_since(Instant::now()).expect("timed out waiting for guest queue message");
            let _ = cv.wait_timeout(g, rem.min(Duration::from_millis(50))).unwrap();
        }
    }

    fn send_guest_msg(handle: u64, send_addr: u64, msg: &[u8], surfaces: &[u32]) {
        unsafe { ptr::copy_nonoverlapping(msg.as_ptr(), send_addr as *mut u8, msg.len()) };
        let mut scalars = vec![msg.len() as u64];
        for &s in surfaces {
            scalars.push(u64::from(s));
        }
        let req = MethodRequest {
            selector: 3,
            scalars: &scalars,
            struct_in: &[],
            scalar_out_count: 1,
            struct_out_cap: 0,
            async_port: 0,
            async_ref: [0; 8],
            async_ref_count: 0,
        };
        let mut resp = MethodResponse::default();
        assert_eq!(external_method(handle, &req, &mut resp), kIOReturnSuccess);
        assert_eq!(resp.scalars, vec![0]);
    }

    fn build_image_desc(codec: &[u8; 4], w: u16, h: u16, ext_type: &[u8; 4], ext_body: &[u8]) -> Vec<u8> {
        let ext_len = 8 + ext_body.len();
        let total = 86 + ext_len;
        let mut d = vec![0u8; total];
        d[0..4].copy_from_slice(&(total as u32).to_be_bytes());
        d[4..8].copy_from_slice(codec);
        d[32..34].copy_from_slice(&w.to_be_bytes());
        d[34..36].copy_from_slice(&h.to_be_bytes());
        d[86..90].copy_from_slice(&(ext_len as u32).to_be_bytes());
        d[90..94].copy_from_slice(ext_type);
        d[94..].copy_from_slice(ext_body);
        d
    }

    fn test_time(value: i64, scale: i32, flags: u32) -> [u8; 24] {
        let mut t = [0; 24];
        t[..8].copy_from_slice(&value.to_be_bytes());
        t[8..12].copy_from_slice(&scale.to_be_bytes());
        t[12..16].copy_from_slice(&flags.to_be_bytes());
        t
    }

    #[test]
    fn encoder_timestamps_are_monotonic_microseconds() {
        let pts = test_time(75, 60, 3);
        let dur = test_time(1, 60, 1);
        assert_eq!(encoder_pts_us(None, &pts, &dur, 0), Some(1_250_000));
        assert_eq!(encoder_pts_us(Some(1_250_000), &pts, &dur, 0), Some(1_266_666));
        assert_eq!(encoder_pts_us(Some(1_260_000), &pts, &[0; 24], 0), Some(1_293_333));
        assert_eq!(encoder_pts_us(None, &[0; 24], &dur, 0), Some(0));
        assert_eq!(encoder_pts_us(Some(i64::MAX), &pts, &dur, 0), None);
        assert_eq!(encoder_pts_us(Some(0), &[0; 24], &[0; 24], 60), Some(16_666));
        for bad in [
            test_time(1, 0, 1),
            test_time(-1, 1, 1),
            test_time(i64::MAX, 1, 1),
            test_time(1, 1, 17),
            test_time(1, 1, 5),
        ] {
            assert_eq!(cm_time_us(&bad), None);
        }
    }

    #[test]
    fn encoder_properties_are_bounded_and_follow_hosted_rate_and_gop_rules() {
        let mut p = Plist::default();
        let constant = p.string("ConstantBitRate");
        let rate = p.integer(8_000_000);
        let limit = p.string("DataRateLimits");
        let bytes = p.integer(1_000_000);
        let one = p.integer(1);
        let two = p.integer(2);
        let pairs = p.array(&[bytes, one, bytes, two]);
        let fps = p.string("ExpectedFrameRate");
        let hz = p.integer(60);
        let gop = p.string("MaxKeyFrameInterval");
        let frames = p.integer(90);
        let duration = p.string("MaxKeyFrameIntervalDuration");
        let dict = p.dict(&[(constant, rate), (limit, pairs), (fps, hz), (gop, frames), (duration, one)]);
        let raw = p.encode(dict).unwrap();
        let mut props = EncoderProperties::default();
        let list = PropertyList::parse(&raw).unwrap();
        for (key, v) in list.dictionary().unwrap() {
            props.set(cc(b"hvc1"), key, &list, v);
        }
        assert_eq!(props.controls(), EncoderControls { bitrate: 4_000_000, fps: 60, gop: 60, mode: 2 });
        assert!(!encoder_properties(cc(b"hvc1")).any(|(k, _)| k == "H264EntropyMode"));
        // Reuse the integer writer's eight-byte slot for a binary plist double.
        let mut single = Plist::default();
        let top = single.integer(0);
        let mut real = single.encode(top).unwrap();
        real[8] = 0x23;
        real[9..17].copy_from_slice(&29.97f64.to_be_bytes());
        props.set(cc(b"avc1"), "ExpectedFrameRate", &PropertyList::parse(&real).unwrap(), top);
        assert_eq!(props.controls().fps, 30);
        assert_eq!(props.controls().gop, 30);
        let no = p.boolean(false);
        let raw_no = p.encode(no).unwrap();
        props.set(cc(b"avc1"), "AllowTemporalCompression", &PropertyList::parse(&raw_no).unwrap(), no);
        assert_eq!(props.controls().gop, 1);
        for end in 0..raw.len() {
            if let Some(short) = PropertyList::parse(&raw[..end]) {
                assert!(short.dictionary().is_none());
            }
        }
        let mut bad = raw.clone();
        let trailer = bad.len() - 32;
        bad[trailer + 7] = 0;
        assert!(PropertyList::parse(&bad).is_none());
        bad[trailer + 7] = 1;
        bad[trailer + 24..].fill(0xff);
        assert!(PropertyList::parse(&bad).is_none());
    }

    const TEST_BGRA_FRAME_ID: i64 = 501;

    /// Starts a mock `codec_link` server answering HELLO (4 decoders + 2 encoders), OPEN, FEED -> FRAME,
    /// DRAIN -> EOS, ENC_OPEN, ENC_FEED -> ENC_CODED, ENC_DRAIN -> ENC_EOS.
    fn spawn_mock_host(path: &str) -> std::thread::JoinHandle<()> {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).unwrap();
        let path_owned = path.to_owned();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let fd = stream.as_raw_fd();
            let pool_size = 2 << 20;
            let pool_fd = make_memfd(pool_size);
            let pool_ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    pool_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    pool_fd.as_raw_fd(),
                    0,
                )
            } as *mut u8;
            assert!(!pool_ptr.is_null() && pool_ptr != libc::MAP_FAILED.cast());

            let (h, p) = recv_ocdc(fd).unwrap();
            assert_eq!(h.kind, MSG_HELLO);
            assert_eq!(p, OCDC_VERSION.to_le_bytes());

            let mut reply = Vec::new();
            reply.extend_from_slice(&OCDC_VERSION.to_le_bytes());
            reply.extend_from_slice(&0x0fu32.to_le_bytes()); // H264|HEVC|VP9|AV1
            reply.extend_from_slice(&(pool_size as u64).to_le_bytes());
            reply.extend_from_slice(b"mock-mediacodec");
            let mut msg = Vec::new();
            msg.extend_from_slice(
                &OcdcHeader { kind: MSG_HELLO_REPLY, flags: 0x03, session: 0, len: reply.len() as u32 }.encode(),
            );
            msg.extend_from_slice(&reply);
            send_with_fd(fd, &msg, pool_fd.as_raw_fd());

            let mut enc_feeds = 0;
            let mut changed = false;
            let mut tiles = false;
            let mut dec_w = 0u32;
            let mut dec_h = 0u32;
            while let Some((h, p)) = recv_ocdc(fd) {
                match h.kind {
                    MSG_OPEN => {
                        dec_w = u32::from_le_bytes(p[4..8].try_into().unwrap());
                        dec_h = u32::from_le_bytes(p[8..12].try_into().unwrap());
                        let mut r = [0u8; 8];
                        r[0..4].copy_from_slice(&h.session.to_le_bytes());
                        r[4..8].copy_from_slice(&0i32.to_le_bytes());
                        assert!(send_all_blocking(fd, &ocdc_message(MSG_OPENED, 42, &r)));
                    }
                    MSG_FEED => {
                        let pts = i64::from_le_bytes(p[0..8].try_into().unwrap());
                        let stride = dec_w;
                        let nbytes = (stride * dec_h * 3 / 2) as usize;
                        // Fill luma with 0x5A and chroma with 0xC3.
                        unsafe {
                            ptr::write_bytes(pool_ptr, 0x5a, (stride * dec_h) as usize);
                            ptr::write_bytes(
                                pool_ptr.add((stride * dec_h) as usize),
                                0xc3,
                                (stride * dec_h / 2) as usize,
                            );
                        }
                        let mut fm = [0u8; 44];
                        fm[0..4].copy_from_slice(&0u32.to_le_bytes());
                        fm[4..8].copy_from_slice(&(nbytes as u32).to_le_bytes());
                        fm[8..16].copy_from_slice(&pts.to_le_bytes());
                        fm[16..24].copy_from_slice(&0u64.to_le_bytes());
                        fm[24..28].copy_from_slice(&0u32.to_le_bytes());
                        fm[28..32].copy_from_slice(&1200u32.to_le_bytes());
                        fm[32..36].copy_from_slice(&dec_w.to_le_bytes());
                        fm[36..40].copy_from_slice(&dec_h.to_le_bytes());
                        fm[40..44].copy_from_slice(&stride.to_le_bytes());
                        assert!(send_all_blocking(fd, &ocdc_message(MSG_FRAME, h.session, &fm)));
                    }
                    MSG_DRAIN => {
                        assert!(send_all_blocking(fd, &ocdc_message(MSG_EOS, h.session, &[])));
                    }
                    MSG_ENC_OPEN => {
                        tiles = p[8..12] == 96u32.to_le_bytes();
                        assert_eq!(p[0..4], u32::from(tiles).to_le_bytes());
                        let config: Vec<_> =
                            p[16..].as_chunks::<4>().0.iter().copied().map(u32::from_le_bytes).collect();
                        assert_eq!(config, if tiles { [0, 1, 0, 0, 2] } else { [8_000_000, 90, 60, 1, 2] });
                        assert_eq!(p[4..8], if tiles { MEDIA_PIXFMT_P010 } else { MEDIA_PIXFMT_NV12 }.to_le_bytes());
                        let mut r = [0u8; 12];
                        r[0..4].copy_from_slice(&h.session.to_le_bytes());
                        r[4..8].copy_from_slice(&0i32.to_le_bytes());
                        r[8..12].copy_from_slice(&u32::from(tiles).to_le_bytes());
                        assert!(send_all_blocking(fd, &ocdc_message(MSG_ENC_OPENED, 77, &r)));
                    }
                    MSG_ENC_SET_BITRATE => {
                        assert_eq!(enc_feeds, 1);
                        assert!(!changed);
                        assert_eq!(p, 4_000_000u32.to_le_bytes());
                        changed = true;
                    }
                    MSG_ENC_FEED => {
                        let pts = i64::from_le_bytes(p[0..8].try_into().unwrap());
                        enc_feeds += 1;
                        assert_eq!(p[8..12], u32::from(matches!(enc_feeds, 1 | 2 | 4)).to_le_bytes());
                        if tiles {
                            assert_eq!(p.len(), 12 + 96 * 96 * 3);
                        }
                        if enc_feeds == 5 {
                            continue;
                        } // outstanding until the test's failed drain
                        if enc_feeds == 2 {
                            assert!(changed);
                            assert_eq!(pts, 1_250_000);
                            // A delayed duplicate of frame 0 must not consume frame 501.
                            let mut stale = vec![0; 12];
                            stale.extend_from_slice(&[0, 0, 0, 1, 0x65, 0xde, 0xad]);
                            assert!(send_all_blocking(fd, &ocdc_message(MSG_ENC_CODED, h.session, &stale)));
                            let (luma, chroma) = p[12..].split_at(128 * 128);
                            assert!(luma.iter().all(|&v| v == 82));
                            assert_eq!(chroma.len(), 128 * 64);
                            assert!(chroma.chunks_exact(2).all(|pair| pair == [90, 240]));
                        }
                        // Annex-B parameter sets and an IDR slice, with no key flag from the helper.
                        let mut coded = Vec::new();
                        coded.extend_from_slice(&pts.to_le_bytes());
                        coded.extend_from_slice(&0u32.to_le_bytes()); // infer sync from the actual IDR
                        if tiles {
                            coded.extend_from_slice(&[0, 0, 1, 0x40, 1, 0x0c, 1]);
                            coded.extend_from_slice(&[
                                0, 0, 1, 0x42, 1, 1, 2, 0x60, 0, 0, 3, 0, 0, 0x90, 0, 0, 3, 0, 0, 3, 0, 153, 0xa0, 2,
                            ]);
                            coded.extend_from_slice(&[0, 0, 1, 0x44, 1, 0xc1, 0x72]);
                            coded.extend_from_slice(&[0, 0, 1, 0x26, 1, 0xaa]);
                        } else {
                            let level = if enc_feeds >= 3 { 0x29 } else { 0x28 };
                            coded.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, level, 0xac]);
                            coded.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80]);
                            coded.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
                        }
                        assert!(send_all_blocking(fd, &ocdc_message(MSG_ENC_CODED, h.session, &coded)));
                    }
                    MSG_ENC_DRAIN => {
                        assert_eq!(enc_feeds, 5);
                        assert!(send_all_blocking(
                            fd,
                            &ocdc_message(MSG_ENC_ERROR, h.session, &VT_ENCODER_MALFUNCTION.to_le_bytes())
                        ));
                    }
                    MSG_RELEASE | MSG_RESTART | MSG_CLOSE | MSG_ENC_CLOSE => {}
                    _ => {}
                }
            }
            unsafe { libc::munmap(pool_ptr.cast(), pool_size) };
            let _ = std::fs::remove_file(&path_owned);
        })
    }

    #[test]
    fn hvcc_strips_emulation_prevention_bytes() {
        // Real HEVC Main SPS with `60 00 00 03 00` emulation prevention inside compatibility flags
        // and two more `00 00 03` inside constraint flags, ending in general_level_idc = 153 (5.1).
        let vps = [0x40, 0x01, 0x0c, 0x01];
        let sps = [
            0x42, 0x01, // NAL header (type 33)
            0x01, // vps_id / max_sub_layers / nesting
            0x01, // general_profile_space/tier/idc (Main = 1)
            0x60, 0x00, 0x00, 0x03, 0x00, // compatibility_flags (4 bytes -> 60 00 00 00)
            0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, // constraint_flags (6 bytes -> 90 00 00 00 00 00)
            153,  // general_level_idc = 5.1
            0xa0, 0x02,
        ];
        let pps = [0x44, 0x01, 0xc1, 0x72];
        let hvcc = build_config_record(true, &vps, &sps, &pps).expect("hvcC");
        assert_eq!(hvcc[0], 1);
        assert_eq!(hvcc[1], 0x01);
        assert_eq!(&hvcc[2..6], &[0x60, 0x00, 0x00, 0x00]);
        assert_eq!(&hvcc[6..12], &[0x90, 0x00, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(hvcc[12], 153, "general_level_idc must survive emulation-prevention stripping");
    }

    #[test]
    fn decodable_format_accepts_8bit_and_rejects_10bit_vp9_av1_and_high10_h264() {
        // H.264 High (100) accepted; High 10 (110) rejected.
        let avc_ok =
            build_image_desc(b"avc1", 1920, 1080, b"avcC", &[1, 100, 0, 41, 0xff, 0xe1, 0, 1, 0x67, 1, 0, 1, 0x68]);
        assert!(decodable_format(&parse_image_description(&avc_ok).unwrap()));
        let avc_10 =
            build_image_desc(b"avc1", 1920, 1080, b"avcC", &[1, 110, 0, 41, 0xff, 0xe1, 0, 1, 0x67, 1, 0, 1, 0x68]);
        assert!(!decodable_format(&parse_image_description(&avc_10).unwrap()));

        // VP9 profile 0 8-bit 4:2:0 accepted; profile 2 10-bit rejected.
        let vp9_ok = build_image_desc(b"vp09", 1280, 720, b"vpcC", &[1, 0, 0, 0, 0, 31, 0x80, 1, 1, 1, 0, 0]);
        assert!(decodable_format(&parse_image_description(&vp9_ok).unwrap()));
        let vp9_10 = build_image_desc(b"vp09", 1280, 720, b"vpcC", &[1, 0, 0, 0, 2, 31, 0xa0, 9, 16, 9, 0, 0]);
        assert!(!decodable_format(&parse_image_description(&vp9_10).unwrap()));

        // AV1 Main 8-bit 4:2:0 accepted; 10-bit high_bitdepth rejected.
        let av1_ok = build_image_desc(b"av01", 1920, 1080, b"av1C", &[0x81, 0x0d, 0x0c, 0x00, 0x0a, 0x01]);
        assert!(decodable_format(&parse_image_description(&av1_ok).unwrap()));
        let av1_10 = build_image_desc(b"av01", 1920, 1080, b"av1C", &[0x81, 0x0d, 0x4c, 0x00]);
        assert!(!decodable_format(&parse_image_description(&av1_10).unwrap()));
    }

    #[test]
    fn bplist_round_trip_string_and_color_matrix_inference() {
        let mut p = Plist::default();
        let top = p.string("UsingHardwareAcceleratedVideoDecoder");
        let raw = p.encode(top).unwrap();
        assert_eq!(parse_plist_string(&raw).as_deref(), Some("UsingHardwareAcceleratedVideoDecoder"));

        let hd = build_image_desc(b"avc1", 1920, 1080, b"avcC", &[1, 100, 0, 41]);
        assert_eq!(color_matrix_from_description(&parse_image_description(&hd).unwrap()), ColorMatrix::Rec709);
        let sd = build_image_desc(b"avc1", 640, 360, b"avcC", &[1, 100, 0, 30]);
        assert_eq!(color_matrix_from_description(&parse_image_description(&sd).unwrap()), ColorMatrix::Rec601);
    }

    #[test]
    fn capabilities_decs_encs_dcap_and_decode_session_lifecycle() {
        let _guard = TEST_SOCK_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let path = temp_sock_path("dec");
        let server = spawn_mock_host(&path);
        let cpath = CString::new(path.clone()).unwrap();
        set_socket(&cpath);
        let handle = open_user_client(0).expect("open_user_client");
        assert!(is_available());

        // Selector 0: allocate send + queue buffers, then register notification port type 0.
        let req0 = MethodRequest {
            selector: 0,
            scalars: &[FIRST_SEND_BYTES],
            struct_in: &[],
            scalar_out_count: 3,
            struct_out_cap: 0,
            async_port: 0,
            async_ref: [0; 8],
            async_ref_count: 0,
        };
        let mut resp0 = MethodResponse::default();
        assert_eq!(external_method(handle, &req0, &mut resp0), kIOReturnSuccess);
        let send_addr = resp0.scalars[1];
        let queue_addr = resp0.scalars[2];
        assert_eq!(register_notification_port(handle, 0, 0x1003), kIOReturnSuccess);

        let uuid = [0x11u8; 16];

        // 1. `decs`: must list H.264, HEVC, VP9, and AV1.
        let m_decs = VtWriter::new(cc(b"decs"), FLAG_REQUEST, &uuid, 1).into_bytes();
        send_guest_msg(handle, send_addr, &m_decs, &[]);
        let r_decs = dequeue_guest(queue_addr);
        let h_decs = parse_vt_header(&r_decs).unwrap();
        assert_eq!(h_decs.msg_type, cc(b"decs"));
        let p_dec = find_param(&r_decs, cc(b",dec")).unwrap();
        assert!(p_dec.value.windows(4).any(|w| w == b"avc1"));
        assert!(p_dec.value.windows(4).any(|w| w == b"hvc1"));
        assert!(p_dec.value.windows(4).any(|w| w == b"vp09"));
        assert!(p_dec.value.windows(4).any(|w| w == b"av01"));

        // 2. `dcap` for AV1 and VP9: must reply err=0 and `,cda` with `VTIsHardwareAccelerated`.
        for fourcc in [cc(b"av01"), cc(b"vp09"), cc(b"avc1"), cc(b"hvc1")] {
            let mut w = VtWriter::new(cc(b"dcap"), FLAG_REQUEST, &uuid, 2);
            w.s32(cc(b",cod"), fourcc as i32);
            send_guest_msg(handle, send_addr, &w.into_bytes(), &[]);
            let r = dequeue_guest(queue_addr);
            assert_eq!(param_s32(&r, cc(b",err")), Some(0));
            let cda = find_param(&r, cc(b",cda")).unwrap();
            assert!(cda.value.windows(23).any(|w| w == b"VTIsHardwareAccelerated"));
        }

        // 3. `+dec` + `dcop(UsingHardwareAcceleratedVideoDecoder)`.
        let mut w_add = VtWriter::new(cc(b"+dec"), FLAG_REQUEST, &uuid, 3);
        w_add.s32(cc(b",cod"), cc(b"avc1") as i32);
        send_guest_msg(handle, send_addr, &w_add.into_bytes(), &[]);
        let r_add = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_add, cc(b",err")), Some(0));

        let mut pkey = Plist::default();
        let top_k = pkey.string("UsingHardwareAcceleratedVideoDecoder");
        let mut w_cop = VtWriter::new(cc(b"dcop"), FLAG_REQUEST, &uuid, 4);
        w_cop.plist(cc(b",key"), &pkey, top_k);
        send_guest_msg(handle, send_addr, &w_cop.into_bytes(), &[]);
        let r_cop = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_cop, cc(b",err")), Some(0));

        // 4. `dsta` (128x128 H.264) -> expects `Dpba` with 256-byte row alignment + `dsta` reply 0.
        let avcc = [1, 100, 0, 31, 0xff, 0xe1, 0, 4, 0x67, 0x64, 0x00, 0x1f, 1, 0, 2, 0x68, 0xee];
        let fds = build_image_desc(b"avc1", 128, 128, b"avcC", &avcc);
        let mut w_sta = VtWriter::new(cc(b"dsta"), FLAG_REQUEST, &uuid, 5);
        w_sta.para(cc(b",fds"), cc(b"=fds"), &fds);
        send_guest_msg(handle, send_addr, &w_sta.into_bytes(), &[]);
        let dpba = dequeue_guest(queue_addr);
        assert_eq!(parse_vt_header(&dpba).unwrap().msg_type, cc(b"Dpba"));
        let r_sta = dequeue_guest(queue_addr);
        assert_eq!(parse_vt_header(&r_sta).unwrap().msg_type, cc(b"dsta"));
        assert_eq!(param_s32(&r_sta, cc(b",err")), Some(0));

        // 5. `dcan` with identical format description -> `,can = 1`.
        let mut w_can = VtWriter::new(cc(b"dcan"), FLAG_REQUEST, &uuid, 6);
        w_can.para(cc(b",fds"), cc(b"=fds"), &fds);
        send_guest_msg(handle, send_addr, &w_can.into_bytes(), &[]);
        let r_can = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_can, cc(b",can")), Some(1));

        // 6. Register a 256-byte aligned 128x128 `420v` IOSurface, send `dfrm`, answer `Dbuf`, verify pixels + seed!
        let surf_id = 9001u32;
        let bpr = 256u64;
        let y_bytes = bpr * 128;
        let uv_bytes = bpr * 64;
        host_bridge::test_surfaces().lock().unwrap().insert(
            surf_id,
            host_bridge::TestSurface {
                layout: SurfaceLayout {
                    alloc_size: y_bytes + uv_bytes,
                    pixel_format: cc(b"420v"),
                    plane_count: 2,
                    planes: [
                        SurfacePlane { width: 128, height: 128, offset: 0, bytes_per_row: bpr },
                        SurfacePlane { width: 64, height: 64, offset: y_bytes, bytes_per_row: bpr },
                    ],
                },
                pixels: vec![0u8; (y_bytes + uv_bytes) as usize],
                seed: 0,
                locks: 0,
                unlocks: 0,
            },
        );

        let mut sbuf = AtomOut::new(64);
        let top = sbuf.begin(cc(b"sbuf"));
        sbuf.leaf(cc(b"sdat"), &[0, 0, 0, 4, 0x65, 0x88, 0x84, 0x21]);
        sbuf.end(top);
        let mut w_frm = VtWriter::new(cc(b"dfrm"), FLAG_REQUEST, &uuid, 7);
        w_frm.s64(cc(b",frm"), 101);
        w_frm.para(cc(b",sbf"), cc(b"=sbf"), &sbuf.buf);
        send_guest_msg(handle, send_addr, &w_frm.into_bytes(), &[]);
        let r_frm = dequeue_guest(queue_addr);
        assert_eq!(parse_vt_header(&r_frm).unwrap().msg_type, cc(b"dfrm"));
        assert_eq!(param_s32(&r_frm, cc(b",err")), Some(0));

        // Worker asks `Dbuf` -> guest replies with IOSurface 9001 -> worker copies NV12 & sends `Demt`.
        let dbuf = dequeue_guest(queue_addr);
        let h_dbuf = parse_vt_header(&dbuf).unwrap();
        assert_eq!(h_dbuf.msg_type, cc(b"Dbuf"));
        let mut r_dbuf = VtWriter::new(cc(b"Dbuf"), FLAG_GUEST_REPLY, &uuid, h_dbuf.request);
        r_dbuf.s32(cc(b",err"), 0);
        r_dbuf.uuid(cc(b",uui"), &[0x22u8; 16]);
        send_guest_msg(handle, send_addr, &r_dbuf.into_bytes(), &[surf_id]);

        let demt = dequeue_guest(queue_addr);
        let h_demt = parse_vt_header(&demt).unwrap();
        assert_eq!(h_demt.msg_type, cc(b"Demt"));
        assert_eq!(param_s32(&demt, cc(b",err")), Some(0));
        assert_eq!(param_s64(&demt, cc(b",frm")), Some(101));
        let mut r_demt = VtWriter::new(cc(b"Demt"), FLAG_GUEST_REPLY, &uuid, h_demt.request);
        r_demt.s32(cc(b",err"), 0);
        send_guest_msg(handle, send_addr, &r_demt.into_bytes(), &[]);

        {
            let map = host_bridge::test_surfaces().lock().unwrap();
            let s = map.get(&surf_id).unwrap();
            assert_eq!(s.seed, 1, "writable unlock must bump kStSeed for GPU coherence");
            assert_eq!(s.locks, 1);
            assert_eq!(s.unlocks, 1);
            assert_eq!(&s.pixels[0..128], &[0x5au8; 128]);
            assert_eq!(&s.pixels[y_bytes as usize..y_bytes as usize + 128], &[0xc3u8; 128]);
        }

        // 7. `dfin` drains cleanly and replies 0; `dinv` + `-dec` + close tear down cleanly.
        let m_fin = VtWriter::new(cc(b"dfin"), FLAG_REQUEST, &uuid, 8).into_bytes();
        send_guest_msg(handle, send_addr, &m_fin, &[]);
        let r_fin = dequeue_guest(queue_addr);
        assert_eq!(parse_vt_header(&r_fin).unwrap().msg_type, cc(b"dfin"));
        assert_eq!(param_s32(&r_fin, cc(b",err")), Some(0));

        let m_inv = VtWriter::new(cc(b"dinv"), FLAG_REQUEST, &uuid, 9).into_bytes();
        send_guest_msg(handle, send_addr, &m_inv, &[]);
        let r_inv = dequeue_guest(queue_addr);
        assert_eq!(parse_vt_header(&r_inv).unwrap().msg_type, cc(b"dinv"));

        let m_rm = VtWriter::new(cc(b"-dec"), 0, &uuid, 10).into_bytes();
        send_guest_msg(handle, send_addr, &m_rm, &[]);
        assert_eq!(close_user_client(handle), kIOReturnSuccess);
        server.join().unwrap();
    }

    #[test]
    fn encoder_session_lifecycle_emits_efds_and_eemt() {
        let _guard = TEST_SOCK_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let path = temp_sock_path("enc");
        let server = spawn_mock_host(&path);
        let cpath = CString::new(path.clone()).unwrap();
        set_socket(&cpath);
        let handle = open_user_client(0).expect("open_user_client");

        let req0 = MethodRequest {
            selector: 0,
            scalars: &[FIRST_SEND_BYTES],
            struct_in: &[],
            scalar_out_count: 3,
            struct_out_cap: 0,
            async_port: 0,
            async_ref: [0; 8],
            async_ref_count: 0,
        };
        let mut resp0 = MethodResponse::default();
        assert_eq!(external_method(handle, &req0, &mut resp0), kIOReturnSuccess);
        let send_addr = resp0.scalars[1];
        let queue_addr = resp0.scalars[2];
        assert_eq!(register_notification_port(handle, 0, 0x1004), kIOReturnSuccess);

        let uuid = [0x33u8; 16];
        // `encs` lists H.264 & HEVC; `jcap` returns -12908.
        send_guest_msg(handle, send_addr, &VtWriter::new(cc(b"encs"), FLAG_REQUEST, &uuid, 1).into_bytes(), &[]);
        let r_encs = dequeue_guest(queue_addr);
        let p_enc = find_param(&r_encs, cc(b",enc")).unwrap();
        assert!(p_enc.value.windows(5).any(|w| w == b"H.264"));
        assert!(p_enc.value.windows(4).any(|w| w == b"HEVC"));

        send_guest_msg(handle, send_addr, &VtWriter::new(cc(b"jcap"), FLAG_REQUEST, &uuid, 2).into_bytes(), &[]);
        let r_jcap = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_jcap, cc(b",err")), Some(VT_NO_ENCODER));

        // `+enc` -> `esta` (128x128) -> `Epba` + `esta` reply 0.
        let mut w_add = VtWriter::new(cc(b"+enc"), FLAG_REQUEST, &uuid, 3);
        w_add.s32(cc(b",cod"), cc(b"avc1") as i32);
        send_guest_msg(handle, send_addr, &w_add.into_bytes(), &[]);
        let _ = dequeue_guest(queue_addr);

        let mut w_sta = VtWriter::new(cc(b"esta"), FLAG_REQUEST, &uuid, 4);
        w_sta.size32(cc(b",vdi"), 128, 128);
        send_guest_msg(handle, send_addr, &w_sta.into_bytes(), &[]);
        let epba = dequeue_guest(queue_addr);
        assert_eq!(parse_vt_header(&epba).unwrap().msg_type, cc(b"Epba"));
        let r_sta = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_sta, cc(b",err")), Some(0));

        send_guest_msg(handle, send_addr, &VtWriter::new(cc(b"esup"), FLAG_REQUEST, &uuid, 20).into_bytes(), &[]);
        let supported = dequeue_guest(queue_addr);
        let list = PropertyList::parse(find_param(&supported, cc(b",sup")).unwrap().value).unwrap();
        assert!(list.dictionary().unwrap().any(|(name, _)| name == "ExpectedFrameRate"));
        // Properties set after esta still configure the first and only MediaCodec open.
        let mut p = Plist::default();
        let avg = p.string("AverageBitRate");
        let rate = p.integer(8_000_000);
        let fps = p.string("ExpectedFrameRate");
        let hz = p.integer(60);
        let gop = p.string("MaxKeyFrameInterval");
        let interval = p.integer(90);
        let values = p.dict(&[(avg, rate), (fps, hz), (gop, interval)]);
        let mut set = VtWriter::new(cc(b"emul"), FLAG_REQUEST, &uuid, 21);
        set.plist(cc(b",pro"), &p, values);
        send_guest_msg(handle, send_addr, &set.into_bytes(), &[]);
        assert_eq!(param_s32(&dequeue_guest(queue_addr), cc(b",err")), Some(0));

        // Submit `efrm` with a 128x128 `420v` surface -> receive `Efds` + `Eemt`.
        let surf_id = 9002u32;
        let bpr = 256u64;
        let y_bytes = bpr * 128;
        let uv_bytes = bpr * 64;
        host_bridge::test_surfaces().lock().unwrap().insert(
            surf_id,
            host_bridge::TestSurface {
                layout: SurfaceLayout {
                    alloc_size: y_bytes + uv_bytes,
                    pixel_format: cc(b"420v"),
                    plane_count: 2,
                    planes: [
                        SurfacePlane { width: 128, height: 128, offset: 0, bytes_per_row: bpr },
                        SurfacePlane { width: 64, height: 64, offset: y_bytes, bytes_per_row: bpr },
                    ],
                },
                pixels: vec![0x42u8; (y_bytes + uv_bytes) as usize],
                seed: 7,
                locks: 0,
                unlocks: 0,
            },
        );

        let mut w_frm = VtWriter::new(cc(b"efrm"), FLAG_REQUEST, &uuid, 5);
        w_frm.s64(cc(b",frm"), 500);
        w_frm.para(cc(b",pts"), cc(b"=tim"), &[0u8; 24]);
        w_frm.uuid(cc(b",uui"), &[0x44u8; 16]);
        send_guest_msg(handle, send_addr, &w_frm.into_bytes(), &[surf_id]);
        let r_frm = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_frm, cc(b",err")), Some(0));

        let efds = dequeue_guest(queue_addr);
        let h_efds = parse_vt_header(&efds).unwrap();
        assert_eq!(h_efds.msg_type, cc(b"Efds"));
        assert_eq!(param_s32(&efds, cc(b",cod")), Some(cc(b"avc1") as i32));
        let mut r_efds = VtWriter::new(cc(b"Efds"), FLAG_GUEST_REPLY, &uuid, h_efds.request);
        r_efds.s32(cc(b",err"), 0);
        send_guest_msg(handle, send_addr, &r_efds.into_bytes(), &[]);

        let eemt = dequeue_guest(queue_addr);
        let h_eemt = parse_vt_header(&eemt).unwrap();
        assert_eq!(h_eemt.msg_type, cc(b"Eemt"));
        assert_eq!(param_s64(&eemt, cc(b",frm")), Some(500));
        assert_eq!(param_s32(&eemt, cc(b",err")), Some(0));
        assert!(find_param(&eemt, cc(b",sbf")).is_some());
        let mut r_eemt = VtWriter::new(cc(b"Eemt"), FLAG_GUEST_REPLY, &uuid, h_eemt.request);
        r_eemt.s32(cc(b",err"), 0);
        send_guest_msg(handle, send_addr, &r_eemt.into_bytes(), &[]);

        let mut set = VtWriter::new(cc(b"eset"), FLAG_REQUEST, &uuid, 22);
        let lower = p.integer(4_000_000);
        set.plist(cc(b",key"), &p, avg);
        set.plist(cc(b",val"), &p, lower);
        send_guest_msg(handle, send_addr, &set.into_bytes(), &[]);
        assert_eq!(param_s32(&dequeue_guest(queue_addr), cc(b",err")), Some(0));
        let mut copy = VtWriter::new(cc(b"ecop"), FLAG_REQUEST, &uuid, 23);
        copy.plist(cc(b",key"), &p, avg);
        send_guest_msg(handle, send_addr, &copy.into_bytes(), &[]);
        let reply = dequeue_guest(queue_addr);
        let list = PropertyList::parse(find_param(&reply, cc(b",val")).unwrap().value).unwrap();
        assert_eq!(list.number(list.top), Some(4_000_000.0));

        // Submit a packed compositor frame on the same streaming session.
        let bgra_surface = 9004;
        let pixels = [0, 0, 255, 255].repeat(128 * 128);
        host_bridge::test_surfaces().lock().unwrap().insert(
            bgra_surface,
            host_bridge::TestSurface {
                layout: SurfaceLayout {
                    alloc_size: pixels.len() as u64,
                    pixel_format: PIXEL_FORMAT_BGRA,
                    plane_count: 0,
                    planes: [
                        SurfacePlane { width: 128, height: 128, offset: 0, bytes_per_row: 512 },
                        SurfacePlane::default(),
                    ],
                },
                pixels,
                seed: 7,
                locks: 0,
                unlocks: 0,
            },
        );
        let mut frame = VtWriter::new(cc(b"efrm"), FLAG_REQUEST, &uuid, 6);
        frame.s64(cc(b",frm"), TEST_BGRA_FRAME_ID);
        let key = p.string("EncoderForceKeyframe");
        let yes = p.boolean(true);
        let options = p.dict(&[(key, yes)]);
        frame.plist(cc(b",fpr"), &p, options);
        frame.para(cc(b",pts"), cc(b"=tim"), &test_time(75, 60, 1));
        frame.uuid(cc(b",uui"), &[0x55; 16]);
        send_guest_msg(handle, send_addr, &frame.into_bytes(), &[bgra_surface]);
        assert_eq!(param_s32(&dequeue_guest(queue_addr), cc(b",err")), Some(0));
        let eemt = dequeue_guest(queue_addr);
        let header = parse_vt_header(&eemt).unwrap();
        assert_eq!(header.msg_type, cc(b"Eemt"));
        assert_eq!(param_s64(&eemt, cc(b",frm")), Some(TEST_BGRA_FRAME_ID));
        assert_eq!(param_s32(&eemt, cc(b",err")), Some(0));
        let sample = find_param(&eemt, cc(b",sbf")).unwrap().value;
        assert!(sample.windows(4).any(|v| v == [0x65, 0x88, 0x84, 0x21]));
        assert!(!sample.windows(7).any(|v| v == b"NotSync"));
        assert!(sample.windows(24).any(|v| v == cm_time_little(&test_time(75, 60, 1))));
        let mut reply = VtWriter::new(cc(b"Eemt"), FLAG_GUEST_REPLY, &uuid, header.request);
        reply.s32(cc(b",err"), 0);
        send_guest_msg(handle, send_addr, &reply.into_bytes(), &[]);

        // Only the worker locks pixels. Reading either surface keeps the IOSurface seed.
        {
            let surfaces = host_bridge::test_surfaces().lock().unwrap();
            for id in [surf_id, bgra_surface] {
                let surface = &surfaces[&id];
                assert_eq!((surface.seed, surface.locks, surface.unlocks), (7, 1, 1));
            }
        }

        // `ecfr` drains cleanly.
        send_guest_msg(handle, send_addr, &VtWriter::new(cc(b"ecfr"), FLAG_REQUEST, &uuid, 7).into_bytes(), &[]);
        let r_ecfr = dequeue_guest(queue_addr);
        assert_eq!(parse_vt_header(&r_ecfr).unwrap().msg_type, cc(b"ecfr"));
        assert_eq!(param_s32(&r_ecfr, cc(b",err")), Some(0));

        // Reject a changed format, then accept its retry. Only the retry gets sample data.
        let submit = |id: i64| {
            let mut f = VtWriter::new(cc(b"efrm"), FLAG_REQUEST, &uuid, id as u64);
            f.s64(cc(b",frm"), id);
            f.para(cc(b",pts"), cc(b"=tim"), &[0; 24]);
            f.uuid(cc(b",uui"), &[0x66; 16]);
            send_guest_msg(handle, send_addr, &f.into_bytes(), &[surf_id]);
            assert_eq!(param_s32(&dequeue_guest(queue_addr), cc(b",err")), Some(0));
        };
        let answer = |msg: &[u8], kind: &[u8; 4], err: i32| {
            let h = parse_vt_header(msg).unwrap();
            assert_eq!(h.msg_type, cc(kind));
            let mut reply = VtWriter::new(h.msg_type, FLAG_GUEST_REPLY, &uuid, h.request);
            reply.s32(cc(b",err"), err);
            send_guest_msg(handle, send_addr, &reply.into_bytes(), &[]);
        };
        for (id, err) in [(502, VT_PARAMETER_ERR), (503, 0)] {
            submit(id);
            answer(&dequeue_guest(queue_addr), b"Efds", err);
            let sample = dequeue_guest(queue_addr);
            assert_eq!(param_s64(&sample, cc(b",frm")), Some(id));
            assert_eq!(param_s32(&sample, cc(b",err")), Some(err));
            assert_eq!(find_param(&sample, cc(b",sbf")).is_some(), err == 0);
            answer(&sample, b"Eemt", 0);
        }
        submit(504);
        send_guest_msg(handle, send_addr, &VtWriter::new(cc(b"ecfr"), FLAG_REQUEST, &uuid, 24).into_bytes(), &[]);
        let failure = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&failure, cc(b",err")), Some(VT_ENCODER_MALFUNCTION));
        answer(&failure, b"Eemt", 0);
        let finish = dequeue_guest(queue_addr);
        assert_eq!(parse_vt_header(&finish).unwrap().msg_type, cc(b"ecfr"));
        assert_eq!(param_s32(&finish, cc(b",err")), Some(VT_ENCODER_MALFUNCTION));
        assert_eq!(close_user_client(handle), kIOReturnSuccess);
        server.join().unwrap();
    }

    #[test]
    fn tile_encode_session_and_parallel_strip_conversion() {
        let _guard = TEST_SOCK_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let path = temp_sock_path("tile");
        let server = spawn_mock_host(&path);
        let cpath = CString::new(path.clone()).unwrap();
        set_socket(&cpath);
        let handle = open_user_client(0).expect("open_user_client");

        let req0 = MethodRequest {
            selector: 0,
            scalars: &[FIRST_SEND_BYTES],
            struct_in: &[],
            scalar_out_count: 3,
            struct_out_cap: 0,
            async_port: 0,
            async_ref: [0; 8],
            async_ref_count: 0,
        };
        let mut resp0 = MethodResponse::default();
        assert_eq!(external_method(handle, &req0, &mut resp0), kIOReturnSuccess);
        let send_addr = resp0.scalars[1];
        let queue_addr = resp0.scalars[2];
        assert_eq!(register_notification_port(handle, 0, 0x1005), kIOReturnSuccess);

        let uuid = [0x55u8; 16];
        let mut w_add = VtWriter::new(cc(b"+enc"), FLAG_REQUEST, &uuid, 1);
        w_add.s32(cc(b",cod"), cc(b"hvc1") as i32);
        send_guest_msg(handle, send_addr, &w_add.into_bytes(), &[]);
        let _ = dequeue_guest(queue_addr);

        // `ests` (96x96 tiles) -> emits `TEsa` + `ests` reply 0.
        let mut w_ests = VtWriter::new(cc(b"ests"), FLAG_REQUEST, &uuid, 2);
        w_ests.size32(cc(b",twh"), 96, 96);
        send_guest_msg(handle, send_addr, &w_ests.into_bytes(), &[]);
        let tesa = dequeue_guest(queue_addr);
        assert_eq!(parse_vt_header(&tesa).unwrap().msg_type, cc(b"TEsa"));
        let r_ests = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_ests, cc(b",err")), Some(0));

        // `epti` -> 0.
        send_guest_msg(handle, send_addr, &VtWriter::new(cc(b"epti"), FLAG_REQUEST, &uuid, 3).into_bytes(), &[]);
        let r_epti = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_epti, cc(b",err")), Some(0));

        // 10-bit `xf20` surface (128x128) encoded as an 84x84 edge tile (padded to 96x96 P010 via StripPool).
        let surf_id = 9003u32;
        let bpr = 256u64; // 128 * 2 bytes/sample
        let y_bytes = bpr * 128;
        let uv_bytes = bpr * 64;
        let mut px = vec![0u8; (y_bytes + uv_bytes) as usize];
        for i in (0..px.len()).step_by(2) {
            px[i] = 0x00;
            px[i + 1] = 0x99;
        }
        host_bridge::test_surfaces().lock().unwrap().insert(
            surf_id,
            host_bridge::TestSurface {
                layout: SurfaceLayout {
                    alloc_size: y_bytes + uv_bytes,
                    pixel_format: cc(b"xf20"),
                    plane_count: 2,
                    planes: [
                        SurfacePlane { width: 128, height: 128, offset: 0, bytes_per_row: bpr },
                        SurfacePlane { width: 64, height: 64, offset: y_bytes, bytes_per_row: bpr },
                    ],
                },
                pixels: px,
                seed: 0,
                locks: 0,
                unlocks: 0,
            },
        );

        let mut w_etil = VtWriter::new(cc(b"etil"), FLAG_REQUEST, &uuid, 4);
        w_etil.s64(cc(b",til"), 7);
        w_etil.size32(cc(b",tio"), 0, 0);
        w_etil.size32(cc(b",tia"), 84, 84);
        w_etil.uuid(cc(b",uui"), &[0x66u8; 16]);
        send_guest_msg(handle, send_addr, &w_etil.into_bytes(), &[surf_id]);
        let r_etil = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_etil, cc(b",err")), Some(0));

        let tecd = dequeue_guest(queue_addr);
        let h_tecd = parse_vt_header(&tecd).unwrap();
        assert_eq!(h_tecd.msg_type, cc(b"TEcd"));
        assert!(find_param(&tecd, cc(b",ext")).unwrap().value.windows(4).any(|v| v == b"hvcC"));
        let mut r_tecd = VtWriter::new(cc(b"TEcd"), FLAG_GUEST_REPLY, &uuid, h_tecd.request);
        r_tecd.s32(cc(b",err"), 0);
        send_guest_msg(handle, send_addr, &r_tecd.into_bytes(), &[]);

        let teem = dequeue_guest(queue_addr);
        let h_teem = parse_vt_header(&teem).unwrap();
        assert_eq!(h_teem.msg_type, cc(b"TEem"));
        assert_eq!(param_s64(&teem, cc(b",til")), Some(7));
        assert_eq!(param_s32(&teem, cc(b",err")), Some(0));
        assert!(find_param(&teem, cc(b",sbf")).is_some());
        let mut r_teem = VtWriter::new(cc(b"TEem"), FLAG_GUEST_REPLY, &uuid, h_teem.request);
        r_teem.s32(cc(b",err"), 0);
        send_guest_msg(handle, send_addr, &r_teem.into_bytes(), &[]);

        send_guest_msg(handle, send_addr, &VtWriter::new(cc(b"ecti"), FLAG_REQUEST, &uuid, 5).into_bytes(), &[]);
        let r_ecti = dequeue_guest(queue_addr);
        assert_eq!(parse_vt_header(&r_ecti).unwrap().msg_type, cc(b"ecti"));
        assert_eq!(param_s32(&r_ecti, cc(b",err")), Some(0));

        assert_eq!(close_user_client(handle), kIOReturnSuccess);
        server.join().unwrap();
    }

    #[test]
    fn bgra_encoder_crop_respects_visible_offset_and_stride() {
        let mut src = vec![0xfb; 8 + 4 * 20];
        let red = [0, 0, 255, 1];
        let blue = [255, 0, 0, 2];
        let white = [255, 255, 255, 3];
        let black = [0, 0, 0, 4];
        let green = [0, 255, 0, 5];
        for (y, row) in [[red, red, blue], [red, red, blue], [white, black, green]].iter().enumerate() {
            for (x, pixel) in row.iter().enumerate() {
                let at = 8 + (y + 1) * 20 + (x + 1) * 4;
                src[at..at + 4].copy_from_slice(pixel);
            }
        }
        let mut layout = SurfaceLayout {
            alloc_size: src.len() as u64,
            pixel_format: PIXEL_FORMAT_BGRA,
            plane_count: 0,
            planes: [SurfacePlane { width: 4, height: 4, offset: 8, bytes_per_row: 20 }, SurfacePlane::default()],
        };
        let mut dst = [0; 24];
        assert!(copy_surface_to_encoder(&mut dst, 1, 4, 4, &layout, src.as_ptr(), 1, 1, 3, 3));
        assert_eq!(&dst[..16], &[82, 82, 41, 41, 82, 82, 41, 41, 235, 16, 144, 144, 235, 16, 144, 144]);
        assert_eq!(&dst[16..], &[90, 240, 240, 110, 128, 128, 54, 34]);

        assert!(!copy_surface_to_encoder(&mut dst[..23], 1, 4, 4, &layout, src.as_ptr(), 1, 1, 3, 3));
        assert!(!copy_surface_to_encoder(&mut dst, 1, 3, 4, &layout, src.as_ptr(), 1, 1, 3, 3));
        assert!(!copy_surface_to_encoder(&mut dst, 2, 4, 4, &layout, src.as_ptr(), 1, 1, 3, 3));
        layout.planes[0].offset = u64::MAX;
        assert!(!copy_surface_to_encoder(&mut dst, 1, 4, 4, &layout, src.as_ptr(), 1, 1, 3, 3));
        layout.planes[0] = SurfacePlane { width: 4, height: 4, offset: 8, bytes_per_row: 15 };
        assert!(!copy_surface_to_encoder(&mut dst, 1, 4, 4, &layout, src.as_ptr(), 1, 1, 3, 3));
    }

    #[test]
    fn parallel_nv12_and_p010_strip_copies_match_expected_pixels() {
        // Test multi-threaded StripPool across 128x128 luma + 64-row chroma (>= MIN_PARALLEL_ROWS = 32).
        let w = 128usize;
        let h = 128usize;
        let bpr = 256usize;
        let mut src = vec![0u8; w * h * 3 / 2];
        for y in 0..h {
            for x in 0..w {
                src[y * w + x] = ((x + y) & 0xff) as u8;
            }
        }
        for y in 0..(h / 2) {
            for x in 0..w {
                src[w * h + y * w + x] = ((x ^ y) & 0xff) as u8;
            }
        }
        let mut dst = vec![0u8; bpr * h + bpr * (h / 2)];
        let layout = SurfaceLayout {
            alloc_size: dst.len() as u64,
            pixel_format: cc(b"420v"),
            plane_count: 2,
            planes: [
                SurfacePlane { width: w as u64, height: h as u64, offset: 0, bytes_per_row: bpr as u64 },
                SurfacePlane {
                    width: (w / 2) as u64,
                    height: (h / 2) as u64,
                    offset: (bpr * h) as u64,
                    bytes_per_row: bpr as u64,
                },
            ],
        };
        assert!(copy_nv12_to_surface(&src, w as u32, h as u32, w as u32, &layout, dst.as_mut_ptr()));
        for y in 0..h {
            assert_eq!(&dst[y * bpr..y * bpr + w], &src[y * w..(y + 1) * w]);
        }
        for y in 0..(h / 2) {
            assert_eq!(&dst[bpr * h + y * bpr..bpr * h + y * bpr + w], &src[w * h + y * w..w * h + (y + 1) * w]);
        }

        // Round-trip back out via encoder packer into tightly packed NV12 and P010.
        let mut nv12_out = vec![0u8; w * h * 3 / 2];
        assert!(copy_surface_to_encoder(
            &mut nv12_out,
            1,
            w as u32,
            h as u32,
            &layout,
            dst.as_ptr(),
            0,
            0,
            w as u32,
            h as u32,
        ));
        assert_eq!(nv12_out, src);

        let mut p010_out = vec![0u8; w * h * 3];
        assert!(copy_surface_to_encoder(
            &mut p010_out,
            2,
            w as u32,
            h as u32,
            &layout,
            dst.as_ptr(),
            0,
            0,
            w as u32,
            h as u32,
        ));
        for i in 0..src.len() {
            assert_eq!(p010_out[i * 2], src[i]);
            assert_eq!(p010_out[i * 2 + 1], src[i]);
        }
    }

    #[test]
    fn dcan_reloads_params_and_dsta_refuses_small_or_10bit_streams() {
        let _guard = TEST_SOCK_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let path = temp_sock_path("dcan");
        let server = spawn_mock_host(&path);
        let cpath = CString::new(path.clone()).unwrap();
        set_socket(&cpath);
        let handle = open_user_client(0).expect("open_user_client");

        let req0 = MethodRequest {
            selector: 0,
            scalars: &[FIRST_SEND_BYTES],
            struct_in: &[],
            scalar_out_count: 3,
            struct_out_cap: 0,
            async_port: 0,
            async_ref: [0; 8],
            async_ref_count: 0,
        };
        let mut resp0 = MethodResponse::default();
        assert_eq!(external_method(handle, &req0, &mut resp0), kIOReturnSuccess);
        let send_addr = resp0.scalars[1];
        let queue_addr = resp0.scalars[2];
        assert_eq!(register_notification_port(handle, 0, 0x1006), kIOReturnSuccess);

        let uuid = [0x77u8; 16];
        let mut w_add = VtWriter::new(cc(b"+dec"), FLAG_REQUEST, &uuid, 1);
        w_add.s32(cc(b",cod"), cc(b"avc1") as i32);
        send_guest_msg(handle, send_addr, &w_add.into_bytes(), &[]);
        let _ = dequeue_guest(queue_addr);

        // Unsupported property in `dcop` -> -12900 (`kVTPropertyNotSupportedErr`).
        let mut p_unk = Plist::default();
        let k_unk = p_unk.string("MVHEVCVideoLayerIDs");
        let mut w_unk = VtWriter::new(cc(b"dcop"), FLAG_REQUEST, &uuid, 2);
        w_unk.plist(cc(b",key"), &p_unk, k_unk);
        send_guest_msg(handle, send_addr, &w_unk.into_bytes(), &[]);
        let r_unk = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_unk, cc(b",err")), Some(VT_PROPERTY_NOT_SUPPORTED));

        // Tiny 64x64 stream refused at `dsta` with -12910 so VideoToolbox falls back to SW.
        let avcc1 = [1, 100, 0, 31, 0xff, 0xe1, 0, 4, 0x67, 0x64, 0x00, 0x1f, 1, 0, 2, 0x68, 0xee];
        let fds_small = build_image_desc(b"avc1", 64, 64, b"avcC", &avcc1);
        let mut w_small = VtWriter::new(cc(b"dsta"), FLAG_REQUEST, &uuid, 3);
        w_small.para(cc(b",fds"), cc(b"=fds"), &fds_small);
        send_guest_msg(handle, send_addr, &w_small.into_bytes(), &[]);
        let r_small = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_small, cc(b",err")), Some(VT_UNSUPPORTED_FORMAT));

        // Valid 128x128 stream opens cleanly.
        let fds1 = build_image_desc(b"avc1", 128, 128, b"avcC", &avcc1);
        let mut w_sta = VtWriter::new(cc(b"dsta"), FLAG_REQUEST, &uuid, 4);
        w_sta.para(cc(b",fds"), cc(b"=fds"), &fds1);
        send_guest_msg(handle, send_addr, &w_sta.into_bytes(), &[]);
        let _dpba = dequeue_guest(queue_addr);
        let r_sta = dequeue_guest(queue_addr);
        assert_eq!(param_s32(&r_sta, cc(b",err")), Some(0));

        // `dcan` with updated PPS at same size -> `,can = 1`.
        let avcc2 = [1, 100, 0, 31, 0xff, 0xe1, 0, 4, 0x67, 0x64, 0x00, 0x1f, 1, 0, 2, 0x68, 0xef];
        let fds2 = build_image_desc(b"avc1", 128, 128, b"avcC", &avcc2);
        let mut w_can2 = VtWriter::new(cc(b"dcan"), FLAG_REQUEST, &uuid, 5);
        w_can2.para(cc(b",fds"), cc(b"=fds"), &fds2);
        send_guest_msg(handle, send_addr, &w_can2.into_bytes(), &[]);
        assert_eq!(param_s32(&dequeue_guest(queue_addr), cc(b",can")), Some(1));

        // `dcan` with different dimensions (640x360) -> `,can = 0` (forces new session).
        let fds3 = build_image_desc(b"avc1", 640, 360, b"avcC", &avcc2);
        let mut w_can3 = VtWriter::new(cc(b"dcan"), FLAG_REQUEST, &uuid, 6);
        w_can3.para(cc(b",fds"), cc(b"=fds"), &fds3);
        send_guest_msg(handle, send_addr, &w_can3.into_bytes(), &[]);
        assert_eq!(param_s32(&dequeue_guest(queue_addr), cc(b",can")), Some(0));

        assert_eq!(close_user_client(handle), kIOReturnSuccess);
        server.join().unwrap();
    }
}
