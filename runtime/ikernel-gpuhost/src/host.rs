// SPDX-License-Identifier: GPL-3.0-or-later

//! Port of iDroid's `gpu/host/gpu-host.cpp` (tiann/iDroid 3bf37771): the GPU host's device manager (`Host`), control
//! ring, clients, region blocks, `Submit`/`SubmitBatch`, shared events, surfaces in place, display events and present
//! (wired to `display_out.rs` + zero-copy `scanout.rs`), and trace/dump output.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{c_uint, c_void, CString};
use std::fmt::Write as _;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::display_out::DisplayOut;
use crate::frame_hint::FrameHint;
use crate::gpulink;
use crate::rgfx::{
    block_grant, block_release, bytes, get, get32, message, object_destroy, rgfx_context_base, rgfx_context_slots_give,
    rgfx_context_slots_take, rgfx_context_units_for, rgfx_id_chunk_grant, rgfx_id_chunks_hand,
    rgfx_port_ids_in_context, rgfx_queue_flags_granted, rgfx_queue_flags_sent, rgfx_queue_publish, rgfx_region_spans,
    rgfx_shared_event_import_message, rgfx_shared_event_name_message, rgfx_shared_event_unname_message,
    rgfx_submit_admitted, rgfx_submit_batch_size, rgfx_submit_destroys_behind, rgfx_submit_is_pipeline_create,
    rgfx_submit_routes_queue_destroy, set, IdOwners, PublishRing, RgfxContextSlots, RgfxRegionSpan,
    K_RGFX_CONTEXT_SLOTS_EMPTY, K_RGFX_MAX_REGION_SPANS, RGFX_FEATURE_COMMIT_ORDER, RGFX_FEATURE_SURFACE_ORDER,
    RGFX_FEATURE_UNSHARED_QUEUES,
};
use crate::rvg::{
    self, Rvg, RvgGraphicsCallbacks, RvgGraphicsDevice, RvgGraphicsDeviceConfig, RvgMemoryMap, RvgMemoryRange,
    RvgWindowConfig,
};
use crate::scanout;
use crate::wire::*;

pub const K_IO_RETURN_SUCCESS: i32 = 0;
pub const K_IO_RETURN_INTERNAL_ERROR: i32 = 0xE000_02BCu32 as i32;
pub const K_IO_RETURN_NO_MEMORY: i32 = 0xE000_02BDu32 as i32;
pub const K_IO_RETURN_NO_RESOURCES: i32 = 0xE000_02BEu32 as i32;
pub const K_IO_RETURN_BAD_ARGUMENT: i32 = 0xE000_02C2u32 as i32;
pub const K_IO_RETURN_EXCLUSIVE_ACCESS: i32 = 0xE000_02C5u32 as i32;
pub const K_IO_RETURN_UNSUPPORTED: i32 = 0xE000_02C7u32 as i32;
pub const K_IO_RETURN_NOT_OPEN: i32 = 0xE000_02CDu32 as i32;
pub const K_IO_RETURN_TIMEOUT: i32 = 0xE000_02D6u32 as i32;
pub const K_IO_RETURN_NOT_READY: i32 = 0xE000_02D8u32 as i32;
pub const K_IO_RETURN_ABORTED: i32 = 0xE000_02EBu32 as i32;

/// The guest's page: a block's granularity, as the arm64 kext's.
const K_PAGE: u64 = 0x4000;
/// The largest lifecycle message and answer (ReimsGraphics.hpp).
const K_LIFECYCLE_MESSAGE_MAX: u64 = RGFX_CONTROL_RING_DATA_SIZE / 2;
const K_LIFECYCLE_REPLY_MAX: usize = 128;
const K_CONTEXT_NUMBER_LIMIT: u32 = 1u32 << (64 - RGFX_CONTEXT_OBJ_ID_SHIFT);
/// The display's context's one block: its listen queue's two rings, each a half of it.
const K_DISPLAY_BLOCK: u64 = 0x10000;
/// The surface RAM's place among the device's guest physical addresses (none is 0), and a surface block's parts
/// (RgfxSurfaceBlocks.hpp): the span its holders map, the hold room, the runs, one run a surface here.
const K_SURFACE_RAM_BASE: u64 = 0x1_0000_0000;
const K_SURFACE_SPAN: u64 = K_PAGE;
const K_SURFACE_RUNS_FROM: u64 = K_SURFACE_SPAN + RGFX_SURFACE_HOLD_ROOM;
const K_SURFACE_TOTAL: u64 = K_SURFACE_RUNS_FROM + 0x1000;
const K_SURFACE_TAKEN: u64 = (K_SURFACE_TOTAL + K_PAGE - 1) & !(K_PAGE - 1);
const K_SURFACE_CLIENTS_AT: u64 = 12;
const K_SURFACE_GEN_AT: u64 = 16;
const K_DISPLAY_RING: u32 = 0x4000;
const K_RECORD_MAGIC: u32 = 0x5644_4749;
const K_PRESENT_COPIED: u32 = 0x4944_4350; // IDCP, CompleteAnswer::android_copy_notice
const K_PRESENT_DRAWN_MS: u64 = 50;
const K_SIZE_CACHE_GEN_MAX: usize = 8192;
const K_REFUSAL_CACHE_TTL: Duration = Duration::from_secs(30);

const K_PRODUCER: usize = RgfxRingHeader_producer.0;
const K_CONSUMER: usize = RgfxRingHeader_consumer.0;
const K_CONSUMER_IDLE: usize = RgfxRingHeader_consumer_idle.0;
const K_ARMED: usize = RgfxRingHeader_armed.0;
// Reims' native control-ring wake extension. Value 1 remains reserved for wire SUBMIT_ROOM.
const K_PRODUCER_WAITING: usize = 0x10;
const K_FUTEX_ROOM_WAITING: u32 = 2;
const K_QUEUE_COMPOSITOR: u32 = 0x4f49_0001;
const K_QUEUE_POSTER: u32 = 0x4f49_0002;
const K_QUEUE_BACKGROUND: u32 = 0x4f49_0003;

/// Features from bit 3 that `ikernel-gpuhost` and the guest Metal bundle carry out (`RgfxFeatures.hpp`):
/// - `SURFACE_ORDER` (bit 11): cross-queue/cross-process GPU timeline ordering over shared IOSurfaces (RAW/WAR/WAW).
/// - `UNSHARED_QUEUES` (bit 13): compositor/display queues carry `RGFX_QUEUE_UNSHARED` -> high-priority host queue.
/// - `COMMIT_ORDER` (bit 18): per-process cross-queue commit ordering across host queue service threads.
/// - `SHARED_EVENT_NAMES` (bit 26): cross-process `MTLSharedEvent` export/import ports.
const K_HOST_DRIVER_FEATURES: u64 = RGFX_FEATURE_SURFACE_ORDER
    | RGFX_FEATURE_UNSHARED_QUEUES
    | RGFX_FEATURE_COMMIT_ORDER
    | RGFX_FEATURE_SHARED_EVENT_NAMES;

fn comm_of(name: &str) -> &str {
    name.split_once(' ').map_or(name, |(_, comm)| comm)
}

fn is_poster_comm(comm: &str) -> bool {
    comm == "MercuryPosterEx" || comm == "PosterBoard" || comm.contains("PosterEx")
}

fn is_background_gpu_comm(comm: &str) -> bool {
    matches!(comm, "iconservicesage" | "WidgetRenderer_" | "cameracaptured" | "chronod")
}

fn native_queue_priority(enabled: bool, compositor: bool, draws_poster: bool, name: &str, guest: u32) -> u32 {
    let comm = comm_of(name);
    if enabled && (compositor || comm == "SpringBoard") {
        K_QUEUE_COMPOSITOR
    } else if enabled && (draws_poster || is_poster_comm(comm)) {
        K_QUEUE_POSTER
    } else if enabled && is_background_gpu_comm(comm) {
        K_QUEUE_BACKGROUND
    } else if matches!(guest, K_QUEUE_COMPOSITOR | K_QUEUE_POSTER | K_QUEUE_BACKGROUND) {
        0
    } else {
        guest
    }
}

#[cfg(target_os = "android")]
fn configure_reims(rvg: &Rvg, refresh_mhz: u32, caps: u32, enabled: &AtomicU32) -> bool {
    // The loader uses RTLD_LOCAL. Resolve the optional entry point from the exact DSO it opened.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(rvg.graphics_device_create as *const c_void, &mut info) == 0 || info.dli_fname.is_null() {
            return false;
        }
        let handle = libc::dlopen(info.dli_fname, libc::RTLD_NOW | libc::RTLD_NOLOAD);
        if handle.is_null() {
            return false;
        }
        let setter = libc::dlsym(handle, c"rvg_android_set_kms_refresh_mhz".as_ptr());
        if !setter.is_null() {
            let set_refresh: unsafe extern "C" fn(u32) = std::mem::transmute(setter);
            set_refresh(refresh_mhz);
        }
        if caps != 0 {
            let callback = libc::dlsym(handle, c"rvg_android_set_kms_draw".as_ptr());
            if !callback.is_null() {
                let install: unsafe extern "C" fn(extern "C" fn(u32)) -> bool = std::mem::transmute(callback);
                if install(crate::scanout_window::kms_draw) {
                    enabled.store(caps, Ordering::Release);
                }
            }
        }
        libc::dlclose(handle);
        !setter.is_null()
    }
}

/// The record ikernel reads a device from (`kernel/gpu.cpp`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub magic: u32,
    pub wire_version: u32,
    pub region_size: u64,
    pub features: u64,
    pub taken: u64,
    pub features_ext: u32,
    pub device_info_size: u32,
    pub video_caps_size: u32,
    pub reserved: u32,
}

impl Record {
    pub const SIZE: usize = 48;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.magic.to_le_bytes());
        b[4..8].copy_from_slice(&self.wire_version.to_le_bytes());
        b[8..16].copy_from_slice(&self.region_size.to_le_bytes());
        b[16..24].copy_from_slice(&self.features.to_le_bytes());
        b[24..32].copy_from_slice(&self.taken.to_le_bytes());
        b[32..36].copy_from_slice(&self.features_ext.to_le_bytes());
        b[36..40].copy_from_slice(&self.device_info_size.to_le_bytes());
        b[40..44].copy_from_slice(&self.video_caps_size.to_le_bytes());
        b[44..48].copy_from_slice(&self.reserved.to_le_bytes());
        b
    }
}

/// Switches for `Host` (set by `main`'s CLI flags).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostConfig {
    pub verbose: bool,
    pub trace: bool,
    pub trace_draws: bool,
    pub batch: bool,
    pub frame_hint: bool,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self { verbose: false, trace: false, trace_draws: false, batch: true, frame_hint: true }
    }
}

/// Writes a line of the host's log (`gpu-host: ...`).
pub fn say(msg: &str) {
    eprintln!("gpu-host: {msg}");
}

#[inline]
unsafe fn load64(p: *const u8) -> u64 {
    (*(p as *const AtomicU64)).load(Ordering::SeqCst)
}

#[inline]
unsafe fn load32(p: *const u8) -> u32 {
    (*(p as *const AtomicU32)).load(Ordering::SeqCst)
}

#[inline]
unsafe fn store64(p: *mut u8, v: u64) {
    (*(p as *const AtomicU64)).store(v, Ordering::SeqCst);
}

#[inline]
unsafe fn store32(p: *mut u8, v: u32) {
    (*(p as *const AtomicU32)).store(v, Ordering::SeqCst);
}

/// Whether the peer of a connection that owes us nothing has gone: it sends nothing while its call is in flight, so
/// anything to read is its end.
pub fn peer_gone(fd: RawFd) -> bool {
    let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    if unsafe { libc::poll(&mut p, 1, 0) } <= 0 {
        return false;
    }
    let mut c: u8 = 0;
    let n = unsafe { libc::recv(fd, &mut c as *mut u8 as *mut c_void, 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    if n == 0 {
        return true;
    }
    if n < 0 {
        let e = scanout::errno();
        return e != libc::EAGAIN && e != libc::EINTR;
    }
    false
}

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec as u64)
}

/// The clock the completion records' `gpu_start_ns`/`gpu_end_ns` are taken on: metal2vulkan's runtime counts
/// `CLOCK_MONOTONIC` on Android, and the pinned reims-vgpu forwards those times unchanged (`Domain::Device` - an
/// offset between the clocks leaves a run's length as it is), so the third time of a latency is read on
/// `CLOCK_MONOTONIC` too. `CLOCK_MONOTONIC_RAW` here would measure the NTP slew between the two clocks as well as
/// the delay, which is the one thing this line exists to tell apart.
fn record_now_ns() -> u64 {
    monotonic_ns()
}

fn trace_now_ms() -> f64 {
    monotonic_ns() as f64 / 1e6
}

fn status_of(reply: &[u8]) -> u32 {
    if reply.len() < SIZEOF_RgfxComplete {
        return RGFX_STATUS_INVALID_ARGUMENT;
    }
    get32(reply, RgfxComplete_status)
}

/// Whether a `LIBRARY_FROM_REGION` message is its library's last chunk, the one the device answers.
pub fn last_library_chunk(msg: &[u8]) -> bool {
    if msg.len() < SIZEOF_RgfxLibraryFromRegion {
        return false;
    }
    let chunk_offset = get(msg, RgfxLibraryFromRegion_chunk_offset);
    let byte_length = get(msg, RgfxLibraryFromRegion_byte_length);
    let total_length = get(msg, RgfxLibraryFromRegion_total_length);
    let end = chunk_offset.wrapping_add(byte_length);
    end < chunk_offset || end >= total_length
}

/// A pipeline create's identity, for `refused_pipelines`: its type, the libraries its functions come from (the
/// client's own obj_ids for them, stable across its retries), and everything from the first name offset on. Excluded:
/// the header and the new pipeline's obj_id, which the client picks afresh for every attempt. `None` for layouts this
/// does not know (mesh).
pub fn pipeline_refusal_key(type_: u32, msg: &[u8]) -> Option<u64> {
    let skip = if type_ == RGFX_CMD_RENDER_PIPELINE_CREATE && msg.len() >= SIZEOF_RgfxRenderPipelineCreate {
        RgfxRenderPipelineCreate_vertex_name_offset.0
    } else if type_ == RGFX_CMD_COMPUTE_PIPELINE_CREATE && msg.len() >= SIZEOF_RgfxComputePipelineCreate {
        RgfxComputePipelineCreate_name_offset.0
    } else {
        return None;
    };
    if msg.len() <= skip {
        return None;
    }
    let mut h: u64 = 1_469_598_103_934_665_603;
    let mut mix = |slice: &[u8]| {
        for &b in slice {
            h ^= b as u64;
            h = h.wrapping_mul(1_099_511_628_211);
        }
    };
    mix(&type_.to_le_bytes());
    if type_ == RGFX_CMD_RENDER_PIPELINE_CREATE {
        mix(bytes(msg, RgfxRenderPipelineCreate_vertex_library_obj_id));
        mix(bytes(msg, RgfxRenderPipelineCreate_fragment_library_obj_id));
    } else {
        mix(bytes(msg, RgfxComputePipelineCreate_function_library_obj_id));
    }
    mix(&msg[skip..]);
    Some(if h != 0 { h } else { 1 })
}

// ---- GpuPerf ----------------------------------------------------------------------------------------------------

/// Applies normal-CFS `uclamp.min` to `tid` via `SYS_sched_setattr` (`SCHED_FLAG_KEEP_POLICY |
/// SCHED_FLAG_KEEP_PARAMS | SCHED_FLAG_UTIL_CLAMP_MIN`). Strictly `SCHED_OTHER`, NEVER realtime.
fn sched_setattr_uclamp(tid: i32, util_min: u32) -> bool {
    #[repr(C)]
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
    // SCHED_FLAG_KEEP_POLICY (0x08) | SCHED_FLAG_KEEP_PARAMS (0x10) | SCHED_FLAG_UTIL_CLAMP_MIN (0x20)
    let attr = SchedAttr {
        size: std::mem::size_of::<SchedAttr>() as u32,
        policy: 0,
        flags: 0x08 | 0x10 | 0x20,
        nice: 0,
        priority: 0,
        runtime: 0,
        deadline: 0,
        period: 0,
        util_min,
        util_max: 0,
    };
    unsafe { libc::syscall(libc::SYS_sched_setattr, tid, &raw const attr, 0u32) == 0 }
}

/// Whether a `/proc/self/task/<tid>/comm` name belongs to a hot per-frame GPU/display thread that should run with
/// `nice -8` + `uclamp.min = 768` on Big/Prime cores. Matches the `<= 15`-byte Android `PR_SET_NAME` comms given to
/// Reims's control, vblank refresh, ring-0, and compositor queue/lane threads (`rgfx-ctrl`, `rgfx-vbl`, `rgfx-ring0`,
/// `rgfx-q-ui`, `rgfx-lane-ui`), while never matching `"reims-vgpu.grap"` (the shader compile pool) or background
/// queue/lane workers (`rgfx-q-bg`, `rgfx-lane-bg`).
pub(crate) fn is_hot_gpu_thread_comm(comm: &[u8]) -> bool {
    comm.starts_with(b"reims-vgpu.wind")
        || comm.starts_with(b"m2v-submit")
        || comm.starts_with(b"m2v-complete")
        || comm.starts_with(b"gpu-service")
        || comm.starts_with(b"scanout-link")
        || comm.starts_with(b"display-link")
        || comm.starts_with(b"rgfx-ctrl")
        || comm.starts_with(b"rgfx-vbl")
        || comm.starts_with(b"rgfx-ring0")
        || comm.starts_with(b"rgfx-q-ui")
        || comm.starts_with(b"rgfx-lane-ui")
}

/// Normal-CFS `(nice, uclamp_min, pin_p_cores)` profile for a `gpulink` connection thread based on the guest client.
fn client_thread_profile(compositor: bool, draws_poster: bool, name: &str) -> (i32, u32, bool) {
    let comm = comm_of(name);
    if compositor {
        (-8, 768, true)
    } else if comm == "SpringBoard" {
        (-6, 640, true)
    } else if draws_poster || is_poster_comm(comm) {
        (4, 0, false)
    } else if is_background_gpu_comm(comm) {
        (2, 0, false)
    } else {
        (0, 0, false)
    }
}

/// Queue creation can arrive in bursts. Serialize discovery and remember only successful
/// placements from the last scan, so exits and changes of thread name invalidate the cache.
#[derive(Default)]
struct PlacementScan {
    last: Option<Instant>,
    placed: HashMap<i32, Vec<u8>>,
}

impl PlacementScan {
    fn refresh<I: Iterator<Item = (i32, Vec<u8>)>>(
        &mut self,
        now: Instant,
        discover: impl FnOnce() -> std::io::Result<I>,
        mut place: impl FnMut(i32) -> bool,
    ) {
        if self.last.is_some_and(|last| now.duration_since(last) < Duration::from_millis(500)) {
            return;
        }
        self.last = Some(now);
        let Ok(threads) = discover() else { return };
        self.placed = threads
            .filter(|(tid, comm)| is_hot_gpu_thread_comm(comm) && (self.placed.get(tid) == Some(comm) || place(*tid)))
            .collect();
    }
}

/// The big.LITTLE placement of this process's render/display threads: a thread that wakes per frame gets the render
/// priority (`SCHED_OTHER` nice + `uclamp.min`, never realtime), and on a heterogeneous CPU the performance cores.
struct GpuPerf {
    has_p_cores: AtomicBool,
    p_mask: Mutex<libc::cpu_set_t>,
    scan_lock: Mutex<PlacementScan>,
}

impl GpuPerf {
    fn new() -> Self {
        Self {
            has_p_cores: AtomicBool::new(false),
            p_mask: Mutex::new(unsafe { std::mem::zeroed() }),
            scan_lock: Mutex::default(),
        }
    }

    fn init(&self) {
        struct Pol {
            max_khz: i64,
            mask: libc::cpu_set_t,
        }
        let mut pols: Vec<Pol> = Vec::new();
        let mut min_khz: i64 = 0;
        let mut max_khz: i64 = 0;
        if let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu/cpufreq") {
            for e in entries.flatten() {
                if pols.len() >= 16 {
                    break;
                }
                let name = e.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with("policy") {
                    continue;
                }
                let max_path = format!("/sys/devices/system/cpu/cpufreq/{name}/cpuinfo_max_freq");
                let Ok(max_str) = std::fs::read_to_string(&max_path) else { continue };
                let Ok(khz) = max_str.trim().parse::<i64>() else { continue };
                if khz <= 0 {
                    continue;
                }
                let rel_path = format!("/sys/devices/system/cpu/cpufreq/{name}/related_cpus");
                let Ok(rel_str) = std::fs::read_to_string(&rel_path) else { continue };
                let mut mask: libc::cpu_set_t = unsafe { std::mem::zeroed() };
                unsafe { libc::CPU_ZERO(&mut mask) };
                let mut count = 0;
                for tok in rel_str.split(|c: char| c.is_ascii_whitespace() || c == ',') {
                    if tok.is_empty() {
                        continue;
                    }
                    let (a, b) = if let Some((lo, hi)) = tok.split_once('-') {
                        let Ok(a) = lo.parse::<i64>() else { continue };
                        let Ok(b) = hi.parse::<i64>() else { continue };
                        (a, b)
                    } else {
                        let Ok(a) = tok.parse::<i64>() else { continue };
                        (a, a)
                    };
                    for c in a..=b {
                        if c >= 0 && (c as usize) < libc::CPU_SETSIZE as usize {
                            unsafe {
                                if !libc::CPU_ISSET(c as usize, &mask) {
                                    libc::CPU_SET(c as usize, &mut mask);
                                    count += 1;
                                }
                            }
                        }
                    }
                }
                if count > 0 {
                    if min_khz == 0 || khz < min_khz {
                        min_khz = khz;
                    }
                    if khz > max_khz {
                        max_khz = khz;
                    }
                    pols.push(Pol { max_khz: khz, mask });
                }
            }
        }
        if pols.len() >= 2 && max_khz > min_khz + min_khz / 10 {
            let mut p_mask: libc::cpu_set_t = unsafe { std::mem::zeroed() };
            unsafe { libc::CPU_ZERO(&mut p_mask) };
            let mut p_cpus = 0;
            for pol in &pols {
                if pol.max_khz <= min_khz + min_khz / 20 {
                    continue;
                }
                for c in 0..(libc::CPU_SETSIZE as usize) {
                    unsafe {
                        if libc::CPU_ISSET(c, &pol.mask) && !libc::CPU_ISSET(c, &p_mask) {
                            libc::CPU_SET(c, &mut p_mask);
                            p_cpus += 1;
                        }
                    }
                }
            }
            *self.p_mask.lock().unwrap_or_else(|e| e.into_inner()) = p_mask;
            self.has_p_cores.store(p_cpus >= 4, Ordering::Release);
        }
    }

    fn boost_tid(&self, tid: i32, nice_val: i32, uclamp_min: u32, pin_p: bool) -> bool {
        unsafe {
            let mut placed = libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, nice_val) == 0;
            placed &= sched_setattr_uclamp(tid, uclamp_min);
            if pin_p && self.has_p_cores.load(Ordering::Acquire) {
                let mask = *self.p_mask.lock().unwrap_or_else(|e| e.into_inner());
                placed &= libc::sched_setaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &mask) == 0;
            }
            placed
        }
    }

    /// Each thread of this process whose work is a frame's: its window draw, its submissions and their completions.
    /// Never `"reims-vgpu.grap"`: Linux truncates a thread's comm to 15 bytes, so the background shader compile pool
    /// (`"reims-vgpu.graphics-compile-0..3"`) shares that prefix and is no part of a frame.
    fn apply_placement(&self) {
        let mut scan = self.scan_lock.lock().unwrap_or_else(|e| e.into_inner());
        scan.refresh(
            Instant::now(),
            || {
                Ok(std::fs::read_dir("/proc/self/task")?.filter_map(|entry| {
                    let entry = entry.ok()?;
                    let tid = entry.file_name().to_str()?.parse().ok()?;
                    let comm = std::fs::read(entry.path().join("comm")).ok()?;
                    Some((tid, comm))
                }))
            },
            |tid| self.boost_tid(tid, -8, 768, true),
        );
    }
}

// ---- Device abstraction (real libreims_vgpu vs mock for unit tests) ---------------------------------------------

pub trait DeviceOps: Send + Sync {
    fn mmio_read(&self, offset: u32) -> u32;
    fn mmio_write_taking(&self, offset: u32, value: u32);
}

struct RvgDevice {
    device: *mut RvgGraphicsDevice,
    rvg: &'static Rvg,
}

// SAFETY: `libreims_vgpu`'s MMIO read/write entry points are thread-safe as used by `gpu-host.cpp`.
unsafe impl Send for RvgDevice {}
unsafe impl Sync for RvgDevice {}

impl DeviceOps for RvgDevice {
    fn mmio_read(&self, offset: u32) -> u32 {
        unsafe { (self.rvg.graphics_device_mmio_read)(self.device, offset as u64) }
    }

    fn mmio_write_taking(&self, offset: u32, value: u32) {
        unsafe { (self.rvg.graphics_device_mmio_write_taking)(self.device, offset as u64, value) }
    }
}

struct Started {
    device: Box<dyn DeviceOps>,
    region: usize,
    size: u64,
    region_fd: RawFd,
    features: u64,
    taken: u64,
    features_ext: u32,
    ram_fd: RawFd,
    ram_size: u64,
    surfaces_in_place: bool,
    display_out: Option<Arc<DisplayOut>>,
}

impl Started {
    #[inline]
    fn region(&self) -> *mut u8 {
        self.region as *mut u8
    }

    #[inline]
    fn ring0_submit(&self) -> *mut u8 {
        unsafe { self.region().add(RGFX_CONTROL_SUBMIT_OFFSET as usize) }
    }

    #[inline]
    fn ring0_complete(&self) -> *mut u8 {
        unsafe { self.region().add(RGFX_CONTROL_COMPLETE_OFFSET as usize) }
    }

    #[inline]
    fn write_reg(&self, offset: u32, value: u32) {
        self.device.mmio_write_taking(offset, value);
    }

    fn arm_control(&self) {
        unsafe {
            store32(self.ring0_complete().add(K_ARMED), 1);
        }
        std::sync::atomic::fence(Ordering::SeqCst);
    }
}

// ---- Data structures --------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct QueueInfo {
    obj_id: u64,
    submit_offset: u64,
    complete_offset: u64,
    submit_data_size: u32,
    complete_data_size: u32,
}

#[derive(Clone, Debug)]
struct Queue {
    create: QueueInfo,
    last_producer: u64,
    completed: u64,
    posted_seen: u64,
}

/// A surface's block in place: the region block that names its pages, and who holds it.
#[derive(Default)]
struct SurfaceBlock {
    offset: u64,
    size: u64,
    serial: u64,
    ram_offset: u64,
    length: u64,
    holds: BTreeMap<u64, i32>,
    making: bool,
    releasing: bool,
    quarantined: bool,
    cpu_gen: u64,
    syncing: bool,
    written: bool,
    writes: Vec<(u64, u64)>,
}

/// A shared event's port, by its name: what the kext keeps of one (`RgfxPortName`), and the display's event made of
/// it.
#[derive(Clone, Copy, Default)]
struct EventPort {
    exporting: bool,
    exported: bool,
    display_obj: u64,
    value: u64,
}

/// Immutable/atomic identity + condvar of a guest client, held by every connection thread serving it.
struct ClientShared {
    id: u64,
    key: u64,
    name: String,
    draws_poster: bool,
    compositor: bool,
    closed: AtomicBool,
    wakes_changed: Condvar,
}

struct Client {
    shared: Arc<ClientShared>,
    connections: i32,
    calls: i32,
    has_context: bool,
    context: u32,
    context_created_ns: u64,
    first_unit: u32,
    units: u32,
    blocks: BTreeMap<u64, u64>,
    queues: Vec<Queue>,
    wakes: u64,
    completion_waiters: usize,
    gpu_buffers: u64,
    gpu_ns: u64,
    gpu_longest_ns: u64,
    gpu_first_ns: u64,
    gpu_last_ns: u64,
    /// The delivery of completions, as the record's own times say: from the GPU ending a command buffer to this
    /// process reading its completion record. 1 ms buckets to 255, the rest in the last one: the distribution says
    /// whether the wait is the GPU or the delivery.
    lat_ms: [u64; 256],
    lat_count: u64,
    lat_sum_ms: u64,
    lat_max_ms: u64,
    lat_run_ns: u64,
    lat_rejected: u32,
    lat_first_ns: u64,
    calls_noted: BTreeMap<u64, (u64, u64)>,
    submits_noted: BTreeMap<u32, u64>,
    refusal_cache_hits: u64,
    calls_since: Option<Instant>,
    posted_buffers: u64,
    posted_bytes: u64,
    passes: u64,
    computes: u64,
    blits: u64,
    draws: u64,
    dispatches: u64,
}

impl Client {
    fn in_blocks(&self, offset: u64, length: u64) -> bool {
        let Some((&base, &size)) = self.blocks.range(..=offset).next_back() else { return false };
        offset - base <= size && length <= size - (offset - base)
    }
}

struct Waiter {
    ready: Arc<Condvar>,
    type_: u32,
    reply: Vec<u8>,
    done: bool,
    sent_type: u32,
}

struct RefusedPipeline {
    reply: Vec<u8>,
    at: Instant,
}

struct PostState {
    produced: u64,
    seqno: u64,
}

#[derive(Default)]
struct TraceState {
    sizes: BTreeMap<u64, (u32, u32)>,
    names: HashMap<u64, String>,
    formats: HashMap<u64, u32>,
    kinds: HashMap<u64, u8>,
    where_: HashMap<u64, u64>,
    shown: HashMap<String, i32>,
    posted_text: BTreeMap<(u64, u64), String>,
    trace_base_ns: u64,
}

/// Free spans in the shared region (`offset -> bytes`, no two adjacent). Reclaiming pages can take milliseconds;
/// keep it off the completion thread's `lock`. Take `blocks_lock` before `lock`, and never wait for it while
/// holding `surface_lock`.
#[derive(Default)]
struct FreeBlocks {
    free: BTreeMap<u64, u64>,
    #[cfg(test)]
    before_reclaim: Option<Box<dyn FnOnce() + Send>>,
}

impl FreeBlocks {
    fn take_block(&mut self, bytes: u64, align: u64) -> Option<u64> {
        let mut chosen = None;
        for (&lo, &len) in &self.free {
            let at = lo.wrapping_add(align - 1) & !(align - 1);
            if at < lo || at - lo > len || len - (at - lo) < bytes {
                continue;
            }
            chosen = Some((lo, len, at));
            break;
        }
        let (lo, len, at) = chosen?;
        self.free.remove(&lo);
        if at > lo {
            self.free.insert(lo, at - lo);
        }
        if lo + len > at + bytes {
            self.free.insert(at + bytes, lo + len - (at + bytes));
        }
        Some(at)
    }

    /// The device has let go and the block is neither a client's nor free. Keep it that way until it reads as zero,
    /// without holding up other clients' queue completions on `lock`.
    fn give_block(&mut self, region: *mut u8, offset: u64, mut bytes: u64) {
        #[cfg(test)]
        if let Some(before_reclaim) = self.before_reclaim.take() {
            before_reclaim();
        }
        unsafe {
            let at = region.add(offset as usize);
            if libc::madvise(at as *mut c_void, bytes as usize, libc::MADV_REMOVE) != 0 {
                std::ptr::write_bytes(at, 0, bytes as usize);
            }
        }
        if let Some((&next_off, &next_len)) = self.free.range(offset..).next() {
            if next_off == offset + bytes {
                bytes += next_len;
                self.free.remove(&next_off);
            }
        }
        if let Some((&prev_off, prev_len)) = self.free.range_mut(..offset).next_back() {
            if prev_off + *prev_len == offset {
                *prev_len += bytes;
                return;
            }
        }
        self.free.insert(offset, bytes);
    }
}

struct HostState {
    writer_waiters: usize,
    waiters: BTreeMap<u64, Waiter>,
    refused_pipelines: HashMap<u64, RefusedPipeline>,
    clients: BTreeMap<u64, Client>,
    client_ids: u64,
    slots: RgfxContextSlots,
    context_units: u32,
    next_context: u32,
    id_owners: IdOwners,
    events: BTreeMap<u64, EventPort>,
    event_names: u64,
    display_context: u32,
    display_queue: u64,
}

impl HostState {
    fn new() -> Self {
        Self {
            writer_waiters: 0,
            waiters: BTreeMap::new(),
            refused_pipelines: HashMap::new(),
            clients: BTreeMap::new(),
            client_ids: 0,
            slots: K_RGFX_CONTEXT_SLOTS_EMPTY,
            context_units: kRgfxContextOldSpanUnits,
            next_context: 1,
            id_owners: [0; RGFX_RESOURCE_ID_SMALL_CHUNKS as usize],
            events: BTreeMap::new(),
            event_names: 0,
            display_context: 0,
            display_queue: 0,
        }
    }

    /// Whether the buffer `seqno` of queue `queue` still runs (`lock` held): not where the queue is gone.
    fn still_runs(&self, queue: u64, seqno: u64) -> bool {
        for c in self.clients.values() {
            for q in &c.queues {
                if q.create.obj_id == queue {
                    return q.completed < seqno;
                }
            }
        }
        false
    }
}

struct DisplayState {
    failed: bool,
    ids: u64,
}

#[derive(Default)]
struct SurfaceState {
    surfaces: BTreeMap<u32, SurfaceBlock>,
    // One entry per outstanding (queue, surface), ordered by the queue's retirement watermark.
    writers: BTreeSet<(u64, u64, u32)>,
    serials: u64,
    locks: u64,
    downloads: u64,
    refused: u32,
    downloads_refused: u32,
    waits_out: u32,
}

impl SurfaceState {
    fn note_write(&mut self, surface: u32, offset: u64, queue: u64, seqno: u64) {
        let Some(b) = self.surfaces.get_mut(&surface) else { return };
        if b.offset != offset {
            return;
        }
        b.written = true;
        if let Some((_, seq)) = b.writes.iter_mut().find(|(q, _)| *q == queue) {
            if *seq >= seqno {
                return;
            }
            self.writers.remove(&(queue, *seq, surface));
            *seq = seqno;
        } else {
            b.writes.push((queue, seqno));
        }
        self.writers.insert((queue, seqno, surface));
    }

