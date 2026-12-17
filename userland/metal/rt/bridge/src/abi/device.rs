// SPDX-License-Identifier: MIT
//! The device: Turnip opened with no loader (crate::driver), rt's device on it, the bridge's index grants, its retire gate
//! and small-buffer pools; the device answers the frontend installs as methods; the counts of its telemetry rows.

use super::{boxed, copy_out, e, get, guard, release};
use crate::indices::Indices;
use metal2vulkan_runtime as rt;
use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

type RetireCallback = Box<dyn FnOnce() + Send>;

/// The order in which command buffers were made, and those not yet retired. Whatever a released object leaves (a texture or
/// sampler index, a small buffer's range, a heap's range) may be held by any command buffer made before its release, so it is
/// handed out again only once every such command buffer retired (rt's "Set 1 and index grants": the consumer keeps a released
/// ID back until then; the same holds for the bridge's own ranges of blocks).
pub struct RetireGate {
    inner: Mutex<GateInner>,
}

impl Default for RetireGate {
    fn default() -> Self {
        Self {
            inner: Mutex::new(GateInner {
                next: 0,
                open: VecDeque::with_capacity(16),
                waiting: VecDeque::with_capacity(16),
            }),
        }
    }
}

struct GateInner {
    next: u64,
    /// Open command buffer sequence numbers, strictly increasing because `next` advances under `inner`.
    open: VecDeque<u64>,
    /// Callbacks waiting on `stamp = next` at registration, non-decreasing in `stamp`.
    waiting: VecDeque<(u64, RetireCallback)>,
}

enum Ready {
    None,
    One(RetireCallback),
    Many(Vec<RetireCallback>),
}

impl RetireGate {
    /// A new command buffer's number, open until `close`.
    pub fn open(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let seq = inner.next;
        inner.next += 1;
        inner.open.push_back(seq);
        seq
    }

    /// The command buffer retired (or was released never committed): runs what waited only for it and those before it.
    pub fn close(&self, seq: u64) {
        let ready = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let front_advanced = if inner.open.front() == Some(&seq) {
                inner.open.pop_front();
                true
            } else if let Some(pos) = inner.open.iter().position(|&s| s == seq) {
                inner.open.remove(pos);
                false
            } else {
                false
            };
            if front_advanced {
                Self::take_ready(&mut inner)
            } else {
                Ready::None
            }
        };
        match ready {
            Ready::None => {}
            Ready::One(f) => f(),
            Ready::Many(fs) => {
                for f in fs {
                    f();
                }
            }
        }
    }

    /// Runs `f` once every command buffer made so far has retired: at once where none is open.
    pub fn after_retire(&self, f: impl FnOnce() + Send + 'static) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if !inner.open.is_empty() {
                let stamp = inner.next;
                inner.waiting.push_back((stamp, Box::new(f)));
                return;
            }
        }
        f();
    }

    fn take_ready(inner: &mut GateInner) -> Ready {
        let low = inner.open.front().copied().unwrap_or(u64::MAX);
        if !inner.waiting.front().is_some_and(|(stamp, _)| *stamp <= low) {
            return Ready::None;
        }
        let first = inner.waiting.pop_front().unwrap().1;
        if !inner.waiting.front().is_some_and(|(stamp, _)| *stamp <= low) {
            return Ready::One(first);
        }
        let mut ready = Vec::with_capacity(4);
        ready.push(first);
        while inner.waiting.front().is_some_and(|(stamp, _)| *stamp <= low) {
            ready.push(inner.waiting.pop_front().unwrap().1);
        }
        Ready::Many(ready)
    }

    /// Releases waiting for retirement.
    pub fn waiting(&self) -> usize {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).waiting.len()
    }
}

pub struct NmbDevice {
    pub(crate) device: rt::Device,
    pub(crate) indices: Arc<Indices>,
    pub(crate) gate: Arc<RetireGate>,
    pub(crate) pools: Arc<super::memory::SmallPools>,
    pub(crate) name: String,
    pub(crate) limits: ash::vk::PhysicalDeviceLimits,
    pub(crate) instance: rt::Instance,
    pub(crate) physical: rt::PhysicalDevice,
}

static PANIC_NOTE: std::sync::atomic::AtomicPtr<c_void> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Sends each panic's message, place and thread to `note` before the panic unwinds, then runs the hook installed before (rt's
/// threads catch no panic; on arm64e an unwind through them failed a pointer authentication, so the text is noted first).
#[unsafe(no_mangle)]
pub extern "C" fn nmb_set_panic_note(note: Option<extern "C" fn(*const c_char)>) {
    PANIC_NOTE.store(note.map_or(std::ptr::null_mut(), |f| f as *mut c_void), std::sync::atomic::Ordering::Release);
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let earlier = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let note = PANIC_NOTE.load(std::sync::atomic::Ordering::Acquire);
            if !note.is_null() {
                let thread = std::thread::current();
                let text = format!("rust panic on {}: {info}", thread.name().unwrap_or("?")).replace('\0', " ");
                if let Ok(text) = std::ffi::CString::new(text) {
                    // SAFETY: `note` was stored from an `extern "C" fn(*const c_char)`.
                    let note: extern "C" fn(*const c_char) = unsafe { std::mem::transmute(note) };
                    note(text.as_ptr());
                }
            }
            earlier(info);
        }));
    });
}

