// SPDX-License-Identifier: MIT
//! The C ABI of NativeMetal's bridge (NativeMetalBridge.h, NativeMetalObjects.h at b0d6a07), unchanged, over metal2vulkan-rt.
//! Every handle is a box the matching release call frees; a call that fails returns 0/NULL/false and leaves its reason in
//! nmb_last_error() (per thread); no call unwinds into C.

pub mod command;
pub mod device;
pub mod memory;
pub mod shader;
pub mod texture;

use metal2vulkan_runtime as rt;
use std::cell::RefCell;
use std::ffi::c_char;

thread_local! {
    static LAST: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn set_error(why: String) {
    LAST.with(|last| {
        let mut last = last.borrow_mut();
        last.clear();
        last.extend(why.bytes().filter(|b| *b != 0));
        last.push(0);
    });
}

/// Runs `body`, turning an error or a panic into the per-thread reason and `fallback`.
pub(crate) fn guard<T>(fallback: T, body: impl FnOnce() -> Result<T, String>) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(Ok(value)) => value,
        Ok(Err(why)) => {
            set_error(why);
            fallback
        }
        Err(_) => {
            set_error("panic in the Metal runtime".into());
            fallback
        }
    }
}

pub(crate) fn boxed<T>(value: T) -> *mut T {
    Box::into_raw(Box::new(value))
}

/// The object a handle points at.
pub(crate) fn get<'a, T>(handle: *const T) -> Result<&'a T, String> {
    // SAFETY: handles come from `boxed` and live until their release call (the header's contract).
    unsafe { handle.as_ref() }.ok_or_else(|| "null handle".to_string())
}

pub(crate) fn get_mut<'a, T>(handle: *mut T) -> Result<&'a mut T, String> {
    // SAFETY: as in `get`; an encoder is used by one thread at a time (Metal's rule).
    unsafe { handle.as_mut() }.ok_or_else(|| "null handle".to_string())
}

pub(crate) fn release<T>(handle: *mut T) {
    if !handle.is_null() {
        // SAFETY: from `boxed`, released once.
        drop(unsafe { Box::from_raw(handle) });
    }
}

pub(crate) fn copy_out(text: &str, out: *mut c_char, size: usize) -> usize {
    if !out.is_null() && size > 0 {
        let n = text.len().min(size - 1);
        // SAFETY: the caller's buffer holds `size` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(text.as_ptr(), out as *mut u8, n);
            *out.add(n) = 0;
        }
    }
    text.len()
}

/// A raw Metal value through the translator's checked conversion; a value it does not know fails the call.
pub(crate) fn raw<T: TryFrom<u32>>(value: u64, what: &str) -> Result<T, String> {
    u32::try_from(value)
        .ok()
        .and_then(|v| T::try_from(v).ok())
        .ok_or_else(|| format!("{what} {value} is not a Metal value"))
}

/// The format the runtime holds a texture or a color attachment of Metal format `pf` in. rt makes no texture of Apple's
/// extended-range and padded 10-bit forms (`Gap::TextureFormat`) and blends into no attachment of them (the extended-range
/// ones `Format`, the padded ones `FramebufferFetch`: not implemented on any device). Core Animation renders and blends
/// into them: its blur's `downsample_blur_vert_lph` + `alpha_threshold_lph` over `BGR10_XR` aborted backboardd at every boot
/// on v0.1.36 (issue #81). Each is held in a format a pixel of which Turnip renders and blends: the XR forms in
/// `RGBA16Float` (negative values and values past 1 kept, which `RG11B10Float` was not: it drops negatives), the padded
/// ones in 16-bit unorm or plain `RGB10A2Unorm` (the codes' sRGB transfer dropped: the values are kept, not the bytes).
/// A texture of an XR form over a buffer or a surface keeps Apple's bytes there all the same: rt patch 0012
/// (`Buffer::new_xr_texture`, `texture.rs`'s `over_buffer_xr`) decodes them into its float image and encodes them back,
/// so the device answers `supportsExtendedXR10Formats` true again (`device.rs`). `nmb_texture_describe` answers the
/// format asked for.
pub fn stored(pf: rt::PixelFormat) -> rt::PixelFormat {
    use rt::PixelFormat as P;
    match pf {
        P::BGR10XR | P::BGR10XRSRGB => P::RGBA16Float,
        P::BGRA10XR | P::BGRA10XRSRGB => P::RGBA16Float,
        P::RGB10A82PXR10 | P::RGB10A82PXR10SRGB => P::RGBA16Float,
        P::RGB10A2UnormSRGB => P::RGB10A2Unorm,
        P::R10UnormX6 | P::R10UnormX6SRGB => P::R16Unorm,
        P::RG10UnormX12 | P::RG10UnormX12SRGB => P::RG16Unorm,
        P::R16Bfloat => P::R16Float,
        P::RG16Bfloat => P::RG16Float,
        P::RGBA16Bfloat => P::RGBA16Float,
        other => other,
    }
}