    fn retire(&mut self, queue: u64, through: u64) {
        let range = (queue, 0, 0)..=(queue, through, u32::MAX);
        while let Some(&key @ (_, seq, surface)) = self.writers.range(range.clone()).next() {
            self.writers.remove(&key);
            if let Some(b) = self.surfaces.get_mut(&surface) {
                b.writes.retain(|&w| w != (queue, seq));
            }
        }
    }

    fn remove_surface(&mut self, surface: u32) {
        if let Some(b) = self.surfaces.remove(&surface) {
            for (queue, seq) in b.writes {
                self.writers.remove(&(queue, seq, surface));
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PresentReply {
    Copied,
    Shown,
    Rejected,
}

#[derive(Default)]
struct PresentState {
    replies: BTreeMap<u64, Option<PresentReply>>,
    present_ids: u32,
    presents: BTreeMap<u64, (u32, u64)>,
    shown_surface: u32,
    shown_seqno: u64,
    shown_block: u64,
    blank_seqno: Option<u64>,
    presents_refused: u32,
}

impl PresentState {
    // Older presents may still be waiting for their final answer after a newer copy.
    // Releasing one of those blocks must never blank the newer frame.
    fn release_target(&self) -> (u32, u64) {
        match self.presents.last_key_value() {
            Some((&seqno, &target)) if seqno > self.shown_seqno => target,
            _ => (self.shown_surface, self.shown_block),
        }
    }

    fn note_shown(&mut self, seqno: u64, surface: u32, block: u64) {
        if seqno >= self.shown_seqno {
            self.shown_seqno = seqno;
            self.shown_surface = surface;
            self.shown_block = block;
        }
    }
}

type SizeDescKey = [u8; SIZEOF_RgfxTextureDescriptor];
type SizeAnsBytes = [u8; SIZEOF_RgfxSizeAndAlign];

/// Two-generation texture size-and-align cache. `HashMap` hashes the full 48-byte binary descriptor in 8-byte
/// blocks (including any embedded zeros) rather than byte-by-byte FNV-1a.
#[derive(Default)]
struct SizeCache {
    cur: HashMap<SizeDescKey, SizeAnsBytes>,
    prev: HashMap<SizeDescKey, SizeAnsBytes>,
}

impl SizeCache {
    /// Keep both generations' buckets across rotations (`size_cache_lock` held).
    fn rotate(&mut self) {
        std::mem::swap(&mut self.cur, &mut self.prev);
        self.cur.clear();
    }
}

#[derive(Default)]
struct IrqState {
    raised: u64,
    sleeping: bool,
}

/// The GPU host: holds the graphics device, serves guest clients over `gpulink`, and forwards presented surfaces to
/// `DisplayOut`.
pub struct Host {
    kms_transfers: AtomicU32,
    config: HostConfig,
    say: fn(&str),
    batch_features: u64,
    deadline_submit: bool,
    started: OnceLock<Started>,

    irq_lock: Mutex<IrqState>,
    irq_changed: Condvar,
    stop_service: AtomicBool,
    #[cfg(test)]
    service: Mutex<Option<std::thread::JoinHandle<()>>>,

    post_lock: Mutex<PostState>,
    trace_lock: Mutex<TraceState>,

    blocks_lock: Mutex<FreeBlocks>,
    lock: Mutex<HostState>,
    queues_changed: Condvar,
    events_changed: Condvar,

    display_lock: Mutex<DisplayState>,
    display_complete: AtomicU64,
    display_consumed: AtomicU64,

    surface_lock: Mutex<SurfaceState>,
    surface_changed: Condvar,

    presents_not_drawn: AtomicU64,
    frame_hint: FrameHint,
    present_lock: Mutex<PresentState>,
    copy_changed: Condvar,

    size_cache_lock: Mutex<SizeCache>,
    perf: GpuPerf,
    pipelines_refused: AtomicU32,
}

/// Whether `RGFX_CMD_TEXTURE_FROM_IOSURFACE` needs a host-side CPU wait for pending cross-context GPU writers.
/// When `RGFX_FEATURE_SURFACE_ORDER` is negotiated, every command buffer emits `RGFX_OP_SURFACE_ORDER` GPU timeline
/// waits for all cross-queue RAW/WAR/WAW IOSurface hazards, so the CPU wait is skipped. Otherwise, wait for any
/// usage that may sample the IOSurface (`MTLTextureUsageUnknown == 0` or `MTLTextureUsageShaderRead` set).
fn surface_texture_needs_cpu_writer_wait(taken_features: u64, usage: u32) -> bool {
    const K_SHADER_READ: u32 = 1;
    (taken_features & RGFX_FEATURE_SURFACE_ORDER) == 0 && (usage == 0 || (usage & K_SHADER_READ) != 0)
}

impl Host {
    pub fn new(config: HostConfig, say_fn: fn(&str)) -> Arc<Self> {
        let batch_features = if config.batch { kRgfxKextFeatureSubmitBatch | kRgfxKextFeatureQueuePublish } else { 0 };
        Arc::new(Self {
            config,
            say: say_fn,
            batch_features,
            kms_transfers: AtomicU32::new(0),
            deadline_submit: std::env::var_os("IKERNEL_GPU_DEADLINE_SUBMIT").as_deref() != Some("0".as_ref()),
            started: OnceLock::new(),
            irq_lock: Mutex::default(),
            irq_changed: Condvar::new(),
            stop_service: AtomicBool::new(false),
            #[cfg(test)]
            service: Mutex::new(None),
            post_lock: Mutex::new(PostState { produced: 0, seqno: 0 }),
            trace_lock: Mutex::new(TraceState::default()),
            blocks_lock: Mutex::new(FreeBlocks::default()),
            lock: Mutex::new(HostState::new()),
            queues_changed: Condvar::new(),
            events_changed: Condvar::new(),
            display_lock: Mutex::new(DisplayState { failed: false, ids: 1 }),
            display_complete: AtomicU64::new(0),
            display_consumed: AtomicU64::new(0),
            surface_lock: Mutex::new(SurfaceState::default()),
            surface_changed: Condvar::new(),
            presents_not_drawn: AtomicU64::new(0),
            frame_hint: FrameHint::new(say_fn),
            present_lock: Mutex::new(PresentState::default()),
            copy_changed: Condvar::new(),
            size_cache_lock: Mutex::new(SizeCache::default()),
            perf: GpuPerf::new(),
            pipelines_refused: AtomicU32::new(0),
        })
    }

    fn say(&self, msg: &str) {
        (self.say)(msg);
    }

    fn verbose(&self, msg: &str) {
        if self.config.verbose {
            (self.say)(msg);
        }
    }

    fn started(&self) -> &Started {
        self.started.get().expect("Host::start has not succeeded")
    }

    /// Starts the graphics device (`libreims_vgpu.so`), allocates optional surface RAM, finds the region memfd, and
    /// spawns the interrupt service thread.
    pub fn start(self: &Arc<Self>, display: Option<Arc<DisplayOut>>, surface_ram_bytes: u64) -> bool {
        let (ram_fd, ram_size, ram_addr) = self.alloc_surface_ram(surface_ram_bytes);
        let ram_range =
            RvgMemoryRange { physical_address: K_SURFACE_RAM_BASE, physical_length: ram_size, host_address: ram_addr };
        let ram_map = RvgMemoryMap { ranges: &ram_range, range_count: 1 };

        let rvg = match rvg::get() {
            Ok(r) => r,
            Err(e) => {
                self.say(&format!("no graphics device ({e})"));
                return false;
            }
        };
        #[cfg(target_os = "android")]
        if !configure_reims(
            rvg,
            display.as_ref().map_or(0, |d| d.startup_refresh_mhz()),
            display.as_ref().map_or(0, |d| d.direct_hdr_caps()),
            &self.kms_transfers,
        ) {
            self.say(
                "no graphics device: rebuild libreims_vgpu.so with the OneiOS Android screen and control-ring patches",
            );
            return false;
        }
        let cb = RvgGraphicsCallbacks {
            ctx: Arc::as_ptr(self) as *mut c_void,
            raise_interrupt: Some(Self::raise_trampoline),
            ..Default::default()
        };
        let mut window = RvgWindowConfig::default();
        let mut config =
            RvgGraphicsDeviceConfig { callbacks: &cb, guest_arch: RVG_GUEST_ARCH_ARM64, ..Default::default() };
        if let Some(ref d) = display {
            window.mode_width = d.width() as u16;
            window.mode_height = d.height() as u16;
            if let Some(set_win) = rvg.android_set_native_window {
                unsafe { set_win(d.window()) };
            }
            config.window = &window;
        }
        if ram_size != 0 {
            config.memory_map = &ram_map;
        }
        let mut device: *mut RvgGraphicsDevice = std::ptr::null_mut();
        let status = unsafe { (rvg.graphics_device_create)(&config, &mut device) };
        if status != RVG_OK || device.is_null() {
            self.say(&format!("no graphics device (status {status})"));
            return false;
        }
        let mut size: u64 = 0;
        let region = unsafe { (rvg.graphics_device_region)(device, &mut size) } as *mut u8;
        let dev: Box<dyn DeviceOps> = Box::new(RvgDevice { device, rvg });
        self.finish_start(dev, region, size, None, display, ram_fd, ram_size)
    }

    fn alloc_surface_ram(&self, surface_ram_bytes: u64) -> (RawFd, u64, *mut c_void) {
        if surface_ram_bytes == 0 {
            return (-1, 0, std::ptr::null_mut());
        }
        unsafe {
            let name = CString::new("idroid-surfaces").unwrap();
            let fd = libc::syscall(libc::SYS_memfd_create, name.as_ptr(), libc::MFD_CLOEXEC as c_uint) as RawFd;
            let mut at = libc::MAP_FAILED;
            if fd >= 0 && libc::ftruncate(fd, surface_ram_bytes as libc::off_t) == 0 {
                at = libc::mmap(
                    std::ptr::null_mut(),
                    surface_ram_bytes as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_NORESERVE,
                    fd,
                    0,
                );
            }
            if at == libc::MAP_FAILED {
                self.say(&format!(
                    "no surface RAM of {} MiB ({}): surfaces are copied",
                    surface_ram_bytes >> 20,
                    std::io::Error::last_os_error()
                ));
                if fd >= 0 {
                    libc::close(fd);
                }
                (-1, 0, std::ptr::null_mut())
            } else {
                (fd, surface_ram_bytes, at)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_start(
        self: &Arc<Self>,
        device: Box<dyn DeviceOps>,
        region: *mut u8,
        size: u64,
        explicit_region_fd: Option<RawFd>,
        display: Option<Arc<DisplayOut>>,
        ram_fd: RawFd,
        ram_size: u64,
    ) -> bool {
        if device.mmio_read(RGFX_REG_MAGIC) != RGFX_MAGIC || device.mmio_read(RGFX_REG_VERSION) != RGFX_VERSION {
            self.say(&format!("not the device, or not wire version {RGFX_VERSION}"));
            return false;
        }
        let reg_size = ((device.mmio_read(RGFX_REG_REGION_SIZE_HI) as u64) << 32)
            | device.mmio_read(RGFX_REG_REGION_SIZE_LO) as u64;
        if region.is_null() || reg_size != size || size <= RGFX_CONTEXT_ALLOCATIONS_OFFSET + RGFX_CURSOR_SPAN {
            self.say(&format!("a region of {size} bytes, the register says {reg_size}"));
            return false;
        }
        let features =
            ((device.mmio_read(RGFX_REG_FEATURES_HI) as u64) << 32) | device.mmio_read(RGFX_REG_FEATURES_LO) as u64;
        let features_ext = device.mmio_read(RGFX_REG_FEATURES_EXT);
        device.mmio_write_taking(RGFX_REG_STATUS, RGFX_STATUS_RESET);
        // Features from bit 3 this driver and guest bundle carry out (RgfxFeatures.hpp).
        let wanted = features & K_HOST_DRIVER_FEATURES;
        device.mmio_write_taking(RGFX_REG_DRIVER_FEATURES_LO, wanted as u32);
        device.mmio_write_taking(RGFX_REG_DRIVER_FEATURES_HI, (wanted >> 32) as u32);

        let produced = unsafe { load64(region.add(RGFX_CONTROL_SUBMIT_OFFSET as usize + K_PRODUCER)) };
        let consumed = unsafe { load64(region.add(RGFX_CONTROL_COMPLETE_OFFSET as usize + K_CONSUMER)) };
        self.post_lock.lock().unwrap_or_else(|e| e.into_inner()).produced = produced;

        device.mmio_write_taking(RGFX_REG_STATUS, RGFX_STATUS_DRIVER_READY);
        if device.mmio_read(RGFX_REG_STATUS) != RGFX_STATUS_DRIVER_READY {
            self.say("the device did not take DRIVER_READY");
            return false;
        }
        let taken = ((device.mmio_read(RGFX_REG_DRIVER_FEATURES_HI) as u64) << 32)
            | device.mmio_read(RGFX_REG_DRIVER_FEATURES_LO) as u64;

        unsafe {
            store32(region.add(RGFX_CONTROL_COMPLETE_OFFSET as usize + K_ARMED), 1);
        }
        std::sync::atomic::fence(Ordering::SeqCst);

        let region_fd = match explicit_region_fd {
            Some(fd) => fd,
            None => Self::find_region_file(region, size),
        };
        if region_fd < 0 {
            self.say("the region's file is not among this process's");
            return false;
        }

        let surfaces_in_place = ram_size != 0
            && (features & RGFX_FEATURE_SURFACE_PAGES) != 0
            && (features & RGFX_FEATURE_SURFACE_CACHE) != 0;

        let started = Started {
            device,
            region: region as usize,
            size,
            region_fd,
            features,
            taken,
            features_ext,
            ram_fd,
            ram_size,
            surfaces_in_place,
            display_out: display,
        };
        if self.started.set(started).is_err() {
            return false;
        }

        let end = (size - RGFX_CURSOR_SPAN) & !(K_PAGE - 1);
        {
            let mut blocks = self.blocks_lock.lock().unwrap_or_else(|e| e.into_inner());
            blocks.free.insert(RGFX_CONTEXT_ALLOCATIONS_OFFSET, end - RGFX_CONTEXT_ALLOCATIONS_OFFSET);
        }

        self.perf.init();
        let this = Arc::clone(self);
        let _service = std::thread::Builder::new()
            .name("gpu-service".into())
            .spawn(move || this.service_loop(consumed))
            .expect("gpu service thread");
        #[cfg(test)]
        {
            *self.service.lock().unwrap() = Some(_service);
        }

        let info_slice =
            unsafe { std::slice::from_raw_parts(region.add(RGFX_DEVICE_INFO_OFFSET as usize), SIZEOF_RgfxDeviceInfo) };
        let info_version = get32(info_slice, RgfxDeviceInfo_version);
        let max_buffer_length = if info_version == RGFX_DEVICE_INFO_VERSION {
            let sizes_bytes = bytes(info_slice, RgfxDeviceInfo_sizes);
            let off = (RGFX_DEVICE_INFO_MAX_BUFFER_LENGTH as usize) * 8;
            u64::from_le_bytes(sizes_bytes[off..off + 8].try_into().unwrap())
        } else {
            0
        };
        let min_linear_align = if info_version == RGFX_DEVICE_INFO_VERSION {
            get(info_slice, RgfxDeviceInfo_min_linear_alignment_bgra8)
        } else {
            0
        };
        {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            st.context_units = rgfx_context_units_for(max_buffer_length);
        }

        self.say(&format!(
            "wire {RGFX_VERSION}, region {} MiB, features {features:#x} ext {features_ext:#x}, taken {taken:#x}, \
             device info version {info_version}",
            size >> 20
        ));
        self.say(&format!(
            "surfaces: {} (surface RAM {} MiB, linear textures' rows aligned to {min_linear_align} bytes)",
            if surfaces_in_place { "in place, cached" } else { "copied" },
            ram_size >> 20
        ));
        self.perf.apply_placement();
        true
    }

    /// The region's file: the library maps a memfd of its own and hands out the mapping alone, so it is found among
    /// this process's files by the mapping's inode.
    fn find_region_file(region: *mut u8, size: u64) -> RawFd {
        let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else { return -1 };
        let target_lo = region as usize as u64;
        let mut inode: u64 = 0;
        for line in maps.lines() {
            let mut parts = line.split_whitespace();
            let Some(range) = parts.next() else { continue };
            let Some(_perms) = parts.next() else { continue };
            let Some(off_s) = parts.next() else { continue };
            let Some(_dev) = parts.next() else { continue };
            let Some(ino_s) = parts.next() else { continue };
            let Some((lo_s, _hi_s)) = range.split_once('-') else { continue };
            let Ok(lo) = u64::from_str_radix(lo_s, 16) else { continue };
            let Ok(off) = u64::from_str_radix(off_s, 16) else { continue };
            let Ok(ino) = ino_s.parse::<u64>() else { continue };
            if lo == target_lo && off == 0 {
                inode = ino;
                break;
            }
        }
        if inode == 0 {
            return -1;
        }
        let Ok(dir) = std::fs::read_dir("/proc/self/fd") else { return -1 };
        let mut found: RawFd = -1;
        for e in dir.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            let Ok(fd) = name.parse::<RawFd>() else { continue };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut st) } != 0 {
                continue;
            }
            if (st.st_mode & libc::S_IFMT) == libc::S_IFREG && st.st_ino == inode && (st.st_size as u64) >= size {
                found = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
                break;
            }
        }
        if found < 0 {
            return -1;
        }
        unsafe {
            let probe = libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ,
                libc::MAP_SHARED,
                found,
                RGFX_CONTROL_COMPLETE_OFFSET as libc::off_t,
            );
            if probe == libc::MAP_FAILED {
                libc::close(found);
                return -1;
            }
            let armed_ptr = region.add(RGFX_CONTROL_COMPLETE_OFFSET as usize + K_ARMED);
            let before = load32(armed_ptr);
            store32(armed_ptr, before ^ 1);
            let same = load32((probe as *const u8).add(K_ARMED)) == (before ^ 1);
            store32(armed_ptr, before);
            libc::munmap(probe, 4096);
            if !same {
                libc::close(found);
                return -1;
            }
        }
        found
    }

    unsafe extern "C" fn raise_trampoline(ctx: *mut c_void, vector: u32) {
        if ctx.is_null() {
            return;
        }
        let host = &*(ctx as *const Host);
        host.raise(vector);
    }

    /// Device interrupt callback.
    pub fn raise(&self, vector: u32) {
        if vector != RGFX_CONTROL_VECTOR {
            return;
        }
        let mut irq = self.irq_lock.lock().unwrap_or_else(|e| e.into_inner());
        irq.raised += 1;
        // One service thread. The counter preserves interrupts raised while it is
        // draining the rings, so only the first raise after parking needs a futex wake.
        if std::mem::take(&mut irq.sleeping) {
            self.irq_changed.notify_one();
        }
    }

    // ---- Interrupt service loop ---------------------------------------------------------------------------------

    fn service_loop(self: Arc<Self>, mut consumed: u64) {
        let tid = unsafe { libc::syscall(libc::SYS_gettid) as i32 };
        self.perf.boost_tid(tid, -8, 768, true);
        self.perf.apply_placement();

        let data = RGFX_CONTROL_RING_DATA_SIZE;
        let mut serviced: u64 = 0;
        let mut posted_scratch: Vec<u8> = Vec::new();
        let s = self.started();

        loop {
            {
                let mut irq = self.irq_lock.lock().unwrap_or_else(|e| e.into_inner());
                while irq.raised == serviced && !self.stop_service.load(Ordering::Acquire) {
                    irq.sleeping = true;
                    irq = self.irq_changed.wait(irq).unwrap_or_else(|e| e.into_inner());
                }
                if self.stop_service.load(Ordering::Acquire) {
                    return;
                }
                serviced = irq.raised;
            }
            loop {
                let produced = unsafe { load64(s.ring0_complete().add(K_PRODUCER)) };
                while consumed != produced {
                    let off = (consumed % data) as usize;
                    let rec = unsafe { s.ring0_complete().add(RGFX_RING_HEADER_SIZE as usize + off) };
                    let mut words = [0u8; 8];
                    unsafe { std::ptr::copy_nonoverlapping(rec, words.as_mut_ptr(), 8) };
                    let h_type = u32::from_le_bytes(words[0..4].try_into().unwrap());
                    let h_size = u32::from_le_bytes(words[4..8].try_into().unwrap());
                    if h_size < 8 || h_size % 8 != 0 || (h_size as u64) > data - (consumed % data) {
                        self.say(&format!(
                            "a broken record on the control completion ring (type {h_type}, size {h_size})"
                        ));
                        std::process::abort();
                    }
                    // Copy before advancing the ring. Present notices and ordinary completions fit
                    // on the stack. Padding can span the rest of the ring and has no payload.
                    let mut small = [0u8; SIZEOF_RgfxComplete];
                    let mut large = Vec::new();
                    let len = if h_type == RGFX_MSG_PAD { 0 } else { h_size as usize };
                    let bytes = if len <= small.len() {
                        &mut small[..len]
                    } else {
                        large.resize(len, 0);
                        large.as_mut_slice()
                    };
                    unsafe { std::ptr::copy_nonoverlapping(rec, bytes.as_mut_ptr(), len) };
                    consumed += h_size as u64;
                    unsafe { store64(s.ring0_complete().add(K_CONSUMER), consumed) };
                    if h_type == RGFX_MSG_PAD || (h_size as usize) < SIZEOF_RgfxMsgHeader {
                        continue;
                    }
                    let seqno = get(bytes, RgfxMsgHeader_seqno);
                    if h_type == K_PRESENT_COPIED {
                        let mut p = self.present_lock.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(&(surface, block)) = p.presents.get(&seqno) {
                            p.note_shown(seqno, surface, block);
                        }
                        if let Some(reply) = p.replies.get_mut(&seqno) {
                            *reply = Some(PresentReply::Copied);
                            self.copy_changed.notify_all();
                        }
                        continue;
                    }
                    if h_type == RGFX_EVT_COMPLETE && self.present_answered(seqno, status_of(bytes)) {
                        continue;
                    }
                    let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(w) = st.waiters.get_mut(&seqno) {
                        if w.type_ == h_type {
                            if len <= small.len() {
                                w.reply.clear();
                                w.reply.extend_from_slice(&small[..len]);
                            } else {
                                w.reply = large;
                            }
                            w.done = true;
                            w.ready.notify_one();
                        }
                    }
                }
                s.arm_control();
                if unsafe { load64(s.ring0_complete().add(K_PRODUCER)) } == consumed {
                    break;
                }
            }
            self.take_display_ring();
            {
                let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut completed = false;
                for c in st.clients.values_mut() {
                    let mut client_woke = false;
                    for qi in 0..c.queues.len() {
                        if self.config.verbose {
                            self.note_posted_idx(c, qi, &mut posted_scratch);
                        }
                        let complete = unsafe { s.region().add(c.queues[qi].create.complete_offset as usize) };
                        let producer = unsafe { load64(complete.add(K_PRODUCER)) };
                        if producer == c.queues[qi].last_producer {
                            continue;
                        }
                        completed |= self.note_completed_idx(c, qi, complete, producer);
                        c.queues[qi].last_producer = producer;
                        if producer != unsafe { load64(complete.add(K_CONSUMER)) } {
                            c.wakes += 1;
                            client_woke = true;
                        }
                    }
                    if client_woke && c.completion_waiters != 0 {
                        c.shared.wakes_changed.notify_all();
                    }
                }
                if completed && st.writer_waiters != 0 {
                    self.queues_changed.notify_all();
                }
            }
        }
    }

    fn take_display_ring(&self) {
        let at = self.display_complete.load(Ordering::Acquire);
        if at == 0 {
            return;
        }
        let s = self.started();
        let ring = unsafe { s.region().add(at as usize) };
        let mut display_consumed = self.display_consumed.load(Ordering::Relaxed);
        let ring_size = K_DISPLAY_RING as u64;
        loop {
            let produced = unsafe { load64(ring.add(K_PRODUCER)) };
            while display_consumed != produced {
                let off = (display_consumed % ring_size) as usize;
                let rec = unsafe { ring.add(RGFX_RING_HEADER_SIZE as usize + off) };
                let mut words = [0u8; 8];
                unsafe { std::ptr::copy_nonoverlapping(rec, words.as_mut_ptr(), 8) };
                let w0 = u32::from_le_bytes(words[0..4].try_into().unwrap());
                let w1 = u32::from_le_bytes(words[4..8].try_into().unwrap());
                if w1 < 8 || w1 % 8 != 0 || (w1 as u64) > ring_size - (display_consumed % ring_size) {
                    self.say(&format!("a broken record on the display's ring (type {w0}, size {w1})"));
                    self.display_complete.store(0, Ordering::Release);
                    return;
                }
                let mut sig_obj = 0u64;
                let mut sig_val = 0u64;
                if w0 == RGFX_EVT_EVENT_SIGNALLED && (w1 as usize) >= SIZEOF_RgfxEventSignalled {
                    let mut buf = [0u8; SIZEOF_RgfxEventSignalled];
                    unsafe { std::ptr::copy_nonoverlapping(rec, buf.as_mut_ptr(), buf.len()) };
                    sig_obj = get(&buf, RgfxEventSignalled_obj_id);
                    sig_val = get(&buf, RgfxEventSignalled_value);
                }
                display_consumed += w1 as u64;
                self.display_consumed.store(display_consumed, Ordering::Relaxed);
                unsafe { store64(ring.add(K_CONSUMER), display_consumed) };
                if sig_obj == 0 {
                    continue;
                }
                let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut advanced = false;
                for e in st.events.values_mut() {
                    if e.display_obj == sig_obj && e.value < sig_val {
                        e.value = sig_val;
                        advanced = true;
                    }
                }
                if advanced {
                    self.events_changed.notify_all();
                }
            }
            unsafe { store32(ring.add(K_ARMED), 1) };
            std::sync::atomic::fence(Ordering::SeqCst);
            if unsafe { load64(ring.add(K_PRODUCER)) } == display_consumed {
                break;
            }
        }
    }

    // ---- Control ring posting -----------------------------------------------------------------------------------

    /// Publishes pending control records before waiting, so the consumer can advance with no host lock held.
    fn publish_posts(&self, posting: &PostState) {
        let s = self.started();
        unsafe { store64(s.ring0_submit().add(K_PRODUCER), posting.produced) };
        std::sync::atomic::fence(Ordering::SeqCst);
        if unsafe { load32(s.ring0_submit().add(K_CONSUMER_IDLE)) } == RGFX_CONSUMER_ASLEEP {
            s.write_reg(RGFX_REG_DOORBELL, RGFX_CONTROL_RING_ID);
        }
    }

    fn post_room<'a>(&'a self, mut posting: MutexGuard<'a, PostState>, size: u64) -> (MutexGuard<'a, PostState>, u64) {
        let ring = self.started().ring0_submit();
        let data = RGFX_CONTROL_RING_DATA_SIZE;
        loop {
            let consumed = unsafe { load64(ring.add(K_CONSUMER)) };
            let left = data - (posting.produced % data);
            let pad = if left < size { left } else { 0 };
            if data - posting.produced.wrapping_sub(consumed) >= pad + size {
                return (posting, pad);
            }
            // Keep the marker armed until every blocked writer has returned from its futex.
            let waiting = unsafe { &*ring.add(K_PRODUCER_WAITING).cast::<AtomicU32>() };
            waiting.fetch_add(K_FUTEX_ROOM_WAITING, Ordering::SeqCst);
            self.publish_posts(&posting);
            drop(posting);
            // The atomic compare in FUTEX_WAIT closes the race with progress before we block.
            // Reims wakes all waiters directly on advance, independently of completion delivery.
            unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    ring.add(K_CONSUMER).cast::<u32>(),
                    libc::FUTEX_WAIT,
                    consumed as u32,
                    std::ptr::null::<libc::timespec>(),
                );
            }
            waiting.fetch_sub(K_FUTEX_ROOM_WAITING, Ordering::SeqCst);
            posting = self.post_lock.lock().unwrap_or_else(|e| e.into_inner());
        }
    }

