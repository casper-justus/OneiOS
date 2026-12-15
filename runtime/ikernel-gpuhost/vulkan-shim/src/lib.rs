// SPDX-License-Identifier: GPL-3.0-or-later

//! libidroid_vulkan.so: the Vulkan loader of a gpu-host given --driver DIR (gpu-host.cpp,
//! use_driver), where the device's own driver is below metal2vulkan's floor (Adreno 740's
//! Qualcomm driver has no shaderInt64) and DIR holds one that is not (Mesa's Turnip).
//!
//! Its soname is libvulkan.so.1, the first name metal2vulkan's runtime opens the loader by, so
//! once gpu-host has loaded it (and the library's compile helpers have it preloaded, LD_PRELOAD)
//! it is the loader the runtime finds. Its one function, vkGetInstanceProcAddr, opens at its first
//! call the system's own loader through libadrenotools, which has that loader take the driver in
//! IDROID_VULKAN_DRIVER_DIR (libvulkan_freedreno.so, or IDROID_VULKAN_DRIVER_NAME) in place of the
//! vendor's, with its hooks from IDROID_VULKAN_HOOK_DIR (the package's native library directory),
//! and hands every call to it. The system's loader stays the one that presents: Android's
//! swapchain is the loader's, over the driver's VK_ANDROID_native_buffer. Where adrenotools opens
//! nothing, the system's loader with the vendor's driver, as without --driver.
//!
//! Port of iDroid's `gpu/host/vulkan_shim.c` (tiann/iDroid 2340844). build.rs links it with
//! libadrenotools.a and liblinkernsbypass.a from ADRENOTOOLS_DIR (the libadrenotools build directory), with the
//! soname libvulkan.so.1 and `vulkan_shim.map` as its version script, as scripts/build-gpu.sh does.

#![allow(clippy::missing_safety_doc)]

use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::Once;

type VoidFunction = Option<unsafe extern "C" fn()>;
type GetInstanceProcAddr = unsafe extern "C" fn(instance: *mut c_void, name: *const c_char) -> VoidFunction;

/// libadrenotools' `include/adrenotools/driver.h`: `ADRENOTOOLS_DRIVER_CUSTOM = 1 << 0`.
const ADRENOTOOLS_DRIVER_CUSTOM: c_int = 1 << 0;

#[cfg(target_os = "android")]
extern "C" {
    fn adrenotools_open_libvulkan(
        dlopen_mode: c_int,
        feature_flags: c_int,
        tmp_lib_dir: *const c_char,
        hook_lib_dir: *const c_char,
        custom_driver_dir: *const c_char,
        custom_driver_name: *const c_char,
        file_redirect_dir: *const c_char,
        user_mapping_handle: *mut *mut c_void,
    ) -> *mut c_void;
}

/// Off Android there is no libadrenotools: nothing is opened through it (the system's loader is), as where
/// adrenotools opens nothing. Only so the crate checks and tests on the build host.
#[cfg(not(target_os = "android"))]
#[allow(clippy::too_many_arguments)]
unsafe fn adrenotools_open_libvulkan(
    _dlopen_mode: c_int,
    _feature_flags: c_int,
    _tmp_lib_dir: *const c_char,
    _hook_lib_dir: *const c_char,
    _custom_driver_dir: *const c_char,
    _custom_driver_name: *const c_char,
    _file_redirect_dir: *const c_char,
    _user_mapping_handle: *mut *mut c_void,
) -> *mut c_void {
    std::ptr::null_mut()
}

static mut TARGET: Option<GetInstanceProcAddr> = None;
static ONCE: Once = Once::new();

fn c_str(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

unsafe fn open_loader() {
    let dir = libc::getenv(c"IDROID_VULKAN_DRIVER_DIR".as_ptr());
    let hooks = libc::getenv(c"IDROID_VULKAN_HOOK_DIR".as_ptr());
    let mut name = libc::getenv(c"IDROID_VULKAN_DRIVER_NAME".as_ptr()) as *const c_char;
    if name.is_null() {
        name = c"libvulkan_freedreno.so".as_ptr();
    }
    let mut loader: *mut c_void = std::ptr::null_mut();
    if !dir.is_null() && !hooks.is_null() {
        loader = adrenotools_open_libvulkan(
            libc::RTLD_NOW,
            ADRENOTOOLS_DRIVER_CUSTOM,
            std::ptr::null(),
            hooks,
            dir,
            name,
            std::ptr::null(),
            std::ptr::null_mut(),
        );
    }
    if !loader.is_null() {
        eprintln!("libidroid_vulkan: the driver {}{}", c_str(dir), c_str(name));
    } else {
        eprintln!("libidroid_vulkan: no driver {}{}: the system's", c_str(dir), c_str(name));
        loader = libc::dlopen(c"libvulkan.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
    }
    if !loader.is_null() {
        let sym = libc::dlsym(loader, c"vkGetInstanceProcAddr".as_ptr());
        if !sym.is_null() {
            TARGET = Some(std::mem::transmute::<*mut c_void, GetInstanceProcAddr>(sym));
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn vkGetInstanceProcAddr(instance: *mut c_void, name: *const c_char) -> VoidFunction {
    ONCE.call_once(|| open_loader());
    // Written once, inside call_once, before any read here.
    match *std::ptr::addr_of!(TARGET) {
        Some(target) => target(instance, name),
        None => None,
    }
}
