// SPDX-License-Identifier: MIT
//! The Vulkan driver opened with no loader: iOS has no Khronos loader, so the bridge loads Turnip's
//! dylib itself and hands its instance entry to metal2vulkan-rt (`Instance::from_driver`, rt patch
//! 0001). The same path opens ANV or lavapipe on Linux for the host tests (`m2v-rt-check`).

use ash::vk;
use metal2vulkan_runtime as rt;
use std::ffi::{c_char, c_void, CStr, CString};

/// A driver's library, loaded for the life of the process (never closed: the instance and every
/// object made from it call into it), and its instance entry.
pub struct Driver {
    pub entry: vk::PFN_vkGetInstanceProcAddr,
    /// Which symbol the entry is: `vk_icdGetInstanceProcAddr` (a driver built for the loader) or
    /// `vkGetInstanceProcAddr`.
    pub entry_name: &'static str,
}

/// Loads the driver at `path` and finds its instance entry.
pub fn open(path: &str) -> Result<Driver, String> {
    let c = CString::new(path).map_err(|_| "a path with a NUL".to_string())?;
    // SAFETY: a library path; loading a Vulkan driver runs its initialisers and nothing else.
    let handle = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        // SAFETY: dlerror's text is valid until the next dl call on this thread.
        let why = unsafe { CStr::from_ptr(libc::dlerror()) }.to_string_lossy().into_owned();
        return Err(format!("dlopen {path}: {why}"));
    }
    for name in ["vk_icdGetInstanceProcAddr", "vkGetInstanceProcAddr"] {
        let symbol = CString::new(name).unwrap();
        // SAFETY: the handle is live.
        let found = unsafe { libc::dlsym(handle, symbol.as_ptr()) };
        if !found.is_null() {
            // The interface version a loader would negotiate first: Mesa answers 7 and keeps it.
            let negotiate = CString::new("vk_icdNegotiateLoaderICDInterfaceVersion").unwrap();
            // SAFETY: the handle is live.
            let n = unsafe { libc::dlsym(handle, negotiate.as_ptr()) };
            if !n.is_null() {
                let mut version: u32 = 7;
                // SAFETY: the driver's own export of this signature.
                let negotiate: unsafe extern "system" fn(*mut u32) -> vk::Result = unsafe { std::mem::transmute(n) };
                let _ = unsafe { negotiate(&mut version) };
            }
            // SAFETY: the symbol is the driver's vkGetInstanceProcAddr-shaped entry.
            let entry: vk::PFN_vkGetInstanceProcAddr = unsafe {
                std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "system" fn(vk::Instance, *const c_char) -> vk::PFN_vkVoidFunction,
                >(found)
            };
            return Ok(Driver {
                entry,
                entry_name: if name.starts_with("vk_icd") {
                    "vk_icdGetInstanceProcAddr"
                } else {
                    "vkGetInstanceProcAddr"
                },
            });
        }
    }
    Err(format!("{path} exports neither vk_icdGetInstanceProcAddr nor vkGetInstanceProcAddr"))
}

impl Driver {
    /// The runtime's instance over this driver alone.
    pub fn instance(&self) -> Result<rt::Instance, rt::Error> {
        // SAFETY: the driver's library is never closed.
        unsafe { rt::Instance::from_driver(self.entry, &[]) }
    }
}

/// Whether the device's driver is Turnip: by its driver ID (`VkPhysicalDeviceDriverProperties`, Vulkan 1.2), or by a
/// device name that begins with "Turnip". The name alone does not say it: Turnip names a device "Turnip Adreno (TM)
/// 750" only where freedreno's own name of the GPU begins with "FD" (`tu_device.cc`), and the Adreno 830's is "Adreno
/// (TM) 830", so the S25 Ultra's device is "Adreno (TM) 830 (raytracing disabled)" (zm122's iOS log, Vision's
/// MLGPUComputeDevice line). The options asked of Turnip alone by the name (rt 0057's textures in place, rt 0005's
/// DONT_CARE stores) were never on there: zm118 to zm122 ran `host_in_place=1` with every texture over a surface
/// still a copy (`GK ob 27/59M ... co 27` in backboardd with no camera, `GO host ... u1`).
pub fn is_turnip(instance: &rt::Instance, physical: &rt::PhysicalDevice) -> bool {
    let (_, raw) = instance.raw();
    let mut driver = vk::PhysicalDeviceDriverProperties::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
    // SAFETY: the instance listed the device, and is Vulkan 1.1 or later (rt's floor is 1.3).
    unsafe { raw.get_physical_device_properties2(physical.raw(), &mut properties) };
    let id = driver.driver_id;
    turnip(id, &device_name(instance, physical))
}

/// [`is_turnip`]'s rule, of a driver ID and a device name.
pub(crate) fn turnip(id: vk::DriverId, name: &str) -> bool {
    id == vk::DriverId::MESA_TURNIP || name.starts_with("Turnip")
}

/// The device's name, as the driver answers it.
pub fn device_name(instance: &rt::Instance, physical: &rt::PhysicalDevice) -> String {
    let (_, raw) = instance.raw();
    // SAFETY: the instance listed the device.
    let properties = unsafe { raw.get_physical_device_properties(physical.raw()) };
    properties.device_name_as_c_str().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::turnip;
    use ash::vk;

    /// The S25 Ultra's device has no "Turnip" in its name (zm122: "Adreno (TM) 830 (raytracing disabled)"), the S24
    /// Ultra's has ("Turnip Adreno (TM) 750"): both are Turnip by the driver's ID, and a driver that answers no ID is by
    /// such a name. Lavapipe and ANV (the host tests' devices) are not.
    #[test]
    fn turnip_is_known_by_its_driver_id_whatever_the_device_is_named() {
        assert!(turnip(vk::DriverId::MESA_TURNIP, "Adreno (TM) 830 (raytracing disabled)"));
        assert!(turnip(vk::DriverId::MESA_TURNIP, "Turnip Adreno (TM) 750"));
        assert!(turnip(vk::DriverId::default(), "Turnip Adreno (TM) 750"));
        assert!(!turnip(vk::DriverId::default(), "Adreno (TM) 830 (raytracing disabled)"));
        assert!(!turnip(vk::DriverId::MESA_LLVMPIPE, "llvmpipe (LLVM 20.1.2, 256 bits)"));
        assert!(!turnip(vk::DriverId::INTEL_OPEN_SOURCE_MESA, "Intel(R) Iris(R) Xe Graphics (RPL-P)"));
    }
}