    fn post_with<G: FnMut() -> bool>(
        &self,
        mut msg: Vec<u8>,
        reply_type: u32,
        mut reply_out: Option<&mut Vec<u8>>,
        out_seqno: Option<&mut u64>,
        mut gone: G,
    ) -> i32 {
        let s = self.started();
        let data = RGFX_CONTROL_RING_DATA_SIZE;
        let seqno;
        let ready = (reply_type != 0).then(|| Arc::new(Condvar::new()));
        {
            let posting = self.post_lock.lock().unwrap_or_else(|e| e.into_inner());
            let h_type = get32(&msg, RgfxMsgHeader_type);
            let len = msg.len();
            let (mut posting, pad) = self.post_room(posting, len as u64);
            posting.seqno += 1;
            seqno = posting.seqno;
            set(&mut msg, RgfxMsgHeader_size, len as u64);
            set(&mut msg, RgfxMsgHeader_seqno, seqno);
            if pad != 0 {
                let mut words = [0u8; 8];
                words[0..4].copy_from_slice(&RGFX_MSG_PAD.to_le_bytes());
                words[4..8].copy_from_slice(&(pad as u32).to_le_bytes());
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        words.as_ptr(),
                        s.ring0_submit().add(RGFX_RING_HEADER_SIZE as usize + (posting.produced % data) as usize),
                        8,
                    );
                }
                posting.produced += pad;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    msg.as_ptr(),
                    s.ring0_submit().add(RGFX_RING_HEADER_SIZE as usize + (posting.produced % data) as usize),
                    len,
                );
            }
            posting.produced += len as u64;
            if let Some(ready) = &ready {
                // The ring owns its copy. Reuse small request storage for the matching reply, but
                // don't retain large library chunks while waiting for a compile.
                msg.clear();
                if msg.capacity() > 256 {
                    msg = Vec::new();
                }
                let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                st.waiters.insert(
                    seqno,
                    Waiter { ready: Arc::clone(ready), type_: reply_type, reply: msg, done: false, sent_type: h_type },
                );
            }
            self.publish_posts(&posting);
        }
        if let Some(o) = out_seqno {
            *o = seqno;
        }
        let Some(ready) = ready else { return K_IO_RETURN_SUCCESS };
        let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut r = K_IO_RETURN_SUCCESS;
        while !st.waiters.get(&seqno).is_some_and(|w| w.done) {
            let (guard, _) = ready.wait_timeout(st, Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner());
            st = guard;
            if st.waiters.get(&seqno).is_some_and(|w| w.done) {
                break;
            }
            drop(st); // (the caller's question may post)
            let is_gone = gone();
            st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            if is_gone && !st.waiters.get(&seqno).is_some_and(|w| w.done) {
                r = K_IO_RETURN_ABORTED;
                break;
            }
        }
        if let Some(w) = st.waiters.remove(&seqno) {
            if r == K_IO_RETURN_SUCCESS {
                if let Some(ref mut out) = reply_out {
                    **out = w.reply;
                }
            }
        }
        r
    }

    fn post_fire(&self, msg: Vec<u8>) -> i32 {
        self.post_with(msg, 0, None, None, || false)
    }

    fn post_wait(&self, msg: Vec<u8>, reply_type: u32, reply: &mut Vec<u8>) -> i32 {
        self.post_with(msg, reply_type, Some(reply), None, || false)
    }

    /// Posts `count` consecutive messages with type and size set and no control waiter.
    /// Return the last sequence for present tracking. Publish once per batch when
    /// there is room and release the lock when the ring fills.
    fn post_run(&self, mut messages: &[u8], count: u32) -> u64 {
        let s = self.started();
        let data = RGFX_CONTROL_RING_DATA_SIZE;
        let mut posting = self.post_lock.lock().unwrap_or_else(|e| e.into_inner());
        for _ in 0..count {
            let h_type = get32(messages, RgfxMsgHeader_type);
            let h_size = get32(messages, RgfxMsgHeader_size) as usize;
            let pad;
            (posting, pad) = self.post_room(posting, h_size as u64);
            posting.seqno += 1;
            let seqno = posting.seqno;
            if pad != 0 {
                let mut words = [0u8; 8];
                words[0..4].copy_from_slice(&RGFX_MSG_PAD.to_le_bytes());
                words[4..8].copy_from_slice(&(pad as u32).to_le_bytes());
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        words.as_ptr(),
                        s.ring0_submit().add(RGFX_RING_HEADER_SIZE as usize + (posting.produced % data) as usize),
                        8,
                    );
                }
                posting.produced += pad;
            }
            unsafe {
                let at = s.ring0_submit().add(RGFX_RING_HEADER_SIZE as usize + (posting.produced % data) as usize);
                let mut hdr = [0u8; SIZEOF_RgfxMsgHeader];
                set(&mut hdr, RgfxMsgHeader_type, h_type as u64);
                set(&mut hdr, RgfxMsgHeader_size, h_size as u64);
                set(&mut hdr, RgfxMsgHeader_seqno, seqno);
                std::ptr::copy_nonoverlapping(hdr.as_ptr(), at, SIZEOF_RgfxMsgHeader);
                let payload = &messages[SIZEOF_RgfxMsgHeader..h_size];
                std::ptr::copy_nonoverlapping(payload.as_ptr(), at.add(SIZEOF_RgfxMsgHeader), payload.len());
            }
            posting.produced += h_size as u64;
            messages = &messages[h_size..];
        }
        self.publish_posts(&posting);
        posting.seqno
    }

    // ---- Size cache ---------------------------------------------------------------------------------------------

    fn lookup_size_cache(&self, key: &SizeDescKey) -> Option<SizeAnsBytes> {
        let mut sc = self.size_cache_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&v) = sc.cur.get(key) {
            return Some(v);
        }
        // Detach before rotating: the old generation may be cleared beneath this hit.
        let (k, v) = sc.prev.remove_entry(key)?;
        if sc.cur.len() >= K_SIZE_CACHE_GEN_MAX {
            sc.rotate();
        }
        sc.cur.insert(k, v);
        Some(v)
    }

    fn store_size_cache(&self, key: SizeDescKey, val: SizeAnsBytes) {
        let mut sc = self.size_cache_lock.lock().unwrap_or_else(|e| e.into_inner());
        if sc.cur.len() >= K_SIZE_CACHE_GEN_MAX {
            // A concurrent answer for an existing key must not age out the previous generation.
            if sc.cur.contains_key(&key) {
                return;
            }
            sc.rotate();
        }
        sc.cur.entry(key).or_insert(val);
    }

    // ---- Serving a connection -----------------------------------------------------------------------------------

    /// One connection, to its end. Closes `fd` on return.
    pub fn serve(&self, fd: RawFd) {
        let mut client: Option<Arc<ClientShared>> = None;
        let mut thread_boosted = false;
        let mut packet = vec![0u8; gpulink::REQUEST_SIZE + gpulink::STRUCT_MAX];
        let mut struct_out = Vec::new();
        let s = self.started();
        let boost_for_client = |c: &ClientShared| {
            let (nice, uclamp, pin) = client_thread_profile(c.compositor, c.draws_poster, &c.name);
            if nice != 0 || uclamp != 0 || pin {
                let tid = unsafe { libc::syscall(libc::SYS_gettid) as i32 };
                self.perf.boost_tid(tid, nice, uclamp, pin);
            }
        };

        loop {
            let n = loop {
                let n = unsafe { libc::recv(fd, packet.as_mut_ptr() as *mut c_void, packet.len(), 0) };
                if n < 0 && scanout::errno() == libc::EINTR {
                    continue;
                }
                break n;
            };
            if n <= 0 {
                break;
            }
            let n = n as usize;
            let Some(rq) = gpulink::Request::decode(&packet[..n]) else { break };
            if rq.magic != gpulink::MAGIC
                || rq.scalars_in as usize > gpulink::SCALARS
                || rq.scalars_out as usize > gpulink::SCALARS
                || gpulink::REQUEST_SIZE + rq.struct_in_size as usize != n
            {
                break;
            }
            let mut rp = gpulink::Reply::default();
            struct_out.clear();
            let mut pass_fd: RawFd = -1;
            let struct_in = &packet[gpulink::REQUEST_SIZE..n];

            match rq.op {
                gpulink::HELLO => {
                    let r = Record {
                        magic: K_RECORD_MAGIC,
                        wire_version: RGFX_VERSION,
                        region_size: s.size,
                        features: s.features,
                        taken: s.taken,
                        features_ext: s.features_ext,
                        device_info_size: SIZEOF_RgfxDeviceInfo as u32,
                        video_caps_size: SIZEOF_RgfxVideoCaps as u32,
                        reserved: 0,
                    };
                    struct_out.extend_from_slice(&r.encode());
                    let info_caps = unsafe {
                        std::slice::from_raw_parts(
                            s.region().add(RGFX_DEVICE_INFO_OFFSET as usize),
                            SIZEOF_RgfxDeviceInfo + SIZEOF_RgfxVideoCaps,
                        )
                    };
                    struct_out.extend_from_slice(info_caps);
                }
                gpulink::OPEN => {
                    if client.is_some() {
                        rp.result = K_IO_RETURN_BAD_ARGUMENT;
                    } else {
                        let c = self.new_client(fd);
                        if !thread_boosted {
                            boost_for_client(&c);
                            thread_boosted = true;
                        }
                        rp.client = c.id;
                        rp.key = c.key;
                        pass_fd = s.region_fd;
                        client = Some(c);
                    }
                }
                gpulink::ATTACH => {
                    if client.is_some() {
                        rp.result = K_IO_RETURN_NOT_OPEN;
                    } else if let Some(c) = self.attach(rq.client, rq.key) {
                        if !thread_boosted {
                            boost_for_client(&c);
                            thread_boosted = true;
                        }
                        client = Some(c);
                    } else {
                        rp.result = K_IO_RETURN_NOT_OPEN;
                    }
                }
                gpulink::EVENT_PORT => {
                    let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    if s.taken & RGFX_FEATURE_SHARED_EVENT_NAMES == 0 {
                        rp.result = K_IO_RETURN_UNSUPPORTED;
                    } else {
                        rp.scalars_out = 1;
                        st.event_names += 1;
                        let name = st.event_names;
                        rp.out[0] = name;
                        st.events.insert(name, EventPort::default());
                    }
                }
                gpulink::EVENT_UNNAME => {
                    self.event_unname(rq.input[0]);
                }
                gpulink::EVENT_WAIT => {
                    rp.scalars_out = 1;
                    rp.result = self.display_wait(fd, rq.input[0], rq.input[1], rq.input[2], &mut rp.out[0]);
                }
                gpulink::EVENT_SIGNAL => {
                    rp.result = self.display_signal(rq.input[0], rq.input[1]);
                }
                gpulink::PRESENT => {
                    if !thread_boosted {
                        let tid = unsafe { libc::syscall(libc::SYS_gettid) as i32 };
                        self.perf.boost_tid(tid, -8, 768, true);
                        thread_boosted = true;
                    }
                    rp.scalars_out = 1;
                    let since_ns = if rq.scalars_in > 1 { rq.input[1] } else { 0 };
                    let period_ns = if rq.scalars_in > 2 { rq.input[2] } else { 0 };
                    let transfer = match (rq.scalars_in, rq.input[3]) {
                        (4, v @ (2 | 4)) if rq.input[0] != 0 => v as u32 & self.kms_transfers.load(Ordering::Acquire),
                        _ => 0,
                    };
                    rp.result = self.present(fd, rq.input[0] as u32, &mut rp.out[0], since_ns, period_ns, transfer);
                }
                gpulink::SURFACE_RAM => {
                    if !s.surfaces_in_place {
                        rp.result = K_IO_RETURN_UNSUPPORTED;
                    } else {
                        rp.scalars_out = 1;
                        rp.out[0] = s.ram_size;
                        pass_fd = s.ram_fd;
                    }
                }
                gpulink::SURFACE_LOCK => {
                    rp.result = self.surface_lock(fd, rq.input[0] as u32, rq.input[1] != 0);
                }
                gpulink::SURFACE_GONE => {
                    rp.result = self.surface_gone(fd, rq.input[0] as u32);
                }
                gpulink::EVENT_EXPORT | gpulink::EVENT_IMPORT | gpulink::METHOD => {
                    if let Some(ref c) = client {
                        rp.scalars_out = rq.scalars_out;
                        rp.result = self.call(c, fd, &rq, struct_in, &mut rp, &mut struct_out);
                        if rp.result != K_IO_RETURN_SUCCESS {
                            self.verbose(&format!(
                                "client {}: op {} selector {:#x} -> {:#x}",
                                c.id, rq.op, rq.selector, rp.result as u32
                            ));
                        }
                    } else {
                        rp.result = K_IO_RETURN_NOT_OPEN;
                    }
                }
                _ => {
                    rp.result = K_IO_RETURN_UNSUPPORTED;
                }
            }
            rp.struct_out_size = struct_out.len() as u32;
            if !Self::send_packet(fd, &rp, &struct_out, pass_fd) {
                break;
            }
        }
        if let Some(c) = client {
            self.detach(&c);
        }
        unsafe { libc::close(fd) };
    }

    fn send_packet(fd: RawFd, rp: &gpulink::Reply, struct_out: &[u8], pass_fd: RawFd) -> bool {
        let header = rp.encode();
        unsafe {
            let mut iov = [
                libc::iovec { iov_base: header.as_ptr() as *mut c_void, iov_len: header.len() },
                libc::iovec { iov_base: struct_out.as_ptr() as *mut c_void, iov_len: struct_out.len() },
            ];
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = iov.as_mut_ptr();
            msg.msg_iovlen = if struct_out.is_empty() { 1 } else { 2 };
            let mut control = [0u64; 4];
            if pass_fd >= 0 {
                msg.msg_control = control.as_mut_ptr() as *mut c_void;
                msg.msg_controllen = libc::CMSG_SPACE(4) as _;
                let cm = libc::CMSG_FIRSTHDR(&msg);
                (*cm).cmsg_level = libc::SOL_SOCKET;
                (*cm).cmsg_type = libc::SCM_RIGHTS;
                (*cm).cmsg_len = libc::CMSG_LEN(4) as _;
                std::ptr::copy_nonoverlapping(&pass_fd as *const RawFd as *const u8, libc::CMSG_DATA(cm), 4);
            }
            let n = loop {
                let n = libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL);
                if n < 0 && scanout::errno() == libc::EINTR {
                    continue;
                }
                break n;
            };
            n == (gpulink::REPLY_SIZE + struct_out.len()) as isize
        }
    }

    // ---- Clients ------------------------------------------------------------------------------------------------

    fn identify_peer(fd: RawFd) -> (String, bool, bool) {
        let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let ok = unsafe {
            libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut _ as *mut c_void, &mut len) == 0
        };
        if !ok {
            return ("?".to_string(), false, false);
        }
        let comm = std::fs::read_to_string(format!("/proc/{}/comm", cred.pid))
            .ok()
            .and_then(|s| s.lines().next().map(|l| l.to_string()))
            .unwrap_or_else(|| "?".to_string());
        let name = format!("{} {comm}", cred.pid);
        // Linux comm keeps only the first 15 bytes of MercuryPosterExtension (and other *PosterEx* extensions).
        let draws_poster = is_poster_comm(&comm);
        // backboardd can import the poster before its first present or while the panel is blank.
        let compositor = comm == "backboardd";
        (name, draws_poster, compositor)
    }

    fn new_client(&self, peer: RawFd) -> Arc<ClientShared> {
        let (name, draws_poster, compositor) = Self::identify_peer(peer);
        let mut key: u64 = 0;
        unsafe {
            let fd = libc::open(c"/dev/urandom".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            if fd >= 0 {
                let mut buf = [0u8; 8];
                if libc::read(fd, buf.as_mut_ptr() as *mut c_void, 8) == 8 {
                    key = u64::from_ne_bytes(buf);
                }
                libc::close(fd);
            }
        }
        let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        st.client_ids += 1;
        let id = st.client_ids;
        let full_key = key ^ id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let shared = Arc::new(ClientShared {
            id,
            key: full_key,
            name,
            draws_poster,
            compositor,
            closed: AtomicBool::new(false),
            wakes_changed: Condvar::new(),
        });
        let client = Client {
            shared: Arc::clone(&shared),
            connections: 1,
            calls: 0,
            has_context: false,
            context: 0,
            context_created_ns: 0,
            first_unit: 0,
            units: 0,
            blocks: BTreeMap::new(),
            queues: Vec::new(),
            wakes: 0,
            completion_waiters: 0,
            gpu_buffers: 0,
            gpu_ns: 0,
            gpu_longest_ns: 0,
            gpu_first_ns: 0,
            gpu_last_ns: 0,
            lat_ms: [0; 256],
            lat_count: 0,
            lat_sum_ms: 0,
            lat_max_ms: 0,
            lat_run_ns: 0,
            lat_rejected: 0,
            lat_first_ns: 0,
            calls_noted: BTreeMap::new(),
            submits_noted: BTreeMap::new(),
            refusal_cache_hits: 0,
            calls_since: None,
            posted_buffers: 0,
            posted_bytes: 0,
            passes: 0,
            computes: 0,
            blits: 0,
            draws: 0,
            dispatches: 0,
        };
        st.clients.insert(id, client);
        self.verbose(&format!("client {} opened ({})", shared.id, shared.name));
        shared
    }

    fn attach(&self, id: u64, key: u64) -> Option<Arc<ClientShared>> {
        let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let c = st.clients.get_mut(&id)?;
        if c.shared.key != key || c.shared.closed.load(Ordering::Acquire) {
            return None;
        }
        c.connections += 1;
        Some(Arc::clone(&c.shared))
    }

    /// A connection of the client's ended: the client's close, at the first that does, and its end at the last.
    fn detach(&self, c: &Arc<ClientShared>) {
        let mut closer = false;
        {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            if !c.closed.load(Ordering::Acquire) {
                c.closed.store(true, Ordering::Release);
                closer = true;
                c.wakes_changed.notify_all();
                // Wake cancellable calls on disconnect. Ownership transfers still need their device reply.
                for waiter in st.waiters.values() {
                    waiter.ready.notify_one();
                }
                while st.clients.get(&c.id).is_some_and(|cl| cl.calls != 0) {
                    st = c.wakes_changed.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        if closer {
            self.close_context(c);
        }
        let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let erase = if let Some(cl) = st.clients.get_mut(&c.id) {
            cl.connections -= 1;
            cl.connections == 0
        } else {
            false
        };
        if erase {
            self.verbose(&format!("client {} gone ({})", c.id, c.name));
            st.clients.remove(&c.id);
        }
    }

    /// The context's close, as the kext's at a process's end: its queues no longer watched and destroyed, its
    /// `CONTEXT_CLOSE` answered, then its id chunks and blocks free again.
    fn close_context(&self, c: &Arc<ClientShared>) {
        let (queues, blocks, had, context) = {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cl) = st.clients.get_mut(&c.id) else { return };
            let queues = std::mem::take(&mut cl.queues);
            let blocks = std::mem::take(&mut cl.blocks);
            if !queues.is_empty() {
                self.queues_changed.notify_all();
            }
            (queues, blocks, cl.has_context, cl.context)
        };
        if !had {
            return;
        }
        // Reims can wait for the display's source while draining the last context that holds it.
        // Leave shared sources on screen for surviving clients.
        let blank_last_surface = || {
            self.present_none_if(Some("the display surface's last context is closing"), |surface, _| {
                self.surface_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .surfaces
                    .get(&surface)
                    .is_some_and(|b| b.holds.len() == 1 && b.holds.contains_key(&c.id))
            })
        };
        let mut blanked = blank_last_surface();
        for q in &queues {
            self.post_fire(object_destroy(q.create.obj_id));
        }
        let mut close_msg = message(RGFX_CMD_CONTEXT_CLOSE, SIZEOF_RgfxContextClose);
        set(&mut close_msg, RgfxContextClose_context, context as u64);
        let mut reply = Vec::new();
        self.post_with(close_msg, RGFX_EVT_COMPLETE, Some(&mut reply), None, || {
            if !blanked {
                blanked = blank_last_surface();
            }
            false
        });
        let status = status_of(&reply);
        if status != RGFX_STATUS_OK {
            self.say(&format!("context {context}: its close was answered {status}; its blocks stay held"));
            return;
        }
        self.surface_let_go_all(c.id, context);

        // Reims has closed the context and its surfaces. New clients can take its slots and IDs
        // while the detached blocks are still being cleared under the separate block lock.
        {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            rgfx_id_chunks_hand(&mut st.id_owners, c.id, 0);
            if let Some(cl) = st.clients.get_mut(&c.id) {
                cl.has_context = false;
                let (first_unit, units) = (cl.first_unit, cl.units);
                rgfx_context_slots_give(&mut st.slots, first_unit, units);
            }
        }
        let block_count = blocks.len();
        if !blocks.is_empty() {
            let region = self.started().region();
            let mut reclaim = self.blocks_lock.lock().unwrap_or_else(|e| e.into_inner());
            for (offset, bytes) in blocks {
                reclaim.give_block(region, offset, bytes);
            }
        }
        self.verbose(&format!("context {context} closed ({} queues, {block_count} blocks)", queues.len()));
    }

    // ---- Client calls -------------------------------------------------------------------------------------------

    fn destroy_queue_if_tracked(&self, client_id: u64, obj_id: u64) -> bool {
        {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cl) = st.clients.get_mut(&client_id) else { return false };
            let Some(pos) = cl.queues.iter().position(|q| q.create.obj_id == obj_id) else { return false };
            cl.queues.remove(pos);
            self.queues_changed.notify_all();
        }
        self.post_fire(object_destroy(obj_id));
        true
    }

    fn call(
        &self,
        c: &Arc<ClientShared>,
        fd: RawFd,
        rq: &gpulink::Request,
        struct_in: &[u8],
        rp: &mut gpulink::Reply,
        struct_out: &mut Vec<u8>,
    ) -> i32 {
        {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            if c.closed.load(Ordering::Acquire) {
                return K_IO_RETURN_NOT_OPEN;
            }
            let Some(cl) = st.clients.get_mut(&c.id) else { return K_IO_RETURN_NOT_OPEN };
            cl.calls += 1;
        }
        let began = if self.config.verbose { Some(Instant::now()) } else { None };
        let r = self.dispatch(c, fd, rq, struct_in, rp, struct_out);
        let took = began.map_or(0, |b| b.elapsed().as_micros() as u64);
        let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cl) = st.clients.get_mut(&c.id) {
            cl.calls -= 1;
            if cl.calls == 0 && c.closed.load(Ordering::Acquire) {
                c.wakes_changed.notify_all();
            }
            if self.config.verbose {
                Self::note_call(self.say, cl, rq.op, rq.selector, took);
            }
        }
        r
    }

    fn note_call(say_fn: fn(&str), c: &mut Client, op: u32, selector: u32, micros: u64) {
        let now = Instant::now();
        if c.calls_noted.is_empty() {
            c.calls_since = Some(now);
        }
        let entry = c.calls_noted.entry(((op as u64) << 32) | selector as u64).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += micros;
        let since = c.calls_since.unwrap_or(now);
        if now.duration_since(since) < Duration::from_secs(1) {
            return;
        }
        const K_ASLEEP: u64 = ((gpulink::METHOD as u64) << 32) | kRgfxAccelMethodWaitCompletions as u64;
        let mut all = String::new();
        let mut asleep = String::new();
        let mut count = 0u64;
        let mut sum = 0u64;
        for (&key, &(cnt, us)) in &c.calls_noted {
            let text = format!(" {}/{:#x}:{}x{:.1}ms", (key >> 32) as u32, key as u32, cnt, us as f64 / 1e3);
            if key == K_ASLEEP {
                asleep = format!(" asleep for completions:{text}");
                continue;
            }
            all.push_str(&text);
            count += cnt;
            sum += us;
        }
        if !c.submits_noted.is_empty() {
            all.push_str("; submits by type");
            for (&ty, &n) in &c.submits_noted {
                let _ = write!(all, " {ty}:{n}");
            }
            c.submits_noted.clear();
        }
        if c.refusal_cache_hits != 0 {
            let _ = write!(all, "; refusal cache hits {}", c.refusal_cache_hits);
            c.refusal_cache_hits = 0;
        }
        if !all.is_empty() && !asleep.is_empty() {
            all.push(';');
        }
        all.push_str(&asleep);
        say_fn(&format!(
            "calls: {}: {} in {:.2} s, {:.1} ms here;{}",
            c.shared.name,
            count,
            now.duration_since(since).as_secs_f64(),
            sum as f64 / 1e3,
            all
        ));
        c.calls_noted.clear();
    }

    fn dispatch(
        &self,
        c: &Arc<ClientShared>,
        fd: RawFd,
        rq: &gpulink::Request,
        struct_in: &[u8],
        rp: &mut gpulink::Reply,
        struct_out: &mut Vec<u8>,
    ) -> i32 {
        let s = self.started();
        let inp = &rq.input;
        let n_in = rq.scalars_in;
        let n_out = rq.scalars_out;
        let word = (s.features & 7) | (s.taken & !7u64);
        let gone = || peer_gone(fd) || c.closed.load(Ordering::Acquire);

        if rq.op != gpulink::METHOD {
            return self.event_call(c, rq, rp, gone);
        }

        #[allow(non_upper_case_globals)]
        match rq.selector {
            kRgfxAccelMethodFeatures => {
                if n_in != 0 || n_out != 3 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                rp.out[0] = word;
                rp.out[1] = kRgfxKextFeatureZeroedBlocks
                    | kRgfxKextFeatureContextSpan
                    | self.batch_features
                    | if s.taken & RGFX_FEATURE_SHARED_EVENT_NAMES != 0 { kRgfxKextFeatureSharedEvents } else { 0 };
                rp.out[2] = kRgfxSelectorMap;
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodDeviceInfo => {
                let all = (SIZEOF_RgfxDeviceInfo + SIZEOF_RgfxVideoCaps) as u64;
                if n_in != 0
                    || rq.struct_in_size != 0
                    || (rq.struct_out_max != SIZEOF_RgfxDeviceInfo as u64 && rq.struct_out_max != all)
                {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let info = unsafe {
                    std::slice::from_raw_parts(
                        s.region().add(RGFX_DEVICE_INFO_OFFSET as usize),
                        rq.struct_out_max as usize,
                    )
                };
                struct_out.clear();
                struct_out.extend_from_slice(info);
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodOpenContext => {
                let span_asked = n_out == 6;
                if n_in != 0 || (n_out != 5 && !span_asked) {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                let context_units = st.context_units;
                let has_context = st.clients.get(&c.id).is_some_and(|cl| cl.has_context);
                if !has_context {
                    let want = if span_asked { context_units } else { kRgfxContextOldSpanUnits };
                    let Some(first) = rgfx_context_slots_take(&mut st.slots, want, true) else {
                        self.say(&format!(
                            "every context slot is held ({} of {kRgfxContextUnits} units free, {want} asked)",
                            st.slots.free_units
                        ));
                        return K_IO_RETURN_NO_RESOURCES;
                    };
                    let ctx = st.next_context;
                    st.next_context = if ctx + 1 < K_CONTEXT_NUMBER_LIMIT { ctx + 1 } else { 1 };
                    let Some(cl) = st.clients.get_mut(&c.id) else {
                        rgfx_context_slots_give(&mut st.slots, first, want);
                        return K_IO_RETURN_NOT_OPEN;
                    };
                    cl.first_unit = first;
                    cl.units = want;
                    cl.context = ctx;
                    cl.context_created_ns = record_now_ns();
                    cl.has_context = true;
                    self.verbose(&format!("client {}: context {ctx} at unit {first} ({want} units)", c.id));
                }
                let Some(cl) = st.clients.get(&c.id) else { return K_IO_RETURN_NOT_OPEN };
                let span = (cl.units as u64) * RGFX_CONTEXT_VA_UNIT;
                if !span_asked && span < RGFX_CONTEXT_VA_SPAN {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                rp.out[0] = cl.context as u64;
                rp.out[1] = (cl.context as u64) << RGFX_CONTEXT_OBJ_ID_SHIFT;
                rp.out[2] = rgfx_context_base(cl.first_unit);
                rp.out[3] = 0; // the window's base: ikernel's, in the process
                rp.out[4] = s.size;
                if span_asked {
                    rp.out[5] = span;
                }
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodResourceIds => {
                if n_out != 1 && n_out != 2 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let (g, context) = {
                    let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(cl) = st.clients.get(&c.id) else { return K_IO_RETURN_NOT_OPEN };
                    if !cl.has_context {
                        return K_IO_RETURN_BAD_ARGUMENT;
                    }
                    let ctx = cl.context;
                    (rgfx_id_chunk_grant(&mut st.id_owners, word, c.id), ctx)
                };
                if g.first < 0 {
                    self.say(&format!("context {context}: every resource-id chunk is held"));
                    return K_IO_RETURN_NO_RESOURCES;
                }
                let mut grant = message(g.type_, SIZEOF_RgfxResourceIdChunk);
                set(&mut grant, RgfxResourceIdChunk_context, context as u64);
                set(&mut grant, RgfxResourceIdChunk_chunk, g.chunk as u64);
                self.post_fire(grant);
                rp.out[0] = g.first_id;
                if n_out == 2 {
                    rp.out[1] = (g.units as u64) * RGFX_RESOURCE_ID_SMALL_CHUNK;
                }
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodAlloc => {
                if n_in != 2 || n_out != 1 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let size = inp[0];
                let align = inp[1].max(K_PAGE);
                if size == 0 || size > s.size || (align & (align - 1)) != 0 || align > s.size {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let bytes = (size + K_PAGE - 1) & !(K_PAGE - 1);
                let (offset, context) = {
                    let mut blocks = self.blocks_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(cl) = st.clients.get(&c.id) else { return K_IO_RETURN_NOT_OPEN };
                    if !cl.has_context {
                        return K_IO_RETURN_BAD_ARGUMENT;
                    }
                    let ctx = cl.context;
                    let Some(offset) = blocks.take_block(bytes, align) else {
                        self.say(&format!("context {ctx}: no room for a block of {bytes} bytes"));
                        return K_IO_RETURN_NO_MEMORY;
                    };
                    st.clients.get_mut(&c.id).unwrap().blocks.insert(offset, bytes);
                    (offset, ctx)
                };
                self.post_fire(block_grant(RGFX_CMD_BLOCK_GRANT, context, offset, bytes));
                rp.out[0] = offset;
                rp.map_offset = offset;
                rp.map_size = bytes;
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodFree => {
                if n_in != 1 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let offset = inp[0];
                let (bytes, context) = {
                    let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(cl) = st.clients.get_mut(&c.id) else { return K_IO_RETURN_NOT_OPEN };
                    let Some(bytes) = cl.blocks.remove(&offset) else { return K_IO_RETURN_BAD_ARGUMENT };
                    let before = cl.queues.len();
                    let in_block = |at: u64| at >= offset && at - offset < bytes;
                    cl.queues.retain(|q| !(in_block(q.create.submit_offset) || in_block(q.create.complete_offset)));
                    if cl.queues.len() != before {
                        self.queues_changed.notify_all();
                    }
                    (bytes, cl.context)
                };
                let release = block_release(context, offset, bytes);
                let mut reply = Vec::new();
                let mut asked = false;
                self.post_with(release, RGFX_EVT_COMPLETE, Some(&mut reply), None, || {
                    if !asked {
                        asked = self.present_none(Some("a block's release waits"), offset);
                    }
                    false
                });
                let st_code = status_of(&reply);
                if st_code != RGFX_STATUS_OK {
                    self.say(&format!(
                        "context {context}: the release of the block at {offset:#x} was answered {st_code}; it stays \
                         held"
                    ));
                    return K_IO_RETURN_SUCCESS;
                }
                let mut blocks = self.blocks_lock.lock().unwrap_or_else(|e| e.into_inner());
                blocks.give_block(s.region(), offset, bytes);
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodQueueCreate => {
                let flagged = n_in == 7;
                if (n_in != 6 && !flagged) || n_out != if flagged { 2 } else { 1 } {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                if flagged && inp[6] > u32::MAX as u64 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let granted = if flagged { rgfx_queue_flags_granted(inp[6] as u32, word) } else { 0 };
                let obj_id = inp[0];
                let submit_offset = inp[1];
                let complete_offset = inp[2];
                let submit_data_size = inp[3] as u32;
                let complete_data_size = inp[4] as u32;
                let priority =
                    native_queue_priority(self.deadline_submit, c.compositor, c.draws_poster, &c.name, inp[5] as u32);
                let sent_flags = rgfx_queue_flags_sent(granted, priority == K_QUEUE_COMPOSITOR, word);
                let msg_len = if sent_flags != 0 {
                    SIZEOF_RgfxQueueCreate + SIZEOF_RgfxQueueCreateFlags
                } else {
                    SIZEOF_RgfxQueueCreate
                };
                let mut msg = message(RGFX_CMD_QUEUE_CREATE, msg_len);
                set(&mut msg, RgfxQueueCreate_obj_id, obj_id);
                set(&mut msg, RgfxQueueCreate_submit_offset, submit_offset);
                set(&mut msg, RgfxQueueCreate_complete_offset, complete_offset);
                set(&mut msg, RgfxQueueCreate_submit_data_size, submit_data_size as u64);
                set(&mut msg, RgfxQueueCreate_complete_data_size, complete_data_size as u64);
                set(&mut msg, RgfxQueueCreate_priority, priority as u64);
                set(&mut msg, RgfxQueueCreate_vector, RGFX_CONTROL_VECTOR as u64);
                if sent_flags != 0 {
                    set(&mut msg[SIZEOF_RgfxQueueCreate..], RgfxQueueCreateFlags_flags, sent_flags as u64);
                }
                {
                    let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(cl) = st.clients.get_mut(&c.id) else { return K_IO_RETURN_NOT_OPEN };
                    if !cl.has_context
                        || (obj_id >> RGFX_CONTEXT_OBJ_ID_SHIFT) != cl.context as u64
                        || !cl.in_blocks(submit_offset, RGFX_RING_HEADER_SIZE + submit_data_size as u64)
                        || !cl.in_blocks(complete_offset, RGFX_RING_HEADER_SIZE + complete_data_size as u64)
                    {
                        return K_IO_RETURN_BAD_ARGUMENT;
                    }
                    let last_producer = unsafe { load64(s.region().add(complete_offset as usize + K_PRODUCER)) };
                    cl.queues.push(Queue {
                        create: QueueInfo {
                            obj_id,
                            submit_offset,
                            complete_offset,
                            submit_data_size,
                            complete_data_size,
                        },
                        last_producer,
                        completed: 0,
                        posted_seen: 0,
                    });
                }
                let mut reply = Vec::new();
                self.post_wait(msg, RGFX_EVT_COMPLETE, &mut reply);
                let status = status_of(&reply);
                if status != RGFX_STATUS_OK {
                    let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(cl) = st.clients.get_mut(&c.id) {
                        if let Some(pos) = cl.queues.iter().position(|q| q.create.obj_id == obj_id) {
                            cl.queues.remove(pos);
                            self.queues_changed.notify_all();
                        }
                    }
                } else {
                    self.perf.apply_placement();
                }
                rp.out[0] = status as u64;
                if flagged {
                    rp.out[1] = granted as u64;
                }
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodQueueDestroy => {
                if n_in != 1 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                self.destroy_queue_if_tracked(c.id, inp[0]);
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodSubmit => {
                if n_in > 1 || (n_in == 1 && inp[0] != 0) || n_out != 1 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let size = struct_in.len() as u64;
                if size < (SIZEOF_RgfxMsgHeader + 8) as u64 || !size.is_multiple_of(8) || size > K_LIFECYCLE_MESSAGE_MAX
                {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let type_ = get32(struct_in, RgfxMsgHeader_type);
                let obj_id =
                    u64::from_le_bytes(struct_in[SIZEOF_RgfxMsgHeader..SIZEOF_RgfxMsgHeader + 8].try_into().unwrap());
                let context = {
                    let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(cl) = st.clients.get(&c.id) else { return K_IO_RETURN_NOT_OPEN };
                    if !cl.has_context
                        || !rgfx_submit_admitted(type_)
                        || (obj_id >> RGFX_CONTEXT_OBJ_ID_SHIFT) != cl.context as u64
                    {
                        return K_IO_RETURN_BAD_ARGUMENT;
                    }
                    cl.context
                };
                if rgfx_submit_routes_queue_destroy(type_) && self.destroy_queue_if_tracked(c.id, obj_id) {
                    rp.out[0] = 0;
                    return K_IO_RETURN_SUCCESS;
                }
                let mut spans = [RgfxRegionSpan::default(); K_RGFX_MAX_REGION_SPANS];
                let span_count = rgfx_region_spans(type_, struct_in, &mut spans);
                if span_count < 0 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                {
                    let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(cl) = st.clients.get(&c.id) else { return K_IO_RETURN_NOT_OPEN };
                    for span in &spans[..span_count as usize] {
                        if !cl.in_blocks(span.offset, span.length) {
                            return K_IO_RETURN_BAD_ARGUMENT;
                        }
                    }
                }
                if type_ == RGFX_CMD_HEAP_TEXTURE_SIZE_AND_ALIGN
                    && struct_in.len() == SIZEOF_RgfxHeapTextureSizeAndAlign
                {
                    let key: SizeDescKey = bytes(struct_in, RgfxHeapTextureSizeAndAlign_desc).try_into().unwrap();
                    if let Some(mut cached) = self.lookup_size_cache(&key) {
                        set(&mut cached, RgfxMsgHeader_seqno, 0);
                        let n =
                            SIZEOF_RgfxSizeAndAlign.min(rq.struct_out_max.min(K_LIFECYCLE_REPLY_MAX as u64) as usize);
                        rp.out[0] = 0;
                        struct_out.clear();
                        struct_out.extend_from_slice(&cached[..n]);
                        return K_IO_RETURN_SUCCESS;
                    }
                }
                let refusal_key =
                    if rgfx_submit_is_pipeline_create(type_) { pipeline_refusal_key(type_, struct_in) } else { None };
                if let Some(rk) = refusal_key {
                    let cached = {
                        let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                        let hit = match st.refused_pipelines.get(&rk) {
                            Some(rp_entry) if rp_entry.at.elapsed() < K_REFUSAL_CACHE_TTL => {
                                Some(rp_entry.reply.clone())
                            }
                            Some(_) => {
                                st.refused_pipelines.remove(&rk);
                                None
                            }
                            None => None,
                        };
                        if hit.is_some() && self.config.verbose {
                            if let Some(cl) = st.clients.get_mut(&c.id) {
                                cl.refusal_cache_hits += 1;
                            }
                        }
                        hit
                    };
                    if let Some(mut cached) = cached {
                        if cached.len() >= SIZEOF_RgfxPipelineReflection {
                            let seqno = {
                                let mut posting = self.post_lock.lock().unwrap_or_else(|e| e.into_inner());
                                posting.seqno += 1;
                                posting.seqno
                            };
                            set(&mut cached, RgfxMsgHeader_seqno, seqno);
                            set(&mut cached, RgfxPipelineReflection_obj_id, obj_id);
                            rp.out[0] = seqno;
                            let n = cached.len().min(rq.struct_out_max.min(K_LIFECYCLE_REPLY_MAX as u64) as usize);
                            struct_out.clear();
                            struct_out.extend_from_slice(&cached[..n]);
                            return K_IO_RETURN_SUCCESS;
                        }
                    }
                }
                let reply_type = if rgfx_submit_is_pipeline_create(type_) {
                    RGFX_EVT_PIPELINE_REFLECTION
                } else if type_ == RGFX_CMD_HEAP_TEXTURE_SIZE_AND_ALIGN {
                    RGFX_EVT_SIZE_AND_ALIGN
                } else if type_ == RGFX_CMD_SAMPLER_CREATE {
                    RGFX_EVT_SAMPLER_STATE
                } else if type_ == RGFX_CMD_ICB_CREATE {
                    RGFX_EVT_ICB_STATE
                } else if type_ == RGFX_CMD_RATE_MAP_CREATE || type_ == RGFX_CMD_RATE_MAP_RESET {
                    RGFX_EVT_RATE_MAP_STATE
                } else if type_ == RGFX_CMD_RATE_MAP_QUERY {
                    RGFX_EVT_RATE_MAP_ANSWER
                } else if type_ == RGFX_CMD_FUNCTION_HANDLE_CREATE || type_ == RGFX_CMD_FUNCTION_TABLE_CREATE {
                    RGFX_EVT_FUNCTION_POINTER_STATE
                } else if type_ == RGFX_CMD_LIBRARY_CREATE
                    || type_ == RGFX_CMD_LIBRARY_LOOKUP
                    || type_ == RGFX_CMD_ARGUMENT_LAYOUT
                    || type_ == RGFX_CMD_DYNAMIC_LIBRARY_CREATE
                    || type_ == RGFX_CMD_PAGES_BUFFER_ADDRESS
                    || (type_ == RGFX_CMD_LIBRARY_FROM_REGION && last_library_chunk(struct_in))
                {
                    RGFX_EVT_COMPLETE
                } else {
                    0
                };
                if self.config.trace {
                    self.note_texture(struct_in);
                }
                if self.config.verbose {
                    let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(cl) = st.clients.get_mut(&c.id) {
                        *cl.submits_noted.entry(type_).or_insert(0) += 1;
                    }
                }
                let msg = struct_in.to_vec();
                if type_ == RGFX_CMD_TEXTURE_FROM_IOSURFACE
                    && msg.len() >= SIZEOF_RgfxTextureFromIOSurface
                    && !self.prepare_surface_texture(context, &msg)
                {
                    return K_IO_RETURN_TIMEOUT;
                }
                let mut reply = Vec::new();
                let mut seqno = 0u64;
                let r = self.post_with(msg, reply_type, Some(&mut reply), Some(&mut seqno), gone);
                let closed_since = c.closed.load(Ordering::Acquire);
                if rgfx_submit_destroys_behind(type_, true, r == K_IO_RETURN_ABORTED, closed_since) {
                    self.post_fire(object_destroy(obj_id));
                }
                if reply_type == RGFX_EVT_PIPELINE_REFLECTION
                    && r == K_IO_RETURN_SUCCESS
                    && reply.len() >= SIZEOF_RgfxPipelineReflection
                {
                    let status = get32(&reply, RgfxPipelineReflection_status);
                    if status != RGFX_PIPELINE_OK {
                        self.pipeline_refused(&c.name, type_, struct_in, status);
                        if let Some(rk) = refusal_key {
                            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                            let now = Instant::now();
                            if st.refused_pipelines.len() >= 512 {
                                st.refused_pipelines.retain(|_, v| now.duration_since(v.at) < K_REFUSAL_CACHE_TTL);
                                if st.refused_pipelines.len() >= 512 {
                                    st.refused_pipelines.clear();
                                }
                            }
                            st.refused_pipelines.insert(rk, RefusedPipeline { reply: reply.clone(), at: now });
                        }
                    }
                }
                if r != K_IO_RETURN_SUCCESS {
                    return r;
                }
                if type_ == RGFX_CMD_HEAP_TEXTURE_SIZE_AND_ALIGN
                    && struct_in.len() == SIZEOF_RgfxHeapTextureSizeAndAlign
                    && reply.len() >= SIZEOF_RgfxSizeAndAlign
                    && get32(&reply, RgfxMsgHeader_type) == RGFX_EVT_SIZE_AND_ALIGN
                    && get32(&reply, RgfxSizeAndAlign_status) == RGFX_STATUS_OK
                {
                    let mut ans: SizeAnsBytes = reply[..SIZEOF_RgfxSizeAndAlign].try_into().unwrap();
                    set(&mut ans, RgfxMsgHeader_seqno, 0);
                    let key: SizeDescKey = bytes(struct_in, RgfxHeapTextureSizeAndAlign_desc).try_into().unwrap();
                    self.store_size_cache(key, ans);
                }
                rp.out[0] = seqno;
                let n = reply.len().min(rq.struct_out_max.min(K_LIFECYCLE_REPLY_MAX as u64) as usize);
                struct_out.clear();
                struct_out.extend_from_slice(&reply[..n]);
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodSubmitBatch => {
                let publishes = n_in == 3;
                let size = struct_in.len();
                let context = {
                    let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(cl) = st.clients.get(&c.id) else { return K_IO_RETURN_NOT_OPEN };
                    if !cl.has_context {
                        return K_IO_RETURN_BAD_ARGUMENT;
                    }
                    cl.context
                };
                if (n_in != 0 && !publishes)
                    || n_out != if publishes { 2 } else { 1 }
                    || size == 0
                    || (size as u64) > kRgfxSubmitBatchBytes
                    || (publishes && (inp[2] & !kRgfxPublishFlags) != 0)
                {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let obj_at = |at: usize| -> u64 {
                    u64::from_le_bytes(
                        struct_in[at + SIZEOF_RgfxMsgHeader..at + SIZEOF_RgfxMsgHeader + 8].try_into().unwrap(),
                    )
                };
                let mut count = 0u32;
                let mut at = 0usize;
                while at < size {
                    if size - at < SIZEOF_RgfxMsgHeader + 8 {
                        return K_IO_RETURN_BAD_ARGUMENT;
                    }
                    let ty = get32(&struct_in[at..], RgfxMsgHeader_type);
                    let sz = get32(&struct_in[at..], RgfxMsgHeader_size);
                    if sz == 0 || sz != rgfx_submit_batch_size(ty) || (sz as usize) > size - at {
                        return K_IO_RETURN_BAD_ARGUMENT;
                    }
                    if (obj_at(at) >> RGFX_CONTEXT_OBJ_ID_SHIFT) != context as u64 {
                        return K_IO_RETURN_BAD_ARGUMENT;
                    }
                    at += sz as usize;
                    count += 1;
                }
                if self.config.trace {
                    let mut p = 0;
                    while p < size {
                        let sz = get32(&struct_in[p..], RgfxMsgHeader_size) as usize;
                        self.note_texture(&struct_in[p..p + sz]);
                        p += sz;
                    }
                }
                let queue_listed = |obj_id: u64| -> bool {
                    let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    st.clients.get(&c.id).is_some_and(|cl| cl.queues.iter().any(|q| q.create.obj_id == obj_id))
                };
                let mut from_at = 0usize;
                let mut at = 0usize;
                let mut from = 0u32;
                for i in 0..=count {
                    if i < count {
                        let ty = get32(&struct_in[at..], RgfxMsgHeader_type);
                        if !(rgfx_submit_routes_queue_destroy(ty) && queue_listed(obj_at(at))) {
                            at += get32(&struct_in[at..], RgfxMsgHeader_size) as usize;
                            continue;
                        }
                    }
                    if i > from {
                        self.post_run(&struct_in[from_at..], i - from);
                    }
                    if i < count {
                        let obj = obj_at(at);
                        if !self.destroy_queue_if_tracked(c.id, obj) {
                            self.post_run(&struct_in[at..], 1);
                        }
                        at += get32(&struct_in[at..], RgfxMsgHeader_size) as usize;
                    }
                    from = i + 1;
                    from_at = at;
                }
                if c.closed.load(Ordering::Acquire) {
                    let mut at = 0usize;
                    for _ in 0..count {
                        let ty = get32(&struct_in[at..], RgfxMsgHeader_type);
                        if rgfx_submit_destroys_behind(ty, true, false, true) {
                            self.post_fire(object_destroy(obj_at(at)));
                        }
                        at += get32(&struct_in[at..], RgfxMsgHeader_size) as usize;
                    }
                }
                if publishes {
                    struct RingPtr(*mut u8);
                    impl PublishRing for RingPtr {
                        fn store_producer(&mut self, producer: u64) {
                            unsafe { store64(self.0.add(K_PRODUCER), producer) };
                        }
                        fn full_fence(&mut self) {
                            std::sync::atomic::fence(Ordering::SeqCst);
                        }
                        fn consumer_idle(&mut self) -> u32 {
                            unsafe { load32(self.0.add(K_CONSUMER_IDLE)) }
                        }
                    }
                    let (kept, ring_word) = {
                        let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut kept = false;
                        let mut ring_word = None;
                        if let Some(cl) = st.clients.get(&c.id) {
                            if let Some(q) = cl.queues.iter().find(|q| q.create.obj_id == inp[0]) {
                                if q.create.submit_offset <= u32::MAX as u64 {
                                    let mut ring = RingPtr(unsafe { s.region().add(q.create.submit_offset as usize) });
                                    kept = true;
                                    ring_word =
                                        rgfx_queue_publish(&mut ring, q.create.submit_offset as u32, inp[1], inp[2]);
                                }
                            }
                        }
                        (kept, ring_word)
                    };
                    let before = if self.config.trace { trace_now_ms() } else { 0.0 };
                    if let Some(w) = ring_word {
                        s.write_reg(RGFX_REG_DOORBELL, w);
                    }
                    if self.config.trace {
                        self.say(&format!(
                            "pub {}: producer {} flags {} rung {} at {:.2}, write took {:.2}",
                            c.name,
                            inp[1],
                            inp[2],
                            i32::from(ring_word.is_some()),
                            before,
                            trace_now_ms() - before
                        ));
                    }
                    rp.out[1] = u64::from(kept);
                }
                rp.out[0] = count as u64;
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodDoorbell => {
                if n_in != 1 || inp[0] > u32::MAX as u64 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                if inp[0] == RGFX_CONTROL_RING_ID as u64 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                if self.config.trace {
                    self.say(&format!("bell {}: {} at {:.2}", c.name, inp[0], trace_now_ms()));
                }
                s.write_reg(RGFX_REG_DOORBELL, inp[0] as u32);
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodWaitCompletions => {
                if (n_in != 1 && n_in != 2) || n_out != 1 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let peer_check = Duration::from_millis(200);
                let mut next_check = Instant::now() + peer_check;
                let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    let wakes = st.clients.get(&c.id).map_or(0, |cl| cl.wakes);
                    if wakes != inp[0] || c.closed.load(Ordering::Acquire) {
                        rp.out[0] = wakes;
                        return if c.closed.load(Ordering::Acquire) {
                            K_IO_RETURN_NOT_OPEN
                        } else {
                            K_IO_RETURN_SUCCESS
                        };
                    }
                    let wait_for = next_check.saturating_duration_since(Instant::now());
                    // Both the counter and the wake generation are protected by Host::lock.
                    // A completion outside the wait is observed by the next generation check.
                    let Some(cl) = st.clients.get_mut(&c.id) else { return K_IO_RETURN_NOT_OPEN };
                    cl.completion_waiters += 1;
                    let (guard, _) = c.wakes_changed.wait_timeout(st, wait_for).unwrap_or_else(|e| e.into_inner());
                    st = guard;
                    let Some(cl) = st.clients.get_mut(&c.id) else { return K_IO_RETURN_NOT_OPEN };
                    cl.completion_waiters -= 1;
                    let wakes = cl.wakes;
                    if wakes != inp[0] || c.closed.load(Ordering::Acquire) {
                        rp.out[0] = wakes;
                        return if c.closed.load(Ordering::Acquire) {
                            K_IO_RETURN_NOT_OPEN
                        } else {
                            K_IO_RETURN_SUCCESS
                        };
                    }
                    if Instant::now() >= next_check {
                        drop(st);
                        let is_gone = peer_gone(fd);
                        st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                        next_check = Instant::now() + peer_check;
                        if is_gone {
                            let wakes = st.clients.get(&c.id).map_or(0, |cl| cl.wakes);
                            rp.out[0] = wakes;
                            if c.closed.load(Ordering::Acquire) {
                                return K_IO_RETURN_NOT_OPEN;
                            }
                            return if wakes == inp[0] { K_IO_RETURN_ABORTED } else { K_IO_RETURN_SUCCESS };
                        }
                    }
                }
            }
            kRgfxAccelMethodSurfaceBlock => {
                if n_in != 8 || n_out != 5 {
                    return K_IO_RETURN_UNSUPPORTED;
                }
                self.surface_block(c, inp, struct_in, rp, gone)
            }
            kRgfxAccelMethodSurfaceBlockRelease => {
                if n_in != 1 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let context = {
                    let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    st.clients.get(&c.id).map_or(0, |cl| cl.context)
                };
                self.surface_let_go(c.id, context, inp[0], false)
            }
            kRgfxAccelMethodSurfaceWrites => {
                if struct_in.len() < 24 || !struct_in.len().is_multiple_of(8) {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let w0 = u64::from_le_bytes(struct_in[0..8].try_into().unwrap());
                let w1 = u64::from_le_bytes(struct_in[8..16].try_into().unwrap());
                let w2 = u64::from_le_bytes(struct_in[16..24].try_into().unwrap());
                if w2 > ((struct_in.len() - 24) / 16) as u64 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let mut surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
                for i in 0..w2 as usize {
                    let off = 24 + i * 16;
                    let p0 = u64::from_le_bytes(struct_in[off..off + 8].try_into().unwrap());
                    let p1 = u64::from_le_bytes(struct_in[off + 8..off + 16].try_into().unwrap());
                    surf.note_write(p1 as u32, p0, w0, w1);
                }
                K_IO_RETURN_SUCCESS
            }
            kRgfxAccelMethodSurfaceRetire => {
                if n_in != 2 {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                // Waiters already holding a snapshot cannot see a vector removal. The
                // guest retires after taking completion, even when the shared completion
                // ring wrapped before our observer could sample it. Advance only its own
                // queue, under the same mutex as still_runs, before pruning snapshots.
                {
                    let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(cl) = st.clients.get_mut(&c.id) else { return K_IO_RETURN_NOT_OPEN };
                    let Some(q) = cl.queues.iter_mut().find(|q| q.create.obj_id == inp[0]) else {
                        return K_IO_RETURN_BAD_ARGUMENT;
                    };
                    if q.completed < inp[1] {
                        q.completed = inp[1];
                        if st.writer_waiters != 0 {
                            self.queues_changed.notify_all();
                        }
                    }
                }
                // Writer waits use queues_changed. Surface lifecycle predicates did not change.
                self.surface_lock.lock().unwrap_or_else(|e| e.into_inner()).retire(inp[0], inp[1]);
                K_IO_RETURN_SUCCESS
            }
            _ => K_IO_RETURN_UNSUPPORTED,
        }
    }

    fn pipeline_refused(&self, client: &str, type_: u32, msg: &[u8], status: u32) {
        let n = self.pipelines_refused.fetch_add(1, Ordering::Relaxed) + 1;
        if n > 64 {
            return;
        }
        let mut name = String::new();
        if type_ == RGFX_CMD_RENDER_PIPELINE_CREATE && msg.len() >= SIZEOF_RgfxRenderPipelineCreate {
            let off = get32(msg, RgfxRenderPipelineCreate_fragment_name_offset) as usize;
            let len = get32(msg, RgfxRenderPipelineCreate_fragment_name_len) as usize;
            if off <= msg.len() && len <= msg.len() - off {
                name = String::from_utf8_lossy(&msg[off..off + len]).into_owned();
            }
        } else if type_ == RGFX_CMD_COMPUTE_PIPELINE_CREATE && msg.len() >= SIZEOF_RgfxComputePipelineCreate {
            let off = get32(msg, RgfxComputePipelineCreate_name_offset) as usize;
            let len = get32(msg, RgfxComputePipelineCreate_name_len) as usize;
            if off <= msg.len() && len <= msg.len() - off {
                name = String::from_utf8_lossy(&msg[off..off + len]).into_owned();
            }
        }
        let kind = if type_ == RGFX_CMD_RENDER_PIPELINE_CREATE {
            "render"
        } else if type_ == RGFX_CMD_COMPUTE_PIPELINE_CREATE {
            "compute"
        } else {
            "other"
        };
        let display_name = if name.is_empty() { "(unnamed)" } else { name.as_str() };
        let tail = if n == 64 { " (no more of these this run)" } else { "" };
        self.say(&format!("pipeline refused: client {client}, {kind} pipeline {display_name}: status {status}{tail}"));
    }

    // ---- Shared event ports -------------------------------------------------------------------------------------

    fn event_call<G: FnMut() -> bool>(
        &self,
        c: &Arc<ClientShared>,
        rq: &gpulink::Request,
        rp: &mut gpulink::Reply,
        gone: G,
    ) -> i32 {
        let exporting = rq.op == gpulink::EVENT_EXPORT;
        if rq.scalars_in != 4 || rq.scalars_out != if exporting { 1 } else { 2 } {
            return K_IO_RETURN_BAD_ARGUMENT;
        }
        let (name, ctx, event, listen) = (rq.input[0], rq.input[1], rq.input[2], rq.input[3]);
        if !rgfx_port_ids_in_context(ctx, event, listen) {
            return K_IO_RETURN_BAD_ARGUMENT;
        }
        let context = {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cl) = st.clients.get(&c.id) else { return K_IO_RETURN_NOT_OPEN };
            if !cl.has_context || cl.context as u64 != ctx || !cl.queues.iter().any(|q| q.create.obj_id == listen) {
                return K_IO_RETURN_BAD_ARGUMENT;
            }
            let context = cl.context;
            let Some(ev) = st.events.get_mut(&name) else { return K_IO_RETURN_BAD_ARGUMENT };
            if exporting {
                if ev.exported || ev.exporting {
                    return K_IO_RETURN_EXCLUSIVE_ACCESS;
                }
                ev.exporting = true;
            } else if !ev.exported {
                return K_IO_RETURN_NOT_READY;
            }
            context
        };
        let mut reply = Vec::new();
        if exporting {
            let r = self.post_with(
                rgfx_shared_event_name_message(event, name, listen),
                RGFX_EVT_COMPLETE,
                Some(&mut reply),
                None,
                gone,
            );
            let status = if r == K_IO_RETURN_SUCCESS { status_of(&reply) } else { RGFX_STATUS_REFUSED };
            let named = r == K_IO_RETURN_SUCCESS && status == RGFX_STATUS_OK;
            {
                let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ev) = st.events.get_mut(&name) {
                    ev.exporting = false;
                    ev.exported = named;
                }
            }
            if !named {
                self.post_fire(rgfx_shared_event_unname_message(name));
            }
            self.verbose(&format!("context {context}: event {event:#x} is port {name}'s (status {status})"));
            rp.out[0] = status as u64;
            return r;
        }
        let r = self.post_with(
            rgfx_shared_event_import_message(event, name, listen),
            RGFX_EVT_SHARED_EVENT_VALUE,
            Some(&mut reply),
            None,
            gone,
        );
        if r == K_IO_RETURN_ABORTED {
            self.post_fire(object_destroy(event));
        }
        if r != K_IO_RETURN_SUCCESS {
            return r;
        }
        if reply.len() < SIZEOF_RgfxSharedEventValue {
            return K_IO_RETURN_INTERNAL_ERROR;
        }
        rp.out[0] = get32(&reply, RgfxSharedEventValue_status) as u64;
        rp.out[1] = get(&reply, RgfxSharedEventValue_value);
        K_IO_RETURN_SUCCESS
    }

    fn event_unname(&self, name: u64) {
        let _display = self.display_lock.lock().unwrap_or_else(|e| e.into_inner());
        let e = {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(e) = st.events.remove(&name) else { return };
            self.events_changed.notify_all();
            e
        };
        if e.display_obj != 0 {
            self.post_fire(object_destroy(e.display_obj));
        }
        if e.exported || e.exporting {
            self.post_fire(rgfx_shared_event_unname_message(name));
        }
    }

    // ---- Surfaces in place --------------------------------------------------------------------------------------

    fn prepare_surface_texture(&self, context: u32, msg: &[u8]) -> bool {
        let iosurface_id = get32(msg, RgfxTextureFromIOSurface_iosurface_id);
        let desc = bytes(msg, RgfxTextureFromIOSurface_desc);
        let usage = get32(desc, RgfxTextureDescriptor_usage);
        // When `RGFX_FEATURE_SURFACE_ORDER` is negotiated, every command buffer carries GPU timeline waits
        // (`RGFX_OP_SURFACE_ORDER`) for all cross-queue RAW/WAR/WAW IOSurface hazards without stalling the reader's
        // CPU thread here. Fall back to a CPU writer wait (matching unknown and composite read usages too) only on
        // devices that do not offer `SURFACE_ORDER`.
        //
        // Note: do NOT rewrite full-screen poster texture swizzle to `K_RGB_ONE` (iDroid #592). MercuryPosterExtension
        // shares one non-premultiplied BGRA8_sRGB IOSurface between its opaque background layer (level -2000) and its
        // Depth-Effect foreground CAPortalLayer (level +1000, above the Lock Screen clock at TIME4 = 0). Forcing
        // alpha = 1.0 makes the level +1000 portal completely paint over the Lock Screen clock; the underlying
        // double-blending bug is fixed properly by persisting IOSurface bulk attachments (selector 27 / trap 9) in
        // ikernel/src/iosurface.rs so backboardd observes CAMetalLayer.premultiplied = NO.
        !surface_texture_needs_cpu_writer_wait(self.started().taken, usage)
            || self.wait_for_surface_writers(context, iosurface_id)
    }

    fn wait_for_surface_writers(&self, context: u32, surface: u32) -> bool {
        let writes: Vec<(u64, u64)> = {
            let surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(b) = surf.surfaces.get(&surface) else { return true };
            b.writes.iter().copied().filter(|w| (w.0 >> RGFX_CONTEXT_OBJ_ID_SHIFT) != context as u64).collect()
        };
        if writes.is_empty() {
            return true;
        }
        let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        st.writer_waiters += 1;
        let (mut st, timeout) = self
            .queues_changed
            .wait_timeout_while(st, Duration::from_millis(500), |st| {
                writes.iter().any(|&(q, seq)| st.still_runs(q, seq))
            })
            .unwrap_or_else(|e| e.into_inner());
        st.writer_waiters -= 1;
        drop(st);
        if timeout.timed_out() {
            self.verbose(&format!("surface {surface}: a read view still has pending writes after 500 ms"));
        }
        !timeout.timed_out()
    }

    fn surface_block<G: FnMut() -> bool>(
        &self,
        c: &Arc<ClientShared>,
        inp: &[u64; gpulink::SCALARS],
        struct_in: &[u8],
        rp: &mut gpulink::Reply,
        mut gone: G,
    ) -> i32 {
        let s = self.started();
        let size = inp[2];
        let ram_offset = inp[6];
        let length = inp[7];
        let surface = inp[4] as u32;
        if !s.surfaces_in_place || inp[3] != 1 || inp[5] == 0 || surface == 0 {
            return K_IO_RETURN_UNSUPPORTED;
        }
        if size == 0
            || size > K_SURFACE_SPAN
            || length == 0
            || !ram_offset.is_multiple_of(K_PAGE)
            || !length.is_multiple_of(K_PAGE)
            || ram_offset > s.ram_size
            || length > s.ram_size - ram_offset
        {
            return K_IO_RETURN_UNSUPPORTED;
        }
        let context = {
            let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cl) = st.clients.get(&c.id).filter(|cl| cl.has_context) else {
                return K_IO_RETURN_NOT_OPEN;
            };
            cl.context
        };
        let with_layout = struct_in.len() >= SIZEOF_RgfxSurfacePagesLayout;
        let mut surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
        let offset = loop {
            if let Some(b) = surf.surfaces.get_mut(&surface) {
                if b.quarantined {
                    return K_IO_RETURN_ABORTED;
                }
                if b.making || b.releasing {
                    let (guard, _) = self
                        .surface_changed
                        .wait_timeout(surf, Duration::from_millis(200))
                        .unwrap_or_else(|e| e.into_inner());
                    surf = guard;
                    if gone() {
                        return K_IO_RETURN_ABORTED;
                    }
                    continue;
                }
                if b.ram_offset != ram_offset || b.length != length || b.size != size {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let entry = b.holds.entry(c.id).or_insert(0);
                let first_for_client = *entry == 0;
                *entry += 1;
                let n_holds = b.holds.len() as u32;
                let (b_offset, b_size, b_serial) = (b.offset, b.size, b.serial);
                if first_for_client {
                    self.post_fire(block_grant(RGFX_CMD_BLOCK_SHARE, context, b_offset, b_size));
                    unsafe { store32(s.region().add((b_offset + K_SURFACE_CLIENTS_AT) as usize), n_holds) };
                }
                rp.out[0] = b_offset;
                rp.out[1] = b_size;
                rp.out[2] = b_serial;
                rp.out[3] = 0;
                rp.out[4] = 1;
                rp.map_offset = b_offset;
                rp.map_size = K_SURFACE_SPAN;
                return K_IO_RETURN_SUCCESS;
            }
            // A present needs surface_lock too. If reclamation is busy, let it through and recheck whether another
            // client made the block while we waited.
            let mut blocks = match self.blocks_lock.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    drop(surf);
                    let blocks = self.blocks_lock.lock().unwrap_or_else(|e| e.into_inner());
                    surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if surf.surfaces.contains_key(&surface) {
                        continue;
                    }
                    blocks
                }
            };
            let Some(off) = blocks.take_block(K_SURFACE_TAKEN, K_PAGE) else {
                return K_IO_RETURN_NO_RESOURCES;
            };
            break off;
        };
        surf.serials += 1;
        let serial = surf.serials;
        surf.surfaces.insert(
            surface,
            SurfaceBlock { offset, size, serial, ram_offset, length, making: true, ..Default::default() },
        );
        unsafe {
            std::ptr::write_bytes(s.region().add(offset as usize), 0, K_SURFACE_TAKEN as usize);
            store32(s.region().add((offset + K_SURFACE_CLIENTS_AT) as usize), 1);
            let mut run = [0u8; SIZEOF_RgfxPageRun];
            run[0..8].copy_from_slice(&(K_SURFACE_RAM_BASE + ram_offset).to_le_bytes());
            run[8..16].copy_from_slice(&length.to_le_bytes());
            std::ptr::copy_nonoverlapping(
                run.as_ptr(),
                s.region().add((offset + K_SURFACE_RUNS_FROM) as usize),
                SIZEOF_RgfxPageRun,
            );
        }
        drop(surf);

        let msg_size = if with_layout {
            RGFX_SURFACE_PAGES_LAYOUT_OFFSET as usize + SIZEOF_RgfxSurfacePagesLayout
        } else {
            RGFX_SURFACE_PAGES_LAYOUT_OFFSET as usize
        };
        let mut msg = message(RGFX_CMD_SURFACE_PAGES, msg_size);
        set(&mut msg, RgfxSurfacePages_context, context as u64);
        set(&mut msg, RgfxSurfacePages_run_count, 1);
        set(&mut msg, RgfxSurfacePages_block_offset, offset);
        set(&mut msg, RgfxSurfacePages_block_size, K_SURFACE_TOTAL);
        set(&mut msg, RgfxSurfacePages_runs_offset, offset + K_SURFACE_RUNS_FROM);
        set(&mut msg, RgfxSurfacePages_length, length);
        set(
            &mut msg[RGFX_SURFACE_PAGES_CACHE_OFFSET as usize..],
            RgfxSurfacePagesCache_flags,
            RGFX_SURFACE_PAGES_CACHED as u64,
        );
        if with_layout {
            msg[RGFX_SURFACE_PAGES_LAYOUT_OFFSET as usize..msg_size]
                .copy_from_slice(&struct_in[..SIZEOF_RgfxSurfacePagesLayout]);
        }

        let mut reply = Vec::new();
        // Once posted, SURFACE_PAGES can succeed even if jetsam disconnects the client. Keep the
        // waiter until ownership is known. detach waits for this call, so a late successful import
        // gets a normal hold and close_context can release it after the device drains the context.
        self.post_wait(msg, RGFX_EVT_COMPLETE, &mut reply);
        let status = status_of(&reply);
        if status != RGFX_STATUS_OK {
            {
                // Refused: the device holds nothing of it, and the process copies the surface.
                let mut blocks = self.blocks_lock.lock().unwrap_or_else(|e| e.into_inner());
                blocks.give_block(s.region(), offset, K_SURFACE_TAKEN);
            }
            let mut surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
            surf.refused += 1;
            if surf.refused <= 8 {
                self.say(&format!("surface {surface}: the device refused its pages (status {status}): it is copied"));
            }
            surf.remove_surface(surface);
            self.surface_changed.notify_all();
            return K_IO_RETURN_UNSUPPORTED;
        }
        let mut surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(b) = surf.surfaces.get_mut(&surface) {
            b.making = false;
            b.holds.insert(c.id, 1);
        }
        self.post_fire(block_grant(RGFX_CMD_BLOCK_SHARE, context, offset, size));
        self.surface_changed.notify_all();
        rp.out[0] = offset;
        rp.out[1] = size;
        rp.out[2] = serial;
        rp.out[3] = 1;
        rp.out[4] = 1;
        rp.map_offset = offset;
        rp.map_size = K_SURFACE_SPAN;
        self.verbose(&format!(
            "surface {surface}: block {offset:#x} in place, {} KiB at {ram_offset:#x}{}",
            length >> 10,
            if with_layout { "" } else { ", no layout" }
        ));
        K_IO_RETURN_SUCCESS
    }

    fn surface_let_go(&self, client_id: u64, context: u32, offset: u64, all: bool) -> i32 {
        let s = self.started();
        let surface = {
            let mut surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some((&surface_id, b)) =
                surf.surfaces.iter_mut().find(|(_, b)| b.offset == offset && !b.making && !b.releasing)
            else {
                return K_IO_RETURN_BAD_ARGUMENT;
            };
            let Some(cnt) = b.holds.get_mut(&client_id) else { return K_IO_RETURN_BAD_ARGUMENT };
            if !all {
                *cnt -= 1;
                if *cnt > 0 {
                    return K_IO_RETURN_SUCCESS;
                }
            }
            b.holds.remove(&client_id);
            if !b.holds.is_empty() {
                let n_holds = b.holds.len() as u32;
                let (b_offset, b_size) = (b.offset, b.size);
                // CONTEXT_CLOSE already revoked this context's grant.
                if !all {
                    self.post_fire(block_grant(RGFX_CMD_BLOCK_UNSHARE, context, b_offset, b_size));
                }
                unsafe { store32(s.region().add((b_offset + K_SURFACE_CLIENTS_AT) as usize), n_holds) };
                return K_IO_RETURN_SUCCESS;
            }
            b.releasing = true;
            #[cfg(test)]
            self.surface_changed.notify_all();
            // A CPU lock drops surface_lock while waiting for writers and downloading by
            // block offset. Keep that offset pinned until it finishes. Mark releasing first
            // so no new lock can slip in between the last download and BLOCK_RELEASE.
            drop(
                self.surface_changed
                    .wait_while(surf, |s| s.surfaces[&surface_id].syncing)
                    .unwrap_or_else(|e| e.into_inner()),
            );
            surface_id
        };
        let release = block_release(context, offset, K_SURFACE_TOTAL);
        let mut reply = Vec::new();
        let blank = || self.present_none(Some("releasing a displayed surface block"), offset);
        let mut blanked = blank();
        self.post_with(release, RGFX_EVT_COMPLETE, Some(&mut reply), None, || {
            if !blanked {
                blanked = blank();
            }
            false
        });
        let status = status_of(&reply);
        let mut surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
        let result = if status == RGFX_STATUS_OK {
            surf.remove_surface(surface);
            drop(surf);
            let mut blocks = self.blocks_lock.lock().unwrap_or_else(|e| e.into_inner());
            blocks.give_block(s.region(), offset, K_SURFACE_TAKEN);
            K_IO_RETURN_SUCCESS
        } else {
            if let Some(b) = surf.surfaces.get_mut(&surface) {
                b.releasing = false;
                b.quarantined = true;
            }
            self.say(&format!(
                "surface {surface}: block {offset:#x} release answered {status}; its pages are quarantined"
            ));
            K_IO_RETURN_ABORTED
        };
        self.surface_changed.notify_all();
        result
    }

    fn surface_let_go_all(&self, client_id: u64, context: u32) {
        let offsets: Vec<u64> = self
            .surface_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .surfaces
            .values()
            .filter(|b| b.holds.contains_key(&client_id))
            .map(|b| b.offset)
            .collect();
        for offset in offsets {
            self.surface_let_go(client_id, context, offset, true);
        }
    }

    fn surface_lock(&self, fd: RawFd, surface: u32, read_only: bool) -> i32 {
        let s = self.started();
        let peer_check = Duration::from_millis(200);
        let mut next_check = Instant::now() + peer_check;
        let (writes, serial, offset, written) = {
            let mut surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let Some(b) = surf.surfaces.get(&surface) else { return K_IO_RETURN_SUCCESS };
                if b.quarantined {
                    return K_IO_RETURN_ABORTED;
                }
                if !b.making && !b.releasing && !b.syncing {
                    break;
                }
                let wait_for = next_check.saturating_duration_since(Instant::now());
                let (guard, _) = self.surface_changed.wait_timeout(surf, wait_for).unwrap_or_else(|e| e.into_inner());
                surf = guard;
                if Instant::now() >= next_check {
                    drop(surf);
                    let is_gone = peer_gone(fd);
                    surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
                    next_check = Instant::now() + peer_check;
                    if is_gone {
                        return K_IO_RETURN_ABORTED;
                    }
                }
            }
            surf.locks += 1;
            let b = surf.surfaces.get_mut(&surface).unwrap();
            b.syncing = true;
            let writes = b.writes.clone();
            let serial = b.serial;
            let offset = b.offset;
            let written = b.written;
            b.written = false;
            (writes, serial, offset, written)
        };

        let mut result = K_IO_RETURN_SUCCESS;
        if !writes.is_empty() {
            let deadline = Instant::now() + Duration::from_secs(5);
            let qcheck = Duration::from_millis(100);
            let mut next_qcheck = Instant::now() + qcheck;
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            while result == K_IO_RETURN_SUCCESS && writes.iter().any(|&(q, seq)| st.still_runs(q, seq)) {
                let now = Instant::now();
                if now >= deadline {
                    drop(st);
                    let mut surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
                    result = K_IO_RETURN_TIMEOUT;
                    surf.waits_out += 1;
                    if surf.waits_out <= 8 {
                        self.say(&format!(
                            "surface {surface}: a CPU lock timed out waiting for a GPU writer \
                             after 5 s"
                        ));
                    }
                    break;
                }
                let until = deadline.min(next_qcheck);
                st.writer_waiters += 1;
                let (guard, _) = self
                    .queues_changed
                    .wait_timeout(st, until.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
                st.writer_waiters -= 1;
                if Instant::now() >= next_qcheck {
                    drop(st);
                    let is_gone = peer_gone(fd);
                    st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    next_qcheck = Instant::now() + qcheck;
                    if is_gone {
                        result = K_IO_RETURN_ABORTED;
                    }
                }
            }
        }
        if written && result == K_IO_RETURN_SUCCESS {
            let mut dl = message(RGFX_CMD_SURFACE_DOWNLOAD, SIZEOF_RgfxSurfaceDownload);
            set(&mut dl, RgfxSurfaceDownload_block_offset, offset);
            let mut reply = Vec::new();
            result = self.post_with(dl, RGFX_EVT_COMPLETE, Some(&mut reply), None, || peer_gone(fd));
            if result == K_IO_RETURN_SUCCESS && status_of(&reply) != RGFX_STATUS_OK {
                let mut surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
                result = K_IO_RETURN_ABORTED;
                surf.downloads_refused += 1;
                if surf.downloads_refused <= 8 {
                    self.say(&format!(
                        "surface {surface}: the device's copy was not written to its pages (status {})",
                        status_of(&reply)
                    ));
                }
            }
        }
        let mut surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut inc_downloads = false;
        let SurfaceState { surfaces, writers, .. } = &mut *surf;
        if let Some(now_b) = surfaces.get_mut(&surface) {
            if now_b.serial == serial {
                now_b.syncing = false;
                if result == K_IO_RETURN_SUCCESS {
                    if written {
                        inc_downloads = true;
                    }
                    now_b.writes.retain(|&(queue, seq)| {
                        if !writes.contains(&(queue, seq)) {
                            return true;
                        }
                        writers.remove(&(queue, seq, surface));
                        false
                    });
                    if !read_only {
                        now_b.cpu_gen += 1;
                        unsafe {
                            store64(s.region().add((now_b.offset + K_SURFACE_GEN_AT) as usize), now_b.cpu_gen);
                        }
                    }
                } else if written {
                    now_b.written = true;
                }
            }
        }
        if inc_downloads {
            surf.downloads += 1;
        }
        self.surface_changed.notify_all();
        result
    }

    fn surface_gone(&self, fd: RawFd, surface: u32) -> i32 {
        let mut surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + Duration::from_secs(3);
        let peer_check = Duration::from_millis(100);
        let mut next_check = Instant::now() + peer_check;
        while let Some(block) = surf.surfaces.get(&surface) {
            if block.quarantined {
                return K_IO_RETURN_ABORTED;
            }
            let now = Instant::now();
            if now >= deadline {
                return K_IO_RETURN_TIMEOUT;
            }
            let until = deadline.min(next_check);
            let (guard, _) = self
                .surface_changed
                .wait_timeout(surf, until.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            surf = guard;
            if !surf.surfaces.contains_key(&surface) {
                break;
            }
            if Instant::now() >= next_check {
                drop(surf);
                let is_gone = peer_gone(fd);
                surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
                next_check = Instant::now() + peer_check;
                if is_gone {
                    return K_IO_RETURN_ABORTED;
                }
            }
        }
        K_IO_RETURN_SUCCESS
    }

    // ---- Display events & present -------------------------------------------------------------------------------

    fn display_start_locked(&self, disp: &mut DisplayState) -> bool {
        {
            let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.display_queue != 0 {
                return true;
            }
        }
        if disp.failed {
            return false;
        }
        disp.failed = true;
        let offset = {
            let mut blocks = self.blocks_lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(off) = blocks.take_block(K_DISPLAY_BLOCK, K_PAGE) else {
                self.say("the display: no room for its queue's rings");
                return false;
            };
            off
        };
        let context = {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let ctx = st.next_context;
            st.next_context = if ctx + 1 < K_CONTEXT_NUMBER_LIMIT { ctx + 1 } else { 1 };
            ctx
        };
        self.post_fire(block_grant(RGFX_CMD_BLOCK_GRANT, context, offset, K_DISPLAY_BLOCK));
        let obj_id = ((context as u64) << RGFX_CONTEXT_OBJ_ID_SHIFT) | 1;
        let complete_offset = offset + K_DISPLAY_BLOCK / 2;
        let s = self.started();
        let word = (s.features & 7) | (s.taken & !7u64);
        let sent_flags = rgfx_queue_flags_sent(0, self.deadline_submit, word);
        let msg_len =
            if sent_flags != 0 { SIZEOF_RgfxQueueCreate + SIZEOF_RgfxQueueCreateFlags } else { SIZEOF_RgfxQueueCreate };
        let mut open = message(RGFX_CMD_QUEUE_CREATE, msg_len);
        set(&mut open, RgfxQueueCreate_obj_id, obj_id);
        if self.deadline_submit {
            set(&mut open, RgfxQueueCreate_priority, K_QUEUE_COMPOSITOR as u64);
        }
        set(&mut open, RgfxQueueCreate_submit_offset, offset);
        set(&mut open, RgfxQueueCreate_complete_offset, complete_offset);
        set(&mut open, RgfxQueueCreate_submit_data_size, K_DISPLAY_RING as u64);
        set(&mut open, RgfxQueueCreate_complete_data_size, K_DISPLAY_RING as u64);
        set(&mut open, RgfxQueueCreate_vector, RGFX_CONTROL_VECTOR as u64);
        if sent_flags != 0 {
            set(&mut open[SIZEOF_RgfxQueueCreate..], RgfxQueueCreateFlags_flags, sent_flags as u64);
        }

        unsafe {
            let consumed = load64(s.region().add(complete_offset as usize + K_CONSUMER));
            self.display_consumed.store(consumed, Ordering::Relaxed);
            store32(s.region().add(complete_offset as usize + K_ARMED), 1);
        }
        self.display_complete.store(complete_offset, Ordering::Release);
        let mut reply = Vec::new();
        self.post_wait(open, RGFX_EVT_COMPLETE, &mut reply);
        if status_of(&reply) != RGFX_STATUS_OK {
            self.say(&format!("the display: its queue's create was answered {}", status_of(&reply)));
            self.display_complete.store(0, Ordering::Release);
            return false;
        }
        {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            st.display_context = context;
            st.display_queue = obj_id;
        }
        disp.failed = false;
        self.say(&format!("the display holds context {context}"));
        true
    }

    fn display_event(&self, name: u64) -> u64 {
        let mut disp = self.display_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(e) = st.events.get(&name) else { return 0 };
            if !e.exported {
                return 0;
            }
            if e.display_obj != 0 {
                return e.display_obj;
            }
        }
        if !self.display_start_locked(&mut disp) {
            return 0;
        }
        let (display_context, display_queue) = {
            let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            (st.display_context, st.display_queue)
        };
        disp.ids += 1;
        let obj = ((display_context as u64) << RGFX_CONTEXT_OBJ_ID_SHIFT) | disp.ids;
        {
            let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = st.events.get_mut(&name) {
                e.display_obj = obj;
            } else {
                return 0;
            }
        }
        let mut reply = Vec::new();
        self.post_wait(
            rgfx_shared_event_import_message(obj, name, display_queue),
            RGFX_EVT_SHARED_EVENT_VALUE,
            &mut reply,
        );
        let (status, val) = if reply.len() >= SIZEOF_RgfxSharedEventValue {
            (get32(&reply, RgfxSharedEventValue_status), get(&reply, RgfxSharedEventValue_value))
        } else {
            (RGFX_STATUS_INVALID_ARGUMENT, 0)
        };
        let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(e) = st.events.get_mut(&name) else { return 0 };
        if reply.len() < SIZEOF_RgfxSharedEventValue || status != RGFX_STATUS_OK {
            self.say(&format!("the display: no event of port {name} (status {status})"));
            e.display_obj = 0;
            return 0;
        }
        if e.value < val {
            e.value = val;
        }
        self.verbose(&format!("the display: event {obj:#x} of port {name}, at {val}"));
        obj
    }

    fn display_wait(&self, fd: RawFd, name: u64, value: u64, timeout_ms: u64, now_val: &mut u64) -> i32 {
        if self.display_event(name) == 0 {
            return K_IO_RETURN_NOT_READY;
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let peer_check = Duration::from_millis(200);
        let mut next_check = Instant::now() + peer_check;
        let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(e) = st.events.get(&name) else { return K_IO_RETURN_ABORTED };
            *now_val = e.value;
            if *now_val >= value {
                return K_IO_RETURN_SUCCESS;
            }
            let now = Instant::now();
            if now >= deadline {
                return K_IO_RETURN_TIMEOUT;
            }
            let until = deadline.min(next_check);
            let (guard, _) = self
                .events_changed
                .wait_timeout(st, until.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            if Instant::now() >= next_check {
                drop(st);
                let is_gone = peer_gone(fd);
                st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                next_check = Instant::now() + peer_check;
                if is_gone {
                    return K_IO_RETURN_ABORTED;
                }
            }
        }
    }

    fn display_signal(&self, name: u64, value: u64) -> i32 {
        let obj = self.display_event(name);
        if obj == 0 {
            return K_IO_RETURN_NOT_READY;
        }
        let mut msg = message(RGFX_CMD_SHARED_EVENT_SET_VALUE, SIZEOF_RgfxSharedEventSetValue);
        set(&mut msg, RgfxSharedEventSetValue_obj_id, obj);
        set(&mut msg, RgfxSharedEventSetValue_value, value);
        self.post_fire(msg);
        let mut st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = st.events.get_mut(&name) {
            if e.value < value {
                e.value = value;
            }
        }
        self.events_changed.notify_all();
        K_IO_RETURN_SUCCESS
    }

    fn present(&self, fd: RawFd, surface: u32, copied: &mut u64, since_ns: u64, period_ns: u64, transfer: u32) -> i32 {
        *copied = 0;
        let Some(ref display_out) = self.started().display_out else { return K_IO_RETURN_UNSUPPORTED };
        if surface != 0 && !display_out.showing() && !display_out.wait_showing_if_scanout(Duration::from_millis(50)) {
            self.present_none(Some("the app shows nothing"), 0);
            return K_IO_RETURN_UNSUPPORTED;
        }
        let mut p = self.present_lock.lock().unwrap_or_else(|e| e.into_inner());
        let seqno = match self.post_present_locked(&mut p, surface, transfer) {
            Some(seqno) => seqno,
            None => return K_IO_RETURN_UNSUPPORTED,
        };
        p.replies.insert(seqno, None);
        if surface != 0 {
            display_out.note_presented(since_ns);
        }
        let pending = |p: &mut PresentState| p.replies.get(&seqno).is_some_and(Option::is_none);
        let (guard, timeout) = self
            .copy_changed
            .wait_timeout_while(p, Duration::from_millis(K_PRESENT_DRAWN_MS), pending)
            .unwrap_or_else(|e| e.into_inner());
        p = guard;
        if timeout.timed_out() {
            let n = self.presents_not_drawn.fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 10 || n.is_multiple_of(256) {
                self.say(&format!(
                    "the display: surface {surface}'s present is still in flight after {K_PRESENT_DRAWN_MS} ms ({n} so far)"
                ));
            }
            // SwapEnd is asynchronous. Keep this RPC and the guest's surface hold until Reims
            // answers. A timeout is neither a safe fallback nor a compositor release fence.
            while pending(&mut p) {
                p = self
                    .copy_changed
                    .wait_timeout_while(p, Duration::from_millis(200), pending)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                if pending(&mut p) && peer_gone(fd) {
                    break;
                }
            }
        }
        let reply = p.replies.remove(&seqno).flatten();
        drop(p);
        match reply {
            Some(PresentReply::Rejected) => K_IO_RETURN_UNSUPPORTED,
            Some(PresentReply::Shown) => K_IO_RETURN_SUCCESS,
            Some(PresentReply::Copied) => {
                *copied = 1;
                if since_ns != 0 && period_ns != 0 && self.config.frame_hint {
                    let now = monotonic_ns();
                    if now > since_ns {
                        self.frame_hint.report((now - since_ns) as i64, period_ns as i64);
                    }
                }
                K_IO_RETURN_SUCCESS
            }
            None => K_IO_RETURN_ABORTED, // Peer went away; Reims still owns the pending present.
        }
    }

    fn present_none(&self, why: Option<&str>, releasing: u64) -> bool {
        self.present_none_if(why, |_, block| releasing == 0 || releasing == block)
    }

    fn present_none_if(&self, why: Option<&str>, matches: impl Fn(u32, u64) -> bool) -> bool {
        let mut p = self.present_lock.lock().unwrap_or_else(|e| e.into_inner());
        if p.blank_seqno.is_some() {
            return false;
        }
        let (surface, block) = p.release_target();
        if surface == 0 || !matches(surface, block) {
            return false;
        }
        if let Some(w) = why {
            self.verbose(&format!("the display lets go of surface {surface}: {w}"));
        }
        self.post_present_locked(&mut p, 0, 0).is_some()
    }

    fn post_present_locked(&self, p: &mut PresentState, surface: u32, transfer: u32) -> Option<u64> {
        let mut block = 0;
        let mut cpu_gen = 0;
        if surface != 0 {
            let surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(b) = surf.surfaces.get(&surface) {
                if b.making || b.releasing || b.quarantined {
                    return None;
                }
                block = b.offset;
                cpu_gen = b.cpu_gen;
            }
        }
        let cached = block != 0;
        p.present_ids = p.present_ids.wrapping_add(1);
        // The ring takes a copy and present_lock already protects replies. Avoid allocating
        // a request Vec per frame, including when the surface has a generation trailer.
        const WITH_GEN: usize = RGFX_PRESENT_SURFACE_GEN_OFFSET as usize + SIZEOF_RgfxPresentSurfaceGen;
        let mut storage = [0u8; WITH_GEN];
        let msg_size = if cached { WITH_GEN } else { SIZEOF_RgfxPresentSurface };
        let msg = &mut storage[..msg_size];
        set(msg, RgfxMsgHeader_type, RGFX_CMD_PRESENT_SURFACE as u64);
        set(msg, RgfxMsgHeader_size, msg_size as u64);
        set(msg, RgfxPresentSurface_iosurface_id, surface as u64);
        set(msg, RgfxPresentSurface_flags, u64::from(transfer));
        set(msg, RgfxPresentSurface_transaction_id, p.present_ids as u64);
        if cached {
            set(&mut msg[RGFX_PRESENT_SURFACE_GEN_OFFSET as usize..], RgfxPresentSurfaceGen_cpu_gen, cpu_gen);
        }
        let seqno = self.post_run(msg, 1);
        p.presents.insert(seqno, (surface, block));
        if surface == 0 {
            p.blank_seqno = Some(seqno);
        }
        Some(seqno)
    }

    fn present_answered(&self, seqno: u64, status: u32) -> bool {
        let mut p = self.present_lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some((surface, block)) = p.presents.remove(&seqno) else { return false };
        if p.blank_seqno == Some(seqno) {
            p.blank_seqno = None;
        }
        let answer = if status == RGFX_STATUS_OK {
            p.note_shown(seqno, surface, block);
            PresentReply::Shown
        } else {
            p.presents_refused = p.presents_refused.saturating_add(1);
            if p.presents_refused <= 10 || p.presents_refused.is_multiple_of(256) {
                self.say(&format!(
                    "the display: the present of surface {surface} was answered {status} ({} so far)",
                    p.presents_refused
                ));
            }
            PresentReply::Rejected
        };
        if let Some(reply @ None) = p.replies.get_mut(&seqno) {
            // K_PRESENT_COPIED may already have resolved and signalled this RPC.
            *reply = Some(answer);
            self.copy_changed.notify_all();
        }
        true
    }

    // ---- Trace & verbose accounting -----------------------------------------------------------------------------

    fn note_texture(&self, msg: &[u8]) {
        if msg.len() < SIZEOF_RgfxMsgHeader + 8 {
            return;
        }
        let h_type = get32(msg, RgfxMsgHeader_type);
        let obj_id = u64::from_le_bytes(msg[SIZEOF_RgfxMsgHeader..SIZEOF_RgfxMsgHeader + 8].try_into().unwrap());
        let place = |id: u64, at: u64| {
            let mut tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
            if tr.where_.len() > 200_000 {
                tr.where_.clear();
            }
            tr.where_.insert(id, at);
        };
        let placed = |id: u64| -> Option<u64> {
            let tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
            tr.where_.get(&id).copied()
        };
        if h_type == RGFX_CMD_HEAP_OVER_HOST_MEMORY && msg.len() >= SIZEOF_RgfxHeapOverHostMemory {
            return place(obj_id, get(msg, RgfxHeapOverHostMemory_region_offset));
        } else if h_type == RGFX_CMD_HEAP_OVER_PAGES && msg.len() >= SIZEOF_RgfxHeapOverPages {
            return place(obj_id, get(msg, RgfxHeapOverPages_block_offset));
        } else if h_type == RGFX_CMD_BUFFER_OVER_HOST_MEMORY && msg.len() >= SIZEOF_RgfxBufferOverHostMemory {
            return place(obj_id, get(msg, RgfxBufferOverHostMemory_region_offset));
        } else if h_type == RGFX_CMD_BUFFER_OVER_PAGES && msg.len() >= SIZEOF_RgfxBufferOverPages {
            return place(obj_id, get(msg, RgfxBufferOverPages_block_offset) + get(msg, RgfxBufferOverPages_offset));
        } else if h_type == RGFX_CMD_BUFFER_AT_OFFSET && msg.len() >= SIZEOF_RgfxBufferAtOffset {
            if let Some(heap) = placed(get(msg, RgfxBufferAtOffset_heap_obj_id)) {
                place(obj_id, heap + get(msg, RgfxBufferAtOffset_offset));
            }
            return;
        } else if h_type == RGFX_CMD_BUFFER_MANAGED_AT_OFFSET && msg.len() >= SIZEOF_RgfxBufferManagedAtOffset {
            if let Some(heap) = placed(get(msg, RgfxBufferManagedAtOffset_heap_obj_id)) {
                place(obj_id, heap + get(msg, RgfxBufferManagedAtOffset_offset));
            }
            return;
        }

        let mut wh = (0u32, 0u32);
        let mut format = 0u32;
        let kind: u8;
        let mut memoryless = false;
        let read_desc = |d: &[u8]| -> ((u32, u32), u32) {
            (
                (get32(d, RgfxTextureDescriptor_width), get32(d, RgfxTextureDescriptor_height)),
                get32(d, RgfxTextureDescriptor_pixel_format),
            )
        };
        if h_type == RGFX_CMD_TEXTURE_CREATE && msg.len() >= SIZEOF_RgfxTextureCreate {
            let d = bytes(msg, RgfxTextureCreate_desc);
            (wh, format) = read_desc(d);
            kind = if get(msg, RgfxTextureCreate_heap_obj_id) != 0 { b'h' } else { b'p' };
            memoryless = ((get32(d, RgfxTextureDescriptor_options) >> 4) & 0xf) == 3;
        } else if h_type == RGFX_CMD_TEXTURE_FROM_IOSURFACE && msg.len() >= SIZEOF_RgfxTextureFromIOSurface {
            (wh, format) = read_desc(bytes(msg, RgfxTextureFromIOSurface_desc));
            kind = b'i';
        } else if h_type == RGFX_CMD_MANAGED_TEXTURE_CREATE && msg.len() >= SIZEOF_RgfxManagedTextureCreate {
            (wh, format) = read_desc(bytes(msg, RgfxManagedTextureCreate_desc));
            kind = b'm';
        } else if h_type == RGFX_CMD_TEXTURE_FROM_BUFFER && msg.len() >= SIZEOF_RgfxTextureFromBuffer {
            (wh, format) = read_desc(bytes(msg, RgfxTextureFromBuffer_desc));
            kind = b'b';
        } else if h_type == RGFX_CMD_LINEAR_TEXTURE_FROM_BUFFER && msg.len() >= SIZEOF_RgfxLinearTextureFromBuffer {
            (wh, format) = read_desc(bytes(msg, RgfxLinearTextureFromBuffer_desc));
            kind = b'l';
        } else if h_type == RGFX_CMD_SHARED_TEXTURE_CREATE && msg.len() >= SIZEOF_RgfxSharedTextureCreate {
            (wh, format) = read_desc(bytes(msg, RgfxSharedTextureCreate_desc));
            kind = b's';
        } else if h_type == RGFX_CMD_SHARED_TEXTURE_IMPORT && msg.len() >= SIZEOF_RgfxSharedTextureImport {
            kind = b'x';
        } else if h_type == RGFX_CMD_COMPUTE_PIPELINE_CREATE && msg.len() >= SIZEOF_RgfxComputePipelineCreate {
            let off = get32(msg, RgfxComputePipelineCreate_name_offset) as usize;
            let len = get32(msg, RgfxComputePipelineCreate_name_len) as usize;
            if off > msg.len() || len > msg.len() - off {
                return;
            }
            let mut tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
            if tr.names.len() > 20_000 {
                tr.names.clear();
            }
            tr.names.insert(obj_id, String::from_utf8_lossy(&msg[off..off + len]).into_owned());
            return;
        } else if h_type == RGFX_CMD_RENDER_PIPELINE_CREATE && msg.len() >= SIZEOF_RgfxRenderPipelineCreate {
            let off = get32(msg, RgfxRenderPipelineCreate_fragment_name_offset) as usize;
            let len = get32(msg, RgfxRenderPipelineCreate_fragment_name_len) as usize;
            if off > msg.len() || len > msg.len() - off {
                return;
            }
            let mut tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
            if tr.names.len() > 20_000 {
                tr.names.clear();
            }
            tr.names.insert(obj_id, String::from_utf8_lossy(&msg[off..off + len]).into_owned());
            return;
        } else if h_type == RGFX_CMD_TEXTURE_VIEW && msg.len() >= SIZEOF_RgfxTextureView {
            let parent = get(msg, RgfxTextureView_parent_obj_id);
            let pf = get32(msg, RgfxTextureView_pixel_format);
            let mut tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&sz) = tr.sizes.get(&parent) {
                tr.sizes.insert(obj_id, sz);
            }
            tr.formats.insert(obj_id, pf);
            tr.kinds.insert(obj_id, b'v');
            return;
        } else {
            return;
        }
        let mut tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
        if tr.sizes.len() > 200_000 {
            tr.sizes.clear();
            tr.formats.clear();
            tr.kinds.clear();
        }
        tr.sizes.insert(obj_id, wh);
        tr.formats.insert(obj_id, format);
        tr.kinds.insert(obj_id, if memoryless { kind.to_ascii_uppercase() } else { kind });
    }

    fn note_completed_idx(&self, c: &mut Client, qi: usize, complete: *const u8, producer: u64) -> bool {
        let data = c.queues[qi].create.complete_data_size as u64;
        let last_producer = c.queues[qi].last_producer;
        if data == 0 || producer.wrapping_sub(last_producer) > data {
            return false;
        }
        let queue_obj = c.queues[qi].create.obj_id;
        let mut moved = false;
        let mut at = last_producer;
        while at + 8 <= producer {
            let off = (at % data) as usize;
            let rec = unsafe { complete.add(RGFX_RING_HEADER_SIZE as usize + off) };
            let mut words = [0u8; 8];
            unsafe { std::ptr::copy_nonoverlapping(rec, words.as_mut_ptr(), 8) };
            let w0 = u32::from_le_bytes(words[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(words[4..8].try_into().unwrap());
            if w1 < 8 || w1 % 8 != 0 || (w1 as u64) > data - (at % data) {
                break;
            }
            if self.config.trace && (w1 as usize) >= SIZEOF_RgfxMsgHeader {
                let mut hdr = [0u8; SIZEOF_RgfxMsgHeader];
                unsafe { std::ptr::copy_nonoverlapping(rec, hdr.as_mut_ptr(), hdr.len()) };
                let seqno = get(&hdr, RgfxMsgHeader_seqno);
                let kind = match w0 {
                    RGFX_EVT_CB_COMPLETE => "complete",
                    RGFX_EVT_CB_SUBMITTED => "submitted",
                    RGFX_EVT_CB_SCHEDULED => "scheduled",
                    _ => "other",
                };
                let c_name = &c.shared.name;
                self.say(&format!("rec {c_name}: seq {seqno} {kind} at {:.2}", trace_now_ms()));
            }
            if w0 == RGFX_EVT_CB_COMPLETE && (w1 as usize) >= SIZEOF_RgfxMsgHeader {
                let mut hdr = [0u8; SIZEOF_RgfxMsgHeader];
                unsafe { std::ptr::copy_nonoverlapping(rec, hdr.as_mut_ptr(), hdr.len()) };
                let seqno = get(&hdr, RgfxMsgHeader_seqno);
                if seqno > c.queues[qi].completed {
                    c.queues[qi].completed = seqno;
                    moved = true;
                }
                if (w1 as usize) >= SIZEOF_RgfxCbComplete {
                    let mut done = [0u8; SIZEOF_RgfxCbComplete];
                    unsafe { std::ptr::copy_nonoverlapping(rec, done.as_mut_ptr(), done.len()) };
                    let start_ns = get(&done, RgfxCbComplete_gpu_start_ns);
                    let end_ns = get(&done, RgfxCbComplete_gpu_end_ns);
                    self.note_delivery(c, start_ns, end_ns);
                    if self.config.verbose {
                        self.note_gpu_time(c, start_ns, end_ns);
                        if self.config.trace {
                            let mut tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
                            if tr.trace_base_ns == 0 {
                                tr.trace_base_ns = start_ns;
                            }
                            let c_name = &c.shared.name;
                            let base = tr.trace_base_ns;
                            let text = tr.posted_text.remove(&(queue_obj, seqno));
                            if tr.posted_text.len() > 4096 {
                                tr.posted_text.clear();
                            }
                            self.say(&format!(
                                "cb {c_name}: seq {seqno} from {:.1} ms ran {:.1} ms:{}",
                                (start_ns as f64 - base as f64) / 1e6,
                                (end_ns.saturating_sub(start_ns)) as f64 / 1e6,
                                text.as_deref().unwrap_or(" ?")
                            ));
                        }
                    }
                }
            }
            at += w1 as u64;
        }
        moved
    }

    fn note_posted_idx(&self, c: &mut Client, qi: usize, scratch: &mut Vec<u8>) {
        let s = self.started();
        let ring = unsafe { s.region().add(c.queues[qi].create.submit_offset as usize) };
        let data = c.queues[qi].create.submit_data_size as u64;
        let producer = unsafe { load64(ring.add(K_PRODUCER)) };
        let seen = c.queues[qi].posted_seen;
        if data == 0 || seen == 0 || producer.wrapping_sub(seen) > data {
            c.queues[qi].posted_seen = producer;
            return;
        }
        const K_POSTED_SCRATCH_CAP: usize = 256 << 10;
        let queue_obj = c.queues[qi].create.obj_id;
        let mut at = seen;
        while at + 8 <= producer {
            let off = (at % data) as usize;
            let rec = unsafe { ring.add(RGFX_RING_HEADER_SIZE as usize + off) };
            let mut words = [0u8; 8];
            unsafe { std::ptr::copy_nonoverlapping(rec, words.as_mut_ptr(), 8) };
            let w0 = u32::from_le_bytes(words[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(words[4..8].try_into().unwrap());
            if w1 < 8 || w1 % 8 != 0 || (w1 as u64) > data - (at % data) || (w1 as u64) > producer - at {
                break;
            }
            let mut large_record: Vec<u8> = Vec::new();
            let mut seqno = 0u64;
            let mut use_large = false;
            let mut whole = false;
            if w0 == RGFX_CMD_COMMAND_BUFFER && (w1 as usize) >= SIZEOF_RgfxCommandBuffer {
                let len = w1 as usize;
                let dst = if len <= K_POSTED_SCRATCH_CAP {
                    scratch.resize(len, 0);
                    &mut *scratch
                } else {
                    use_large = true;
                    large_record.resize(len, 0);
                    &mut large_record
                };
                unsafe { std::ptr::copy_nonoverlapping(rec, dst.as_mut_ptr(), len) };
                seqno = get(dst, RgfxMsgHeader_seqno);
                whole = true;
            } else if w0 == RGFX_CMD_COMMAND_BUFFER_IN_REGION && (w1 as usize) >= SIZEOF_RgfxCommandBufferInRegion {
                let mut ref_buf = [0u8; SIZEOF_RgfxCommandBufferInRegion];
                unsafe { std::ptr::copy_nonoverlapping(rec, ref_buf.as_mut_ptr(), ref_buf.len()) };
                seqno = get(&ref_buf, RgfxMsgHeader_seqno);
                let region_offset = get(&ref_buf, RgfxCommandBufferInRegion_region_offset);
                let byte_length = get(&ref_buf, RgfxCommandBufferInRegion_byte_length);
                if byte_length >= SIZEOF_RgfxCommandBuffer as u64
                    && byte_length <= (64u64 << 20)
                    && region_offset <= s.size
                    && byte_length <= s.size - region_offset
                {
                    let len = byte_length as usize;
                    let dst = if len <= K_POSTED_SCRATCH_CAP {
                        scratch.resize(len, 0);
                        &mut *scratch
                    } else {
                        use_large = true;
                        large_record.resize(len, 0);
                        &mut large_record
                    };
                    unsafe {
                        std::ptr::copy_nonoverlapping(s.region().add(region_offset as usize), dst.as_mut_ptr(), len);
                    }
                    whole = true;
                }
            }
            if whole {
                let record: &[u8] = if use_large { &large_record } else { scratch };
                c.posted_buffers += 1;
                c.posted_bytes += record.len() as u64;
                let mut text = String::new();
                let mut kernel = String::new();
                let mut pass_draws = 0u32;
                let mut in_pass = false;
                let mut pipeline_draws = 0u32;
                let end_pass =
                    |in_pass: &mut bool, pass_draws: &mut u32, pipeline_draws: &mut u32, text: &mut String| {
                        if *in_pass {
                            let _ = write!(text, ":{pass_draws}d");
                        }
                        *in_pass = false;
                        *pass_draws = 0;
                        *pipeline_draws = 0;
                    };
                let mut o = SIZEOF_RgfxCommandBuffer;
                while o + SIZEOF_RgfxOpHeader <= record.len() {
                    let op = &record[o..];
                    let tag = get32(op, RgfxOpHeader_tag);
                    let len = get32(op, RgfxOpHeader_len) as usize;
                    if len < SIZEOF_RgfxOpHeader || !len.is_multiple_of(8) || len > record.len() - o {
                        break;
                    }
                    let body = &op[SIZEOF_RgfxOpHeader..len];
                    if tag == 1 {
                        c.passes += 1;
                        if self.config.trace {
                            end_pass(&mut in_pass, &mut pass_draws, &mut pipeline_draws, &mut text);
                            in_pass = true;
                            let mut color_count = 0u32;
                            let mut has_ds = false;
                            if body.len() >= SIZEOF_RgfxRenderPassDesc {
                                color_count = get32(body, RgfxRenderPassDesc_color_count);
                                has_ds = get(body, RgfxRenderPassDesc_depth_texture_obj_id) != 0
                                    || get(body, RgfxRenderPassDesc_stencil_texture_obj_id) != 0;
                            }
                            let (mut c_tex, mut c_load, mut c_store) = (0u64, 0u32, 0u32);
                            if color_count != 0
                                && body.len() >= SIZEOF_RgfxRenderPassDesc + SIZEOF_RgfxRenderPassColorAttachment
                            {
                                let col = &body[SIZEOF_RgfxRenderPassDesc..];
                                c_tex = get(col, RgfxRenderPassColorAttachment_texture_obj_id);
                                c_load = get32(col, RgfxRenderPassColorAttachment_load_action);
                                c_store = get32(col, RgfxRenderPassColorAttachment_store_action);
                            }
                            let (wh, format, kind) = {
                                let tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
                                (
                                    tr.sizes.get(&c_tex).copied().unwrap_or((0, 0)),
                                    tr.formats.get(&c_tex).copied().unwrap_or(0),
                                    tr.kinds.get(&c_tex).copied().filter(|&k| k != 0).unwrap_or(b'?') as char,
                                )
                            };
                            if self.config.trace_draws {
                                let _ = write!(text, " #{:x}/f{format}{kind}", c_tex & 0xffff);
                            }
                            let load_ch = match c_load {
                                1 => 'L',
                                2 => 'C',
                                _ => '-',
                            };
                            let store_ch = match c_store {
                                1 => 'S',
                                0 => '-',
                                _ => 'r',
                            };
                            let _ = write!(
                                text,
                                "{}R{}x{}/{load_ch}{store_ch}{}",
                                if self.config.trace_draws { "" } else { " " },
                                wh.0,
                                wh.1,
                                if has_ds { "+ds" } else { "" }
                            );
                            if self.config.trace_draws {
                                for i in 1..color_count.min(8) {
                                    let att_off =
                                        SIZEOF_RgfxRenderPassDesc + (i as usize) * SIZEOF_RgfxRenderPassColorAttachment;
                                    if body.len() < att_off + SIZEOF_RgfxRenderPassColorAttachment {
                                        break;
                                    }
                                    let more = &body[att_off..];
                                    let m_tex = get(more, RgfxRenderPassColorAttachment_texture_obj_id);
                                    if m_tex == 0 {
                                        continue;
                                    }
                                    let m_load = get32(more, RgfxRenderPassColorAttachment_load_action);
                                    let m_store = get32(more, RgfxRenderPassColorAttachment_store_action);
                                    let (mf, mk) = {
                                        let tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
                                        (
                                            tr.formats.get(&m_tex).copied().unwrap_or(0),
                                            tr.kinds.get(&m_tex).copied().filter(|&k| k != 0).unwrap_or(b'?') as char,
                                        )
                                    };
                                    let lc = match m_load {
                                        1 => 'L',
                                        2 => 'C',
                                        _ => '-',
                                    };
                                    let sc = match m_store {
                                        1 => 'S',
                                        0 => '-',
                                        _ => 'r',
                                    };
                                    let _ = write!(text, "+{i}#{:x}/f{mf}{mk}/{lc}{sc}", m_tex & 0xffff);
                                }
                            }
                        }
                    } else if tag == 2 {
                        c.computes += 1;
                        if self.config.trace {
                            end_pass(&mut in_pass, &mut pass_draws, &mut pipeline_draws, &mut text);
                            text.push_str(" C");
                        }
                    } else if tag == 3 {
                        c.blits += 1;
                        if self.config.trace {
                            end_pass(&mut in_pass, &mut pass_draws, &mut pipeline_draws, &mut text);
                            text.push_str(" B");
                        }
                    } else if self.config.trace && (tag == 5 || tag == 6) && body.len() >= 16 {
                        let b0 = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let b1 = u64::from_le_bytes(body[8..16].try_into().unwrap());
                        end_pass(&mut in_pass, &mut pass_draws, &mut pipeline_draws, &mut text);
                        let _ = write!(text, " {}({b0:x},{b1})", if tag == 5 { "signal" } else { "wait" });
                    } else if self.config.trace_draws
                        && tag == RGFX_OP_RENDER_SET_RENDER_PIPELINE_STATE
                        && body.len() >= 8
                    {
                        let id = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
                        if pass_draws != pipeline_draws {
                            let _ = write!(text, "*{}", pass_draws - pipeline_draws);
                        }
                        pipeline_draws = pass_draws;
                        let name = tr.names.get(&id).map(String::as_str).unwrap_or("?");
                        let _ = write!(text, " {{{name}}}");
                    } else if self.config.trace_draws && tag == RGFX_OP_RENDER_SET_FRAGMENT_TEXTURE && body.len() >= 16
                    {
                        let d0 = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let d1 = u64::from_le_bytes(body[8..16].try_into().unwrap());
                        let tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let wh = tr.sizes.get(&d0).copied().unwrap_or((0, 0));
                        let f = tr.formats.get(&d0).copied().unwrap_or(0);
                        let k = tr.kinds.get(&d0).copied().filter(|&k| k != 0).unwrap_or(b'?') as char;
                        let _ = write!(text, " t{d1}=#{:x}:{}x{}/f{f}{k}", d0 & 0xffff, wh.0, wh.1);
                    } else if self.config.trace_draws && tag == RGFX_OP_RENDER_SET_SCISSOR_RECT && body.len() >= 32 {
                        let d0 = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let d1 = u64::from_le_bytes(body[8..16].try_into().unwrap());
                        let d2 = u64::from_le_bytes(body[16..24].try_into().unwrap());
                        let d3 = u64::from_le_bytes(body[24..32].try_into().unwrap());
                        let _ = write!(text, " s{d0},{d1}+{d2}x{d3}");
                    } else if self.config.trace && tag == RGFX_OP_COMPUTE_SET_COMPUTE_PIPELINE_STATE && body.len() >= 8
                    {
                        let id = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
                        kernel = tr.names.get(&id).cloned().unwrap_or_else(|| "?".to_string());
                        let _ = write!(text, "[{kernel}]");
                    } else if self.config.trace && tag == RGFX_OP_COMPUTE_SET_TEXTURE && body.len() >= 16 {
                        let id = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let wh = tr.sizes.get(&id).copied().unwrap_or((0, 0));
                        let f = tr.formats.get(&id).copied().unwrap_or(0);
                        let _ = write!(text, " t{}x{}/f{f}", wh.0, wh.1);
                        if self.config.trace_draws {
                            let _ = write!(text, "#{:x}", id & 0xffff);
                        }
                    } else if self.config.trace && tag == RGFX_OP_COMPUTE_SET_IMAGEBLOCK_WIDTH && body.len() >= 16 {
                        let d0 = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let d1 = u64::from_le_bytes(body[8..16].try_into().unwrap());
                        let _ = write!(text, " block{d0}x{d1}");
                    } else if self.config.trace
                        && tag == RGFX_OP_COMPUTE_SET_THREADGROUP_MEMORY_LENGTH
                        && body.len() >= 16
                    {
                        let d0 = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let _ = write!(text, " mem{d0}");
                    } else if self.config.trace && tag == RGFX_OP_COMPUTE_SET_BUFFERS && body.len() >= 16 {
                        let d0 = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let d1 = u64::from_le_bytes(body[8..16].try_into().unwrap());
                        for k in 0..d1 {
                            let boff = 16 + (k as usize) * 16;
                            if boff + 16 > body.len() {
                                break;
                            }
                            let b0 = u64::from_le_bytes(body[boff..boff + 8].try_into().unwrap());
                            let b1 = u64::from_le_bytes(body[boff + 8..boff + 16].try_into().unwrap());
                            let loc = {
                                let mut tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
                                let Some(&base) = tr.where_.get(&b0) else { continue };
                                if base.saturating_add(b1).saturating_add(256) > s.size {
                                    continue;
                                }
                                let cnt = tr.shown.entry(kernel.clone()).or_insert(0);
                                let prev = *cnt;
                                *cnt += 1;
                                if prev >= 6 {
                                    continue;
                                }
                                base + b1
                            };
                            let mut raw = [0u8; 256];
                            unsafe {
                                std::ptr::copy_nonoverlapping(s.region().add(loc as usize), raw.as_mut_ptr(), 256);
                            }
                            let mut all = String::new();
                            for &chunk in raw.as_chunks::<4>().0 {
                                let w = u32::from_le_bytes(chunk);
                                if w == 0 {
                                    all.push_str(" 0");
                                } else if w < 65536 {
                                    let _ = write!(all, " #{w}");
                                } else {
                                    let f = f32::from_bits(w);
                                    let _ = write!(all, " {f:.6}");
                                }
                            }
                            self.say(&format!("uniforms of {kernel} at index {}:{all}", d0 + k));
                        }
                    } else if self.config.trace
                        && (tag == RGFX_OP_COMPUTE_DISPATCH_THREADGROUPS || tag == RGFX_OP_COMPUTE_DISPATCH_THREADS)
                        && body.len() >= 48
                    {
                        let d0 = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let d1 = u64::from_le_bytes(body[8..16].try_into().unwrap());
                        let d3 = u64::from_le_bytes(body[24..32].try_into().unwrap());
                        let d4 = u64::from_le_bytes(body[32..40].try_into().unwrap());
                        let _ = write!(
                            text,
                            " {}{d0}x{d1}*{d3}x{d4}",
                            if tag == RGFX_OP_COMPUTE_DISPATCH_THREADS { "grid" } else { "groups" }
                        );
                        c.dispatches += 1;
                    } else if self.config.trace && tag == 8 {
                        end_pass(&mut in_pass, &mut pass_draws, &mut pipeline_draws, &mut text);
                        text.push_str(" ask");
                    } else if (4102..=4113).contains(&tag) {
                        c.draws += 1;
                        pass_draws += 1;
                    } else if (8205..=8208).contains(&tag) {
                        c.dispatches += 1;
                    }
                    o += len;
                }
                if self.config.trace {
                    end_pass(&mut in_pass, &mut pass_draws, &mut pipeline_draws, &mut text);
                    let _ = write!(text, " ({} bytes)", record.len());
                    let mut tr = self.trace_lock.lock().unwrap_or_else(|e| e.into_inner());
                    tr.posted_text.insert((queue_obj, seqno), text);
                }
            }
            at += w1 as u64;
        }
        c.queues[qi].posted_seen = producer;
    }

    /// A completion's delivery: from the GPU's end of a command buffer (the record's own time) to this look at its
    /// record, both on `record_now_ns`'s clock. 1 ms buckets; the line is printed once a second of observations.
    /// Costs a clock read and an array increment per completion, and changes no wait, poll or present.
    ///
    /// The gap is an upper bound, not the delivery itself: the decoder splits a command buffer between encoders by
    /// itself (`reims-vgpu`'s `decode/split.rs`), and the record's end falls before the last part's own end by the
    /// GPU's waits between parts (`wire.rs` `RgfxCbComplete`), so a gap measured from it counts those waits too.
    /// The host cannot tell such a buffer apart: it does not offer `RGFX_FEATURE_CB_PARTS`, so no
    /// `RGFX_CMD_COMMAND_BUFFER_PART` reaches it.
    fn note_delivery(&self, c: &mut Client, start_ns: u64, end_ns: u64) {
        self.note_delivery_at(c, start_ns, end_ns, record_now_ns());
    }

    fn note_delivery_at(&self, c: &mut Client, start_ns: u64, end_ns: u64, now: u64) {
        if start_ns == 0 || end_ns < start_ns {
            return; // The producer did not provide a run.
        }
        // The context's creation predates every possible submission, even on a directly published ring.
        // A common offset on both timestamps leaves an independently plausible duration intact.
        let run = end_ns - start_ns;
        if run <= now.saturating_sub(c.context_created_ns) {
            c.lat_run_ns = c.lat_run_ns.saturating_add(run);
        }
        if start_ns < c.context_created_ns || end_ns > now {
            c.lat_rejected = c.lat_rejected.saturating_add(1);
        } else {
            let gap_ms = (now - end_ns) / 1_000_000;
            c.lat_count += 1;
            c.lat_sum_ms += gap_ms;
            c.lat_max_ms = c.lat_max_ms.max(gap_ms);
            c.lat_ms[gap_ms.min(255) as usize] += 1;
        }
        if c.lat_first_ns == 0 {
            c.lat_first_ns = now;
        }
        if now - c.lat_first_ns < 1_000_000_000 {
            return;
        }
        // A ceiling rank, so that a percentile of a small sample is a bucket that holds a sample (p50 of one is
        // that one), and a flag each so bucket 0 - under a millisecond - is reported as 0 rather than read as
        // "not found".
        let rank = |n: u64, p: u64| (n * p).div_ceil(100);
        let want50 = rank(c.lat_count, 50);
        let want95 = rank(c.lat_count, 95);
        let want99 = rank(c.lat_count, 99);
        let (mut p50, mut p95, mut p99, mut seen) = (0u64, 0u64, 0u64, 0u64);
        let (mut got50, mut got95, mut got99) = (false, false, false);
        for (i, &count) in c.lat_ms.iter().enumerate() {
            seen += count;
            if !got50 && seen >= want50 {
                p50 = i as u64;
                got50 = true;
            }
            if !got95 && seen >= want95 {
                p95 = i as u64;
                got95 = true;
            }
            if !got99 && seen >= want99 {
                p99 = i as u64;
                got99 = true;
            }
        }
        self.say(&format!(
            "delivery (an upper bound: a buffer split between encoders counts its later parts): {}: {} completions \
             over a {:.1} s window, the GPU ran {:.1} ms, placed samples seen this long after the GPU ended it: p50 \
             {} ms, p95 {} ms, p99 {} ms, max {} ms, mean {} ms; {} placements rejected",
            c.shared.name,
            c.lat_count,
            (now - c.lat_first_ns) as f64 / 1e9,
            c.lat_run_ns as f64 / 1e6,
            p50,
            p95,
            p99,
            c.lat_max_ms,
            c.lat_sum_ms / c.lat_count.max(1),
            c.lat_rejected
        ));
        c.lat_first_ns = now;
        c.lat_ms.fill(0);
        c.lat_count = 0;
        c.lat_sum_ms = 0;
        c.lat_max_ms = 0;
        c.lat_run_ns = 0;
        c.lat_rejected = 0;
    }

    fn note_gpu_time(&self, c: &mut Client, start_ns: u64, end_ns: u64) {
        if start_ns == 0 || end_ns < start_ns {
            return;
        }
        if c.gpu_first_ns == 0 {
            c.gpu_first_ns = start_ns;
        }
        c.gpu_buffers += 1;
        let dur = end_ns - start_ns;
        c.gpu_ns += dur;
        if dur > c.gpu_longest_ns {
            c.gpu_longest_ns = dur;
        }
        if end_ns > c.gpu_last_ns {
            c.gpu_last_ns = end_ns;
        }
        if c.gpu_last_ns - c.gpu_first_ns < 1_000_000_000 {
            return;
        }
        self.verbose(&format!(
            "the GPU: {}: {} command buffers in {:.2} s, {:.1} ms of the GPU's time (longest {:.1}); posted {} \
             ({} KiB): {} render passes, {} draws, {} blit and {} compute encoders, {} dispatches",
            c.shared.name,
            c.gpu_buffers,
            (c.gpu_last_ns - c.gpu_first_ns) as f64 / 1e9,
            c.gpu_ns as f64 / 1e6,
            c.gpu_longest_ns as f64 / 1e6,
            c.posted_buffers,
            c.posted_bytes >> 10,
            c.passes,
            c.draws,
            c.blits,
            c.computes,
            c.dispatches
        ));
        c.gpu_buffers = 0;
        c.gpu_ns = 0;
        c.gpu_longest_ns = 0;
        c.gpu_first_ns = 0;
        c.gpu_last_ns = 0;
        c.posted_buffers = 0;
        c.posted_bytes = 0;
        c.passes = 0;
        c.computes = 0;
        c.blits = 0;
        c.draws = 0;
        c.dispatches = 0;
    }

    // ---- SIGUSR1 dump -------------------------------------------------------------------------------------------

    /// The last records of a ring, as `"type/seqno"` (an answer's command buffer after `':'`).
    ///
    /// # Safety
    /// `ring` must point to a valid `RgfxRingHeader` followed by at least `data` bytes.
    pub unsafe fn records(ring: *const u8, data: u64) -> String {
        let producer = unsafe { load64(ring.add(K_PRODUCER)) };
        if producer > data {
            return "wrapped".to_string();
        }
        let mut all = String::new();
        let mut at = 0u64;
        while at + 8 <= producer {
            let rec = unsafe { ring.add(RGFX_RING_HEADER_SIZE as usize + at as usize) };
            let mut words = [0u8; 8];
            unsafe { std::ptr::copy_nonoverlapping(rec, words.as_mut_ptr(), 8) };
            let w0 = u32::from_le_bytes(words[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(words[4..8].try_into().unwrap());
            if w1 < 8 || w1 % 8 != 0 {
                break;
            }
            let mut seqno = 0u64;
            let mut object = 0u64;
            if w1 >= 16 {
                let mut b = [0u8; 8];
                unsafe { std::ptr::copy_nonoverlapping(rec.add(8), b.as_mut_ptr(), 8) };
                seqno = u64::from_le_bytes(b);
            }
            if w1 >= 24 {
                let mut b = [0u8; 8];
                unsafe { std::ptr::copy_nonoverlapping(rec.add(16), b.as_mut_ptr(), 8) };
                object = u64::from_le_bytes(b);
            }
            let _ = write!(all, "{w0}/{seqno}:{:x}({w1}) ", object & 0xffff_ffff);
            if w0 == RGFX_CMD_COMMAND_BUFFER && (w1 as usize) >= SIZEOF_RgfxCommandBuffer {
                all.push('{');
                let ops = unsafe { rec.add(SIZEOF_RgfxCommandBuffer) };
                let ops_len = w1 as usize - SIZEOF_RgfxCommandBuffer;
                let mut o = 0usize;
                while o + SIZEOF_RgfxOpHeader <= ops_len {
                    let mut h = [0u8; SIZEOF_RgfxOpHeader];
                    unsafe { std::ptr::copy_nonoverlapping(ops.add(o), h.as_mut_ptr(), h.len()) };
                    let tag = get32(&h, RgfxOpHeader_tag);
                    let len = get32(&h, RgfxOpHeader_len) as usize;
                    if len < SIZEOF_RgfxOpHeader || !len.is_multiple_of(8) {
                        break;
                    }
                    let _ = write!(all, "{tag}");
                    if len > SIZEOF_RgfxOpHeader && len <= SIZEOF_RgfxOpHeader + 32 {
                        all.push('[');
                        let mut b = SIZEOF_RgfxOpHeader;
                        while b + 8 <= len && o + b + 8 <= ops_len {
                            let mut v = [0u8; 8];
                            unsafe { std::ptr::copy_nonoverlapping(ops.add(o + b), v.as_mut_ptr(), 8) };
                            let _ = write!(all, "{:x} ", u64::from_le_bytes(v));
                            b += 8;
                        }
                        all.push(']');
                    }
                    all.push(' ');
                    o += len;
                }
                all.push_str("} ");
            }
            at += w1 as u64;
        }
        if all.len() > 6000 {
            let start = all.len() - 6000;
            all = format!("... {}", &all[start..]);
        }
        all
    }

    /// SIGUSR1: where every client's rings stand, for a guest that waits and is not answered.
    pub fn dump(&self) {
        let Some(s) = self.started.get() else {
            self.say("not started");
            return;
        };
        {
            let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            self.say(&format!(
                "display: context {}, queue {:#x}, {} event ports",
                st.display_context,
                st.display_queue,
                st.events.len()
            ));
            for (&name, e) in &st.events {
                if e.exported || e.display_obj != 0 {
                    self.say(&format!(
                        "  event port {name}:{} display event {:#x} value {}",
                        if e.exported { "" } else { " not exported," },
                        e.display_obj,
                        e.value
                    ));
                }
            }
        }
        {
            let p = self.present_lock.lock().unwrap_or_else(|e| e.into_inner());
            for (&seqno, &(surface, _)) in &p.presents {
                self.say(&format!("  the present of surface {surface} (control message {seqno}) is not answered"));
            }
        }
        {
            let surf = self.surface_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.say(&format!(
                "surfaces: {} blocks in place; {} made, {} locks, {} downloads",
                surf.surfaces.len(),
                surf.serials,
                surf.locks,
                surf.downloads
            ));
            for (&id, b) in &surf.surfaces {
                self.say(&format!(
                    "  surface {id}: block {:#x}, {} KiB at {:#x}, {} holders, generation {}{}{}{}{}, {} writes pending",
                    b.offset,
                    b.length >> 10,
                    b.ram_offset,
                    b.holds.len(),
                    b.cpu_gen,
                    if b.making { ", making" } else { "" },
                    if b.releasing { ", releasing" } else { "" },
                    if b.quarantined { ", quarantined" } else { "" },
                    if b.written { ", written" } else { "" },
                    b.writes.len()
                ));
            }
        }
        let raised = self.irq_lock.lock().unwrap_or_else(|e| e.into_inner()).raised;
        let st = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            self.say(&format!(
                "control ring: posted {} taken by the host {} (idle {}); answers {} taken {} (armed {}); raised \
                 {raised}",
                load64(s.ring0_submit().add(K_PRODUCER)),
                load64(s.ring0_submit().add(K_CONSUMER)),
                load32(s.ring0_submit().add(K_CONSUMER_IDLE)),
                load64(s.ring0_complete().add(K_PRODUCER)),
                load64(s.ring0_complete().add(K_CONSUMER)),
                load32(s.ring0_complete().add(K_ARMED)),
            ));
        }
        for (&seqno, w) in &st.waiters {
            self.say(&format!(
                "  control message {seqno} (type {}) waits for its answer (type {})",
                w.sent_type, w.type_
            ));
        }
        for (&id, c) in &st.clients {
            self.say(&format!(
                "client {id} ({}): context {}, {} queues, {} calls in flight, wakes {}{}",
                c.shared.name,
                c.context,
                c.queues.len(),
                c.calls,
                c.wakes,
                if c.shared.closed.load(Ordering::Acquire) { ", closing" } else { "" }
            ));
            for q in &c.queues {
                let submit = unsafe { s.region().add(q.create.submit_offset as usize) };
                let complete = unsafe { s.region().add(q.create.complete_offset as usize) };
                unsafe {
                    self.say(&format!(
                        "  queue {:#x}: posted {} taken by the host {} (idle {}); answers {} taken {} (armed {}), \
                         last look {}",
                        q.create.obj_id,
                        load64(submit.add(K_PRODUCER)),
                        load64(submit.add(K_CONSUMER)),
                        load32(submit.add(K_CONSUMER_IDLE)),
                        load64(complete.add(K_PRODUCER)),
                        load64(complete.add(K_CONSUMER)),
                        load32(complete.add(K_ARMED)),
                        q.last_producer
                    ));
                }
                for (which, ring, len) in [
                    ("posted", submit as *const u8, q.create.submit_data_size as u64),
                    ("answers", complete as *const u8, q.create.complete_data_size as u64),
                ] {
                    let all = unsafe { Self::records(ring, len) };
                    let mut at = 0;
                    while at < all.len() {
                        let end = (at + 700).min(all.len());
                        self.say(&format!("    {which}: {}", &all[at..end]));
                        at = end;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rgfx::bytes_mut;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    fn quiet(_: &str) {}

    struct FakeDevice {
        region: usize,
        size: u64,
        features: u64,
        features_ext: u32,
        status: AtomicU32,
        driver_lo: AtomicU32,
        driver_hi: AtomicU32,
        doorbells: Mutex<Vec<u32>>,
        on_control_doorbell: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    }

    impl FakeDevice {
        fn new(region: *mut u8, size: u64, features: u64) -> Arc<Self> {
            Arc::new(Self {
                region: region as usize,
                size,
                features,
                features_ext: 0x1234,
                status: AtomicU32::new(0),
                driver_lo: AtomicU32::new(0),
                driver_hi: AtomicU32::new(0),
                doorbells: Mutex::new(Vec::new()),
                on_control_doorbell: Mutex::new(None),
            })
        }

        fn push_control_reply(&self, host: &Host, reply: &[u8]) {
            let ring = unsafe { (self.region as *mut u8).add(RGFX_CONTROL_COMPLETE_OFFSET as usize) };
            let data = RGFX_CONTROL_RING_DATA_SIZE;
            let mut prod = unsafe { load64(ring.add(K_PRODUCER)) };
            let left = data - (prod % data);
            if left < reply.len() as u64 {
                let mut words = [0u8; 8];
                words[0..4].copy_from_slice(&RGFX_MSG_PAD.to_le_bytes());
                words[4..8].copy_from_slice(&(left as u32).to_le_bytes());
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        words.as_ptr(),
                        ring.add(RGFX_RING_HEADER_SIZE as usize + (prod % data) as usize),
                        8,
                    );
                }
                prod += left;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    reply.as_ptr(),
                    ring.add(RGFX_RING_HEADER_SIZE as usize + (prod % data) as usize),
                    reply.len(),
                );
            }
            prod += reply.len() as u64;
            unsafe { store64(ring.add(K_PRODUCER), prod) };
            std::sync::atomic::fence(Ordering::SeqCst);
            host.raise(RGFX_CONTROL_VECTOR);
        }

        /// Drains all newly submitted control-ring messages and calls `handle(type, seqno, bytes)`.
        fn drain_control(&self, mut handle: impl FnMut(u32, u64, &[u8])) {
            let ring = unsafe { (self.region as *mut u8).add(RGFX_CONTROL_SUBMIT_OFFSET as usize) };
            let data = RGFX_CONTROL_RING_DATA_SIZE;
            let prod = unsafe { load64(ring.add(K_PRODUCER)) };
            let mut cons = unsafe { load64(ring.add(K_CONSUMER)) };
            while cons != prod {
                let rec = unsafe { ring.add(RGFX_RING_HEADER_SIZE as usize + (cons % data) as usize) };
                let mut words = [0u8; 8];
                unsafe { std::ptr::copy_nonoverlapping(rec, words.as_mut_ptr(), 8) };
                let ty = u32::from_le_bytes(words[0..4].try_into().unwrap());
                let sz = u32::from_le_bytes(words[4..8].try_into().unwrap()) as usize;
                let mut buf = vec![0u8; sz];
                unsafe { std::ptr::copy_nonoverlapping(rec, buf.as_mut_ptr(), sz) };
                cons += sz as u64;
                unsafe { store64(ring.add(K_CONSUMER), cons) };
                if ty != RGFX_MSG_PAD && sz >= SIZEOF_RgfxMsgHeader {
                    let seqno = get(&buf, RgfxMsgHeader_seqno);
                    handle(ty, seqno, &buf);
                }
            }
        }
    }

    struct ArcDev(Arc<FakeDevice>);
    impl DeviceOps for ArcDev {
        fn mmio_read(&self, offset: u32) -> u32 {
            match offset {
                RGFX_REG_MAGIC => RGFX_MAGIC,
                RGFX_REG_VERSION => RGFX_VERSION,
                RGFX_REG_REGION_SIZE_LO => self.0.size as u32,
                RGFX_REG_REGION_SIZE_HI => (self.0.size >> 32) as u32,
                RGFX_REG_FEATURES_LO => self.0.features as u32,
                RGFX_REG_FEATURES_HI => (self.0.features >> 32) as u32,
                RGFX_REG_FEATURES_EXT => self.0.features_ext,
                RGFX_REG_STATUS => self.0.status.load(Ordering::SeqCst),
                RGFX_REG_DRIVER_FEATURES_LO => self.0.driver_lo.load(Ordering::SeqCst),
                RGFX_REG_DRIVER_FEATURES_HI => self.0.driver_hi.load(Ordering::SeqCst),
                _ => 0,
            }
        }
        fn mmio_write_taking(&self, offset: u32, value: u32) {
            match offset {
                RGFX_REG_STATUS => self.0.status.store(value, Ordering::SeqCst),
                RGFX_REG_DRIVER_FEATURES_LO => self.0.driver_lo.store(value, Ordering::SeqCst),
                RGFX_REG_DRIVER_FEATURES_HI => self.0.driver_hi.store(value, Ordering::SeqCst),
                RGFX_REG_DOORBELL => {
                    self.0.doorbells.lock().unwrap().push(value);
                    if value == RGFX_CONTROL_RING_ID {
                        if let Some(ref f) = *self.0.on_control_doorbell.lock().unwrap() {
                            f();
                        }
                    }
                }
                _ => {}
            }
        }
    }

    struct TestHarness {
        host: Arc<Host>,
        dev: Arc<FakeDevice>,
        ram: *mut c_void,
        region: *mut u8,
        region_size: usize,
        region_fd: OwnedFd,
    }

    impl Drop for TestHarness {
        fn drop(&mut self) {
            self.host.stop_service.store(true, Ordering::Release);
            self.host.raise(RGFX_CONTROL_VECTOR);
            // A reply wakes its caller before the IRQ thread finishes walking the rings.
            // Stop and join it before the harness gives the mapping back to the next test.
            let service = self.host.service.lock().unwrap().take().unwrap();
            let result = service.join();
            self.dev.on_control_doorbell.lock().unwrap_or_else(|e| e.into_inner()).take();
            unsafe {
                if !self.ram.is_null() {
                    let started = self.host.started();
                    libc::munmap(self.ram, started.ram_size as usize);
                    libc::close(started.ram_fd);
                }
                libc::munmap(self.region as *mut c_void, self.region_size);
            }
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }

    impl TestHarness {
        fn new(features: u64, with_surface_ram: bool) -> Self {
            let region_size = (RGFX_CONTEXT_ALLOCATIONS_OFFSET + RGFX_CURSOR_SPAN + 0x10_0000) as usize;
            let fd = unsafe {
                let name = CString::new("test-region").unwrap();
                let fd = libc::syscall(libc::SYS_memfd_create, name.as_ptr(), libc::MFD_CLOEXEC as c_uint) as RawFd;
                assert!(fd >= 0);
                assert_eq!(libc::ftruncate(fd, region_size as libc::off_t), 0);
                fd
            };
            let region = unsafe {
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    region_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                );
                assert_ne!(p, libc::MAP_FAILED);
                p as *mut u8
            };
            // Mark control submit ring consumer idle so every post rings doorbell 0.
            unsafe {
                store32(region.add(RGFX_CONTROL_SUBMIT_OFFSET as usize + K_CONSUMER_IDLE), 1);
                let info =
                    std::slice::from_raw_parts_mut(region.add(RGFX_DEVICE_INFO_OFFSET as usize), SIZEOF_RgfxDeviceInfo);
                set(info, RgfxDeviceInfo_version, RGFX_DEVICE_INFO_VERSION as u64);
                set(info, RgfxDeviceInfo_min_linear_alignment_bgra8, 256);
            }
            let dev = FakeDevice::new(region, region_size as u64, features);
            let host = Host::new(HostConfig::default(), quiet);
            let (ram_fd, ram_size, ram) =
                if with_surface_ram { host.alloc_surface_ram(1024 * 1024) } else { (-1, 0, std::ptr::null_mut()) };
            let ok = host.finish_start(
                Box::new(ArcDev(Arc::clone(&dev))),
                region,
                region_size as u64,
                Some(fd),
                None,
                ram_fd,
                ram_size,
            );
            assert!(ok);
            Self { host, dev, ram, region, region_size, region_fd: unsafe { OwnedFd::from_raw_fd(fd) } }
        }

        fn rpc(
            &self,
            sock: RawFd,
            rq: &gpulink::Request,
            payload: &[u8],
        ) -> (gpulink::Reply, Vec<u8>, Option<OwnedFd>) {
            let hdr = rq.encode();
            let mut pkt = Vec::with_capacity(hdr.len() + payload.len());
            pkt.extend_from_slice(&hdr);
            pkt.extend_from_slice(payload);
            let n = unsafe { libc::send(sock, pkt.as_ptr() as *const c_void, pkt.len(), libc::MSG_NOSIGNAL) };
            assert_eq!(n, pkt.len() as isize);

            let mut buf = vec![0u8; gpulink::REPLY_SIZE + gpulink::STRUCT_MAX];
            let mut iov = libc::iovec { iov_base: buf.as_mut_ptr() as *mut c_void, iov_len: buf.len() };
            let mut control = [0u64; 8];
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr() as *mut c_void;
            msg.msg_controllen = std::mem::size_of_val(&control) as _;
            let got = unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) };
            assert!(got >= gpulink::REPLY_SIZE as isize);
            let mut recvd_fd = None;
            unsafe {
                let mut c = libc::CMSG_FIRSTHDR(&msg);
                while !c.is_null() {
                    if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                        let mut fd: RawFd = -1;
                        std::ptr::copy_nonoverlapping(libc::CMSG_DATA(c), &mut fd as *mut RawFd as *mut u8, 4);
                        if fd >= 0 {
                            recvd_fd = Some(OwnedFd::from_raw_fd(fd));
                        }
                    }
                    c = libc::CMSG_NXTHDR(&msg, c);
                }
            }
            let rp = gpulink::Reply::decode(&buf[..gpulink::REPLY_SIZE]).unwrap();
            let out = buf[gpulink::REPLY_SIZE..got as usize].to_vec();
            (rp, out, recvd_fd)
        }
    }

    #[test]
    fn teardown_joins_the_irq_thread_and_releases_doorbell_captures() {
        let h = TestHarness::new(0, true);
        let host = Arc::downgrade(&h.host);
        let captured = Arc::clone(&h.host);
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || captured.raise(RGFX_CONTROL_VECTOR)));
        h.host.raise(RGFX_CONTROL_VECTOR);
        drop(h);
        assert!(host.upgrade().is_none());
    }

    #[test]
    fn record_layout_is_48_bytes() {
        assert_eq!(std::mem::size_of::<Record>(), Record::SIZE);
        let r = Record { magic: K_RECORD_MAGIC, wire_version: RGFX_VERSION, region_size: 4096, ..Default::default() };
        let b = r.encode();
        assert_eq!(&b[0..4], &K_RECORD_MAGIC.to_le_bytes());
        assert_eq!(u64::from_le_bytes(b[8..16].try_into().unwrap()), 4096);
    }

    #[test]
    fn pipeline_refusal_key_ignores_obj_id_and_seqno() {
        let mut m1 = message(RGFX_CMD_COMPUTE_PIPELINE_CREATE, SIZEOF_RgfxComputePipelineCreate + 16);
        set(&mut m1, RgfxMsgHeader_seqno, 1);
        m1[16..24].copy_from_slice(&0x100u64.to_le_bytes()); // obj_id
        set(&mut m1, RgfxComputePipelineCreate_function_library_obj_id, 0x200);
        set(&mut m1, RgfxComputePipelineCreate_name_offset, SIZEOF_RgfxComputePipelineCreate as u64);
        set(&mut m1, RgfxComputePipelineCreate_name_len, 6);
        m1[SIZEOF_RgfxComputePipelineCreate..SIZEOF_RgfxComputePipelineCreate + 6].copy_from_slice(b"kernel");

        let mut m2 = m1.clone();
        set(&mut m2, RgfxMsgHeader_seqno, 999);
        m2[16..24].copy_from_slice(&0x999u64.to_le_bytes()); // different obj_id
        assert_eq!(
            pipeline_refusal_key(RGFX_CMD_COMPUTE_PIPELINE_CREATE, &m1),
            pipeline_refusal_key(RGFX_CMD_COMPUTE_PIPELINE_CREATE, &m2)
        );
        // Changing library changes the key.
        set(&mut m2, RgfxComputePipelineCreate_function_library_obj_id, 0x201);
        assert_ne!(
            pipeline_refusal_key(RGFX_CMD_COMPUTE_PIPELINE_CREATE, &m1),
            pipeline_refusal_key(RGFX_CMD_COMPUTE_PIPELINE_CREATE, &m2)
        );
        // Mesh pipeline is not keyed.
        assert_eq!(pipeline_refusal_key(RGFX_CMD_MESH_RENDER_PIPELINE_CREATE, &m1), None);
    }

    #[test]
    fn last_library_chunk_detects_end_and_overflow() {
        let mut m = message(RGFX_CMD_LIBRARY_FROM_REGION, SIZEOF_RgfxLibraryFromRegion);
        set(&mut m, RgfxLibraryFromRegion_chunk_offset, 0);
        set(&mut m, RgfxLibraryFromRegion_byte_length, 100);
        set(&mut m, RgfxLibraryFromRegion_total_length, 200);
        assert!(!last_library_chunk(&m));
        set(&mut m, RgfxLibraryFromRegion_chunk_offset, 100);
        assert!(last_library_chunk(&m));
        set(&mut m, RgfxLibraryFromRegion_chunk_offset, u64::MAX - 10);
        assert!(last_library_chunk(&m));
    }

    #[test]
    fn hello_open_context_alloc_free_and_batch_flow() {
        let h = TestHarness::new(RGFX_FEATURE_SHARED_EVENT_NAMES | RGFX_FEATURE_SMALL_ID_CHUNKS, false);
        let dev_cb = Arc::clone(&h.dev);
        let host_cb = Arc::clone(&h.host);
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            dev_cb.drain_control(|ty, seqno, _| {
                if ty == RGFX_CMD_BLOCK_RELEASE || ty == RGFX_CMD_CONTEXT_CLOSE || ty == RGFX_CMD_QUEUE_CREATE {
                    let mut rep = message(RGFX_EVT_COMPLETE, SIZEOF_RgfxComplete);
                    set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxComplete as u64);
                    set(&mut rep, RgfxMsgHeader_seqno, seqno);
                    set(&mut rep, RgfxComplete_status, RGFX_STATUS_OK as u64);
                    dev_cb.push_control_reply(&host_cb, &rep);
                }
            });
        }));

        let mut sv = [0; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) },
            0
        );
        let client_fd = unsafe { OwnedFd::from_raw_fd(sv[0]) };
        let host_srv = Arc::clone(&h.host);
        let srv_fd = sv[1];
        let server = std::thread::spawn(move || host_srv.serve(srv_fd));

        // HELLO
        let rq = gpulink::Request { magic: gpulink::MAGIC, op: gpulink::HELLO, ..Default::default() };
        let (rp, out, fd) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);
        assert!(fd.is_none());
        assert_eq!(out.len(), Record::SIZE + SIZEOF_RgfxDeviceInfo + SIZEOF_RgfxVideoCaps);
        assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), K_RECORD_MAGIC);

        // OPEN
        let rq = gpulink::Request { magic: gpulink::MAGIC, op: gpulink::OPEN, ..Default::default() };
        let (rp, _, region_fd) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);
        assert!(rp.client >= 1);
        assert!(region_fd.is_some());

        // Features
        let rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodFeatures,
            scalars_out: 3,
            ..Default::default()
        };
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);
        assert_ne!(rp.out[1] & kRgfxKextFeatureSubmitBatch, 0);
        assert_ne!(rp.out[1] & kRgfxKextFeatureSharedEvents, 0);
        assert_eq!(rp.out[2], kRgfxSelectorMap);

        // OpenContext (6 outputs)
        let rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodOpenContext,
            scalars_out: 6,
            ..Default::default()
        };
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);
        let ctx = rp.out[0];
        assert_eq!(ctx, 1);
        assert_eq!(rp.out[1], 1u64 << RGFX_CONTEXT_OBJ_ID_SHIFT);
        assert_eq!(rp.out[4], h.region_size as u64);

        // Alloc + Free
        let mut rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodAlloc,
            scalars_in: 2,
            scalars_out: 1,
            ..Default::default()
        };
        rq.input[0] = 0x8000;
        rq.input[1] = K_PAGE;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);
        let block_off = rp.out[0];
        assert_eq!(rp.map_offset, block_off);
        assert_eq!(rp.map_size, 0x8000);

        // Doorbell rejects control ring 0
        let mut rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodDoorbell,
            scalars_in: 1,
            ..Default::default()
        };
        rq.input[0] = RGFX_CONTROL_RING_ID as u64;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_BAD_ARGUMENT);

        // SubmitBatch with one OBJECT_DESTROY
        let mut destroy = object_destroy((ctx << RGFX_CONTEXT_OBJ_ID_SHIFT) | 99);
        set(&mut destroy, RgfxMsgHeader_size, SIZEOF_RgfxObjectDestroy as u64);
        let rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodSubmitBatch,
            scalars_in: 0,
            scalars_out: 1,
            struct_in_size: destroy.len() as u32,
            ..Default::default()
        };
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &destroy);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);
        assert_eq!(rp.out[0], 1);

        // Free block
        let mut rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodFree,
            scalars_in: 1,
            ..Default::default()
        };
        rq.input[0] = block_off;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);

        // Dump runs cleanly without deadlocking.
        h.host.dump();

        // Close client socket -> triggers detach + close_context.
        drop(client_fd);
        server.join().unwrap();
        let _ = h.region_fd.as_raw_fd();
    }

    #[test]
    fn size_cache_and_refusal_cache_avoid_second_post() {
        let h = TestHarness::new(0, false);
        let posts = Arc::new(AtomicU32::new(0));
        let dev_cb = Arc::clone(&h.dev);
        let host_cb = Arc::clone(&h.host);
        let posts_cb = Arc::clone(&posts);
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            dev_cb.drain_control(|ty, seqno, msg| {
                posts_cb.fetch_add(1, Ordering::SeqCst);
                if ty == RGFX_CMD_HEAP_TEXTURE_SIZE_AND_ALIGN {
                    let mut rep = message(RGFX_EVT_SIZE_AND_ALIGN, SIZEOF_RgfxSizeAndAlign);
                    set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxSizeAndAlign as u64);
                    set(&mut rep, RgfxMsgHeader_seqno, seqno);
                    set(&mut rep, RgfxSizeAndAlign_status, RGFX_STATUS_OK as u64);
                    dev_cb.push_control_reply(&host_cb, &rep);
                } else if ty == RGFX_CMD_COMPUTE_PIPELINE_CREATE {
                    let obj_id =
                        u64::from_le_bytes(msg[SIZEOF_RgfxMsgHeader..SIZEOF_RgfxMsgHeader + 8].try_into().unwrap());
                    let mut rep = message(RGFX_EVT_PIPELINE_REFLECTION, SIZEOF_RgfxPipelineReflection);
                    set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxPipelineReflection as u64);
                    set(&mut rep, RgfxMsgHeader_seqno, seqno);
                    set(&mut rep, RgfxPipelineReflection_obj_id, obj_id);
                    set(&mut rep, RgfxPipelineReflection_status, RGFX_STATUS_REFUSED as u64);
                    dev_cb.push_control_reply(&host_cb, &rep);
                } else if ty == RGFX_CMD_CONTEXT_CLOSE {
                    let mut rep = message(RGFX_EVT_COMPLETE, SIZEOF_RgfxComplete);
                    set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxComplete as u64);
                    set(&mut rep, RgfxMsgHeader_seqno, seqno);
                    set(&mut rep, RgfxComplete_status, RGFX_STATUS_OK as u64);
                    dev_cb.push_control_reply(&host_cb, &rep);
                }
            });
        }));

        let mut sv = [0; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) },
            0
        );
        let client_fd = unsafe { OwnedFd::from_raw_fd(sv[0]) };
        let host_srv = Arc::clone(&h.host);
        let srv_fd = sv[1];
        let server = std::thread::spawn(move || host_srv.serve(srv_fd));

        let (rp, _, _) = h.rpc(
            client_fd.as_raw_fd(),
            &gpulink::Request { magic: gpulink::MAGIC, op: gpulink::OPEN, ..Default::default() },
            &[],
        );
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);
        let (rp, _, _) = h.rpc(
            client_fd.as_raw_fd(),
            &gpulink::Request {
                magic: gpulink::MAGIC,
                op: gpulink::METHOD,
                selector: kRgfxAccelMethodOpenContext,
                scalars_out: 5,
                ..Default::default()
            },
            &[],
        );
        let ctx = rp.out[0];

        // Size-and-align: first call posts, second call hits size cache.
        let mut sz_msg = message(RGFX_CMD_HEAP_TEXTURE_SIZE_AND_ALIGN, SIZEOF_RgfxHeapTextureSizeAndAlign);
        sz_msg[16..24].copy_from_slice(&((ctx << RGFX_CONTEXT_OBJ_ID_SHIFT) | 1).to_le_bytes());
        set(bytes_mut(&mut sz_msg, RgfxHeapTextureSizeAndAlign_desc), RgfxTextureDescriptor_width, 512);
        let rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodSubmit,
            scalars_out: 1,
            struct_in_size: sz_msg.len() as u32,
            struct_out_max: SIZEOF_RgfxSizeAndAlign as u64,
            ..Default::default()
        };
        let (rp1, out1, _) = h.rpc(client_fd.as_raw_fd(), &rq, &sz_msg);
        assert_eq!((rp1.result, out1.len()), (K_IO_RETURN_SUCCESS, SIZEOF_RgfxSizeAndAlign));
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        let (rp2, out2, _) = h.rpc(client_fd.as_raw_fd(), &rq, &sz_msg);
        assert_eq!((rp2.result, out2.len()), (K_IO_RETURN_SUCCESS, SIZEOF_RgfxSizeAndAlign));
        assert_eq!(posts.load(Ordering::SeqCst), 1);

        // Compute pipeline refusal: first call posts, second call with fresh obj_id hits refusal cache.
        let mut p_msg = message(RGFX_CMD_COMPUTE_PIPELINE_CREATE, SIZEOF_RgfxComputePipelineCreate + 8);
        p_msg[16..24].copy_from_slice(&((ctx << RGFX_CONTEXT_OBJ_ID_SHIFT) | 10).to_le_bytes());
        set(&mut p_msg, RgfxComputePipelineCreate_function_library_obj_id, (ctx << RGFX_CONTEXT_OBJ_ID_SHIFT) | 2);
        set(&mut p_msg, RgfxComputePipelineCreate_name_offset, SIZEOF_RgfxComputePipelineCreate as u64);
        set(&mut p_msg, RgfxComputePipelineCreate_name_len, 4);
        p_msg[SIZEOF_RgfxComputePipelineCreate..SIZEOF_RgfxComputePipelineCreate + 4].copy_from_slice(b"fail");
        let rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodSubmit,
            scalars_out: 1,
            struct_in_size: p_msg.len() as u32,
            struct_out_max: SIZEOF_RgfxPipelineReflection as u64,
            ..Default::default()
        };
        let (rp1, out1, _) = h.rpc(client_fd.as_raw_fd(), &rq, &p_msg);
        assert_eq!(rp1.result, K_IO_RETURN_SUCCESS);
        assert_eq!(get32(&out1, RgfxPipelineReflection_status), RGFX_STATUS_REFUSED);
        assert_eq!(posts.load(Ordering::SeqCst), 2);

        p_msg[16..24].copy_from_slice(&((ctx << RGFX_CONTEXT_OBJ_ID_SHIFT) | 11).to_le_bytes());
        let (rp2, out2, _) = h.rpc(client_fd.as_raw_fd(), &rq, &p_msg);
        assert_eq!(rp2.result, K_IO_RETURN_SUCCESS);
        assert_eq!(get(&out2, RgfxPipelineReflection_obj_id), (ctx << RGFX_CONTEXT_OBJ_ID_SHIFT) | 11);
        assert_eq!(posts.load(Ordering::SeqCst), 2);

        drop(client_fd);
        server.join().unwrap();
    }

    #[test]
    fn records_dumper_formats_records_and_ops() {
        let mut ring = vec![0u8; RGFX_RING_HEADER_SIZE as usize + 512];
        // Write one RgfxCommandBuffer with one short op (tag 5, len 24).
        let cb_len = SIZEOF_RgfxCommandBuffer + SIZEOF_RgfxOpHeader + 16;
        let rec = &mut ring[RGFX_RING_HEADER_SIZE as usize..];
        set(rec, RgfxMsgHeader_type, RGFX_CMD_COMMAND_BUFFER as u64);
        set(rec, RgfxMsgHeader_size, cb_len as u64);
        set(rec, RgfxMsgHeader_seqno, 7);
        rec[16..24].copy_from_slice(&0xdead_beefu64.to_le_bytes());
        let op = &mut rec[SIZEOF_RgfxCommandBuffer..];
        set(op, RgfxOpHeader_tag, 5);
        set(op, RgfxOpHeader_len, (SIZEOF_RgfxOpHeader + 16) as u64);
        op[8..16].copy_from_slice(&0x12u64.to_le_bytes());
        op[16..24].copy_from_slice(&0x34u64.to_le_bytes());
        unsafe { store64(ring.as_mut_ptr().add(K_PRODUCER), cb_len as u64) };

        let text = unsafe { Host::records(ring.as_ptr(), 512) };
        assert!(text.contains("768/7:deadbeef(64) {5[12 34 ] }"), "got: {text}");
    }

    #[test]
    fn disconnected_surface_import_is_reclaimed_after_device_reply() {
        let h = TestHarness::new(RGFX_FEATURE_SURFACE_PAGES | RGFX_FEATURE_SURFACE_CACHE, true);
        let initial = h.host.blocks_lock.lock().unwrap().free.clone();
        let client = h.host.new_client(-1);
        let mut rq = gpulink::Request {
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodSurfaceBlock,
            scalars_in: 8,
            scalars_out: 5,
            ..Default::default()
        };
        rq.input[2..8].copy_from_slice(&[K_SURFACE_SPAN, 1, 77, 1, 0, K_PAGE]);
        let call = |host: &Host, client: &Arc<ClientShared>, rq: &gpulink::Request| {
            host.call(client, -1, rq, &[], &mut gpulink::Reply::default(), &mut Vec::new())
        };
        // A client with no context has no teardown path for a hold.
        assert_eq!(call(&h.host, &client, &rq), K_IO_RETURN_NOT_OPEN);
        let open = gpulink::Request {
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodOpenContext,
            scalars_out: 6,
            ..Default::default()
        };
        assert_eq!(call(&h.host, &client, &open), K_IO_RETURN_SUCCESS);
        let (posted, incoming) = std::sync::mpsc::channel();
        let dev = Arc::clone(&h.dev);
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            dev.drain_control(|ty, seq, _| posted.send((ty, seq)).unwrap());
        }));
        let receive = |expected| {
            let (ty, seq) = incoming.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(ty, expected);
            seq
        };
        let answer = |seq| {
            let mut rep = message(RGFX_EVT_COMPLETE, SIZEOF_RgfxComplete);
            set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxComplete as u64);
            set(&mut rep, RgfxMsgHeader_seqno, seq);
            set(&mut rep, RgfxComplete_status, RGFX_STATUS_OK as u64);
            h.dev.push_control_reply(&h.host, &rep);
        };
        let host = Arc::clone(&h.host);
        let importer = Arc::clone(&client);
        let import = std::thread::spawn(move || call(&host, &importer, &rq));
        let seq = receive(RGFX_CMD_SURFACE_PAGES);
        let host = Arc::clone(&h.host);
        let closing = std::thread::spawn(move || host.detach(&client));
        // Detach wakes the outstanding call. No context close or offset reuse before the answer.
        assert_eq!(incoming.recv_timeout(Duration::from_millis(300)), Err(std::sync::mpsc::RecvTimeoutError::Timeout));
        assert_ne!(h.host.blocks_lock.lock().unwrap().free, initial);
        answer(seq);
        receive(RGFX_CMD_BLOCK_SHARE);
        assert_eq!(import.join().unwrap(), K_IO_RETURN_SUCCESS);
        answer(receive(RGFX_CMD_CONTEXT_CLOSE));
        answer(receive(RGFX_CMD_BLOCK_RELEASE));
        closing.join().unwrap();
        assert!(h.host.surface_lock.lock().unwrap().surfaces.is_empty());
        assert_eq!(h.host.blocks_lock.lock().unwrap().free, initial);
    }

    #[test]
    fn context_close_releases_only_unshared_blocks_and_quarantines_refusals() {
        let h = TestHarness::new(RGFX_FEATURE_SURFACE_PAGES | RGFX_FEATURE_SURFACE_CACHE, true);
        let host = &h.host;
        let dev_cb = Arc::clone(&h.dev);
        let host_cb = Arc::clone(host);
        let control = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&control);
        let refusal = Arc::new(AtomicU64::new(0));
        let refused = Arc::clone(&refusal);
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            dev_cb.drain_control(|ty, seqno, msg| {
                recorded.lock().unwrap().push(ty);
                if matches!(ty, RGFX_CMD_CONTEXT_CLOSE | RGFX_CMD_BLOCK_RELEASE | RGFX_CMD_SURFACE_PAGES) {
                    let status = if ty == RGFX_CMD_BLOCK_RELEASE
                        && get(msg, RgfxBlockRelease_offset) == refused.load(Ordering::Relaxed)
                    {
                        RGFX_STATUS_REFUSED
                    } else {
                        RGFX_STATUS_OK
                    };
                    let mut rep = message(RGFX_EVT_COMPLETE, SIZEOF_RgfxComplete);
                    set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxComplete as u64);
                    set(&mut rep, RgfxMsgHeader_seqno, seqno);
                    set(&mut rep, RgfxComplete_status, u64::from(status));
                    dev_cb.push_control_reply(&host_cb, &rep);
                }
            });
        }));

        let open = || {
            let client = host.new_client(-1);
            let rq = gpulink::Request {
                op: gpulink::METHOD,
                selector: kRgfxAccelMethodOpenContext,
                scalars_out: 6,
                ..Default::default()
            };
            assert_eq!(
                host.dispatch(&client, -1, &rq, &[], &mut gpulink::Reply::default(), &mut Vec::new()),
                K_IO_RETURN_SUCCESS
            );
            client
        };
        let first = open();
        let second = open();
        let hold = |client: &Arc<ClientShared>, id: u32, ram: u64| {
            let mut inp = [0; gpulink::SCALARS];
            inp[2..8].copy_from_slice(&[K_SURFACE_SPAN, 1, u64::from(id), 1, ram, K_PAGE]);
            let mut rp = gpulink::Reply::default();
            let result = host.surface_block(client, &inp, &[], &mut rp, || false);
            (result, rp.out[0])
        };
        let shared = hold(&first, 77, 0);
        assert_eq!(shared.0, K_IO_RETURN_SUCCESS);
        assert_eq!(hold(&second, 77, 0), shared);
        let refused = hold(&first, 78, K_PAGE);
        assert_eq!(refused.0, K_IO_RETURN_SUCCESS);
        assert_eq!(hold(&first, 79, 2 * K_PAGE).0, K_IO_RETURN_SUCCESS);
        refusal.store(refused.1, Ordering::Relaxed);
        control.lock().unwrap().clear();

        host.close_context(&first);
        assert_eq!(*control.lock().unwrap(), [RGFX_CMD_CONTEXT_CLOSE, RGFX_CMD_BLOCK_RELEASE, RGFX_CMD_BLOCK_RELEASE]);
        {
            let surf = host.surface_lock.lock().unwrap();
            assert_eq!(surf.surfaces[&77].holds.keys().copied().collect::<Vec<_>>(), [second.id]);
            assert_eq!(surf.surfaces[&78].offset, refused.1);
            assert!(surf.surfaces[&78].quarantined);
            assert!(!surf.surfaces.contains_key(&79));
        }
        assert_eq!(hold(&second, 78, K_PAGE).0, K_IO_RETURN_ABORTED);
        assert_eq!(host.surface_gone(-1, 78), K_IO_RETURN_ABORTED);
        assert_eq!(host.surface_gone(-1, 79), K_IO_RETURN_SUCCESS);

        host.close_context(&second);
        assert_eq!(host.surface_gone(-1, 77), K_IO_RETURN_SUCCESS);
        assert_eq!(host.surface_gone(-1, 78), K_IO_RETURN_ABORTED);
    }

    #[test]
    fn another_client_can_open_during_context_block_reclamation() {
        let h = TestHarness::new(0, false);
        let host = &h.host;
        let dev_cb = Arc::clone(&h.dev);
        let host_cb = Arc::clone(host);
        let close_status = Arc::new(AtomicU32::new(RGFX_STATUS_OK));
        let status = Arc::clone(&close_status);
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            dev_cb.drain_control(|ty, seqno, _| {
                if ty == RGFX_CMD_CONTEXT_CLOSE {
                    let mut reply = message(RGFX_EVT_COMPLETE, SIZEOF_RgfxComplete);
                    set(&mut reply, RgfxMsgHeader_size, SIZEOF_RgfxComplete as u64);
                    set(&mut reply, RgfxMsgHeader_seqno, seqno);
                    set(&mut reply, RgfxComplete_status, u64::from(status.load(Ordering::Relaxed)));
                    dev_cb.push_control_reply(&host_cb, &reply);
                }
            });
        }));

        let opened = gpulink::Request {
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodOpenContext,
            scalars_out: 6,
            ..Default::default()
        };
        let ids = gpulink::Request {
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodResourceIds,
            scalars_out: 2,
            ..Default::default()
        };
        let call = |client: &Arc<ClientShared>, request: &gpulink::Request| {
            let mut reply = gpulink::Reply::default();
            let status = host.dispatch(client, -1, request, &[], &mut reply, &mut Vec::new());
            (status, reply)
        };
        let old = host.new_client(-1);
        let new = host.new_client(-1);
        let (status, old_context) = call(&old, &opened);
        assert_eq!(status, K_IO_RETURN_SUCCESS);
        let (status, old_ids) = call(&old, &ids);
        assert_eq!(status, K_IO_RETURN_SUCCESS);
        let bytes = K_PAGE;
        {
            let block = host.blocks_lock.lock().unwrap().take_block(bytes, K_PAGE).unwrap();
            let mut state = host.lock.lock().unwrap();
            state.clients.get_mut(&old.id).unwrap().blocks.insert(block, bytes);
            // Leave no free slots or ID chunks except those that the old context will release.
            state.slots.held.fill(u64::MAX);
            state.slots.free_units = 0;
            for owner in &mut state.id_owners {
                if *owner == 0 {
                    *owner = u64::MAX;
                }
            }
        }

        let (enter, in_reclaim) = std::sync::mpsc::channel();
        let (leave, resume) = std::sync::mpsc::channel();
        host.blocks_lock.lock().unwrap().before_reclaim = Some(Box::new(move || {
            enter.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        let closer = Arc::clone(host);
        let closing = std::thread::spawn(move || closer.close_context(&old));
        in_reclaim.recv_timeout(Duration::from_secs(5)).unwrap();
        let (open_status, new_context) = call(&new, &opened);
        let (ids_status, new_ids) = call(&new, &ids);
        leave.send(()).unwrap();
        closing.join().unwrap();
        assert_eq!(open_status, K_IO_RETURN_SUCCESS);
        assert_eq!(new_context.out[2], old_context.out[2]);
        assert_ne!(new_context.out[0], old_context.out[0]);
        assert_eq!(ids_status, K_IO_RETURN_SUCCESS);
        assert_eq!(new_ids.out[0], old_ids.out[0]);

        close_status.store(RGFX_STATUS_REFUSED, Ordering::Relaxed);
        host.close_context(&new);
        let state = host.lock.lock().unwrap();
        assert!(state.clients[&new.id].has_context);
        assert_eq!(state.slots.free_units, 0);
        assert!(state.id_owners.contains(&new.id));
    }

    #[test]
    fn control_replies_route_out_of_order_and_preserve_the_full_payload() {
        let h = TestHarness::new(0, false);
        let (tx, rx) = std::sync::mpsc::channel();
        let dev = Arc::downgrade(&h.dev);
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            dev.upgrade().unwrap().drain_control(|_, seqno, _| tx.send(seqno).unwrap());
        }));
        let request = |kind| {
            let host = Arc::clone(&h.host);
            std::thread::spawn(move || {
                let mut reply = Vec::new();
                let deadline = Instant::now() + Duration::from_secs(5);
                let result =
                    host.post_with(object_destroy(1), kind, Some(&mut reply), None, || Instant::now() >= deadline);
                (result, reply)
            })
        };
        let first = request(RGFX_EVT_COMPLETE);
        let a = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = request(RGFX_EVT_SHARED_EVENT_VALUE);
        let b = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut value = message(RGFX_EVT_SHARED_EVENT_VALUE, SIZEOF_RgfxSharedEventValue);
        set(&mut value, RgfxMsgHeader_size, SIZEOF_RgfxSharedEventValue as u64);
        set(&mut value, RgfxMsgHeader_seqno, b);
        set(&mut value, RgfxSharedEventValue_value, 0x1234_5678_9abc_def0);
        h.dev.push_control_reply(&h.host, &value);
        assert_eq!(second.join().unwrap(), (K_IO_RETURN_SUCCESS, value));
        let mut complete = message(RGFX_EVT_COMPLETE, SIZEOF_RgfxComplete);
        set(&mut complete, RgfxMsgHeader_size, SIZEOF_RgfxComplete as u64);
        set(&mut complete, RgfxMsgHeader_seqno, a);
        set(&mut complete, RgfxComplete_status, RGFX_STATUS_REFUSED as u64);
        h.dev.push_control_reply(&h.host, &complete);
        assert_eq!(first.join().unwrap(), (K_IO_RETURN_SUCCESS, complete));
        assert!(h.host.lock.lock().unwrap().waiters.is_empty());
    }

    #[test]
    fn late_answer_cannot_redirect_release_to_an_older_block() {
        let mut p = PresentState::default();
        p.presents.insert(7, (71, 0x4000));
        p.note_shown(8, 72, 0x8000);
        assert_eq!(p.release_target(), (72, 0x8000));
        p.presents.insert(9, (73, 0xc000));
        assert_eq!(p.release_target(), (73, 0xc000));
        p.presents.remove(&9);
        p.note_shown(10, 0, 0);
        p.note_shown(7, 71, 0x4000);
        assert_eq!(p.release_target(), (0, 0));
    }

    #[test]
    fn queue_completion_reaches_the_client_and_the_surface_reader() {
        let h = TestHarness::new(0, false);
        let client = h.host.new_client(-1);
        let queue = 37;
        let offset = RGFX_CONTEXT_ALLOCATIONS_OFFSET;
        h.host.lock.lock().unwrap().clients.get_mut(&client.id).unwrap().queues.push(Queue {
            create: QueueInfo {
                obj_id: queue,
                submit_offset: 0,
                complete_offset: offset,
                submit_data_size: 0,
                complete_data_size: 4096,
            },
            last_producer: 0,
            completed: 0,
            posted_seen: 0,
        });
        {
            let mut s = h.host.surface_lock.lock().unwrap();
            s.surfaces.insert(77, SurfaceBlock { offset: 4096, ..Default::default() });
            s.note_write(77, 4096, queue, 8);
        }
        let reader = h.host.clone();
        let wait = std::thread::spawn(move || reader.wait_for_surface_writers(1, 77));
        let mut msg = message(RGFX_EVT_CB_COMPLETE, SIZEOF_RgfxCbComplete);
        set(&mut msg, RgfxMsgHeader_size, SIZEOF_RgfxCbComplete as u64);
        set(&mut msg, RgfxMsgHeader_seqno, 8);
        unsafe {
            let ring = h.region.add(offset as usize);
            std::ptr::copy_nonoverlapping(msg.as_ptr(), ring.add(RGFX_RING_HEADER_SIZE as usize), msg.len());
            store64(ring.add(K_PRODUCER), msg.len() as u64);
        }
        h.host.raise(RGFX_CONTROL_VECTOR);
        h.host.raise(RGFX_CONTROL_VECTOR);
        let rq = gpulink::Request {
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodWaitCompletions,
            scalars_in: 1,
            scalars_out: 1,
            ..Default::default()
        };
        let mut reply = gpulink::Reply::default();
        assert_eq!(h.host.dispatch(&client, -1, &rq, &[], &mut reply, &mut Vec::new()), K_IO_RETURN_SUCCESS);
        assert_eq!(reply.out[0], 1);
        assert!(wait.join().unwrap());
        let st = h.host.lock.lock().unwrap();
        assert_eq!(st.writer_waiters, 0);
        assert_eq!(st.clients[&client.id].completion_waiters, 0);
    }

    #[test]
    fn last_release_pins_the_block_during_a_cpu_download() {
        let h = TestHarness::new(0, false);
        let offset = h.host.blocks_lock.lock().unwrap().take_block(K_SURFACE_TAKEN, K_PAGE).unwrap();
        h.host
            .surface_lock
            .lock()
            .unwrap()
            .surfaces
            .insert(77, SurfaceBlock { offset, syncing: true, holds: BTreeMap::from([(1, 1)]), ..Default::default() });
        let dev = h.dev.clone();
        let host = h.host.clone();
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            dev.drain_control(|ty, seqno, _| {
                assert_eq!(ty, RGFX_CMD_BLOCK_RELEASE);
                let mut rep = message(RGFX_EVT_COMPLETE, SIZEOF_RgfxComplete);
                set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxComplete as u64);
                set(&mut rep, RgfxMsgHeader_seqno, seqno);
                set(&mut rep, RgfxComplete_status, RGFX_STATUS_OK as u64);
                dev.push_control_reply(&host, &rep);
            });
        }));
        let host = h.host.clone();
        let release = std::thread::spawn(move || host.surface_let_go(1, 1, offset, false));
        let surf = h.host.surface_lock.lock().unwrap();
        let (mut surf, timeout) = h
            .host
            .surface_changed
            .wait_timeout_while(surf, Duration::from_secs(5), |s| !s.surfaces[&77].releasing)
            .unwrap();
        assert!(!timeout.timed_out());
        assert!(h.dev.doorbells.lock().unwrap().is_empty());
        surf.surfaces.get_mut(&77).unwrap().syncing = false;
        drop(surf);
        h.host.surface_changed.notify_all();
        assert_eq!(release.join().unwrap(), K_IO_RETURN_SUCCESS);
        assert!(h.host.surface_lock.lock().unwrap().surfaces.is_empty());
    }

    #[test]
    fn retirement_is_scoped_to_the_queue_and_writes_still_in_its_snapshot() {
        let mut s = SurfaceState::default();
        for id in [2, 3, 4] {
            s.surfaces.insert(id, SurfaceBlock { offset: id as u64 * K_PAGE, ..Default::default() });
            s.note_write(id, id as u64 * K_PAGE, 7, 11);
        }
        s.note_write(2, 2 * K_PAGE, 7, 12);
        s.note_write(2, 2 * K_PAGE, 7, 9);
        s.note_write(3, 3 * K_PAGE, 8, 10);
        s.note_write(4, 3 * K_PAGE, 8, 10); // stale offset
        s.retire(7, 11);
        assert_eq!(s.surfaces[&2].writes, [(7, 12)]);
        assert_eq!(s.surfaces[&3].writes, [(8, 10)]);
        assert!(s.surfaces[&4].writes.is_empty());
        assert!(s.surfaces[&4].written);
        assert_eq!(s.writers.len(), 2);
        s.remove_surface(2);
        s.retire(8, u64::MAX);
        assert!(s.writers.is_empty());
    }

    #[test]
    fn retire_advances_snapshotted_writers_only_for_its_own_queue() {
        let h = TestHarness::new(0, false);
        let client = h.host.new_client(-1);
        let other = h.host.new_client(-1);
        let queue = 37u64;
        h.host.lock.lock().unwrap().clients.get_mut(&client.id).unwrap().queues.push(Queue {
            create: QueueInfo {
                obj_id: queue,
                submit_offset: 0,
                complete_offset: 0,
                submit_data_size: 0,
                complete_data_size: 0,
            },
            last_producer: 0,
            completed: 0,
            posted_seen: 0,
        });
        h.host.surface_lock.lock().unwrap().surfaces.insert(77, SurfaceBlock { offset: 4096, ..Default::default() });
        let method = |owner, selector, scalars: &[u64], words: &[u64]| {
            let mut rq = gpulink::Request {
                op: gpulink::METHOD,
                selector,
                scalars_in: scalars.len() as _,
                ..Default::default()
            };
            rq.input[..scalars.len()].copy_from_slice(scalars);
            let data: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            h.host.dispatch(owner, -1, &rq, &data, &mut gpulink::Reply::default(), &mut Vec::new())
        };
        for seq in [5, 8, 6] {
            assert_eq!(
                method(&client, kRgfxAccelMethodSurfaceWrites, &[], &[queue, seq, 1, 4096, 77]),
                K_IO_RETURN_SUCCESS
            );
        }
        let snapshot = h.host.surface_lock.lock().unwrap().surfaces[&77].writes.clone();
        assert_eq!(snapshot, [(queue, 8)]);
        let retire = |owner, seq| method(owner, kRgfxAccelMethodSurfaceRetire, &[queue, seq], &[]);
        assert_eq!(retire(&other, 8), K_IO_RETURN_BAD_ARGUMENT);
        assert_eq!(retire(&client, 6), K_IO_RETURN_SUCCESS);
        assert!(h.host.lock.lock().unwrap().still_runs(queue, snapshot[0].1));
        assert_eq!(h.host.surface_lock.lock().unwrap().surfaces[&77].writes, snapshot);
        assert_eq!(retire(&client, 8), K_IO_RETURN_SUCCESS);
        assert_eq!(retire(&client, 5), K_IO_RETURN_SUCCESS);
        assert!(!h.host.lock.lock().unwrap().still_runs(queue, snapshot[0].1));
        let surf = h.host.surface_lock.lock().unwrap();
        assert!(surf.surfaces[&77].writes.is_empty());
        assert!(surf.surfaces[&77].written);
    }

    #[test]
    fn present_ring_preserves_generation_transfer_and_copy_reply() {
        let h = TestHarness::new(0, false);
        let generation = 0x1234_5678_9876_5432;
        h.host
            .surface_lock
            .lock()
            .unwrap()
            .surfaces
            .insert(77, SurfaceBlock { offset: 4096, cpu_gen: generation, ..Default::default() });
        let mut p = h.host.present_lock.lock().unwrap();
        let frame = h.host.post_present_locked(&mut p, 77, scanout::PQ).unwrap();
        p.replies.insert(frame, Some(PresentReply::Copied));
        let blank = h.host.post_present_locked(&mut p, 0, 0).unwrap();
        drop(p);
        let mut seen = Vec::new();
        h.dev.drain_control(|kind, seq, msg| {
            assert_eq!(kind, RGFX_CMD_PRESENT_SURFACE);
            seen.push(seq);
            let cached = seq == frame;
            assert_eq!(get32(msg, RgfxPresentSurface_iosurface_id), if cached { 77 } else { 0 });
            assert_eq!(get32(msg, RgfxPresentSurface_transaction_id), seen.len() as u32);
            assert_eq!(get32(msg, RgfxPresentSurface_flags), if cached { scanout::PQ } else { 0 });
            if cached {
                let trailer = &msg[RGFX_PRESENT_SURFACE_GEN_OFFSET as usize..];
                assert_eq!(trailer.len(), SIZEOF_RgfxPresentSurfaceGen);
                assert_eq!(get(trailer, RgfxPresentSurfaceGen_cpu_gen), generation);
            } else {
                assert_eq!(msg.len(), SIZEOF_RgfxPresentSurface);
            }
        });
        assert_eq!(seen, [frame, blank]);
        assert!(h.host.present_answered(frame, RGFX_STATUS_OK));
        assert_eq!(h.host.present_lock.lock().unwrap().replies[&frame], Some(PresentReply::Copied));
    }

    #[test]
    fn a_rejected_present_resolves_only_its_waiter_and_keeps_the_previous_source() {
        let host = Host::new(HostConfig::default(), quiet);
        {
            let mut p = host.present_lock.lock().unwrap();
            p.note_shown(9, 77, 0x4000);
            p.presents.insert(10, (78, 0x8000));
            p.presents.insert(11, (79, 0xc000));
            p.replies.insert(10, None);
            p.replies.insert(11, None);
        }
        assert!(host.present_answered(10, RGFX_STATUS_REFUSED));
        {
            let p = host.present_lock.lock().unwrap();
            assert_eq!(p.replies[&10], Some(PresentReply::Rejected));
            assert_eq!(p.replies[&11], None);
            assert_eq!((p.shown_surface, p.shown_block), (77, 0x4000));
            assert_eq!(p.presents[&11], (79, 0xc000));
        }
        assert!(host.present_answered(11, RGFX_STATUS_OK));
        let p = host.present_lock.lock().unwrap();
        assert_eq!(p.replies[&11], Some(PresentReply::Shown));
        assert_eq!((p.shown_surface, p.shown_block), (79, 0xc000));
    }

    #[test]
    fn surface_ram_block_lock_and_release_flow() {
        let h = TestHarness::new(RGFX_FEATURE_SURFACE_PAGES | RGFX_FEATURE_SURFACE_CACHE, true);
        let refuse_download = AtomicBool::new(true);
        let dev_cb = Arc::clone(&h.dev);
        let host_cb = Arc::clone(&h.host);
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            dev_cb.drain_control(|ty, seqno, _| {
                if matches!(
                    ty,
                    RGFX_CMD_SURFACE_PAGES
                        | RGFX_CMD_SURFACE_DOWNLOAD
                        | RGFX_CMD_BLOCK_RELEASE
                        | RGFX_CMD_CONTEXT_CLOSE
                ) {
                    let mut rep = message(RGFX_EVT_COMPLETE, SIZEOF_RgfxComplete);
                    set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxComplete as u64);
                    set(&mut rep, RgfxMsgHeader_seqno, seqno);
                    let status = if ty == RGFX_CMD_SURFACE_DOWNLOAD && refuse_download.swap(false, Ordering::Relaxed) {
                        RGFX_STATUS_REFUSED
                    } else {
                        RGFX_STATUS_OK
                    };
                    set(&mut rep, RgfxComplete_status, status as u64);
                    dev_cb.push_control_reply(&host_cb, &rep);
                }
            });
        }));

        let mut sv = [0; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) },
            0
        );
        let client_fd = unsafe { OwnedFd::from_raw_fd(sv[0]) };
        let host_srv = Arc::clone(&h.host);
        let srv_fd = sv[1];
        let server = std::thread::spawn(move || host_srv.serve(srv_fd));

        // SURFACE_RAM returns fd + size
        let (rp, _, ram_fd) = h.rpc(
            client_fd.as_raw_fd(),
            &gpulink::Request { magic: gpulink::MAGIC, op: gpulink::SURFACE_RAM, ..Default::default() },
            &[],
        );
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);
        assert_eq!(rp.out[0], 1024 * 1024);
        assert!(ram_fd.is_some());

        // OPEN + OpenContext
        h.rpc(
            client_fd.as_raw_fd(),
            &gpulink::Request { magic: gpulink::MAGIC, op: gpulink::OPEN, ..Default::default() },
            &[],
        );
        h.rpc(
            client_fd.as_raw_fd(),
            &gpulink::Request {
                magic: gpulink::MAGIC,
                op: gpulink::METHOD,
                selector: kRgfxAccelMethodOpenContext,
                scalars_out: 6,
                ..Default::default()
            },
            &[],
        );

        // SurfaceBlock (8 inputs, 5 outputs)
        let mut rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodSurfaceBlock,
            scalars_in: 8,
            scalars_out: 5,
            ..Default::default()
        };
        rq.input[2] = K_SURFACE_SPAN; // size
        rq.input[3] = 1; // in place
        rq.input[4] = 77; // surface id
        rq.input[5] = 1; // cached
        rq.input[6] = 0; // ram_offset
        rq.input[7] = K_PAGE; // length
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);
        let surf_off = rp.out[0];
        assert_eq!(rp.out[3], 1); // newly created
        assert_eq!(rp.out[4], 1); // cached

        // SurfaceLock (read-write bumps generation in region header)
        let mut rq =
            gpulink::Request { magic: gpulink::MAGIC, op: gpulink::SURFACE_LOCK, scalars_in: 2, ..Default::default() };
        rq.input[0] = 77;
        rq.input[1] = 0; // read-write

        // A rejected download must leave the GPU result dirty and CPU generation unchanged.
        h.host.surface_lock.lock().unwrap().note_write(77, surf_off, 7, 8);
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_ABORTED);
        assert!(h.host.surface_lock.lock().unwrap().surfaces[&77].written);
        assert!(h.host.surface_lock.lock().unwrap().writers.contains(&(7, 8, 77)));
        assert_eq!(unsafe { load64(h.region.add((surf_off + K_SURFACE_GEN_AT) as usize)) }, 0);
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);
        let gen = unsafe { load64(h.region.add((surf_off + K_SURFACE_GEN_AT) as usize)) };
        assert_eq!(gen, 1);
        assert!(!h.host.surface_lock.lock().unwrap().surfaces[&77].written);
        assert!(h.host.surface_lock.lock().unwrap().writers.is_empty());

        // SurfaceBlockRelease + SurfaceGone
        let mut rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodSurfaceBlockRelease,
            scalars_in: 1,
            ..Default::default()
        };
        rq.input[0] = surf_off;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);

        let mut rq =
            gpulink::Request { magic: gpulink::MAGIC, op: gpulink::SURFACE_GONE, scalars_in: 1, ..Default::default() };
        rq.input[0] = 77;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);

        drop(client_fd);
        server.join().unwrap();
    }

    #[test]
    fn shared_event_port_export_import_signal_wait_and_unname() {
        let h = TestHarness::new(RGFX_FEATURE_SHARED_EVENT_NAMES, false);
        let dev_cb = Arc::clone(&h.dev);
        let host_cb = Arc::clone(&h.host);
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            dev_cb.drain_control(|ty, seqno, _| {
                if matches!(ty, RGFX_CMD_QUEUE_CREATE | RGFX_CMD_SHARED_EVENT_NAME | RGFX_CMD_CONTEXT_CLOSE) {
                    let mut rep = message(RGFX_EVT_COMPLETE, SIZEOF_RgfxComplete);
                    set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxComplete as u64);
                    set(&mut rep, RgfxMsgHeader_seqno, seqno);
                    set(&mut rep, RgfxComplete_status, RGFX_STATUS_OK as u64);
                    dev_cb.push_control_reply(&host_cb, &rep);
                } else if ty == RGFX_CMD_SHARED_EVENT_IMPORT {
                    let mut rep = message(RGFX_EVT_SHARED_EVENT_VALUE, SIZEOF_RgfxSharedEventValue);
                    set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxSharedEventValue as u64);
                    set(&mut rep, RgfxMsgHeader_seqno, seqno);
                    set(&mut rep, RgfxSharedEventValue_status, RGFX_STATUS_OK as u64);
                    set(&mut rep, RgfxSharedEventValue_value, 5);
                    dev_cb.push_control_reply(&host_cb, &rep);
                }
            });
        }));

        let mut sv = [0; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) },
            0
        );
        let client_fd = unsafe { OwnedFd::from_raw_fd(sv[0]) };
        let host_srv = Arc::clone(&h.host);
        let srv_fd = sv[1];
        let server = std::thread::spawn(move || host_srv.serve(srv_fd));

        // Open, OpenContext, Alloc, QueueCreate
        h.rpc(
            client_fd.as_raw_fd(),
            &gpulink::Request { magic: gpulink::MAGIC, op: gpulink::OPEN, ..Default::default() },
            &[],
        );
        let (rp, _, _) = h.rpc(
            client_fd.as_raw_fd(),
            &gpulink::Request {
                magic: gpulink::MAGIC,
                op: gpulink::METHOD,
                selector: kRgfxAccelMethodOpenContext,
                scalars_out: 6,
                ..Default::default()
            },
            &[],
        );
        let ctx = rp.out[0];
        let mut rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodAlloc,
            scalars_in: 2,
            scalars_out: 1,
            ..Default::default()
        };
        rq.input[0] = 0x10000;
        rq.input[1] = K_PAGE;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        let blk = rp.out[0];

        let q_id = (ctx << RGFX_CONTEXT_OBJ_ID_SHIFT) | 1;
        let mut rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodQueueCreate,
            scalars_in: 6,
            scalars_out: 1,
            ..Default::default()
        };
        rq.input[0] = q_id;
        rq.input[1] = blk;
        rq.input[2] = blk + 0x8000;
        rq.input[3] = 0x4000;
        rq.input[4] = 0x4000;
        rq.input[5] = 0;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!((rp.result, rp.out[0]), (K_IO_RETURN_SUCCESS, RGFX_STATUS_OK as u64));

        // EVENT_PORT
        let (rp, _, _) = h.rpc(
            client_fd.as_raw_fd(),
            &gpulink::Request { magic: gpulink::MAGIC, op: gpulink::EVENT_PORT, ..Default::default() },
            &[],
        );
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);
        let port = rp.out[0];

        // EVENT_EXPORT
        let ev_id = (ctx << RGFX_CONTEXT_OBJ_ID_SHIFT) | 2;
        let mut rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::EVENT_EXPORT,
            scalars_in: 4,
            scalars_out: 1,
            ..Default::default()
        };
        rq.input[0] = port;
        rq.input[1] = ctx;
        rq.input[2] = ev_id;
        rq.input[3] = q_id;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!((rp.result, rp.out[0]), (K_IO_RETURN_SUCCESS, RGFX_STATUS_OK as u64));

        // EVENT_IMPORT
        let ev2_id = (ctx << RGFX_CONTEXT_OBJ_ID_SHIFT) | 3;
        let mut rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::EVENT_IMPORT,
            scalars_in: 4,
            scalars_out: 2,
            ..Default::default()
        };
        rq.input[0] = port;
        rq.input[1] = ctx;
        rq.input[2] = ev2_id;
        rq.input[3] = q_id;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!((rp.result, rp.out[0], rp.out[1]), (K_IO_RETURN_SUCCESS, RGFX_STATUS_OK as u64, 5));

        // EVENT_SIGNAL to 10, then EVENT_WAIT for 10 succeeds immediately
        let mut rq =
            gpulink::Request { magic: gpulink::MAGIC, op: gpulink::EVENT_SIGNAL, scalars_in: 2, ..Default::default() };
        rq.input[0] = port;
        rq.input[1] = 10;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);

        let mut rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::EVENT_WAIT,
            scalars_in: 3,
            scalars_out: 1,
            ..Default::default()
        };
        rq.input[0] = port;
        rq.input[1] = 10;
        rq.input[2] = 100;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!((rp.result, rp.out[0]), (K_IO_RETURN_SUCCESS, 10));

        // EVENT_UNNAME
        let mut rq =
            gpulink::Request { magic: gpulink::MAGIC, op: gpulink::EVENT_UNNAME, scalars_in: 1, ..Default::default() };
        rq.input[0] = port;
        let (rp, _, _) = h.rpc(client_fd.as_raw_fd(), &rq, &[]);
        assert_eq!(rp.result, K_IO_RETURN_SUCCESS);

        drop(client_fd);
        server.join().unwrap();
    }

    #[test]
    fn size_cache_rotation_retains_capacity_and_avoids_duplicate_eviction() {
        let host = Host::new(HostConfig::default(), quiet);
        let key_of = |id: u32| -> SizeDescKey {
            let mut k = [0u8; SIZEOF_RgfxTextureDescriptor];
            k[0..4].copy_from_slice(&id.to_le_bytes());
            // Include embedded zeros and trailing bytes so full binary descriptor hashing is exercised.
            k[SIZEOF_RgfxTextureDescriptor - 4..].copy_from_slice(&id.wrapping_mul(31).to_le_bytes());
            k
        };
        let val_of = |id: u32| -> SizeAnsBytes {
            let mut v = [0u8; SIZEOF_RgfxSizeAndAlign];
            v[0..4].copy_from_slice(&id.to_le_bytes());
            v
        };

        // Fill generation 0 to K_SIZE_CACHE_GEN_MAX.
        for i in 0..K_SIZE_CACHE_GEN_MAX as u32 {
            host.store_size_cache(key_of(i), val_of(i));
        }
        // Store one more to rotate generation 0 -> prev, and place key_of(GEN_MAX) in cur.
        let gen1_start = K_SIZE_CACHE_GEN_MAX as u32;
        host.store_size_cache(key_of(gen1_start), val_of(gen1_start));
        let (prev_cap_after_rot1, cur_cap_after_rot1) = {
            let sc = host.size_cache_lock.lock().unwrap();
            assert_eq!(sc.prev.len(), K_SIZE_CACHE_GEN_MAX);
            assert_eq!(sc.cur.len(), 1);
            (sc.prev.capacity(), sc.cur.capacity())
        };
        assert!(prev_cap_after_rot1 >= K_SIZE_CACHE_GEN_MAX);

        // Fill generation 1 to K_SIZE_CACHE_GEN_MAX.
        for i in (gen1_start + 1)..(2 * gen1_start) {
            host.store_size_cache(key_of(i), val_of(i));
        }

        // Concurrent answer for an existing key in a full `cur` must NOT rotate away `prev` or overwrite.
        host.store_size_cache(key_of(gen1_start), val_of(0xdead_beef));
        assert_eq!(host.lookup_size_cache(&key_of(gen1_start)), Some(val_of(gen1_start)));
        {
            let sc = host.size_cache_lock.lock().unwrap();
            assert_eq!(sc.cur.len(), K_SIZE_CACHE_GEN_MAX);
            assert_eq!(sc.prev.len(), K_SIZE_CACHE_GEN_MAX);
            assert!(sc.prev.contains_key(&key_of(0)));
        }

        // Promoting a hit from `prev` while `cur` is full detaches before rotating so the promoted entry survives
        // in the new `cur` and both maps keep their bucket capacities across rotation.
        let cur_cap_before_rot2 = host.size_cache_lock.lock().unwrap().cur.capacity();
        assert_eq!(host.lookup_size_cache(&key_of(0)), Some(val_of(0)));
        {
            let sc = host.size_cache_lock.lock().unwrap();
            assert_eq!(sc.cur.len(), 1);
            assert_eq!(sc.prev.len(), K_SIZE_CACHE_GEN_MAX);
            assert_eq!(sc.cur.get(&key_of(0)), Some(&val_of(0)));
            assert!(sc.cur.capacity() >= prev_cap_after_rot1);
            assert!(sc.prev.capacity() >= cur_cap_before_rot2);
            let _ = cur_cap_after_rot1;
        }
    }

    #[test]
    fn delivery_latency_computes_percentiles_and_resets() {
        static DELIVER_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
        fn capture(s: &str) {
            DELIVER_LINES.lock().unwrap().push(s.to_string());
        }
        DELIVER_LINES.lock().unwrap().clear();

        let host = Host::new(HostConfig::default(), capture);
        let shared = Arc::new(ClientShared {
            id: 1,
            key: 1,
            name: "SpringBoard".into(),
            draws_poster: false,
            compositor: true,
            closed: AtomicBool::new(false),
            wakes_changed: Condvar::new(),
        });
        let mut client = Client {
            shared,
            connections: 1,
            calls: 0,
            has_context: false,
            context: 0,
            context_created_ns: 0,
            first_unit: 0,
            units: 0,
            blocks: BTreeMap::new(),
            queues: Vec::new(),
            wakes: 0,
            completion_waiters: 0,
            gpu_buffers: 0,
            gpu_ns: 0,
            gpu_longest_ns: 0,
            gpu_first_ns: 0,
            gpu_last_ns: 0,
            lat_ms: [0; 256],
            lat_count: 0,
            lat_sum_ms: 0,
            lat_max_ms: 0,
            lat_run_ns: 0,
            lat_rejected: 0,
            lat_first_ns: 0,
            calls_noted: BTreeMap::new(),
            submits_noted: BTreeMap::new(),
            refusal_cache_hits: 0,
            calls_since: None,
            posted_buffers: 0,
            posted_bytes: 0,
            passes: 0,
            computes: 0,
            blits: 0,
            draws: 0,
            dispatches: 0,
        };

        let offset_ns = 182_695_681_000_000;
        let t0 = offset_ns + 10_000_000_000;
        client.context_created_ns = t0 - 10_000_000;
        // Missing or reversed timestamps carry no duration.
        host.note_delivery_at(&mut client, 100, 0, t0);
        host.note_delivery_at(&mut client, 200, 100, t0);
        assert_eq!(client.lat_count, 0);

        // 4 samples over a 1.0 s window:
        // - gap 0 ms (sub-ms, bucket 0), run 2 ms
        // - gap 0 ms (sub-ms, bucket 0), run 3 ms
        // - gap 5 ms, run 1 ms
        // - gap 400 ms (clamped to bucket 255, max stays 400), run 4 ms
        // Total run including the misplaced sample = 14.0 ms, sum = 405 ms, mean = 101 ms; n = 4 -> want50 = 2 (0 ms), want95 = 4 (255 ms), want99 = 4 (255 ms).
        host.note_delivery_at(&mut client, t0 - 2_500_000, t0 - 500_000, t0);
        host.note_delivery_at(&mut client, t0 + 100_000_000 - 3_200_000, t0 + 100_000_000 - 200_000, t0 + 100_000_000);
        host.note_delivery_at(
            &mut client,
            t0 + 500_000_000 - 6_000_000,
            t0 + 500_000_000 - 5_000_000,
            t0 + 500_000_000,
        );
        host.note_delivery_at(
            &mut client,
            t0 + 500_000_000 - 9_000_000 - offset_ns,
            t0 + 500_000_000 - 5_000_000 - offset_ns,
            t0 + 500_000_000,
        );
        assert_eq!(client.lat_rejected, 1);
        assert_eq!(client.lat_run_ns, 10_000_000);
        assert_eq!(client.lat_sum_ms, 5);
        assert!(DELIVER_LINES.lock().unwrap().is_empty());

        let t1 = t0 + 1_000_000_000;
        host.note_delivery_at(&mut client, t1 - 404_000_000, t1 - 400_000_000, t1);

        let lines = DELIVER_LINES.lock().unwrap().clone();
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0],
            "delivery (an upper bound: a buffer split between encoders counts its later parts): SpringBoard: 4 \
             completions over a 1.0 s window, the GPU ran 14.0 ms, placed samples seen this long after the GPU ended \
             it: p50 0 ms, p95 255 ms, p99 255 ms, max 400 ms, mean 101 ms; 1 placements rejected"
        );
        // Window reset retains lat_first_ns = now and zeros counters/buckets.
        assert_eq!(client.lat_first_ns, t1);
        assert_eq!(client.lat_count, 0);
        assert_eq!(client.lat_sum_ms, 0);
        assert_eq!(client.lat_max_ms, 0);
        assert_eq!(client.lat_run_ns, 0);
        assert!(client.lat_ms.iter().all(|&b| b == 0));
    }

    #[test]
    fn blocks_lock_keeps_reclamation_off_host_lock_and_unwatches_submit_ring() {
        let h = TestHarness::new(RGFX_FEATURE_SURFACE_PAGES | RGFX_FEATURE_SURFACE_CACHE, true);
        let dev_cb = Arc::clone(&h.dev);
        let host_cb = Arc::clone(&h.host);
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            dev_cb.drain_control(|ty, seqno, _| {
                if matches!(
                    ty,
                    RGFX_CMD_QUEUE_CREATE | RGFX_CMD_BLOCK_RELEASE | RGFX_CMD_SURFACE_PAGES | RGFX_CMD_CONTEXT_CLOSE
                ) {
                    let mut rep = message(RGFX_EVT_COMPLETE, SIZEOF_RgfxComplete);
                    set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxComplete as u64);
                    set(&mut rep, RgfxMsgHeader_seqno, seqno);
                    set(&mut rep, RgfxComplete_status, RGFX_STATUS_OK as u64);
                    dev_cb.push_control_reply(&host_cb, &rep);
                }
            });
        }));

        // 1. Holding blocks_lock (as during madvise reclamation) must not block Host::lock or surface_lock.
        {
            let _reclaiming = h.host.blocks_lock.lock().unwrap();
            assert!(h.host.lock.try_lock().is_ok());
            assert!(h.host.surface_lock.try_lock().is_ok());
        }

        let mut sv = [0; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) },
            0
        );
        let client_fd = unsafe { OwnedFd::from_raw_fd(sv[0]) };
        let host_srv = Arc::clone(&h.host);
        let srv_fd = sv[1];
        let server = std::thread::spawn(move || host_srv.serve(srv_fd));

        // Open + OpenContext + two separate blocks: submit ring in block A, complete ring in block B.
        h.rpc(
            client_fd.as_raw_fd(),
            &gpulink::Request { magic: gpulink::MAGIC, op: gpulink::OPEN, ..Default::default() },
            &[],
        );
        let (rp, _, _) = h.rpc(
            client_fd.as_raw_fd(),
            &gpulink::Request {
                magic: gpulink::MAGIC,
                op: gpulink::METHOD,
                selector: kRgfxAccelMethodOpenContext,
                scalars_out: 6,
                ..Default::default()
            },
            &[],
        );
        let ctx = rp.out[0];
        let mut alloc_rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodAlloc,
            scalars_in: 2,
            scalars_out: 1,
            ..Default::default()
        };
        alloc_rq.input[0] = 0x8000;
        alloc_rq.input[1] = K_PAGE;
        let blk_submit = h.rpc(client_fd.as_raw_fd(), &alloc_rq, &[]).0.out[0];
        let blk_complete = h.rpc(client_fd.as_raw_fd(), &alloc_rq, &[]).0.out[0];
        assert_ne!(blk_submit, blk_complete);

        let mut q_rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodQueueCreate,
            scalars_in: 6,
            scalars_out: 1,
            ..Default::default()
        };
        q_rq.input[0] = (ctx << RGFX_CONTEXT_OBJ_ID_SHIFT) | 1;
        q_rq.input[1] = blk_submit;
        q_rq.input[2] = blk_complete;
        q_rq.input[3] = 0x4000;
        q_rq.input[4] = 0x4000;
        q_rq.input[5] = 0;
        assert_eq!(h.rpc(client_fd.as_raw_fd(), &q_rq, &[]).0.result, K_IO_RETURN_SUCCESS);
        assert_eq!(h.host.lock.lock().unwrap().clients.values().next().unwrap().queues.len(), 1);

        // 2. Freeing the block holding ONLY the submit ring must unwatch the queue before reclaiming pages.
        let mut free_rq = gpulink::Request {
            magic: gpulink::MAGIC,
            op: gpulink::METHOD,
            selector: kRgfxAccelMethodFree,
            scalars_in: 1,
            ..Default::default()
        };
        free_rq.input[0] = blk_submit;
        assert_eq!(h.rpc(client_fd.as_raw_fd(), &free_rq, &[]).0.result, K_IO_RETURN_SUCCESS);
        assert_eq!(h.host.lock.lock().unwrap().clients.values().next().unwrap().queues.len(), 0);

        // 3. Contended blocks_lock during surface_block drops surface_lock so present/readers are not starved,
        //    then succeeds once blocks_lock is released.
        let blocks_guard = h.host.blocks_lock.lock().unwrap();
        let host_bg = Arc::clone(&h.host);
        let client_shared = Arc::clone(&h.host.lock.lock().unwrap().clients.values().next().unwrap().shared);
        let surf_thread = std::thread::spawn(move || {
            let mut inp = [0u64; gpulink::SCALARS];
            inp[2] = K_SURFACE_SPAN;
            inp[3] = 1;
            inp[4] = 99;
            inp[5] = 1;
            inp[6] = 0;
            inp[7] = K_PAGE;
            let mut rp = gpulink::Reply::default();
            host_bg.surface_block(&client_shared, &inp, &[], &mut rp, || false)
        });
        // Even while surf_thread is blocked waiting on blocks_lock, surface_lock must stay acquirable.
        std::thread::yield_now();
        {
            let _surf = h.host.surface_lock.lock().unwrap();
        }
        drop(blocks_guard);
        assert_eq!(surf_thread.join().unwrap(), K_IO_RETURN_SUCCESS);

        drop(client_fd);
        server.join().unwrap();
    }

    #[test]
    fn native_priority_marks_compositor_poster_and_rollback() {
        assert_eq!(native_queue_priority(true, true, false, "92 backboardd", 1), K_QUEUE_COMPOSITOR);
        assert_eq!(native_queue_priority(true, false, false, "93 SpringBoard", 1), K_QUEUE_COMPOSITOR);
        assert_eq!(native_queue_priority(true, false, true, "94 MercuryPosterEx", 1), K_QUEUE_POSTER);
        assert_eq!(native_queue_priority(true, false, false, "94 PosterBoard", 1), K_QUEUE_POSTER);
        assert_eq!(native_queue_priority(true, false, false, "95 iconservicesage", 1), K_QUEUE_BACKGROUND);
        assert_eq!(native_queue_priority(true, false, false, "96 WidgetRenderer_", 1), K_QUEUE_BACKGROUND);
        assert_eq!(native_queue_priority(true, false, false, "97 cameracaptured", 1), K_QUEUE_BACKGROUND);
        assert_eq!(native_queue_priority(true, false, false, "98 SpringBoardHelper", 1), 1);
        assert_eq!(native_queue_priority(true, false, false, "99 Preferences", K_QUEUE_BACKGROUND), 0);
        assert_eq!(native_queue_priority(false, true, false, "92 backboardd", 1), 1);
    }

    #[test]
    fn full_control_batch_unlocks_posting_until_consumer_advances() {
        let h = TestHarness::new(0, false);
        let ring = h.host.started().ring0_submit();
        let wait = Duration::from_secs(2);
        let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
        let ring_addr = ring as usize;
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            let ring = ring_addr as *mut u8;
            if unsafe { load32(ring.add(K_PRODUCER_WAITING)) } != 0 {
                let _ = waiting_tx.send(());
            }
        }));

        let writer = Arc::clone(&h.host);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let batch = std::thread::spawn(move || {
            let size = RGFX_CONTROL_RING_DATA_SIZE as usize / 4;
            let mut entry = message(RGFX_CMD_OBJECT_DESTROY, size);
            set(&mut entry, RgfxMsgHeader_size, size as u64);
            let entries = entry.repeat(5);
            writer.post_run(&entries, 5);
            done_tx.send(()).unwrap();
        });
        waiting_rx.recv_timeout(wait).unwrap();

        let competitor = Arc::clone(&h.host);
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let observer = std::thread::spawn(move || {
            let posting = competitor.post_lock.lock().unwrap();
            acquired_tx.send(posting.produced).unwrap();
        });
        let pending = acquired_rx.recv_timeout(wait);
        let mut seen = Vec::new();
        h.dev.drain_control(|_, seqno, _| seen.push(seqno));
        unsafe {
            libc::syscall(libc::SYS_futex, ring.add(K_CONSUMER).cast::<u32>(), libc::FUTEX_WAKE, i32::MAX);
        }
        assert_eq!(pending, Ok(RGFX_CONTROL_RING_DATA_SIZE));
        done_rx.recv_timeout(wait).unwrap();
        h.dev.drain_control(|_, seqno, _| seen.push(seqno));
        assert_eq!(seen, [1, 2, 3, 4, 5]);
        assert_eq!(unsafe { load32(ring.add(K_PRODUCER_WAITING)) }, 0);
        batch.join().unwrap();
        observer.join().unwrap();
    }

    #[test]
    fn placement_limits_discovery_and_retries_incomplete_or_changed_threads() {
        let mut scan = PlacementScan::default();
        let start = Instant::now();
        let mut attempts = Vec::new();
        let mut refresh = |ms, name: &[u8]| {
            scan.refresh(
                start + Duration::from_millis(ms),
                || {
                    assert_ne!(ms, 499, "a burst must not open /proc");
                    Ok([(1, name.to_vec()), (2, b"m2v-submit".to_vec()), (3, b"rgfx-q-bg".to_vec())].into_iter())
                },
                |tid| {
                    attempts.push((ms, tid));
                    tid != 2 || ms != 0
                },
            );
        };
        refresh(0, b"gpu-service");
        refresh(499, b"gpu-service");
        refresh(500, b"gpu-service");
        refresh(1000, b"rgfx-q-ui");
        refresh(1500, b"rgfx-q-bg");
        refresh(2000, b"rgfx-q-ui");
        assert_eq!(attempts, [(0, 1), (0, 2), (500, 2), (1000, 1), (2000, 1)]);
    }

    #[test]
    fn gpu_perf_thread_classification_boosts_compositor_and_display_only() {
        assert!(is_hot_gpu_thread_comm(b"reims-vgpu.wind\n"));
        assert!(is_hot_gpu_thread_comm(b"m2v-submit\n"));
        assert!(is_hot_gpu_thread_comm(b"m2v-complete\n"));
        assert!(is_hot_gpu_thread_comm(b"gpu-service\n"));
        assert!(is_hot_gpu_thread_comm(b"scanout-link\n"));
        assert!(is_hot_gpu_thread_comm(b"display-link\n"));
        assert!(is_hot_gpu_thread_comm(b"rgfx-ctrl\n"));
        assert!(is_hot_gpu_thread_comm(b"rgfx-vbl\n"));
        assert!(is_hot_gpu_thread_comm(b"rgfx-ring0\n"));
        assert!(is_hot_gpu_thread_comm(b"rgfx-q-ui\n"));
        assert!(is_hot_gpu_thread_comm(b"rgfx-lane-ui\n"));
        // Shader compiler pool and poster/background queue workers must stay unboosted.
        assert!(!is_hot_gpu_thread_comm(b"reims-vgpu.grap\n"));
        assert!(!is_hot_gpu_thread_comm(b"rgfx-q-bg\n"));
        assert!(!is_hot_gpu_thread_comm(b"rgfx-lane-bg\n"));
        assert!(!is_hot_gpu_thread_comm(b"rgfx-q-app\n"));
        assert!(!is_hot_gpu_thread_comm(b"worker-0\n"));

        assert_eq!(client_thread_profile(true, false, "9825 backboardd"), (-8, 768, true));
        assert_eq!(client_thread_profile(false, false, "9802 SpringBoard"), (-6, 640, true));
        assert_eq!(client_thread_profile(false, true, "19093 MercuryPosterEx"), (4, 0, false));
        assert_eq!(client_thread_profile(false, false, "15231 iconservicesage"), (2, 0, false));
        assert_eq!(client_thread_profile(false, false, "16913 WidgetRenderer_"), (2, 0, false));
        assert_eq!(client_thread_profile(false, false, "25821 Preferences"), (0, 0, false));
    }

    #[test]
    fn host_negotiates_surface_order_commit_order_and_unshared_queues() {
        let offered = RGFX_FEATURE_SURFACE_PAGES
            | RGFX_FEATURE_SURFACE_CACHE
            | RGFX_FEATURE_SURFACE_ORDER
            | RGFX_FEATURE_UNSHARED_QUEUES
            | RGFX_FEATURE_COMMIT_ORDER
            | RGFX_FEATURE_SHARED_EVENT_NAMES
            | RGFX_FEATURE_SMALL_ID_CHUNKS;
        let h = TestHarness::new(offered, false);
        let expected_taken = RGFX_FEATURE_SURFACE_ORDER
            | RGFX_FEATURE_UNSHARED_QUEUES
            | RGFX_FEATURE_COMMIT_ORDER
            | RGFX_FEATURE_SHARED_EVENT_NAMES;
        assert_eq!(h.host.started().taken, expected_taken);
        assert_eq!(h.dev.driver_lo.load(Ordering::SeqCst), expected_taken as u32);
        assert_eq!(h.dev.driver_hi.load(Ordering::SeqCst), 0);

        // Verify the display queue create attaches RGFX_QUEUE_UNSHARED + K_QUEUE_COMPOSITOR when negotiated.
        let seen_queue_create = Arc::new(Mutex::new(None::<(u32, u32)>));
        let seen_cb = Arc::clone(&seen_queue_create);
        let dev_cb = Arc::clone(&h.dev);
        let host_cb = Arc::clone(&h.host);
        *h.dev.on_control_doorbell.lock().unwrap() = Some(Box::new(move || {
            dev_cb.drain_control(|ty, seqno, raw| {
                if ty == RGFX_CMD_QUEUE_CREATE {
                    let prio = get32(raw, RgfxQueueCreate_priority);
                    let flags = if raw.len() >= SIZEOF_RgfxQueueCreate + SIZEOF_RgfxQueueCreateFlags {
                        get32(&raw[SIZEOF_RgfxQueueCreate..], RgfxQueueCreateFlags_flags)
                    } else {
                        0
                    };
                    *seen_cb.lock().unwrap() = Some((prio, flags));
                    let mut rep = message(RGFX_EVT_COMPLETE, SIZEOF_RgfxComplete);
                    set(&mut rep, RgfxMsgHeader_size, SIZEOF_RgfxComplete as u64);
                    set(&mut rep, RgfxMsgHeader_seqno, seqno);
                    set(&mut rep, RgfxComplete_status, RGFX_STATUS_OK as u64);
                    dev_cb.push_control_reply(&host_cb, &rep);
                }
            });
        }));
        {
            let mut disp = h.host.display_lock.lock().unwrap();
            assert!(h.host.display_start_locked(&mut disp));
        }
        assert_eq!(*seen_queue_create.lock().unwrap(), Some((K_QUEUE_COMPOSITOR, crate::rgfx::RGFX_QUEUE_UNSHARED)));

        // Fallback CPU wait covers unknown and composite shader-read usages when SURFACE_ORDER is absent,
        // and is skipped when SURFACE_ORDER provides GPU timeline synchronization.
        assert!(surface_texture_needs_cpu_writer_wait(0, 0));
        assert!(surface_texture_needs_cpu_writer_wait(0, 1));
        assert!(surface_texture_needs_cpu_writer_wait(0, 1 | 4));
        assert!(surface_texture_needs_cpu_writer_wait(0, 1 | 16));
        assert!(!surface_texture_needs_cpu_writer_wait(0, 4));
        assert!(!surface_texture_needs_cpu_writer_wait(RGFX_FEATURE_SURFACE_ORDER, 0));
        assert!(!surface_texture_needs_cpu_writer_wait(RGFX_FEATURE_SURFACE_ORDER, 1));
        assert!(!surface_texture_needs_cpu_writer_wait(RGFX_FEATURE_SURFACE_ORDER, 1 | 4));
    }

    #[test]
    fn prepare_surface_texture_preserves_poster_alpha_swizzle() {
        let h = TestHarness::new(RGFX_FEATURE_SURFACE_ORDER, false);
        const K_BGRA8: u32 = 80;
        const K_RGBA: u32 = 0x0504_0302;
        let mut msg = message(RGFX_CMD_TEXTURE_FROM_IOSURFACE, SIZEOF_RgfxTextureFromIOSurface);
        set(&mut msg, RgfxTextureFromIOSurface_iosurface_id, 42);
        let desc = bytes_mut(&mut msg, RgfxTextureFromIOSurface_desc);
        set(desc, RgfxTextureDescriptor_usage, 1); // K_SHADER_READ
        set(desc, RgfxTextureDescriptor_width, 1440);
        set(desc, RgfxTextureDescriptor_height, 3120);
        set(desc, RgfxTextureDescriptor_pixel_format, K_BGRA8 as u64);
        set(desc, RgfxTextureDescriptor_swizzle, K_RGBA as u64);

        assert!(h.host.prepare_surface_texture(1, &msg));
        assert_eq!(get32(bytes(&msg, RgfxTextureFromIOSurface_desc), RgfxTextureDescriptor_swizzle), K_RGBA);
    }
}