/// Opens the driver at `loader` (Turnip's dylib: its own instance entry, no Vulkan loader) and rt's device on its first device
/// above rt's floor, with its pipeline cache in `cache`.
pub fn open(loader: &str, cache: Option<&str>) -> Result<NmbDevice, String> {
    let driver = crate::driver::open(loader)?;
    let instance = driver.instance().map_err(e("instance"))?;
    let devices = instance.physical_devices().map_err(e("devices"))?;
    let mut refused = Vec::new();
    for physical in devices {
        if let Err(below) = physical.check() {
            refused.push(format!("{}: {below}", crate::driver::device_name(&instance, &physical)));
            continue;
        }
        // By the driver's ID, not the device's name: the Adreno 830's has no "Turnip" in it (`driver::is_turnip`).
        let turnip = crate::driver::is_turnip(&instance, &physical);
        let name = crate::driver::device_name(&instance, &physical);
        let mut options = rt::DeviceOptions::default();
        options.pipeline_cache_dir = cache.map(Into::into);
        // rt 0005, off unless METAL2VULKAN_DONT_CARE_STORES=1 (boot word oneios-dont-care=1, an A/B of the speed only): rt
        // fixes a store as the rendering begins, and an encoder that ends its rendering early (a memory barrier, an
        // attachment read's feedback move, a copy of a texture over a buffer: RenderCommandEncoder::interrupt) begins it
        // again with LOAD. Turnip leaves a DONT_CARE store's tiles unwritten, so the draws before such a split were lost
        // (read in the code 2026-11-28 as the cause of v0.1.40's garbage band in page transitions). Stored, a split keeps them.
        options.dont_care_stores = turnip && std::env::var("METAL2VULKAN_DONT_CARE_STORES").is_ok_and(|v| v == "1");
        // rt 0049, opt-in (the galaxy-s25-ultra host row's boot words; every other device as before): the textures over one
        // two-plane YCbCr surface share one converted image with METAL2VULKAN_YCBCR_SHARE=1 (oneios-ycbcr-share=1), and a
        // code format's image is RGBA8/RGB10A2 with METAL2VULKAN_YCBCR_NARROW=1 (oneios-ycbcr-narrow=1;
        // `super::ycbcr_codes_f16`).
        options.ycbcr_share = std::env::var("METAL2VULKAN_YCBCR_SHARE").is_ok_and(|v| v == "1");
        options.ycbcr_narrow = !super::ycbcr_codes_f16();
        // rt 0058, opt-in (the galaxy-s25-ultra host row's boot word oneios-ycbcr-narrow-converted=1): an 8-bit format
        // read converted (YCBCR8_420_2P, what backboardd makes of the camera's preview surfaces) in RGB10A2Unorm, half
        // the bytes of RGBA16Float (zm115: 15 images of 21 MiB, 324 MiB).
        options.ycbcr_narrow_converted = super::ycbcr_converted_narrow();
        // rt 0051, on everywhere (zm51: CMImaging's photo pyramids in a Shared MTLHeap came back nil): a texture placed in a
        // Shared heap lies in its Shared block; METAL2VULKAN_SHARED_HEAP_TEXTURES=0 (oneios-shared-heap-textures=0) refuses
        // them again, as before.
        options.shared_heap_textures_refused =
            std::env::var("METAL2VULKAN_SHARED_HEAP_TEXTURES").is_ok_and(|v| v == "0");
        // rt 0053, opt-in (the galaxy-s25-ultra host row's boot word oneios-camera-surface-copies=1, cameracaptured alone;
        // userland/metal/rt/RtSwitches.inc): METAL2VULKAN_SURFACE_COPIES_KEPT=1 decodes a two-plane texture over a named surface
        // only where its bytes changed (its making, a submitted write, the frontend's nmb_buffer_host_writes_done when the
        // surface's seed moved), not at every submission that uses it (zm59: 2749 decodes in 10 s for 9-30 pictures a second).
        options.surface_copies_kept = std::env::var("METAL2VULKAN_SURFACE_COPIES_KEPT").is_ok_and(|v| v == "1");
        // rt 0054, opt-in (the galaxy-s25-ultra host row's boot word oneios-gpu-fence-waiter=1, every process;
        // userland/metal/rt/RtSwitches.inc): METAL2VULKAN_FENCE_WAITER=1 waits for the progress semaphore on a thread of its own,
        // so the completion thread never waits on several semaphores while work is in flight and no event is watched: Turnip
        // emulates timeline semaphores and answers such a wait by polling every pending fence with no sleep (zm66:
        // cameracaptured at 170-280 % CPU, 12-18 thousand Mach calls a second).
        options.fence_waiter = std::env::var("METAL2VULKAN_FENCE_WAITER").is_ok_and(|v| v == "1");
        // rt 0055, opt-in, on no host row (the boot word oneios-gpu-observer-threads=512, every process;
        // userland/metal/rt/RtSwitches.inc): METAL2VULKAN_OBSERVER_THREADS_CAP=N is the most threads a compute state of an
        // observing kernel answers as its maxTotalThreadsPerThreadgroup. An A/B switch: CMCapture's photo setup asserts
        // on 512 (zm72), and ir3-wave-uniform-branches.patch lets ir3 run the 1024-thread barrier kernels it refused.
        options.observer_threads_cap =
            observer_threads_cap(std::env::var("METAL2VULKAN_OBSERVER_THREADS_CAP").ok().as_deref());
        // rt 0052, opt-in (the galaxy-s25-ultra host row's boot word oneios-camera-gpu-pool=1, cameracaptured alone;
        // userland/metal/rt/RtSwitches.inc): METAL2VULKAN_LONG_STEPS=N rounds a take longer than the pool's unit up to the next
        // of N classes between two powers of two, so an idle long allocation serves every take of its class (zm55: a lens
        // switch's zoom changed the size of Core Image's intermediates every frame, and each took an allocation of its own).
        // 2, 4, 8 or 16 (another number to the nearest power of two in 2..=16); unset, 0 or not a number: off, as before.
        options.long_steps = long_steps(std::env::var("METAL2VULKAN_LONG_STEPS").ok().as_deref());
        // rt 0059, opt-in (the galaxy-s25-ultra host row's boot word oneios-pool-wakes=1, every process;
        // userland/metal/rt/RtSwitches.inc): METAL2VULKAN_POOL_WAKES_DUE=1 wakes the pool's block-maker thread at a take
        // or a give-back only where that leaves it something to do (zm118, the Camera's preview: backboardd 600
        // psynch_cvbroad, 1700 psynch_cvwait and 540 psynch_mutexwait traps a second). Exactly `1`; else as before.
        options.pool_wakes_where_due = pool_wakes_due(std::env::var("METAL2VULKAN_POOL_WAKES_DUE").ok().as_deref());
        // rt 0060, opt-in (the galaxy-s25-ultra host row's boot word oneios-clock-counter=1, every process;
        // userland/metal/rt/RtSwitches.inc): METAL2VULKAN_HOST_TIME_COUNTER=1 reads the runtime's host clock from the
        // CPU's counter, placed on the clock once a second, where each read was a clock_gettime before (zm121, the
        // Camera's preview: 11.8 % of backboardd's CPU samples, each read a trap with the 24 MHz virtual timebase).
        // Exactly `1`; else as before.
        options.host_time_from_counter =
            host_time_counter(std::env::var("METAL2VULKAN_HOST_TIME_COUNTER").ok().as_deref());
        // rt 0062, opt-in (the boot word oneios-camera-queue-yield=1, on no host row, cameracaptured alone;
        // userland/metal/rt/RtSwitches.inc): METAL2VULKAN_QUEUE_YIELD_MS=N keeps the queues iOS lowered with
        // setGPUPriority: (nmb_queue_set_gpu_priority), and those whose expected GPU run is past N ms, to one submission
        // in flight between them, each command buffer a submission of its own (zm152/zm153: the Camera's preview waited
        // 261-306 ms behind cameracaptured's photograph work on the process's one queue at each photograph). 0: the
        // lowered queues alone. Unset or not a number: off, as before.
        options.queue_yield_run = queue_yield_run(std::env::var("METAL2VULKAN_QUEUE_YIELD_MS").ok().as_deref());
        // rt 0063, opt-in (the boot word oneios-camera-gpu-depth=2, on no host row, cameracaptured alone):
        // METAL2VULKAN_IN_FLIGHT_MAX=N keeps at most N submissions of the process's Metal queues together in flight,
        // and gives a place that frees to the queue served least (zm157: cameracaptured's 12 queues, 41 submissions of
        // a 10 s sent behind four or more, the preview 468 ms behind them). Unset, 0 or not a number: off, as before.
        options.in_flight_bound = in_flight_bound(std::env::var("METAL2VULKAN_IN_FLIGHT_MAX").ok().as_deref());
        // rt 0068, opt-in (the boot word oneios-camera-gpu-fast-lane=1, on no host row, cameracaptured alone, which
        // sets TU_DARWIN_FAST_QUEUE=1 with it): METAL2VULKAN_FAST_LANE=1 sends the short submissions (their Metal
        // queue's command buffers known to run under 1 ms, whole, with no event, fence, heap or Managed copy, and
        // nothing of theirs in use by first-lane work in flight) to the family's last VkQueue, Turnip's fast queue,
        // and retires them as they complete; nothing is held, every other submission goes to the first queue at once
        // (zm162, zm164: the preview's 300 submissions of 0.25 ms a 10 s wait 300-550 ms behind each photograph).
        // Needs a driver with two queues (xnuhost's gpu-rings=2): with one, off. Exactly `1`; else off, as before.
        options.fast_lane = fast_lane(std::env::var("METAL2VULKAN_FAST_LANE").ok().as_deref());
        // rt 0057, opt-in (the galaxy-s25-ultra host row's boot word oneios-surface-in-place=1, every process;
        // userland/metal/rt/RtSwitches.inc): METAL2VULKAN_HOST_IN_PLACE=1 lays a texture over a host import (an IOSurface's
        // plane, a no-copy buffer) in place where Turnip's linear image takes its rows, with no image of its own and no
        // copy in or back (zm113: 72 MiB of such copies in cameracaptured and up to 216 MiB in backboardd beside the
        // surfaces); =2 render targets too, which then draw into the surface's bytes as the pass runs. Only on Turnip,
        // whose linear images are their memory's bytes in every layout.
        let in_place = host_in_place(std::env::var("METAL2VULKAN_HOST_IN_PLACE").ok().as_deref());
        options.host_imports_in_place = turnip && in_place >= 1;
        options.host_render_targets_in_place = turnip && in_place >= 2;
        // rt 0006: the queues' global priority the plug-in asks for (high in the render server, so the compositor's frames do
        // not wait behind an app's), through whichever of the two extensions the device lists.
        options.queue_global_priority = match std::env::var("METAL2VULKAN_QUEUE_PRIORITY").as_deref() {
            Ok("low") => Some(ash::vk::QueueGlobalPriorityKHR::LOW),
            Ok("medium") => Some(ash::vk::QueueGlobalPriorityKHR::MEDIUM),
            Ok("high") => Some(ash::vk::QueueGlobalPriorityKHR::HIGH),
            Ok("realtime") => Some(ash::vk::QueueGlobalPriorityKHR::REALTIME),
            _ => None,
        };
        if options.queue_global_priority.is_some() {
            options.extensions.push(rt::DeviceExtension::new(c"VK_KHR_global_priority"));
            options.extensions.push(rt::DeviceExtension::new(c"VK_EXT_global_priority"));
        }
        // rt 0019 + 0026 + 0033: the pool's footprint of this process, set before its first device (a later set is
        // refused and changes nothing): METAL2VULKAN_BLOCK_MIB the unit (1..=64 MiB, default 16),
        // METAL2VULKAN_FREE_RESERVE_MS how long the idle reserves, the last empty texture block and the staging
        // region are kept (default 0: for the device's life, made ahead of need), METAL2VULKAN_IDLE_MS how long
        // surplus idle allocations (including > block_len long allocations) stay warm before vkFreeMemory (default
        // 250 ms; clamped 50..=60000 ms when nonzero), and METAL2VULKAN_IDLE_MAX_MIB the per-class cap on surplus
        // idle allocation bytes above which the oldest idle allocation is freed immediately (default 0: unlimited).
        let var = |name: &str| std::env::var(name).ok();
        rt::Footprint::set(rt::Footprint::parse_full(
            var("METAL2VULKAN_BLOCK_MIB").as_deref(),
            var("METAL2VULKAN_FREE_RESERVE_MS").as_deref(),
            var("METAL2VULKAN_IDLE_MS").as_deref(),
            var("METAL2VULKAN_IDLE_MAX_MIB").as_deref(),
        ));
        // A driver may refuse the priority (VK_ERROR_NOT_PERMITTED_KHR: ANV without CAP_SYS_NICE): the device is made
        // at the default one then, as Vulkan asks of an application.
        let device = match rt::Device::new(&physical, options.clone()) {
            Err(why) if options.queue_global_priority.is_some() && format!("{why}").contains("NOT_PERMITTED") => {
                options.queue_global_priority = None;
                rt::Device::new(&physical, options).map_err(e("device"))?
            }
            made => made.map_err(e("device"))?,
        };
        let indices = Arc::new(Indices::grant(&device).map_err(e("index grants"))?);
        let (_, raw) = instance.raw();
        // SAFETY: the instance listed the device.
        let limits = unsafe { raw.get_physical_device_properties(physical.raw()) }.limits;
        return Ok(NmbDevice {
            device,
            indices,
            gate: Arc::default(),
            pools: Arc::default(),
            name,
            limits,
            instance,
            physical,
        });
    }
    Err(format!("no device above metal2vulkan-rt's floor: {}", refused.join("; ")))
}

