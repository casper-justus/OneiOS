// SPDX-License-Identifier: GPL-3.0-or-later

//! Dynamic loader (`dlopen`) and `#[repr(C)]` C ABI mirrors for `libreims_vgpu.so` (`reims_vgpu.h`).
//!
//! Loaded lazily on first use (after `--env` and `--driver` in `main` have configured the process environment and
//! optional Turnip Vulkan shim) so `libreims_vgpu.so` sees every switch and `LD_PRELOAD` / `RTLD_GLOBAL` loader.

use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::OnceLock;

pub type RvgStatus = u32;

/// Opaque graphics device handle (`struct RvgGraphicsDevice`).
#[repr(C)]
pub struct RvgGraphicsDevice {
    _private: [u8; 0],
}

pub type RvgDestroyFn = unsafe extern "C" fn(ctx: *mut c_void);
pub type RvgGraphicsRaiseFn = unsafe extern "C" fn(ctx: *mut c_void, vector: u32);

#[repr(C)]
pub struct RvgGraphicsCallbacks {
    pub struct_size: u32,
    pub ctx: *mut c_void,
    pub destroy: Option<RvgDestroyFn>,
    pub raise_interrupt: Option<RvgGraphicsRaiseFn>,
    pub cursor_glyph: *const c_void,
    pub cursor_show: *const c_void,
    pub cursor_move: *const c_void,
    pub route_doorbell: *const c_void,
    pub route_doorbell_page: *const c_void,
    pub cursor_glyph_at: *const c_void,
    pub cursor_show_at: *const c_void,
    pub cursor_move_at: *const c_void,
    pub pool_add: *const c_void,
    pub pool_remove: *const c_void,
}

impl Default for RvgGraphicsCallbacks {
    fn default() -> Self {
        Self {
            struct_size: std::mem::size_of::<Self>() as u32,
            ctx: std::ptr::null_mut(),
            destroy: None,
            raise_interrupt: None,
            cursor_glyph: std::ptr::null(),
            cursor_show: std::ptr::null(),
            cursor_move: std::ptr::null(),
            route_doorbell: std::ptr::null(),
            route_doorbell_page: std::ptr::null(),
            cursor_glyph_at: std::ptr::null(),
            cursor_show_at: std::ptr::null(),
            cursor_move_at: std::ptr::null(),
            pool_add: std::ptr::null(),
            pool_remove: std::ptr::null(),
        }
    }
}

#[repr(C)]
pub struct RvgWindowConfig {
    pub struct_size: u32,
    pub callbacks: *const c_void,
    pub mode_width: u16,
    pub mode_height: u16,
}