/// A raw Metal pixel format as the runtime holds it ([`stored`]).
pub(crate) fn pixel_format(value: u64, what: &str) -> Result<rt::PixelFormat, String> {
    raw::<rt::PixelFormat>(value, what).map(stored)
}

/// Whether a code format's two-plane image stays `RGBA16Float`, as before rt 0049: unless `METAL2VULKAN_YCBCR_NARROW=1`
/// (boot word oneios-ycbcr-narrow=1, which the galaxy-s25-ultra host row adds; `userland/metal/rt/RtSwitches.inc`), read
/// once; the device's option and the pipelines' attachment format ([`attachment_format`]) read the same answer.
pub(crate) fn ycbcr_codes_f16() -> bool {
    static WIDE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WIDE.get_or_init(|| !std::env::var("METAL2VULKAN_YCBCR_NARROW").is_ok_and(|v| v == "1"))
}

/// Whether an 8-bit two-plane format read converted (`YCBCR8_420_2P`, ...) is held in `RGB10A2Unorm`, half the bytes of
/// `RGBA16Float` (rt patch 0058): `METAL2VULKAN_YCBCR_NARROW_CONVERTED=1` (boot word oneios-ycbcr-narrow-converted=1,
/// which the galaxy-s25-ultra host row adds; `userland/metal/rt/RtSwitches.inc`), read once; the device's option and the
/// pipelines' attachment format ([`attachment_format`]) read the same answer.
pub(crate) fn ycbcr_converted_narrow() -> bool {
    static NARROW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NARROW.get_or_init(|| std::env::var("METAL2VULKAN_YCBCR_NARROW_CONVERTED").is_ok_and(|v| v == "1"))
}

/// A raw Metal pixel format of a render pipeline's colour attachment as the runtime renders it: [`pixel_format`]'s, but a
/// two-plane YCbCr format a pass renders into (`ycbcr_renders`: unpacked 8- and 10-bit codes read converted or as codes,
/// `YCBCR10_420_2P` 505, `RGB10_420_2P` 543, `RGB8_420_2P` 540, ..., and the 4:4:4 `_sRGB` twins) is the format rt holds
/// such a texture over a surface in (`rt::ycbcr_held_format`: a code format's `RGBA8Unorm` / `RGB10A2Unorm` with rt patch
/// 0049's narrow images on, else `RGBA16Float`; `Buffer::new_ycbcr_texture`, rt patch 0011), which the pass renders into and whose copy back
/// encodes it into the surface's planes (rt patch 0048). (On a device that cannot store the narrower format, rt holds it in
/// `RGBA16Float` and the draw is refused with both formats named.) The translator's own candidate for the attachment,
/// `R32G32B32A32_SFLOAT` (`FormatEmulation::YCbCrRendered`), is no image's: every draw of such a pipeline into such a
/// texture was refused, `a draw with AttachmentFormats is not built` (zm42-zm45: VideoStabilizationV2's output 'x420'
/// surface as `RGB10_420_2P`, each frame a VIS -12782 drop and the movie green).
pub(crate) fn attachment_format(value: u64, what: &str) -> Result<rt::PixelFormat, String> {
    let pf = raw::<rt::PixelFormat>(value, what)?;
    Ok(match metal2vulkan::metal::format::ycbcr_renders(pf) {
        true => rt::ycbcr_held_format_with(pf, ycbcr_codes_f16(), ycbcr_converted_narrow()),
        false => stored(pf),
    })
}

pub(crate) fn e<E: std::fmt::Display>(what: &'static str) -> impl FnOnce(E) -> String {
    move |error| format!("{what}: {error}")
}