/// # Safety
/// `loader` and `cache` are C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_device_open(loader: *const c_char, cache: *const c_char) -> *mut NmbDevice {
    guard(std::ptr::null_mut(), || {
        if loader.is_null() || cache.is_null() {
            return Err("loader and cache are required".into());
        }
        // SAFETY: the caller's contract.
        let (loader, cache) = unsafe { (CStr::from_ptr(loader), CStr::from_ptr(cache)) };
        let device = boxed(open(&loader.to_string_lossy(), Some(&cache.to_string_lossy()))?);
        // The process's device, for the plug-in's rows that name none (m2v_memory_census).
        CURRENT.store(device, std::sync::atomic::Ordering::Release);
        Ok(device)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_release(device: *mut NmbDevice) {
    let _ = CURRENT.compare_exchange(
        device,
        std::ptr::null_mut(),
        std::sync::atomic::Ordering::AcqRel,
        std::sync::atomic::Ordering::Acquire,
    );
    release(device)
}

/// The device nmb_device_open made last in this process (the frontend makes one).
static CURRENT: std::sync::atomic::AtomicPtr<NmbDevice> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Render encoders ended (abi::command), for the census's pass words.
pub(crate) static RENDER_ENCODERS: AtomicU64 = AtomicU64::new(0);

#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_name(device: *const NmbDevice, out: *mut c_char, size: usize) -> usize {
    guard(0, || Ok(copy_out(&get(device)?.name, out, size)))
}

/// Metal's maxBufferLength: rt's own bound and the device's.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_max_buffer_length(device: *const NmbDevice) -> u64 {
    guard(0, || {
        let d = get(device)?;
        Ok(rt::MAX_BUFFER_LENGTH
            .min(d.limits.max_storage_buffer_range as u64)
            .max(256 << 20)
            .min(rt::MAX_BUFFER_LENGTH))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_max_threads_per_threadgroup(device: *const NmbDevice, out: *mut u64) -> bool {
    guard(false, || {
        if out.is_null() {
            return Err("null size".into());
        }
        let l = &get(device)?.limits;
        let s = l.max_compute_work_group_size;
        // SAFETY: the header's three words.
        unsafe { std::slice::from_raw_parts_mut(out, 3) }.copy_from_slice(&[
            s[0].min(1024) as u64,
            s[1].min(1024) as u64,
            s[2].min(1024) as u64,
        ]);
        Ok(true)
    })
}

/// The translator source the runtime was built from (pin and patches), which keys the shader priming (PrimeShaders.h).
#[unsafe(no_mangle)]
pub extern "C" fn nmb_runtime_build() -> *const c_char {
    concat!(env!("NMB_RUNTIME_ID"), "\0").as_ptr().cast()
}

static SCANOUT_CONVERT_AIR: &[u8] = include_bytes!(env!("NMB_SCANOUT_AIR"));
static FUNCTION_CONSTANT_AIR: &[u8] = include_bytes!(env!("NMB_FC_AIR"));
pub(crate) static FIXTURE_AIR: &[u8] = include_bytes!(env!("NMB_FIXTURE_AIR"));

fn air(bytes: &'static [u8], length: *mut usize) -> *const c_void {
    // SAFETY: the caller's contract (a writable length or null).
    if let Some(length) = unsafe { length.as_mut() } {
        *length = bytes.len();
    }
    bytes.as_ptr() as *const c_void
}

/// # Safety
/// `length` is writable or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_scanout_convert_air(length: *mut usize) -> *const c_void {
    air(SCANOUT_CONVERT_AIR, length)
}

/// # Safety
/// `length` is writable or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_fixture_air(length: *mut usize) -> *const c_void {
    air(FIXTURE_AIR, length)
}

/// # Safety
/// `length` is writable or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_function_constant_air(length: *mut usize) -> *const c_void {
    air(FUNCTION_CONSTANT_AIR, length)
}

fn fill(out: *mut u64, values: &[u64]) -> bool {
    if out.is_null() {
        return false;
    }
    // SAFETY: the header's `values.len()` words.
    unsafe { std::slice::from_raw_parts_mut(out, values.len()) }.copy_from_slice(values);
    true
}