impl Default for RvgWindowConfig {
    fn default() -> Self {
        Self {
            struct_size: std::mem::size_of::<Self>() as u32,
            callbacks: std::ptr::null(),
            mode_width: 0,
            mode_height: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RvgMemoryRange {
    pub physical_address: u64,
    pub physical_length: u64,
    pub host_address: *mut c_void,
}

impl Default for RvgMemoryRange {
    fn default() -> Self {
        Self { physical_address: 0, physical_length: 0, host_address: std::ptr::null_mut() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RvgMemoryMap {
    pub ranges: *const RvgMemoryRange,
    pub range_count: usize,
}

#[repr(C)]
pub struct RvgGraphicsDeviceConfig {
    pub struct_size: u32,
    pub callbacks: *const RvgGraphicsCallbacks,
    pub window: *const RvgWindowConfig,
    pub memory_map: *const RvgMemoryMap,
    pub memory_files: *const c_void,
    pub guest_arch: u32,
    pub doorbell_pages: u32,
    pub display_count: u32,
    pub display_windows: *const c_void,
    pub pool_physical_address: u64,
    pub pool_physical_length: u64,
    pub pool_host_memory: u32,
    pub headless_mode_width: u16,
    pub headless_mode_height: u16,
    pub headless_modes: *const c_void,
    pub connected_displays: u32,
}

impl Default for RvgGraphicsDeviceConfig {
    fn default() -> Self {
        Self {
            struct_size: std::mem::size_of::<Self>() as u32,
            callbacks: std::ptr::null(),
            window: std::ptr::null(),
            memory_map: std::ptr::null(),
            memory_files: std::ptr::null(),
            guest_arch: 0,
            doorbell_pages: 0,
            display_count: 0,
            display_windows: std::ptr::null(),
            pool_physical_address: 0,
            pool_physical_length: 0,
            pool_host_memory: 0,
            headless_mode_width: 0,
            headless_mode_height: 0,
            headless_modes: std::ptr::null(),
            connected_displays: 0,
        }
    }
}

pub type CreateFn =
    unsafe extern "C" fn(config: *const RvgGraphicsDeviceConfig, device: *mut *mut RvgGraphicsDevice) -> RvgStatus;
pub type RegionFn = unsafe extern "C" fn(device: *const RvgGraphicsDevice, size: *mut u64) -> *mut c_void;
pub type MmioReadFn = unsafe extern "C" fn(device: *mut RvgGraphicsDevice, offset: u64) -> u32;
pub type MmioWriteTakingFn = unsafe extern "C" fn(device: *mut RvgGraphicsDevice, offset: u64, value: u32);
pub type SetNativeWindowFn = unsafe extern "C" fn(a_native_window: *mut c_void);
pub type ReplaceNativeWindowFn = unsafe extern "C" fn(a_native_window: *mut c_void) -> bool;
pub type QuiesceForExitFn = unsafe extern "C" fn(timeout_ms: u64) -> bool;

/// Function table resolved from `libreims_vgpu.so`.
pub struct Rvg {
    pub graphics_device_create: CreateFn,
    pub graphics_device_region: RegionFn,
    pub graphics_device_mmio_read: MmioReadFn,
    pub graphics_device_mmio_write_taking: MmioWriteTakingFn,
    pub android_set_native_window: Option<SetNativeWindowFn>,
    pub android_replace_native_window: Option<ReplaceNativeWindowFn>,
    pub quiesce_for_exit: Option<QuiesceForExitFn>,
}

static RVG: OnceLock<Result<Rvg, String>> = OnceLock::new();

fn dlerror_string() -> String {
    unsafe {
        let p = libc::dlerror();
        if p.is_null() {
            "unknown dlerror".to_string()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

fn dlopen_candidates() -> Result<*mut c_void, String> {
    let mut candidates = vec![CString::new("libreims_vgpu.so").unwrap()];
    if let Ok(exe) = std::fs::read_link("/proc/self/exe") {
        if let Some(dir) = exe.parent() {
            for rel in ["libreims_vgpu.so", "../lib/libreims_vgpu.so"] {
                if let Ok(c) = CString::new(dir.join(rel).to_string_lossy().as_bytes()) {
                    candidates.push(c);
                }
            }
        }
    }
    let mut last_err = String::new();
    for path in candidates {
        let h = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if !h.is_null() {
            return Ok(h);
        }
        last_err = dlerror_string();
    }
    Err(format!("cannot open libreims_vgpu.so: {last_err}"))
}

unsafe fn load_sym(lib: *mut c_void, name: &CStr) -> *mut c_void {
    libc::dlsym(lib, name.as_ptr() as *const c_char)
}

fn load_table() -> Result<Rvg, String> {
    let lib = dlopen_candidates()?;
    unsafe {
        macro_rules! req {
            ($name:expr, $t:ty) => {{
                let p = load_sym(lib, $name);
                if p.is_null() {
                    return Err(format!("libreims_vgpu.so lacks {}", $name.to_string_lossy()));
                }
                std::mem::transmute::<*mut c_void, $t>(p)
            }};
        }
        macro_rules! opt {
            ($name:expr, $t:ty) => {{
                let p = load_sym(lib, $name);
                if p.is_null() {
                    None
                } else {
                    Some(std::mem::transmute::<*mut c_void, $t>(p))
                }
            }};
        }
        Ok(Rvg {
            graphics_device_create: req!(c"rvg_graphics_device_create", CreateFn),
            graphics_device_region: req!(c"rvg_graphics_device_region", RegionFn),
            graphics_device_mmio_read: req!(c"rvg_graphics_device_mmio_read", MmioReadFn),
            graphics_device_mmio_write_taking: req!(c"rvg_graphics_device_mmio_write_taking", MmioWriteTakingFn),
            android_set_native_window: opt!(c"rvg_android_set_native_window", SetNativeWindowFn),
            android_replace_native_window: opt!(c"rvg_android_replace_native_window", ReplaceNativeWindowFn),
            quiesce_for_exit: opt!(c"rvg_quiesce_for_exit", QuiesceForExitFn),
        })
    }
}

/// Loads `libreims_vgpu.so` once and returns its resolved function table.
pub fn get() -> Result<&'static Rvg, &'static str> {
    RVG.get_or_init(load_table).as_ref().map_err(|s| s.as_str())
}

/// Returns the loaded table if already initialized, without triggering `dlopen`.
pub fn loaded() -> Option<&'static Rvg> {
    RVG.get().and_then(|r| r.as_ref().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn structs_match_reims_vgpu_h() {
        assert_eq!(size_of::<RvgGraphicsCallbacks>(), SIZEOF_RvgGraphicsCallbacks);
        assert_eq!(offset_of!(RvgGraphicsCallbacks, ctx), RvgGraphicsCallbacks_ctx.0);
        assert_eq!(offset_of!(RvgGraphicsCallbacks, raise_interrupt), RvgGraphicsCallbacks_raise_interrupt.0);

        assert_eq!(size_of::<RvgGraphicsDeviceConfig>(), SIZEOF_RvgGraphicsDeviceConfig);
        assert_eq!(offset_of!(RvgGraphicsDeviceConfig, callbacks), RvgGraphicsDeviceConfig_callbacks.0);
        assert_eq!(offset_of!(RvgGraphicsDeviceConfig, window), RvgGraphicsDeviceConfig_window.0);
        assert_eq!(offset_of!(RvgGraphicsDeviceConfig, memory_map), RvgGraphicsDeviceConfig_memory_map.0);
        assert_eq!(offset_of!(RvgGraphicsDeviceConfig, guest_arch), RvgGraphicsDeviceConfig_guest_arch.0);
        assert_eq!(
            offset_of!(RvgGraphicsDeviceConfig, connected_displays),
            RvgGraphicsDeviceConfig_connected_displays.0
        );

        assert_eq!(size_of::<RvgWindowConfig>(), SIZEOF_RvgWindowConfig);
        assert_eq!(offset_of!(RvgWindowConfig, mode_width), RvgWindowConfig_mode_width.0);
        assert_eq!(offset_of!(RvgWindowConfig, mode_height), RvgWindowConfig_mode_height.0);

        assert_eq!(size_of::<RvgMemoryRange>(), SIZEOF_RvgMemoryRange);
        assert_eq!(size_of::<RvgMemoryMap>(), SIZEOF_RvgMemoryMap);
    }
}
