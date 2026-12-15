// SPDX-License-Identifier: GPL-3.0-or-later

//! The link of libidroid_vulkan.so as iDroid's scripts/build-gpu.sh makes it: soname libvulkan.so.1, the version
//! script vulkan_shim.map (vkGetInstanceProcAddr alone), libadrenotools.a and liblinkernsbypass.a with their
//! symbols hidden (--exclude-libs,ALL). ADRENOTOOLS_DIR is libadrenotools' build directory (libadrenotools.a and
//! lib/linkernsbypass/liblinkernsbypass.a in it); it is required for Android, where the library is used.

use std::env;
use std::path::Path;

fn main() {
    let dir = env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rerun-if-changed=vulkan_shim.map");
    println!("cargo:rerun-if-env-changed=ADRENOTOOLS_DIR");
    // Apply the same undefined-symbol check as the OneiOS display cdylib.
    println!("cargo:rustc-cdylib-link-arg=-Wl,-z,defs");
    println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libvulkan.so.1");
    println!("cargo:rustc-cdylib-link-arg=-Wl,--version-script,{dir}/vulkan_shim.map");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        return;
    }
    let Ok(a) = env::var("ADRENOTOOLS_DIR") else {
        panic!("vulkan-shim: set ADRENOTOOLS_DIR to libadrenotools' build directory (libadrenotools.a in it)");
    };
    let a = Path::new(&a);
    println!("cargo:rustc-cdylib-link-arg=-Wl,--exclude-libs,ALL");
    println!("cargo:rustc-link-search=native={}", a.display());
    println!("cargo:rustc-link-search=native={}", a.join("lib/linkernsbypass").display());
    println!("cargo:rustc-link-lib=static=adrenotools");
    println!("cargo:rustc-link-lib=static=linkernsbypass");
    // -landroid -ldl -llog -static-libstdc++ (libadrenotools is C++).
    println!("cargo:rustc-link-lib=dylib=android");
    println!("cargo:rustc-link-lib=dylib=dl");
    println!("cargo:rustc-link-lib=dylib=log");
    println!("cargo:rustc-link-lib=static=c++_static");
    println!("cargo:rustc-link-lib=static=c++abi");
}