/// Pipeline makings (count, total us, longest us, waited us, failed), messages (info, warning+), shader cache hits, misses,
/// writes: from rt's metrics where it counts them, else 0.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_work_stats(device: *const NmbDevice, out: *mut u64) -> bool {
    guard(false, || {
        let m = get(device)?.device.counters().metrics();
        Ok(fill(
            out,
            &[m.pipelines_created, m.pipeline_creation_nanos / 1000, 0, 0, 0, 0, 0, m.translations_loaded, 0, 0],
        ))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_shader_cache_detail(device: *const NmbDevice, out: *mut u64) -> bool {
    guard(false, || {
        let m = get(device)?.device.counters().metrics();
        let mut words = [0u64; 24];
        words[0] = m.translations_loaded;
        Ok(fill(out, &words))
    })
}

#[repr(C)]
#[derive(Default)]
pub struct NmbShaderCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub rejected: u64,
    pub read_failures: u64,
    pub writes: u64,
    pub write_failures: u64,
    pub evictions: u64,
    pub driver_loads: u64,
    pub driver_hits: u64,
    pub driver_misses: u64,
    pub driver_saves: u64,
    pub driver_truncated: u64,
    pub driver_mismatched: u64,
    pub driver_unchanged: u64,
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_shader_cache_stats(device: *const NmbDevice, out: *mut NmbShaderCacheStats) -> bool {
    guard(false, || {
        let m = get(device)?.device.counters().metrics();
        let out = super::get_mut(out)?;
        *out = NmbShaderCacheStats { hits: m.translations_loaded, ..Default::default() };
        Ok(true)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_texture_counts(device: *const NmbDevice, out: *mut u64) -> bool {
    guard(false, || {
        let g = get(device)?.device.counters().gauges();
        Ok(fill(out, &[0, 0, 0, g.shadows, 0, 0, 0, 0]))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_pass_counts(device: *const NmbDevice, out: *mut u64) -> bool {
    guard(false, || {
        get(device)?;
        Ok(fill(out, &[0; 10]))
    })
}

/// The MEM row: pooled bytes live and placed, empty kept, dedicated, host imports; allocated so far; pooled and dedicated blocks;
/// blocks made and released. From rt's gauges: its allocations of both classes, the placed blocks and textures, the idle bytes,
/// the textures' own allocations, the imports; the blocks live.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_memory_counts(device: *const NmbDevice, out: *mut u64) -> bool {
    guard(false, || {
        let d = get(device)?;
        let g = d.device.counters().gauges();
        let m = d.device.counters().metrics();
        let allocations = g.shared_allocation_bytes + g.private_allocation_bytes;
        let placed = g.shared_placed_bytes + g.private_placed_bytes + g.texture_block_bytes;
        let idle = g.shared_idle_bytes + g.private_idle_bytes;
        Ok(fill(
            out,
            &[
                allocations,
                placed,
                idle,
                g.texture_own_bytes,
                g.import_bytes,
                allocations + g.texture_own_bytes + g.import_bytes,
                g.blocks,
                0,
                m.consumer_allocations,
                m.allocations_freed,
            ],
        ))
    })
}

/// The old runtime's stage ring (bridge patch 0022) has no counterpart in rt: no records.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_stage_ring_read(from: u64, _out: *mut c_void, _max: usize, next: *mut u64) -> usize {
    // SAFETY: the caller's contract (writable or null).
    if let Some(next) = unsafe { next.as_mut() } {
        *next = from;
    }
    0
}

/// rt frees idle allocations itself after 250 ms (its README, "Memory blocks and buffers"); the bridge gives back its empty small
/// buffer slabs. Returns how many went.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_release_kept_memory(device: *const NmbDevice) -> usize {
    guard(0, || Ok(get(device)?.pools.trim()))
}

/// The guest is short of memory (`on`; the OneiOS frontend's idle timer, from its free pages and
/// `oneios-gpu-free-trim-mib=`) or no longer (rt patch 0073): while it is, rt's pool keeps a surplus idle
/// allocation at most 250 ms and 32 MiB of them a class, and at the change to `on` the bridge's empty slabs
/// and idle heap blocks go at once. Returns how many slabs and heap blocks went, plus 1 << 31 where the
/// word changed (the frontend's line says the change once).
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_set_memory_tight(device: *const NmbDevice, on: bool) -> u32 {
    guard(0, || {
        let d = get(device)?;
        let changed = d.device.set_memory_tight(on);
        let freed = if on && changed { d.pools.trim() + super::memory::trim_idle_heaps(0) } else { 0 };
        Ok((freed as u32 & 0x7fff_ffff) | if changed { 1 << 31 } else { 0 })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_allocation_sites(_out: *mut u64, _max: usize) -> usize {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_no_copy_remaps(out: *mut u64) -> bool {
    fill(out, &[0, 0])
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_scheduler_counts(device: *const NmbDevice, out: *mut u64) -> bool {
    guard(false, || {
        let d = get(device)?;
        let m = d.device.counters().metrics();
        let mut words = [0u64; 16];
        words[0] = m.submissions;
        words[1] = d.gate.waiting() as u64;
        Ok(fill(out, &words))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_trim_memory(device: *const NmbDevice, idle_ms: u32) -> u32 {
    // The empty slabs, and the blocks of the lazy heaps nothing is placed in (`memory::trim_idle_heaps`).
    guard(0, || Ok((get(device)?.pools.trim_idle(idle_ms) + super::memory::trim_idle_heaps(idle_ms)) as u32))
}

/// The old runtime's hold-back (Droid-VM 0020) has no counterpart: rt keeps one 16 MiB reserve per class and frees the rest
/// after 250 ms idle. The bridge gives back its empty slabs.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_hold_back_memory(device: *const NmbDevice, on: bool) -> usize {
    guard(0, || Ok(if on { get(device)?.pools.trim() } else { 0 }))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_last_warning(out: *mut c_char, size: usize) -> usize {
    guard(0, || Ok(copy_out("", out, size)))
}

// ---- device answers ----

/// Apple's private counts (NSUInteger), as the old runtime (624bab3 + its 51 patches) answered them on Turnip's Adreno 750
/// (dumped on the laptop over the noop DRM shim, 2026-11-24; userland/metal/rt/README.md); `None`: no answer of the device's
/// (the selector is not installed). The limits the Vulkan device states are read from it.
const PRIVATE_COUNTS: &[(&str, Option<u64>)] = &[
    // Adreno 750 shader processors (matches NativeBridgeMetalFrontend.mm's gpuCoreCount for MPSCore).
    ("gpuCoreCount", Some(8)),
    // Matches supportsVertexAmplificationCount: (1 | 2 | 4).
    ("maxVertexAmplificationCount", Some(4)),
    ("deviceLinearTextureAlignmentBytes", Some(16)),
    ("linearTextureAlignmentBytes", Some(16)),
    ("iosurfaceTextureAlignmentBytes", Some(16)),
    ("iosurfaceReadOnlyTextureAlignmentBytes", Some(16)),
    ("maxVertexBuffers", Some(31)),
    ("maxFragmentBuffers", Some(31)),
    ("maxComputeBuffers", Some(31)),
    ("maxTileBuffers", Some(31)),
    ("maxVertexTextures", Some(128)),
    ("maxFragmentTextures", Some(128)),
    ("maxComputeTextures", Some(128)),
    ("maxTileTextures", Some(128)),
    ("maxVertexSamplers", Some(16)),
    ("maxFragmentSamplers", Some(16)),
    ("maxComputeSamplers", Some(16)),
    ("maxTileSamplers", Some(16)),
    ("maxComputeLocalMemorySizes", Some(31)),
    // Filled dynamically from VkPhysicalDeviceLimits::max_compute_shared_memory_size below.
    ("maxComputeThreadgroupMemory", Some(0)),
    ("maxComputeThreadgroupMemoryAlignmentBytes", Some(16)),
    // Adreno 750 tile/imageblock storage bits (RenderBox / CoreImage inspect this for tile-sized storage queries).
    ("maxFramebufferStorageBits", Some(512)),
    ("maxPredicatedNestingDepth", Some(4294967295)),
    ("maxRasterizationRateLayerCount", Some(2)),
    ("maxTextureWidth2D", Some(0)),
    ("maxTextureHeight2D", Some(0)),
    ("maxTextureLayers", Some(0)),
    ("maxTotalComputeThreadsPerThreadgroup", Some(0)),
    ("maxViewportCount", Some(0)),
];

/// Apple's private flags (BOOL), as above.
const PRIVATE_FLAGS: &[(&str, Option<bool>)] = &[
    ("isFramebufferReadSupported", Some(true)),
    // Filled dynamically from max_color_attachments > 4 below.
    ("isLargeMRTSupported", Some(false)),
    ("isRGB10A2GammaSupported", Some(true)),
    ("supportsBufferWithAddressRanges", Some(false)),
    ("supportsBufferWithIOSurface", Some(false)),
    ("supportsCommandBufferJump", Some(true)),
    ("supportsComputeCompressedTextureWrite", Some(false)),
    ("supportsConditionalLoadStore", Some(false)),
    ("supportsDynamicAttributeStride", Some(true)),
    // true again (rt patch 0012, 2026-11-28): a texture of an extended-range form over a buffer or a surface keeps Apple's
    // bytes there (`Buffer::new_xr_texture`: its float image is decoded from them and encoded back by a compute pass at the
    // submissions), so an XR IOSurface that a CPU or another process writes or reads is the encoding Apple's own runtime
    // leaves. v0.1.45 answered false to every process (the poster extensions' XR surfaces, which backboardd sampled through
    // RG11B10Float/RGBA16Float, were the S24 Ultra's glitches in transitions). The frontend still withholds it from the
    // render server, whose framebuffer is 8-bit.
    ("supportsExtendedXR10Formats", Some(true)),
    ("supportsFloat16BCubicFiltering", Some(false)),
    ("supportsHeapWithAddressRanges", Some(false)),
    ("supportsImageBlocks", Some(false)),
    // Adreno 750 / Turnip does not implement Apple's lossy texture compression; reporting false keeps QuartzCore/UIKit
    // off lossy-compressed surfaces when CADeviceIsVirtualized=0.
    ("supportsLossyCompression", Some(false)),
    ("supportsMemoryOrderAtomics", Some(true)),
    ("supportsNativeHardwareFP16", Some(true)),
    ("supportsNonSquareTileShaders", Some(false)),
    ("supportsProgrammableSamplePositions", Some(true)),
    ("supportsResourceDetachBacking", Some(false)),
    ("supportsSharedTextureHandles", Some(true)),
    ("supportsSIMDReduction", Some(true)),
    ("supportsSIMDShuffleAndFill", Some(true)),
    ("supportsTexture2DMultisampleArray", Some(true)),
    ("supportsTileShaders", Some(false)),
];

/// The public queries, with their kind (NMB_ANSWER_*).
const PUBLIC_ANSWERS: &[(&str, u32)] = &[
    ("maxThreadgroupMemoryLength", 0),
    ("argumentBuffersSupport", 0),
    ("readWriteTextureSupport", 0),
    ("maxColorAttachments", 0),
    ("minConstantBufferAlignmentBytes", 0),
    ("maxArgumentBufferSamplerCount", 0),
    ("deviceLinearReadOnlyTextureAlignmentBytes", 0),
    ("areRasterOrderGroupsSupported", 1),
    ("supportsRasterOrderGroups", 1),
    ("isDepth24Stencil8PixelFormatSupported", 1),
    ("areProgrammableSamplePositionsSupported", 1),
    ("supports32BitFloatFiltering", 1),
    ("supportsMemorylessRenderTargets", 1),
    ("supportsSamplerReductionMode", 1),
    ("supportsYCBCRFormats", 1),
    ("supportsYCBCRPackedFormats", 1),
    ("supportsYCBCRFormatsPQ", 1),
    ("supportsYCBCRFormatsXR", 1),
    ("supportsYCBCRFormats12", 1),
    ("supportsYCBCRPackedFormats12", 1),
    ("supportsSIMDGroup", 1),
    ("minimumLinearTextureAlignmentForPixelFormat:", 2),
    ("supportsTextureSampleCount:", 3),
    ("supportsVertexAmplificationCount:", 3),
    ("supportsRasterizationRateMapWithLayerCount:", 3),
    ("supportsFamily:", 3),
    ("supportsPrimitiveType:", 3),
    ("supportsTextureWriteRoundingMode:", 3),
];

/// The GPU families `supportsFamily:` answers true: the old bridge's TARGET_FAMILIES (Apple1, Apple2, Apple3, Common1, Common2),
/// which the OS takes its only working path through (Core Image's Metal context needs Apple2; QuartzCore splits frames where
/// Apple3 is false). The old runtime's rows met no family on the Adreno 750 by themselves.
const TARGET_FAMILIES: [i64; 5] = [1001, 1002, 1003, 3001, 3002];

fn answer_selectors() -> &'static [(std::ffi::CString, u32)] {
    static ALL: std::sync::OnceLock<Vec<(std::ffi::CString, u32)>> = std::sync::OnceLock::new();
    ALL.get_or_init(|| {
        let counts = PRIVATE_COUNTS.iter().map(|(s, _)| (*s, 0));
        let flags = PRIVATE_FLAGS.iter().map(|(s, _)| (*s, 1));
        counts
            .chain(flags)
            .chain(PUBLIC_ANSWERS.iter().copied())
            .map(|(s, kind)| (std::ffi::CString::new(s).expect("selector"), kind))
            .collect()
    })
}

/// # Safety
/// `kind` is writable or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_device_answer_selector(index: usize, kind: *mut u32) -> *const c_char {
    let Some((selector, k)) = answer_selectors().get(index) else { return std::ptr::null() };
    // SAFETY: the caller's contract.
    if let Some(kind) = unsafe { kind.as_mut() } {
        *kind = *k;
    }
    selector.as_ptr()
}

fn format_has(d: &NmbDevice, format: ash::vk::Format, feature: ash::vk::FormatFeatureFlags) -> bool {
    let (_, raw) = d.instance.raw();
    // SAFETY: the instance listed the device.
    let p = unsafe { raw.get_physical_device_format_properties(d.physical.raw(), format) };
    p.optimal_tiling_features.contains(feature)
}

fn device_answer(d: &NmbDevice, selector: &str, arg: u64) -> Result<u64, String> {
    let l = &d.limits;
    let none = || format!("the device has no answer for {selector}");
    if let Some((_, value)) = PRIVATE_COUNTS.iter().find(|(s, _)| *s == selector) {
        return Ok(match selector {
            "maxComputeThreadgroupMemory" => l.max_compute_shared_memory_size as u64,
            "maxTextureWidth2D" | "maxTextureHeight2D" => l.max_image_dimension2_d as u64,
            "maxTextureLayers" => l.max_image_array_layers as u64,
            "maxTotalComputeThreadsPerThreadgroup" => l.max_compute_work_group_invocations.min(1024) as u64,
            "maxViewportCount" => l.max_viewports as u64,
            // OneiOS (2026-12-13, `METAL2VULKAN_SURFACE_ROW_ALIGN`): 64 where the switch says so, 16 as before.
            "iosurfaceTextureAlignmentBytes" | "iosurfaceReadOnlyTextureAlignmentBytes" => {
                surface_row_align().unwrap_or(16)
            }
            _ => value.ok_or_else(none)?,
        });
    }
    if let Some((_, value)) = PRIVATE_FLAGS.iter().find(|(s, _)| *s == selector) {
        return Ok(match selector {
            "isLargeMRTSupported" => u64::from(l.max_color_attachments.min(l.max_fragment_output_attachments) > 4),
            _ => u64::from(value.ok_or_else(none)?),
        });
    }
    use ash::vk::{Format, FormatFeatureFlags as F};
    Ok(match selector {
        "maxThreadgroupMemoryLength" => l.max_compute_shared_memory_size as u64,
        "argumentBuffersSupport" => d.device.argument_buffers_support().as_raw() as u64,
        "readWriteTextureSupport" => d.device.read_write_texture_support().as_raw() as u64,
        "maxColorAttachments" => (rt::MAX_COLOR_ATTACHMENTS as u64)
            .min(l.max_color_attachments.min(l.max_fragment_output_attachments) as u64),
        // rt binds a buffer at any offset a scalar's alignment allows.
        "minConstantBufferAlignmentBytes" => 4,
        // Metal's 2048 of a tier 2 device, held to rt's sampler indices (1..3999).
        "maxArgumentBufferSamplerCount" => 2048,
        "deviceLinearReadOnlyTextureAlignmentBytes" => 16,
        "areRasterOrderGroupsSupported" | "supportsRasterOrderGroups" => {
            d.device.extensions().iter().any(|x| x.as_c_str() == ash::ext::fragment_shader_interlock::NAME) as u64
        }
        "isDepth24Stencil8PixelFormatSupported" => {
            format_has(d, Format::D24_UNORM_S8_UINT, F::DEPTH_STENCIL_ATTACHMENT) as u64
        }
        "areProgrammableSamplePositionsSupported" => 1,
        "supports32BitFloatFiltering" => {
            format_has(d, Format::R32G32B32A32_SFLOAT, F::SAMPLED_IMAGE_FILTER_LINEAR) as u64
        }
        // A Memoryless texture is a Private one here (texture.rs Lanes: shared with oneios-memoryless-shared=1).
        "supportsMemorylessRenderTargets" => 1,
        // The old runtime answered false on the Adreno 750.
        "supportsSamplerReductionMode" => 0,
        // Two-plane 8-bit and 10-bit YCbCr/RGB formats (4:2:0, 4:2:2, 4:4:4, unpacked and packed,
        // Converted, sRGB and raw Codes) are converted on the GPU via `Buffer::new_ycbcr_texture`
        // (rt patch 0011). PQ, XR and 12-bit variants stay 0 so CoreAnimation sticks to 8/10-bit SDR.
        "supportsYCBCRFormats" | "supportsYCBCRPackedFormats" => 1,
        "supportsYCBCRFormatsPQ"
        | "supportsYCBCRFormatsXR"
        | "supportsYCBCRFormats12"
        | "supportsYCBCRPackedFormats12" => 0,
        "supportsSIMDGroup" => 1,
        "minimumLinearTextureAlignmentForPixelFormat:" => {
            linear_texture_alignment(d, super::pixel_format(arg, "pixel format")?, arg)?
        }
        "supportsTextureSampleCount:" => d.device.supports_texture_sample_count(arg.min(64) as u32) as u64,
        // As the old runtime answered: 1, 2 and 4 views, rate maps of 1 and 2 layers, every primitive type and rounding mode.
        "supportsVertexAmplificationCount:" => matches!(arg, 1 | 2 | 4) as u64,
        "supportsRasterizationRateMapWithLayerCount:" => matches!(arg, 1 | 2) as u64,
        "supportsFamily:" => TARGET_FAMILIES.contains(&(arg as i64)) as u64,
        "supportsPrimitiveType:" => (arg <= 4) as u64,
        "supportsTextureWriteRoundingMode:" => (arg <= 2) as u64,
        _ => return Err(format!("{selector} is not a device query of the bridge")),
    })
}

/// # Safety
/// `selector` is a C string; `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_device_answer(
    device: *const NmbDevice,
    selector: *const c_char,
    arg: u64,
    out: *mut u64,
) -> bool {
    guard(false, || {
        if selector.is_null() || out.is_null() {
            return Err("null selector or answer".into());
        }
        // SAFETY: the caller's contract.
        let selector = unsafe { CStr::from_ptr(selector) }.to_str().map_err(e("selector"))?;
        let answer = device_answer(get(device)?, selector, arg)?;
        // SAFETY: as above.
        unsafe { *out = answer };
        Ok(true)
    })
}

/// `vendorName`: the Vulkan device's PCI vendor, named where known.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_vendor_name(device: *const NmbDevice, out: *mut c_char, size: usize) -> usize {
    guard(0, || {
        let d = get(device)?;
        let (_, raw) = d.instance.raw();
        // SAFETY: the instance listed the device.
        let id = unsafe { raw.get_physical_device_properties(d.physical.raw()) }.vendor_id;
        let name = match id {
            0x5143 => "Qualcomm".to_string(),
            0x106b => "Apple".to_string(),
            0x10de => "NVIDIA".to_string(),
            0x1002 => "AMD".to_string(),
            0x8086 => "Intel".to_string(),
            0x13b5 => "ARM".to_string(),
            _ => format!("0x{id:04x}"),
        };
        Ok(copy_out(&name, out, size))
    })
}

/// No family rows in rt: the waived families are the five `supportsFamily:` answers true, with no rows to name.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_family_waivers(device: *const NmbDevice, out: *mut c_char, size: usize) -> usize {
    guard(0, || {
        get(device)?;
        Ok(copy_out("Apple1 0:\nApple2 0:\nApple3 0:\nCommon1 0:\nCommon2 0:\n", out, size))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_family_blockers(
    device: *const NmbDevice,
    family: i64,
    out: *mut c_char,
    size: usize,
) -> usize {
    guard(0, || {
        get(device)?;
        let text = if TARGET_FAMILIES.contains(&family) {
            String::new()
        } else {
            format!("{family}: metal2vulkan-rt states no family rows\n")
        };
        Ok(copy_out(&text, out, size))
    })
}

/// Linear texture row alignment (16 bytes for every uncompressed non-depth/stencil format).
/// rt's `minimum_linear_texture_alignment` returns Turnip's VK_IMAGE_TILING_LINEAR pitch rounding (512 bytes), which makes
/// CoreAnimation in backboardd refuse every framebuffer IOSurface (row bytes 5760 and 5888 are not 512-aligned -> black
/// screen). rt's `Buffer::new_texture` takes any whole-texel pitch (using its optimal-image over-copy path for every
/// `import_host_memory` IOSurface regardless), and 16 matches Apple Metal and the old runtime.
fn linear_texture_alignment(d: &NmbDevice, pf: rt::PixelFormat, asked: u64) -> Result<u64, String> {
    let info = d.device.pixel_format_info(pf.as_raw() as u64);
    if !info.describes_a_format() || info.flags & 0x400 != 0 || metal2vulkan::metal::format::is_depth_stencil(pf) {
        return Err(format!("pixel format {asked} is not linear"));
    }
    let _ = d.device.minimum_linear_texture_alignment(pf).map_err(e("linear texture alignment"))?;
    Ok(match surface_row_align() {
        // Turnip's explicit linear rows (`fd6_layout.c`): 64 bytes for a texel of 4 bytes or less, 16 texels above.
        Some(align) => turnip_linear_row_align(align, info.words[0]),
        None => 16,
    })
}

/// `METAL2VULKAN_SURFACE_ROW_ALIGN` (OneiOS, 2026-12-13; the boot word `oneios-surface-align=64`, on no host row, every
/// process; userland/metal/rt/RtSwitches.inc): `Some(64)` for exactly `64`, else `None` (16, as before). perf1's
/// Instagram feed: backboardd copied 27,000 textures over surfaces a 10 s (`GV dp`; `GK ob 387/139M co 240`), mostly
/// A8 labels and f70/f115 icons the `GO pitch` rows name: Turnip lays a linear image of an explicit row pitch only at 64
/// bytes for a texel of 4 bytes or less (`fd6_layout.c`, `pitchalign + 6`), and the device answered 16 to
/// `iosurfaceTextureAlignmentBytes`, `iosurfaceReadOnlyTextureAlignmentBytes` and
/// `minimumLinearTextureAlignmentForPixelFormat:`, so surfaces sized by those answers are not laid in place. With 64
/// those answers say Turnip's rule, for Core Animation to size its surfaces by them (an A/B: whether it does is not
/// known).
pub(crate) fn surface_row_align_of(value: Option<&str>) -> Option<u64> {
    (value == Some("64")).then_some(64)
}

fn surface_row_align() -> Option<u64> {
    static ALIGN: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *ALIGN.get_or_init(|| surface_row_align_of(std::env::var("METAL2VULKAN_SURFACE_ROW_ALIGN").ok().as_deref()))
}

/// The row alignment Turnip lays an explicit linear image of `texel` bytes at: `align` (64) for a texel of 4 bytes or
/// less, `align` times texel / 4 above (8 bytes: 128, 16 bytes: 256); a texel size not a power of two goes to the next.
pub(crate) fn turnip_linear_row_align(align: u64, texel: u64) -> u64 {
    let texel = texel.max(1).next_power_of_two();
    if texel <= 4 {
        align
    } else {
        align * texel / 4
    }
}

/// `requiredLinearTextureBytesPerRowForDescriptor:` (Apple SPI): a row of `width` texels of `format` rounded up to its linear
/// alignment; 0 for a format no buffer can back.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_linear_bytes_per_row(device: *const NmbDevice, format: u64, width: u64) -> u64 {
    guard(0, || {
        let d = get(device)?;
        let pf = super::pixel_format(format, "pixel format")?;
        let alignment = linear_texture_alignment(d, pf, format)?;
        // An extended-range form's buffer holds Apple's bytes (rt patch 0012), not the RGBA16Float rt holds it in.
        let xr = super::raw::<rt::PixelFormat>(format, "pixel format").ok().and_then(rt::XrEncoding::of);
        let info = d.device.pixel_format_info(pf.as_raw() as u64);
        // flags 0x400: a format of blocks; words[0]: the bytes of a texel.
        let texel = match xr {
            Some(e) => u64::from(e.texel_bytes()),
            None if info.flags & 0x400 != 0 => 0,
            None => info.words[0],
        };
        if texel == 0 {
            return Err(format!("pixel format {format} has no texel size"));
        }
        Ok((width * texel).div_ceil(alignment) * alignment)
    })
}

/// Bytes a buffer of `length` takes and its alignment, of a heap.
pub(crate) fn heap_buffer(d: &NmbDevice, length: u64, options: u64) -> rt::SizeAndAlign {
    d.device.heap_buffer_size_and_align(length, options)
}

// Every handle class below names the device it was made on by a raw pointer it never frees: the frontend releases a device
// only after its objects (its one device lives as long as the process).
pub(crate) type DeviceRef = *const NmbDevice;

pub(crate) fn device_of<'a>(d: DeviceRef) -> &'a NmbDevice {
    // SAFETY: see DeviceRef.
    unsafe { &*d }
}

#[allow(dead_code)]
fn _assert_send() {
    fn is_send<T: Send + Sync>() {}
    is_send::<RetireGate>();
}

// The old patched runtime's telemetry the plug-in imports weakly (a static link needs them defined): the command pool row
// (m2v-spare-command-pools.patch), the placement sites (Droid-VM 0028) and the pool report (Droid-VM 0031). rt has none of
// these structures; each answers nothing, so the rows they feed stay silent.

#[unsafe(no_mangle)]
pub extern "C" fn m2v_command_pool_census(_out: *mut u64, _count: usize) -> usize {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn m2v_placement_sites(_out: *mut u8, _size: usize) -> usize {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn m2v_pool_report(_out: *mut u8, _size: usize) -> usize {
    0
}

/// `METAL2VULKAN_OBSERVER_THREADS_CAP`'s value as `DeviceOptions::observer_threads_cap` (rt 0055): 0, no cap, where unset,
/// 0 or not a whole number; else the number, at least 64 (one wave of the smallest Adreno this runs on) and at most
/// Metal's 1024.
pub(crate) fn observer_threads_cap(value: Option<&str>) -> u32 {
    match value.and_then(|v| v.trim().parse::<u32>().ok()) {
        None | Some(0) => 0,
        Some(n) => n.clamp(64, 1024),
    }
}

/// `METAL2VULKAN_HOST_TIME_COUNTER`'s value as `DeviceOptions::host_time_from_counter` (rt 0060): on only for exactly
/// `1`.
pub(crate) fn host_time_counter(value: Option<&str>) -> bool {
    value == Some("1")
}

/// `METAL2VULKAN_IN_FLIGHT_MAX`'s value as `DeviceOptions::in_flight_bound` (rt 0063): None, off, where unset, 0 or not
/// a whole number; else the number, at most 16.
pub(crate) fn in_flight_bound(value: Option<&str>) -> Option<u32> {
    match value?.trim().parse::<u32>().ok()? {
        0 => None,
        n => Some(n.min(16)),
    }
}

/// `METAL2VULKAN_FAST_LANE`'s value as `DeviceOptions::fast_lane` (rt 0068): the family's last queue only for exactly
/// `1`; else off.
pub(crate) fn fast_lane(value: Option<&str>) -> rt::FastLane {
    match value {
        Some("1") => rt::FastLane::Queue,
        _ => rt::FastLane::Off,
    }
}

/// `METAL2VULKAN_QUEUE_YIELD_MS`'s value as `DeviceOptions::queue_yield_run` (rt 0062): None, off, where unset or not a
/// whole number; `0` the lowered queues alone (`u64::MAX`); else the milliseconds, at most 1000, as nanoseconds.
pub(crate) fn queue_yield_run(value: Option<&str>) -> Option<u64> {
    match value?.trim().parse::<u64>().ok()? {
        0 => Some(u64::MAX),
        ms => Some(ms.min(1000) * 1_000_000),
    }
}

/// `METAL2VULKAN_POOL_WAKES_DUE`'s value as `DeviceOptions::pool_wakes_where_due` (rt 0059): on only for exactly `1`.
pub(crate) fn pool_wakes_due(value: Option<&str>) -> bool {
    value == Some("1")
}

/// `METAL2VULKAN_HOST_IN_PLACE`'s value (rt 0057): 0, off, where unset or anything but `1` (textures over host imports in
/// place, render targets excepted) or `2` (render targets too).
pub(crate) fn host_in_place(value: Option<&str>) -> u8 {
    match value {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// `METAL2VULKAN_LONG_STEPS`'s value as `DeviceOptions::long_steps` (rt 0052): 0 where unset, 0 or not a whole number,
/// else the number rounded up to a power of two in 2..=16.
pub(crate) fn long_steps(value: Option<&str>) -> u64 {
    match value.and_then(|v| v.trim().parse::<u64>().ok()) {
        None | Some(0) => 0,
        Some(n) => n.min(16).next_power_of_two().max(2),
    }
}

/// The GPU time row's runtime words (userland/metal/CommandPoolRow.inc, the GT and GA lines), in 10 words, totals since the
/// device's making from rt's metrics, which the row takes the difference of: [0] `vkAllocateMemory` calls made on the
/// process's own threads inside its Metal calls (`consumer_allocations`: takes no free range fit, textures' own
/// allocations, copies' staging buffers), [1] their microseconds, [2] idle allocations the block-maker thread freed
/// (`allocations_freed`), [3] takes a long allocation served again (`shared_long_reuses + private_long_reuses`), [4] bytes
/// of the allocations made for blocks (`block_bytes_made`), [5] the runtime's own command buffers (the uploads and copies
/// in it submits ahead of the process's: `runtime_command_buffers`), [6] their GPU microseconds by their timestamps
/// (`runtime_command_buffer_gpu_nanos`: the two-plane decodes and the other copies in among them), [7] the copies between a
/// texture over a buffer and its image (`over_copies`: a two-plane surface's decode one), [8] their bytes, [9] the pool's
/// long steps (rt 0052, `METAL2VULKAN_LONG_STEPS`; 0 off), and where `count` allows, rt 0053's: [10] the copies in a submission
/// did not make, the image holding its surface's bytes already (`over_copies_kept`), then where the encoding threads' and the
/// submit thread's time waits: [11] takes of the work lock another thread held and [12] their microseconds (commits, staging,
/// the submit thread's recording, the leading copies among it), [13] the submit thread's microseconds waiting for the queue
/// lock, [14] the pool takes' microseconds waiting for the pool's lock, [15] uploads that waited for room or a staging span
/// (`upload_waits + staging_sleeps`), [16] first-use pipeline waits' microseconds, [17] the microseconds from commits to their
/// submission (`commit_to_scheduled_nanos`: the submit thread's lag), and where the submit thread's own time goes (zm61: a
/// lag of 0.5-2.6 s in 10 s): [18] its submissions, [19] its microseconds closing them under the work lock, [20] running
/// the command buffers' scheduled handlers before them (the consumer's own blocks), [21] in the submissions themselves,
/// [22] of which inside `vkQueueSubmit2`, [23] and recording the copies in (the two-plane decodes), and rt 0054's (zm66: the
/// copies 3-4 times the new pictures, and 3-4 ms from a commit to its waiter's wake): of [7], the copies into [24] a two-plane
/// texture's image (`over_copies_in_ycbcr`), [25] an extended-range form's (`over_copies_in_xr`), [26] any other texture's
/// (`over_copies_in_plain`), then [27] the completion thread's waits on several semaphores (`completion_waits_many`, a poll
/// with no sleep on Turnip) and [28] the values the fence-waiter thread saw reached (`fence_waits_reached`), and rt 0059's
/// (zm118: backboardd 600 `psynch_cvbroad` and 1700 `psynch_cvwait` traps a second under the Camera's preview): [29] the
/// pool's takes, give-backs and held releases (`pool_events`: each woke the block-maker thread before 0059) and [30] that
/// thread's passes over the pool (`maker_passes`), and rt 0060's (zm121: 11.8 % of backboardd's CPU samples under the
/// runtime's clock reads): [31] the calls of the runtime's host clock in the process and [32] the readings of the
/// system's clock they made (`host_time_reads`: each call one, or one a second with `METAL2VULKAN_HOST_TIME_COUNTER=1`),
/// and rt 0062's, the GD row (zm153: a fence 306 ms behind its own queue's earlier work, and no line said whether that was
/// several submissions in flight or one long one): [33] to [37] the queues' submissions by how many of the device's
/// submissions were not yet seen complete as each went, none to four or more (`in_flight_depths`), [38] those
/// submissions' expected runs summed, in microseconds (`in_flight_ahead_nanos`), [39] the submissions of more than one
/// command buffer and [40] the command buffers in them (`grouped_submissions`, `grouped_members`), [41] the submissions
/// of queues that yielded and [42] their command buffers scheduled while held (`yield_submissions`, `held_to_yield`),
/// then two that are no totals: [43] the Metal queues the process holds now and [44] those of them lowered; and rt
/// 0063's: [45] the command buffers scheduled while the device's bound on its submissions in flight held them
/// (`held_to_bound`) and [46] the times the bound was lifted for work held with nothing in flight (`bound_lifted`).
/// rt 0064's: [47] the submissions that went though the bound left their queue no place (`sent_past_bound`).
/// rt 0066's, the GN row (zm158, zm159, zm161): [48] to [63] where the queues' submissions would go with a second, lower
/// `VkQueue` (`lane_census`, in its order, its two-word pairs' runs in microseconds: [48] all and [49] their expected
/// runs, [50], [51] those of bulk queues, [52], [53] those for the low lane, [54] the bulk plain ones kept on the first
/// lane, [55] the bulk ones not plain and [56] to [59] why, [60] the first-lane ones that would wait for the low lane
/// and [61] those of them of queues not bulk, [62], [63] the low ones led by uploads).
/// rt 0067's, the GU row (zm162): [64] to [79] where they would go with a second, higher `VkQueue` for the short work
/// (`lane_fast`, in its order, runs in microseconds: [64], [65] those for the fast lane and their expected runs, [66]
/// those of them led by uploads, [67], [68] the short plain ones kept on the first lane, [69], [70] the short ones not
/// plain and [71] to [74] why, [75] the first-lane ones that would wait for the fast lane; [76] to [79] zero).
/// rt 0068's, the GX rows: [80] to [95] where they went with the fast lane (`lane_sent`, in its order, all 0 without
/// it: [80] those sent to the fast queue and [81] their expected runs in microseconds, [82] those of them led by
/// uploads; the short ones kept on the first queue [83] by memory first-lane work in flight uses, [84] by a submission
/// of their own Metal queue in flight there, [85] by their uploads; [86] the short ones that need the first queue's
/// order and [87] to [91] why (an event, a Managed copy, a present, a fence or heap or placed resource, their shape);
/// [92] the first-queue submissions that waited for the fast timeline and [93] the microseconds their vkQueueSubmit2
/// calls took; [94] the fast submissions retired ahead of first-queue work in flight; [95] the first-queue submissions
/// whose uploads went ahead of them on the fast queue), and one that is no total: [96] the lane's state, 0 not asked
/// for, 1 asked for (METAL2VULKAN_FAST_LANE=1) and not made (the driver has one queue, or the device does not allow
/// it), 2 made.
/// Returns the words written (up to 97) once a device is open, else 0.
///
/// # Safety
/// `out` holds `count` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m2v_work_census(out: *mut u64, count: usize) -> usize {
    let device = CURRENT.load(std::sync::atomic::Ordering::Acquire);
    if device.is_null() || out.is_null() || count < 10 {
        return 0;
    }
    guard(0, || {
        let device = &get(device)?.device;
        let m = device.counters().metrics();
        let lane = match (device.fast_lane(), std::env::var("METAL2VULKAN_FAST_LANE").ok().as_deref()) {
            (true, _) => 2,
            (false, Some("1")) => 1,
            (false, _) => 0,
        };
        let words = [
            m.consumer_allocations,
            m.consumer_allocation_nanos / 1000,
            m.allocations_freed,
            m.shared_long_reuses + m.private_long_reuses,
            m.block_bytes_made,
            m.runtime_command_buffers,
            m.runtime_command_buffer_gpu_nanos / 1000,
            m.over_copies,
            m.over_copy_bytes,
            long_steps(std::env::var("METAL2VULKAN_LONG_STEPS").ok().as_deref()),
            m.over_copies_kept,
            m.work_lock_waits,
            m.work_lock_wait_nanos / 1000,
            m.queue_lock_wait_nanos / 1000,
            m.take_lock_waits.total_nanos / 1000,
            m.upload_waits + m.staging_sleeps,
            m.first_use_wait_nanos / 1000,
            m.commit_to_scheduled_nanos / 1000,
            m.submissions,
            m.submission_close_nanos / 1000,
            m.submission_handler_nanos / 1000,
            m.submission_work_nanos / 1000,
            m.submit_call_nanos / 1000,
            m.copy_in_record_nanos / 1000,
            m.over_copies_in_ycbcr,
            m.over_copies_in_xr,
            m.over_copies_in_plain,
            m.completion_waits_many,
            m.fence_waits_reached,
            m.pool_events,
            m.maker_passes,
            rt::host_time_reads().0,
            rt::host_time_reads().1,
            m.in_flight_depths[0],
            m.in_flight_depths[1],
            m.in_flight_depths[2],
            m.in_flight_depths[3],
            m.in_flight_depths[4],
            m.in_flight_ahead_nanos / 1000,
            m.grouped_submissions,
            m.grouped_members,
            m.yield_submissions,
            m.held_to_yield,
            super::command::QUEUES.load(std::sync::atomic::Ordering::Relaxed),
            super::command::QUEUES_LOWERED.load(std::sync::atomic::Ordering::Relaxed),
            m.held_to_bound,
            m.bound_lifted,
            m.sent_past_bound,
            m.lane_census[0],
            m.lane_census[1] / 1000,
            m.lane_census[2],
            m.lane_census[3] / 1000,
            m.lane_census[4],
            m.lane_census[5] / 1000,
            m.lane_census[6],
            m.lane_census[7],
            m.lane_census[8],
            m.lane_census[9],
            m.lane_census[10],
            m.lane_census[11],
            m.lane_census[12],
            m.lane_census[13],
            m.lane_census[14],
            m.lane_census[15] / 1000,
            m.lane_fast[0],
            m.lane_fast[1] / 1000,
            m.lane_fast[2],
            m.lane_fast[3],
            m.lane_fast[4] / 1000,
            m.lane_fast[5],
            m.lane_fast[6] / 1000,
            m.lane_fast[7],
            m.lane_fast[8],
            m.lane_fast[9],
            m.lane_fast[10],
            m.lane_fast[11],
            m.lane_fast[12],
            m.lane_fast[13],
            m.lane_fast[14],
            m.lane_fast[15],
            m.lane_sent[0],
            m.lane_sent[1] / 1000,
            m.lane_sent[2],
            m.lane_sent[3],
            m.lane_sent[4],
            m.lane_sent[5],
            m.lane_sent[6],
            m.lane_sent[7],
            m.lane_sent[8],
            m.lane_sent[9],
            m.lane_sent[10],
            m.lane_sent[11],
            m.lane_sent[12],
            m.lane_sent[13] / 1000,
            m.lane_sent[14],
            m.lane_sent[15],
            lane,
        ];
        let n = count.min(words.len());
        // SAFETY: the caller's `count` words, of which n.
        unsafe { std::slice::from_raw_parts_mut(out, n) }.copy_from_slice(&words[..n]);
        Ok(n)
    })
}

/// The GPU memory row's kinds (userland/metal/CommandPoolRow.inc, the GH lines), in 16 words (12 to a reader that
/// passes 12 to 15): [12] whether the biggest heap is a placement heap, [13] the resources made in it and not yet
/// gone, [14] the furthest end of any resource ever made in it (`HeapInner::reach`), [15] 0; before them [0] the
/// process's live
/// heaps (`newHeapWithDescriptor:`, each rt block of its whole size taken at its making), [1] their bytes, [2] the bytes
/// placed in them, [3]-[8] the three biggest heaps' (size, placed) pairs, biggest first, [9] the bytes of textures placed
/// in rt's texture blocks (the converted images among them), [10] the bytes of Private buffers and [11] of Shared ones
/// (rt's gauges: a buffer placed in a heap counts again there). What the census's pooled bytes (GM `p`) hold, by kind.
/// Returns 12 once a device is open, else 0.
///
/// # Safety
/// `out` holds `count` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m2v_memory_kinds(out: *mut u64, count: usize) -> usize {
    let device = CURRENT.load(std::sync::atomic::Ordering::Acquire);
    if device.is_null() || out.is_null() || count < 12 {
        return 0;
    }
    guard(0, || {
        let g = get(device)?.device.counters().gauges();
        let (heaps, bytes, placed, top, biggest) = super::memory::heap_census();
        let words = [
            heaps,
            bytes,
            placed,
            top[0].0,
            top[0].1,
            top[1].0,
            top[1].1,
            top[2].0,
            top[2].1,
            g.texture_block_bytes,
            g.private_buffer_bytes,
            g.shared_buffer_bytes,
            biggest.0 as u64,
            biggest.1,
            biggest.2,
            0,
        ];
        let n = if count >= 16 { 16 } else { 12 };
        // SAFETY: the caller's 12 words or more, 16 where n is.
        unsafe { std::slice::from_raw_parts_mut(out, n) }.copy_from_slice(&words[..n]);
        Ok(n)
    })
}

/// The texture handles by kind (userland/metal/CommandPoolRow.inc, the GK lines; zm118: backboardd's `GH tex 194-196M`
/// with no camera, and nothing said what they were), in 20 words: the live handles and their bytes by their
/// descriptors (`texture::KIND_COUNT`, `KIND_BYTES`) of [0], [1] textures of their own memory that are render targets,
/// [2], [3] those that are none, [4], [5] textures over a buffer or one plane of a surface (in place or copied), [6], [7]
/// two-plane textures over surfaces, [8], [9] textures placed in heaps, [10], [11] views (0 bytes), [12], [13] of the
/// first two kinds those of 8 MiB and more; then rt's gauges: [14] the textures over buffers that are images of their
/// own, copied in and back, [15], [16] the shadows of attachments a pass reads and their bytes, [17] the bytes of the
/// texture blocks held, of which [9] of `m2v_memory_kinds` is placed, [18] of those the bytes of blocks under a
/// quarter placed, [19] the bytes of textures' allocations of their own. Returns 20 once a device is open, else 0.
///
/// # Safety
/// `out` holds `count` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m2v_texture_kinds(out: *mut u64, count: usize) -> usize {
    let device = CURRENT.load(std::sync::atomic::Ordering::Acquire);
    if device.is_null() || out.is_null() || count < 20 {
        return 0;
    }
    guard(0, || {
        let g = get(device)?.device.counters().gauges();
        let mut words = [0u64; 20];
        for kind in 0..super::texture::KINDS {
            words[2 * kind] = super::texture::KIND_COUNT[kind].load(Relaxed);
            words[2 * kind + 1] = super::texture::KIND_BYTES[kind].load(Relaxed);
        }
        words[14] = g.textures_copied_over;
        words[15] = g.shadows;
        words[16] = g.shadow_bytes;
        words[17] = g.texture_block_held_bytes;
        words[18] = g.texture_block_sparse_bytes;
        words[19] = g.texture_own_bytes;
        // SAFETY: the caller's 20 words or more.
        unsafe { std::slice::from_raw_parts_mut(out, 20) }.copy_from_slice(&words);
        Ok(20)
    })
}

/// The memoryless textures (userland/metal/CommandPoolRow.inc, the GL row; spike1: backboardd's GPU memory 485 -> 965 MiB
/// for 10 s at app switches, Core Animation's memoryless attachments each a Private texture), in 9 words: [0] the handles
/// made, [1] of them those that took lanes already there (`texture::Lanes`: one image for every memoryless texture of a
/// descriptor), [2] the lanes made beyond the first for a pass naming two of one descriptor, [3] the attachments that
/// load or store one (Metal allows neither); the gauges [4] the live handles and [5] their bytes by their descriptors (what
/// they held before the lanes), [6] the live lanes and [7] their bytes; [8] 1 where the lanes are on
/// (`oneios-memoryless-shared=1`; else 0, every memoryless texture a Private one of its own). Returns 9.
///
/// # Safety
/// `out` holds `count` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m2v_memoryless_counts(out: *mut u64, count: usize) -> usize {
    use super::texture as t;
    if out.is_null() || count < 9 {
        return 0;
    }
    let words = [
        t::ML_MADE.load(Relaxed),
        t::ML_SHARED.load(Relaxed),
        t::ML_EXTRA_LANES.load(Relaxed),
        t::ML_KEPT.load(Relaxed),
        t::ML_LIVE.load(Relaxed),
        t::ML_LIVE_BYTES.load(Relaxed),
        t::ML_BACKINGS.load(Relaxed),
        t::ML_BACKING_BYTES.load(Relaxed),
        t::memoryless_shared() as u64,
    ];
    // SAFETY: the caller's 9 words or more.
    unsafe { std::slice::from_raw_parts_mut(out, 9) }.copy_from_slice(&words);
    9
}

/// The kinds of texture over a buffer rt copied into an image of its own and back (userland/metal/CommandPoolRow.inc,
/// the GO lines; rt's `Counters::over_copy_kinds`: each kind once, in the order first copied, at most 256), from the
/// `from`th on, 4 words a kind: the cause (`rt::OverCause` in its order: 0 host memory, 1 a dma-buf, 2 dma-bufs, 3
/// dedicated, 4 a surface, 5 spilled, 6 linear, 7 linear features, 8 the pitch, 9 a render target's reach, 10 the
/// alignment, 11 the image's memory), the Metal pixel format, the width and height (width << 32 | height) and the
/// usage. zm118: with `oneios-surface-in-place=1` cameracaptured still copied 110-780 plane textures in and 650-800
/// back a 10 s (`GV dp`, `GT cp`), and nothing said which textures or why. Returns the kinds written (`count` / 4 at
/// most), 0 where no device is open.
///
/// # Safety
/// `out` holds `count` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m2v_over_kinds(from: usize, out: *mut u64, count: usize) -> usize {
    let device = CURRENT.load(std::sync::atomic::Ordering::Acquire);
    if device.is_null() || out.is_null() || count < 4 {
        return 0;
    }
    guard(0, || {
        let kinds = get(device)?.device.counters().over_copy_kinds(from);
        let n = kinds.len().min(count / 4);
        // SAFETY: the caller's `count` words, of which 4 n.
        let words = unsafe { std::slice::from_raw_parts_mut(out, 4 * n) };
        for (kind, words) in kinds.iter().zip(words.chunks_exact_mut(4)) {
            words[0] = kind.cause as u64;
            words[1] = kind.pixel_format.as_raw() as u64;
            words[2] = u64::from(kind.width) << 32 | u64::from(kind.height);
            words[3] = kind.usage.as_raw() as u64;
        }
        Ok(n)
    })
}

/// The GPU memory row's census (userland/metal/CommandPoolRow.inc, the GM and RP lines), in its 16 words, from rt's gauges:
/// [0] units (16 MiB, or METAL2VULKAN_BLOCK_MIB: rt 0019) holding a block, [1] the bytes of rt's allocations, [2] the bytes placed
/// in them (blocks and textures),
/// [3] idle allocations (counted as units of the unit), [4] their bytes, [5] 0, [6] textures' allocations of their own,
/// [7], [8] the images rt converts a texture over a buffer into and back, and their bytes (rt patch 0048's gauges: a
/// two-plane YCbCr surface's image, patch 0011, which the textures over one surface share since patch 0049, and an
/// extended-range one's, 0012; rt keeps no spare image blocks, which these words counted on the old runtime), [9] imports,
/// [10] their bytes, [11] the shadows' bytes, [12] render encoders ended, [13] their render passes begun (one each and one
/// per split), [14] splits, [15] splits at a memory barrier (rt 0008); where `count` is 17 or more, [16] the textures over
/// the converted images (rt 0049), views not among them; where `count` is 21 or more (zm51: cv and t rose together, and
/// nothing said whether the images were one to a surface or whether any was freed), [17] the surfaces under the converted
/// two-plane images, each once, and [18] those images (rt 0050's `Device::ycbcr_surfaces`: the surfaces named by
/// IOSurface ID, `nmb_buffer_set_surface_id`, else by address), [19] the two-plane images freed so far (rt 0050's
/// `Metrics::converted_images_freed`), and [20] the two-plane textures over surfaces the process holds (made, not yet
/// released: `texture::CONVERTED_HANDLES`; against word 16, textures released but still in rt's work); where `count` is 24
/// or more, the two-plane textures' ring (`texture::Ringed`, METAL2VULKAN_YCBCR_RING): [21] the times a texture's image
/// was let go, [22] the times one was made again at a later use, [23] the times one was taken back before it went.
/// Returns 16, 17, 21 or 24 (the words written) once a device is open, else 0.
///
/// # Safety
/// `out` holds `count` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn m2v_memory_census(out: *mut u64, count: usize) -> usize {
    let device = CURRENT.load(std::sync::atomic::Ordering::Acquire);
    if device.is_null() || out.is_null() || count < 16 {
        return 0;
    }
    guard(0, || {
        let d = get(device)?;
        let g = d.device.counters().gauges();
        let m = d.device.counters().metrics();
        let idle = g.shared_idle_bytes + g.private_idle_bytes;
        let encoders = RENDER_ENCODERS.load(Relaxed);
        let words = [
            g.private_units,
            g.shared_allocation_bytes + g.private_allocation_bytes,
            // `private_placed_bytes` already includes texture blocks (`Places::place`), so use
            // `private_take_bytes` (consumer buffer/heap takes) + `texture_block_bytes` (placed
            // textures) to avoid double-counting texture bytes.
            g.shared_placed_bytes + g.private_take_bytes + g.texture_block_bytes,
            idle.div_ceil(rt::MemoryClass::Private.block_len()),
            idle,
            0,
            g.texture_own_bytes,
            g.converted_images,
            g.converted_image_bytes,
            g.imports,
            g.import_bytes,
            g.shadow_bytes,
            encoders,
            encoders + m.render_pass_splits,
            m.render_pass_splits,
            m.render_pass_barrier_splits,
        ];
        // SAFETY: the caller's 16 words or more.
        unsafe { std::slice::from_raw_parts_mut(out, 16) }.copy_from_slice(&words);
        if count < 17 {
            return Ok(16);
        }
        // SAFETY: the caller's 17 words or more.
        unsafe { *out.add(16) = g.converted_textures };
        if count < 21 {
            return Ok(17);
        }
        let (surfaces, images) = d.device.ycbcr_surfaces();
        let tail = [surfaces, images, m.converted_images_freed, super::texture::CONVERTED_HANDLES.load(Relaxed)];
        // SAFETY: the caller's 21 words or more.
        unsafe { std::slice::from_raw_parts_mut(out.add(17), 4) }.copy_from_slice(&tail);
        if count < 24 {
            return Ok(21);
        }
        let ring = [
            super::texture::RING_PARKED.load(Relaxed),
            super::texture::RING_REMADE.load(Relaxed),
            super::texture::RING_TAKEN_BACK.load(Relaxed),
        ];
        // SAFETY: the caller's 24 words or more.
        unsafe { std::slice::from_raw_parts_mut(out.add(21), 3) }.copy_from_slice(&ring);
        Ok(24)
    })
}

#[cfg(test)]
mod tests {
    use super::RetireGate;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    #[test]
    fn retire_gate_runs_immediately_when_empty() {
        let gate = RetireGate::default();
        let ran = Arc::new(AtomicBool::new(false));
        let r = Arc::clone(&ran);
        gate.after_retire(move || r.store(true, Ordering::SeqCst));
        assert!(ran.load(Ordering::SeqCst));
        assert_eq!(gate.waiting(), 0);

        let s0 = gate.open();
        gate.close(s0);
        let ran2 = Arc::new(AtomicBool::new(false));
        let r2 = Arc::clone(&ran2);
        gate.after_retire(move || r2.store(true, Ordering::SeqCst));
        assert!(ran2.load(Ordering::SeqCst));
        assert_eq!(gate.waiting(), 0);
    }

    #[test]
    fn retire_gate_fifo_retire_and_ordering() {
        let gate = RetireGate::default();
        let log = Arc::new(Mutex::new(Vec::<u32>::new()));

        let s0 = gate.open();
        let s1 = gate.open();
        {
            let log = Arc::clone(&log);
            gate.after_retire(move || log.lock().unwrap().push(1));
        }
        let s2 = gate.open();
        {
            let log = Arc::clone(&log);
            gate.after_retire(move || log.lock().unwrap().push(2));
        }
        {
            let log = Arc::clone(&log);
            gate.after_retire(move || log.lock().unwrap().push(3));
        }
        let s3 = gate.open();
        {
            let log = Arc::clone(&log);
            gate.after_retire(move || log.lock().unwrap().push(4));
        }
        assert_eq!(gate.waiting(), 4);

        gate.close(s0);
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(gate.waiting(), 4);

        // Single ready callback (Ready::One path).
        gate.close(s1);
        assert_eq!(*log.lock().unwrap(), vec![1]);
        assert_eq!(gate.waiting(), 3);

        // Multiple ready callbacks (Ready::Many path), preserved in FIFO order.
        gate.close(s2);
        assert_eq!(*log.lock().unwrap(), vec![1, 2, 3]);
        assert_eq!(gate.waiting(), 1);

        gate.close(s3);
        assert_eq!(*log.lock().unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(gate.waiting(), 0);
    }

    #[test]
    fn retire_gate_out_of_order_drop_and_cancel() {
        let gate = RetireGate::default();
        let log = Arc::new(Mutex::new(Vec::<u32>::new()));

        let s0 = gate.open();
        let s1 = gate.open();
        let s2 = gate.open();
        let s3 = gate.open();
        {
            let log = Arc::clone(&log);
            gate.after_retire(move || log.lock().unwrap().push(10));
        }
        let s4 = gate.open();
        {
            let log = Arc::clone(&log);
            gate.after_retire(move || log.lock().unwrap().push(20));
        }
        assert_eq!(gate.waiting(), 2);

        // Close out-of-order: s0 is still at the front, so nothing fires yet.
        gate.close(s2);
        gate.close(s1);
        gate.close(s3);
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(gate.waiting(), 2);

        // Closing s0 advances front directly past s1..=s3 to s4, firing only the first callback.
        gate.close(s0);
        assert_eq!(*log.lock().unwrap(), vec![10]);
        assert_eq!(gate.waiting(), 1);

        // Duplicate and unknown close calls are safe no-ops.
        gate.close(s2);
        gate.close(999);
        assert_eq!(*log.lock().unwrap(), vec![10]);
        assert_eq!(gate.waiting(), 1);

        gate.close(s4);
        assert_eq!(*log.lock().unwrap(), vec![10, 20]);
        assert_eq!(gate.waiting(), 0);
    }

    #[test]
    fn retire_gate_growth_and_reentrant_callback() {
        let gate = Arc::new(RetireGate::default());
        let seqs: Vec<u64> = (0..32).map(|_| gate.open()).collect();
        let nested_ran = Arc::new(AtomicBool::new(false));
        {
            let g = Arc::clone(&gate);
            let nested = Arc::clone(&nested_ran);
            gate.after_retire(move || {
                // Re-entrant call while draining must not deadlock.
                g.after_retire(move || nested.store(true, Ordering::SeqCst));
            });
        }
        // Close odd indices first (out-of-order), then even indices (FIFO front advances).
        for &s in seqs.iter().skip(1).step_by(2) {
            gate.close(s);
        }
        assert!(!nested_ran.load(Ordering::SeqCst));
        for &s in seqs.iter().step_by(2) {
            gate.close(s);
        }
        assert!(nested_ran.load(Ordering::SeqCst));
        assert_eq!(gate.waiting(), 0);
    }

    #[test]
    fn retire_gate_concurrent_wait_and_zero_lost_wakes() {
        let gate = Arc::new(RetireGate::default());
        let completed = Arc::new(AtomicUsize::new(0));
        let threads = 4usize;
        let per_thread = 100usize;

        let mut handles = Vec::with_capacity(threads);
        for t in 0..threads {
            let gate = Arc::clone(&gate);
            let completed = Arc::clone(&completed);
            handles.push(std::thread::spawn(move || {
                for i in 0..per_thread {
                    let s0 = gate.open();
                    let s1 = gate.open();
                    let done = Arc::new((Mutex::new(false), Condvar::new()));
                    let done_cb = Arc::clone(&done);
                    let completed_cb = Arc::clone(&completed);
                    gate.after_retire(move || {
                        completed_cb.fetch_add(1, Ordering::Relaxed);
                        let (lock, cv) = &*done_cb;
                        *lock.lock().unwrap() = true;
                        cv.notify_one();
                    });
                    // Alternate FIFO and out-of-order closes across threads/iterations.
                    if (t + i) % 2 == 0 {
                        gate.close(s0);
                        gate.close(s1);
                    } else {
                        gate.close(s1);
                        gate.close(s0);
                    }
                    // Wait on this iteration's callback (with a generous timeout to catch lost wakes).
                    let (lock, cv) = &*done;
                    let mut guard = lock.lock().unwrap();
                    while !*guard {
                        let (g, res) = cv.wait_timeout(guard, std::time::Duration::from_secs(5)).unwrap();
                        assert!(!res.timed_out(), "lost wake in RetireGate");
                        guard = g;
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(completed.load(Ordering::SeqCst), threads * per_thread);
        assert_eq!(gate.waiting(), 0);
    }
}