pub(crate) fn words<'a, T>(p: *const T, n: usize, what: &str) -> Result<&'a [T], String> {
    if p.is_null() {
        return Err(format!("null {what}"));
    }
    // SAFETY: the header's `n` words.
    Ok(unsafe { std::slice::from_raw_parts(p, n) })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_last_error() -> *const c_char {
    LAST.with(|last| {
        let last = last.borrow();
        if last.is_empty() {
            c"".as_ptr()
        } else {
            last.as_ptr() as *const c_char
        }
    })
}

/// Metal's resource options word: the storage mode (bits 4..8), the CPU cache mode (0..4), the hazard tracking (8..10).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Options(pub u64);

impl Options {
    pub fn storage(self) -> u64 {
        (self.0 >> 4) & 0xf
    }
    pub fn is_private(self) -> bool {
        self.storage() == 2
    }
    pub fn class(self) -> metal2vulkan_runtime::MemoryClass {
        if self.is_private() {
            metal2vulkan_runtime::MemoryClass::Private
        } else {
            metal2vulkan_runtime::MemoryClass::Shared
        }
    }
    pub fn storage_mode(self) -> metal2vulkan_runtime::StorageMode {
        use metal2vulkan_runtime::StorageMode;
        match self.storage() {
            1 => StorageMode::Managed,
            // Memoryless is backed by a Private texture (texture.rs `Lanes`: one per descriptor, shared with
            // oneios-memoryless-shared=1): rt builds no Memoryless storage (Gap::MemorylessTexture), and Core
            // Animation's attachments are memoryless.
            2 | 3 => StorageMode::Private,
            _ => StorageMode::Shared,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::stored;
    use metal2vulkan_runtime::PixelFormat as P;

    /// Each of Apple's forms rt makes no texture of is held in a format of the same bytes a pixel, but the extended-range
    /// ones, which are all held in `RGBA16Float` (their CPU bytes converted: `texture.rs`'s `xr_replace`, `xr_get`); every
    /// other format is held as it is.
    #[test]
    fn apple_forms_are_held_in_formats_of_their_size() {
        let size = |p: P| match p {
            P::RGB10A2UnormSRGB | P::RG10UnormX12 | P::RG10UnormX12SRGB | P::RG16Bfloat => 4,
            P::RGB10A82PXR10 | P::RGB10A82PXR10SRGB | P::RGBA16Bfloat => 8,
            P::R10UnormX6 | P::R10UnormX6SRGB | P::R16Bfloat => 2,
            P::RG11B10Float | P::RGB10A2Unorm | P::RG16Unorm | P::RG16Float => 4,
            P::RGBA16Float => 8,
            P::R16Unorm | P::R16Float => 2,
            _ => 0,
        };
        for p in [P::BGR10XR, P::BGR10XRSRGB, P::BGRA10XR, P::BGRA10XRSRGB, P::RGB10A82PXR10, P::RGB10A82PXR10SRGB] {
            assert_eq!(stored(p), P::RGBA16Float, "{p:?}");
        }
        for p in [
            P::RGB10A82PXR10,
            P::RGB10A82PXR10SRGB,
            P::RGB10A2UnormSRGB,
            P::R10UnormX6,
            P::R10UnormX6SRGB,
            P::RG10UnormX12,
            P::RG10UnormX12SRGB,
            P::R16Bfloat,
            P::RG16Bfloat,
            P::RGBA16Bfloat,
        ] {
            assert_ne!(stored(p), p, "{p:?}");
            assert_eq!(size(stored(p)), size(p), "{p:?}");
        }
        for p in [P::BGRA8Unorm, P::BGRA8UnormSRGB, P::RGBA16Float, P::A8Unorm, P::R8Unorm, P::Depth32Float] {
            assert_eq!(stored(p), p);
        }
    }

    /// METAL2VULKAN_OBSERVER_THREADS_CAP (rt 0055): no cap where unset, 0 or not a whole number; else within 64..=1024.
    #[test]
    fn observer_threads_cap_parses_to_a_bound_or_none() {
        use super::device::observer_threads_cap;
        for (value, cap) in [(None, 0), (Some(""), 0), (Some("0"), 0), (Some("x"), 0), (Some("512"), 512)] {
            assert_eq!(observer_threads_cap(value), cap, "{value:?}");
        }
        assert_eq!(observer_threads_cap(Some("8")), 64);
        assert_eq!(observer_threads_cap(Some("4096")), 1024);
    }

    /// METAL2VULKAN_HOST_TIME_COUNTER (rt 0060): on only for exactly `1`.
    #[test]
    fn host_time_counter_is_on_only_for_1() {
        use super::device::host_time_counter;
        for (value, on) in [(None, false), (Some(""), false), (Some("0"), false), (Some("2"), false), (Some("1"), true)]
        {
            assert_eq!(host_time_counter(value), on, "{value:?}");
        }
    }

    /// METAL2VULKAN_QUEUE_YIELD_MS (rt 0062): off where unset or not a whole number, the lowered queues alone for 0, else
    /// the bound in nanoseconds, at most a second. A queue is lowered by a priority below a new queue's 1.
    #[test]
    fn queue_yield_run_reads_milliseconds_and_a_priority_of_2_lowers() {
        use super::command::lowers;
        use super::device::queue_yield_run;
        for (value, run) in [
            (None, None),
            (Some(""), None),
            (Some("on"), None),
            (Some("-1"), None),
            (Some("0"), Some(u64::MAX)),
            (Some("8"), Some(8_000_000)),
            (Some(" 16 "), Some(16_000_000)),
            (Some("5000"), Some(1_000_000_000)),
        ] {
            assert_eq!(queue_yield_run(value), run, "{value:?}");
        }
        assert_eq!([0, 1, 2, 3, 4].map(lowers), [false, false, true, true, true]);
    }

    /// METAL2VULKAN_FAST_LANE (rt 0068): the family's last queue only for exactly `1`.
    #[test]
    fn fast_lane_is_on_only_for_1() {
        use super::device::fast_lane;
        for (value, lane) in [
            (None, metal2vulkan_runtime::FastLane::Off),
            (Some(""), metal2vulkan_runtime::FastLane::Off),
            (Some("0"), metal2vulkan_runtime::FastLane::Off),
            (Some("2"), metal2vulkan_runtime::FastLane::Off),
            (Some("on"), metal2vulkan_runtime::FastLane::Off),
            (Some("1"), metal2vulkan_runtime::FastLane::Queue),
        ] {
            assert_eq!(fast_lane(value), lane, "{value:?}");
        }
    }

    /// METAL2VULKAN_IN_FLIGHT_MAX (rt 0063): off where unset, 0 or not a whole number; else the bound, at most 16.
    #[test]
    fn in_flight_bound_reads_a_count() {
        use super::device::in_flight_bound;
        for (value, bound) in [
            (None, None),
            (Some(""), None),
            (Some("0"), None),
            (Some("two"), None),
            (Some("-2"), None),
            (Some("1"), Some(1)),
            (Some(" 2 "), Some(2)),
            (Some("99"), Some(16)),
        ] {
            assert_eq!(in_flight_bound(value), bound, "{value:?}");
        }
    }

    /// METAL2VULKAN_POOL_WAKES_DUE (rt 0059): on only for exactly `1`.
    #[test]
    fn pool_wakes_due_is_on_only_for_1() {
        use super::device::pool_wakes_due;
        for (value, on) in [(None, false), (Some(""), false), (Some("0"), false), (Some("2"), false), (Some("1"), true)]
        {
            assert_eq!(pool_wakes_due(value), on, "{value:?}");
        }
    }

    /// METAL2VULKAN_HOST_IN_PLACE (rt 0057): 1 or 2; off where unset or anything else.
    #[test]
    fn host_in_place_is_a_level_or_off() {
        use super::device::host_in_place;
        for (value, level) in [(None, 0), (Some(""), 0), (Some("0"), 0), (Some("3"), 0), (Some("1"), 1), (Some("2"), 2)]
        {
            assert_eq!(host_in_place(value), level, "{value:?}");
        }
    }

    /// METAL2VULKAN_SURFACE_ROW_ALIGN (2026-12-13): 64 only for exactly `64`; Turnip's explicit linear rows by texel size.
    #[test]
    fn surface_row_align_is_64_or_off_and_follows_turnip() {
        use super::device::{surface_row_align_of, turnip_linear_row_align};
        for (value, align) in [
            (None, None),
            (Some(""), None),
            (Some("0"), None),
            (Some("16"), None),
            (Some("128"), None),
            (Some("64"), Some(64)),
        ] {
            assert_eq!(surface_row_align_of(value), align, "{value:?}");
        }
        for (texel, align) in [(0, 64), (1, 64), (2, 64), (3, 64), (4, 64), (6, 128), (8, 128), (12, 256), (16, 256)] {
            assert_eq!(turnip_linear_row_align(64, texel), align, "{texel}");
        }
    }

    /// METAL2VULKAN_LONG_STEPS (rt 0052): off where unset, 0 or not a whole number; a power of two in 2..=16 otherwise.
    #[test]
    fn long_steps_parse_to_a_power_of_two_or_off() {
        use super::device::long_steps;
        for (value, steps) in
            [(None, 0), (Some("0"), 0), (Some("x"), 0), (Some("-8"), 0), (Some("8.5"), 0), (Some(" 8 "), 8)]
        {
            assert_eq!(long_steps(value), steps, "{value:?}");
        }
        for (value, steps) in
            [("1", 2), ("2", 2), ("3", 4), ("4", 4), ("5", 8), ("8", 8), ("16", 16), ("17", 16), ("1000", 16)]
        {
            assert_eq!(long_steps(Some(value)), steps, "{value}");
        }
    }

    /// METAL2VULKAN_SURFACE_PLANES_KEPT (rt 0054's plane part): on unless it is exactly `0`.
    #[test]
    fn surface_planes_are_kept_unless_switched_off() {
        use super::texture::surface_planes_kept_of;
        for (value, kept) in [(None, true), (Some("1"), true), (Some(""), true), (Some("00"), true), (Some("0"), false)]
        {
            assert_eq!(surface_planes_kept_of(value), kept, "{value:?}");
        }
    }
}
