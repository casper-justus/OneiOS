// SPDX-License-Identifier: GPL-3.0-or-later

//! Optional Wireless CarPlay guest support for `ikernel`, ported from `tiann/iDroid#1370` (author `starfire-lzd`).
//!
//! Strictly opt-in and **disabled by default** (`ONEIOS_IKERNEL_CARPLAY=1` / `ikernel-carplay=1`). When disabled,
//! none of the external display, external HID digitizer, accessory route, or hardware AVC encoder hooks alter
//! primary phone display, touch, camera, Wi-Fi, or Bluetooth behavior.
//!
//! Architecture overview:
//! 1. **External CarPlay display surface & parallel BGRA -> `420f` (NV12) scaler** (from `kernel/display_scale.h`,
//!    `kernel/iosurface.cpp`, and `kernel/iokit.cpp` `AppleM2ScalerCSCDriver`):
//!    - Tracks negotiated CarPlay receiver geometry (default `1920x1080@60`).
//!    - Validates BGRA (`0x42475241`) -> full-range BT.601 bi-planar NV12 (`0x34323066`) layouts and scales across
//!      parallel row strips (never single-threaded on large frames).
//! 2. **CarPlay HID digitizer parser, contact decoder, coordinate mapper, and coalescing report queue** (from
//!    `kernel/hid_digitizer.h` and `kernel/iokit.cpp` `IOHIDResource` / `external-touchscreen`):
//!    - Parses USB HID 1.11 Touchscreen/Finger descriptors (1..=2 contacts).
//!    - Decodes 6-byte transducer reports, maps coordinates to normalized `[0.0, 1.0]` IOHIDEvent space, and tracks
//!      up to 5 external contacts independently of primary phone touch (`from_edge = false`).
//! 3. **iAP2 / accessory session & LAN route state + `<scratch>/carplay.sock` (`OCPL`) client** (from
//!    `kernel/accessory_route.h`, `kernel/tcp_info.h`, `IapSdp.java`, `IncomingIap.java`):
//!    - Parses Wireless iAP2 SDP RFCOMM channels (UUID `00000000-deca-fade-deca-deafdecacafe`).
//!    - Handles `IDR1` / `IDR2` on-link accessory route directives and Darwin `TCP_INFO` (`0x200`) translation.
//!    - Connects to `xnuhost`'s `<scratch>/carplay.sock` (`OCPL` framing, same-UID `SO_PEERCRED` verified).
//! 4. **Guest VideoToolbox / hardware AVC encoder client (`<scratch>/avc.sock`)** (from `kernel/avc_protocol.h`,
//!    `kernel/avc_client.h`, `kernel/vt_bridge.h`):
//!    - `SOCK_SEQPACKET` + `SCM_RIGHTS` shared-memory frame bridge to `xnuhost`'s `oneencoder` H.264 backend.
//!    - Converts Annex-B access units to 4-byte big-endian AVCC length-prefixed samples with cached SPS/PPS for
//!      `CMVideoFormatDescription` (`VtBridgeFrame`, 2144-byte ABI for syscall `0x7f10`).

#![allow(dead_code, non_upper_case_globals)]

use core::ffi::c_int;
use core::mem::{offset_of, size_of, MaybeUninit};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Mutex, OnceLock};

// ---- Opt-in Gate & Environment Configuration ------------------------------------------------------------------------

/// Environment variable enabling wireless CarPlay hooks inside `ikernel` (must be `"1"`; off by default).
pub const ENV_CARPLAY_ENABLE: &str = "ONEIOS_IKERNEL_CARPLAY";
/// Configured CarPlay external display UUID (36-byte canonical `8-4-4-4-12` hex string).
pub const ENV_CARPLAY_DISPLAY_UUID: &str = "ONEIOS_CARPLAY_DISPLAY_UUID";
/// Upstream compatibility alias for the CarPlay display UUID (`tiann/iDroid#1370`).
pub const ENV_IDROID_CARPLAY_DISPLAY_UUID: &str = "IDROID_CARPLAY_DISPLAY_UUID";
/// Host-served CarPlay session & LAN relay Unix socket (`<scratch>/carplay.sock`).
pub const ENV_CARPLAY_SOCKET: &str = "ONEIOS_CARPLAY_SOCKET";
/// Host-served hardware AVC encoder Unix socket (`<scratch>/avc.sock`).
pub const ENV_AVC_SOCKET: &str = "ONEIOS_AVC_SOCKET";
/// Upstream compatibility alias for the AVC encoder endpoint (`tiann/iDroid#1370`).
pub const ENV_IDROID_AVC: &str = "IDROID_AVC";
/// Optional local Bluetooth MAC paired with the CarPlay receiver (normalized 12-hex / colon-separated).
pub const ENV_CARPLAY_BT_MAC: &str = "ONEIOS_CARPLAY_BT_MAC";

/// Default negotiated CarPlay external display geometry.
pub const DEFAULT_CARPLAY_WIDTH: u32 = 1920;
pub const DEFAULT_CARPLAY_HEIGHT: u32 = 1080;
pub const DEFAULT_CARPLAY_FPS: u32 = 60;

/// FourCC pixel format constants matching `kernel/display_scale.h` and `guest/vt_bridge.c`.
pub const PIXEL_FORMAT_BGRA: u32 = 0x4247_5241; // 'BGRA'
pub const PIXEL_FORMAT_420F: u32 = 0x3432_3066; // '420f' (full-range bi-planar NV12)

/// Private screen encoder syscall number matching `guest/vt_bridge.c` and `kernel/bsd.cpp`.
pub const VT_BRIDGE_SYSCALL: i32 = 0x7f10;

/// Apple Wireless iAP2 phone service UUID (`00000000-deca-fade-deca-deafdecacafe`).
pub const IAP2_PHONE_UUID: [u8; 16] =
    [0x00, 0x00, 0x00, 0x00, 0xde, 0xca, 0xfa, 0xde, 0xde, 0xca, 0xde, 0xaf, 0xde, 0xca, 0xca, 0xfe];

/// Maximum dimensions accepted by the external display scaler (`kernel/display_scale.h`).
pub const MAX_SCALE_DIM: u32 = 16384;
/// Minimum destination pixel count that fans out across parallel worker strips (never single-threaded at 720p+).
pub const PARALLEL_SCALE_PIXELS: u64 = 1280 * 720;
/// Row chunk granularity (must stay even for 4:2:0 chroma rows; matches PR #1370 `ScaleWorker` = 48 rows).
pub const SCALE_STRIP_ROWS: u32 = 48;

static CARPLAY_ENABLED: AtomicBool = AtomicBool::new(false);
static CARPLAY_INITIALIZED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CarPlayConfig {
    pub enabled: bool,
    pub display_uuid: Option<String>,
    pub carplay_socket: Option<String>,
    pub avc_socket: Option<String>,
    pub paired_bt_mac: Option<[u8; 6]>,
}

fn config_store() -> &'static Mutex<CarPlayConfig> {
    static CONFIG: OnceLock<Mutex<CarPlayConfig>> = OnceLock::new();
    CONFIG.get_or_init(|| Mutex::new(CarPlayConfig::default()))
}

/// Validates a canonical 36-byte UUID (`8-4-4-4-12` hex digits with hyphens).
pub fn is_valid_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return false;
            }
        } else if !c.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Parses and validates a Bluetooth MAC address (from `CarPlayPhone.java`).
///
/// Accepts 12 hex digits (`AABBCCDDEEFF`) or uniformly colon/hyphen separated pairs (`AA:BB:CC:DD:EE:FF`,
/// `AA-BB-CC-DD-EE-FF`). Rejects all-zero, broadcast (`FF:..:FF`), and Android placeholder `02:00:00:00:00:00`.
pub fn normalize_bt_mac(text: &str) -> Option<[u8; 6]> {
    let s = text.trim();
    let b = s.as_bytes();
    let hex_only: Vec<u8> = if b.len() == 12 {
        if !b.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        b.to_vec()
    } else if b.len() == 17 {
        let sep = b[2];
        if sep != b':' && sep != b'-' {
            return None;
        }
        let mut out = Vec::with_capacity(12);
        for (i, &c) in b.iter().enumerate() {
            if i % 3 == 2 {
                if c != sep {
                    return None;
                }
            } else if c.is_ascii_hexdigit() {
                out.push(c);
            } else {
                return None;
            }
        }
        out
    } else {
        return None;
    };

    let mut mac = [0u8; 6];
    for i in 0..6 {
        let hi = hex_nibble(hex_only[i * 2])?;
        let lo = hex_nibble(hex_only[i * 2 + 1])?;
        mac[i] = (hi << 4) | lo;
    }
    if mac == [0; 6] || mac == [0xff; 6] || mac == [0x02, 0x00, 0x00, 0x00, 0x00, 0x00] {
        return None;
    }
    Some(mac)
}

fn hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Reads CarPlay opt-in configuration from process environment variables. Safe to call once at `ikernel` startup.
pub fn init_from_env() {
    let enabled = std::env::var(ENV_CARPLAY_ENABLE).is_ok_and(|v| v == "1");
    let display_uuid = std::env::var(ENV_CARPLAY_DISPLAY_UUID)
        .ok()
        .or_else(|| std::env::var(ENV_IDROID_CARPLAY_DISPLAY_UUID).ok())
        .filter(|u| is_valid_uuid(u));
    let carplay_socket = std::env::var(ENV_CARPLAY_SOCKET).ok().filter(|s| !s.is_empty());
    let avc_socket =
        std::env::var(ENV_AVC_SOCKET).ok().or_else(|| std::env::var(ENV_IDROID_AVC).ok()).filter(|s| !s.is_empty());
    let paired_bt_mac = std::env::var(ENV_CARPLAY_BT_MAC).ok().and_then(|s| normalize_bt_mac(&s));

    CARPLAY_ENABLED.store(enabled, Ordering::Release);
    CARPLAY_INITIALIZED.store(true, Ordering::Release);
    if let Ok(mut cfg) = config_store().lock() {
        *cfg = CarPlayConfig { enabled, display_uuid, carplay_socket, avc_socket, paired_bt_mac };
    }
}

/// Returns `true` only when optional CarPlay support was explicitly enabled (`ONEIOS_IKERNEL_CARPLAY=1`).
#[inline]
pub fn is_enabled() -> bool {
    if !CARPLAY_INITIALIZED.load(Ordering::Acquire) {
        init_from_env();
    }
    CARPLAY_ENABLED.load(Ordering::Acquire)
}

/// Explicitly overrides the CarPlay opt-in gate (used by CLI flag parsing in `main.rs` and unit tests).
pub fn set_enabled(enabled: bool) {
    CARPLAY_ENABLED.store(enabled, Ordering::Release);
    CARPLAY_INITIALIZED.store(true, Ordering::Release);
    if let Ok(mut cfg) = config_store().lock() {
        cfg.enabled = enabled;
    }
}

/// Configures the CarPlay session and hardware AVC socket paths (e.g. from `--carplay-socket` / `--avc-socket`).
pub fn set_sockets(carplay_socket: Option<&str>, avc_socket: Option<&str>) {
    if let Ok(mut cfg) = config_store().lock() {
        cfg.carplay_socket = carplay_socket.filter(|s| !s.is_empty()).map(str::to_owned);
        cfg.avc_socket = avc_socket.filter(|s| !s.is_empty()).map(str::to_owned);
    }
}

/// Configures the CarPlay external display UUID when valid (`8-4-4-4-12`).
pub fn set_display_uuid(uuid: Option<&str>) -> bool {
    let valid = match uuid {
        Some(u) if is_valid_uuid(u) => Some(u.to_owned()),
        Some(_) => return false,
        None => None,
    };
    if let Ok(mut cfg) = config_store().lock() {
        cfg.display_uuid = valid;
    }
    true
}

/// Snapshots the active CarPlay configuration.
pub fn current_config() -> CarPlayConfig {
    if !CARPLAY_INITIALIZED.load(Ordering::Acquire) {
        init_from_env();
    }
    config_store().lock().map(|c| c.clone()).unwrap_or_default()
}

// ---- External CarPlay Display Surface Descriptor & Parallel BGRA -> 420f Scaler -------------------------------------

/// Planar memory descriptor for a single IOSurface plane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SurfacePlane {
    pub offset: u64,
    pub bytes_per_row: u64,
}

/// IOSurface layout subset required for external display scaling validation (`kernel/display_scale.h`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SurfaceLayout {
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: u64,
    pub alloc_size: u64,
    pub pixel_format: u32,
    pub plane_count: u32,
    pub bytes_per_element: u16,
    pub planes: [SurfacePlane; 2],
}

/// Negotiated external CarPlay display state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalDisplayState {
    pub display_uuid: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub active: bool,
    pub last_layout_sig: u64,
    pub frames_scaled: u64,
    pub last_pts_us: i64,
}

impl Default for ExternalDisplayState {
    fn default() -> Self {
        Self {
            display_uuid: String::new(),
            width: DEFAULT_CARPLAY_WIDTH,
            height: DEFAULT_CARPLAY_HEIGHT,
            fps: DEFAULT_CARPLAY_FPS,
            active: false,
            last_layout_sig: 0,
            frames_scaled: 0,
            last_pts_us: 0,
        }
    }
}

impl ExternalDisplayState {
    /// Updates negotiated receiver geometry, enforcing even dimensions within AVC limits.
    pub fn negotiate(&mut self, width: u32, height: u32, fps: u32) -> bool {
        if !avc_dims_valid(width, height) || !(1..=120).contains(&fps) {
            return false;
        }
        self.width = width;
        self.height = height;
        self.fps = fps;
        self.active = true;
        true
    }

    /// Records a completed surface scale and returns `true` if the `(src -> dst)` layout changed.
    pub fn record_scale(&mut self, src: &SurfaceLayout, dst: &SurfaceLayout) -> bool {
        self.frames_scaled = self.frames_scaled.saturating_add(1);
        let sig =
            ((src.width as u64) << 48) | ((src.height as u64) << 32) | ((dst.width as u64) << 16) | (dst.height as u64);
        let changed = self.last_layout_sig != sig;
        self.last_layout_sig = sig;
        changed
    }
}

fn plane_fits(length: u64, offset: u64, stride: u64, row_bytes: u64, rows: u64) -> bool {
    offset <= length && stride >= row_bytes && stride > 0 && rows <= (length - offset) / stride
}

/// Validates that `src` (packed 32-bit BGRA) and `dst` (bi-planar full-range `420f` / NV12) can be scaled safely.
///
/// Mirrors `idroid::iosurface::can_scale` from `tiann/iDroid#1370` (`kernel/display_scale.h`).
pub fn can_scale(src: &SurfaceLayout, dst: &SurfaceLayout) -> bool {
    let y = dst.planes[0];
    let uv = dst.planes[1];
    let sw = u64::from(src.width);
    let sh = u64::from(src.height);
    let dw = u64::from(dst.width);
    let dh = u64::from(dst.height);

    let y_end = match y.bytes_per_row.checked_mul(dh).and_then(|n| y.offset.checked_add(n)) {
        Some(v) => v,
        None => return false,
    };

    src.pixel_format == PIXEL_FORMAT_BGRA
        && src.plane_count == 0
        && src.bytes_per_element == 4
        && dst.pixel_format == PIXEL_FORMAT_420F
        && dst.plane_count == 2
        && src.width > 0
        && src.height > 0
        && dst.width > 0
        && dst.height > 0
        && (dst.width & 1) == 0
        && (dst.height & 1) == 0
        && src.width <= MAX_SCALE_DIM
        && src.height <= MAX_SCALE_DIM
        && dst.width <= MAX_SCALE_DIM
        && dst.height <= MAX_SCALE_DIM
        && plane_fits(src.alloc_size, 0, src.bytes_per_row, sw * 4, sh)
        && plane_fits(dst.alloc_size, y.offset, y.bytes_per_row, dw, dh)
        && y_end <= uv.offset
        && plane_fits(dst.alloc_size, uv.offset, uv.bytes_per_row, dw, dh / 2)
}

#[inline]
fn clamp_byte(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// Scales destination rows `[first_row, end_row)` from BGRA (`src`) to full-range BT.601 NV12 (`dst`).
///
/// Both `first_row` and `end_row` must be even and `end_row <= dst.height`. Matches `kernel/display_scale.h`
/// bit-for-bit: nearest-neighbor sampling with averaged 2x2 chroma pairs.
pub fn scale_bgra_to_420f_rows(
    src: &SurfaceLayout,
    src_pixels: &[u8],
    dst: &SurfaceLayout,
    dst_pixels: &mut [u8],
    first_row: u32,
    end_row: u32,
) {
    debug_assert!(can_scale(src, dst));
    debug_assert!((first_row & 1) == 0 && (end_row & 1) == 0 && end_row <= dst.height);

    let sw = src.width as usize;
    let sh = src.height as usize;
    let dw = dst.width as usize;
    let dh = dst.height as usize;
    let s_stride = src.bytes_per_row as usize;
    let y_off = dst.planes[0].offset as usize;
    let y_stride = dst.planes[0].bytes_per_row as usize;
    let uv_off = dst.planes[1].offset as usize;
    let uv_stride = dst.planes[1].bytes_per_row as usize;

    let same_width = sw == dw;
    let xmap: Vec<usize> =
        if same_width { Vec::new() } else { (0..dw).map(|x| 4 * (((2 * x + 1) * sw) / (2 * dw))).collect() };

    let (y_region, uv_region) = dst_pixels.split_at_mut(uv_off);
    let y_plane = &mut y_region[y_off..];

    let mut j = first_row as usize;
    let end = end_row as usize;
    while j < end {
        let src_row0_idx = ((2 * j + 1) * sh) / (2 * dh);
        let src_row1_idx = ((2 * (j + 1) + 1) * sh) / (2 * dh);
        let row0 = &src_pixels[src_row0_idx * s_stride..src_row0_idx * s_stride + sw * 4];
        let row1 = &src_pixels[src_row1_idx * s_stride..src_row1_idx * s_stride + sw * 4];

        let y0_start = j * y_stride;
        let y1_start = (j + 1) * y_stride;
        let uv_start = (j / 2) * uv_stride;

        let mut x = 0usize;
        while x < dw {
            let mut r = 0i32;
            let mut g = 0i32;
            let mut b = 0i32;

            for i in 0..2 {
                let off = if same_width { 4 * (x + i) } else { xmap[x + i] };
                let b0 = i32::from(row0[off]);
                let g0 = i32::from(row0[off + 1]);
                let r0 = i32::from(row0[off + 2]);
                y_plane[y0_start + x + i] = ((77 * r0 + 150 * g0 + 29 * b0 + 128) >> 8) as u8;
                r += r0;
                g += g0;
                b += b0;

                let b1 = i32::from(row1[off]);
                let g1 = i32::from(row1[off + 1]);
                let r1 = i32::from(row1[off + 2]);
                y_plane[y1_start + x + i] = ((77 * r1 + 150 * g1 + 29 * b1 + 128) >> 8) as u8;
                r += r1;
                g += g1;
                b += b1;
            }

            uv_region[uv_start + x] = clamp_byte(128 + ((-43 * r - 85 * g + 128 * b + 512) >> 10));
            uv_region[uv_start + x + 1] = clamp_byte(128 + ((128 * r - 107 * g - 21 * b + 512) >> 10));
            x += 2;
        }
        j += 2;
    }
}

/// Scales a full external display frame from BGRA to `420f` (NV12), splitting large frames (>= 1280x720) across
/// parallel worker threads so the display hot path is never single-threaded.
pub fn scale_bgra_to_420f_parallel(
    src: &SurfaceLayout,
    src_pixels: &[u8],
    dst: &SurfaceLayout,
    dst_pixels: &mut [u8],
) -> bool {
    if !can_scale(src, dst) {
        return false;
    }
    if (src_pixels.len() as u64) < src.alloc_size || (dst_pixels.len() as u64) < dst.alloc_size {
        return false;
    }

    let pixels = u64::from(dst.width) * u64::from(dst.height);
    let workers = if pixels >= PARALLEL_SCALE_PIXELS {
        std::thread::available_parallelism().map(|n| n.get().clamp(2, 4)).unwrap_or(2)
    } else {
        1
    };

    if workers <= 1 || dst.height < 4 {
        scale_bgra_to_420f_rows(src, src_pixels, dst, dst_pixels, 0, dst.height);
        return true;
    }

    let sw = src.width as usize;
    let sh = src.height as usize;
    let dw = dst.width as usize;
    let dh = dst.height as usize;
    let s_stride = src.bytes_per_row as usize;
    let y_off = dst.planes[0].offset as usize;
    let y_stride = dst.planes[0].bytes_per_row as usize;
    let uv_off = dst.planes[1].offset as usize;
    let uv_stride = dst.planes[1].bytes_per_row as usize;

    let same_width = sw == dw;
    let xmap: Vec<usize> =
        if same_width { Vec::new() } else { (0..dw).map(|x| 4 * (((2 * x + 1) * sw) / (2 * dw))).collect() };

    // Partition Y and UV regions into disjoint even-aligned bands so every worker has exclusive &mut slices.
    let total_pairs = dh / 2;
    let pairs_per_worker = total_pairs.div_ceil(workers);
    let (y_region, uv_region) = dst_pixels.split_at_mut(uv_off);
    let mut y_rem = &mut y_region[y_off..y_off + dh * y_stride];
    let mut uv_rem = &mut uv_region[..(dh / 2) * uv_stride];

    std::thread::scope(|scope| {
        let mut pair_start = 0usize;
        let xmap_ref = &xmap;
        while pair_start < total_pairs {
            let pair_count = pairs_per_worker.min(total_pairs - pair_start);
            let y_bytes = (pair_count * 2) * y_stride;
            let uv_bytes = pair_count * uv_stride;
            let (y_band, y_rest) = y_rem.split_at_mut(y_bytes);
            let (uv_band, uv_rest) = uv_rem.split_at_mut(uv_bytes);
            y_rem = y_rest;
            uv_rem = uv_rest;

            let row_start = pair_start * 2;
            scope.spawn(move || {
                for local_pair in 0..pair_count {
                    let j = row_start + local_pair * 2;
                    let src_row0_idx = ((2 * j + 1) * sh) / (2 * dh);
                    let src_row1_idx = ((2 * (j + 1) + 1) * sh) / (2 * dh);
                    let row0 = &src_pixels[src_row0_idx * s_stride..src_row0_idx * s_stride + sw * 4];
                    let row1 = &src_pixels[src_row1_idx * s_stride..src_row1_idx * s_stride + sw * 4];

                    let (y0, y1) =
                        y_band[(local_pair * 2) * y_stride..(local_pair * 2 + 2) * y_stride].split_at_mut(y_stride);
                    let uv = &mut uv_band[local_pair * uv_stride..local_pair * uv_stride + dw];

                    let mut x = 0usize;
                    while x < dw {
                        let mut r = 0i32;
                        let mut g = 0i32;
                        let mut b = 0i32;
                        for i in 0..2 {
                            let off = if same_width { 4 * (x + i) } else { xmap_ref[x + i] };
                            let b0 = i32::from(row0[off]);
                            let g0 = i32::from(row0[off + 1]);
                            let r0 = i32::from(row0[off + 2]);
                            y0[x + i] = ((77 * r0 + 150 * g0 + 29 * b0 + 128) >> 8) as u8;
                            r += r0;
                            g += g0;
                            b += b0;
                        }
                        let mut r2 = 0i32;
                        let mut g2 = 0i32;
                        let mut b2 = 0i32;
                        for i in 0..2 {
                            let off = if same_width { 4 * (x + i) } else { xmap_ref[x + i] };
                            let b1 = i32::from(row1[off]);
                            let g1 = i32::from(row1[off + 1]);
                            let r1 = i32::from(row1[off + 2]);
                            y1[x + i] = ((77 * r1 + 150 * g1 + 29 * b1 + 128) >> 8) as u8;
                            r2 += r1;
                            g2 += g1;
                            b2 += b1;
                        }
                        let rt = r + r2;
                        let gt = g + g2;
                        let bt = b + b2;
                        uv[x] = clamp_byte(128 + ((-43 * rt - 85 * gt + 128 * bt + 512) >> 10));
                        uv[x + 1] = clamp_byte(128 + ((128 * rt - 107 * gt - 21 * bt + 512) >> 10));
                        x += 2;
                    }
                }
            });
            pair_start += pair_count;
        }
    });
    true
}

/// Inline payload size of `AppleM2ScalerCSCDriver` selector 1 (`IOSurfaceAcceleratorTransformSurface`).
pub const SCALER_TRANSFORM_INBAND_LEN: usize = 432;

/// Parsed `AppleM2ScalerCSCDriver` transform request (from `kernel/iokit.cpp` in `tiann/iDroid#1370`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalerTransformRequest {
    pub src_surface_id: u32,
    pub dst_surface_id: u32,
    pub event_port: u32,
    pub ready_value: u64,
    pub release_value: u64,
}

impl ScalerTransformRequest {
    /// Whether this request carries a valid producer->scaler->producer shared-event fence.
    #[inline]
    pub fn is_fenced(&self) -> bool {
        self.event_port != 0 && self.ready_value != 0 && self.release_value > self.ready_value
    }
}

/// Parses a 432-byte `AppleM2ScalerCSCDriver` selector-1 inline payload.
pub fn parse_scaler_transform(inband: &[u8]) -> Option<ScalerTransformRequest> {
    if inband.len() != SCALER_TRANSFORM_INBAND_LEN {
        return None;
    }
    let src_surface_id = u32::from_le_bytes(inband[0..4].try_into().ok()?);
    let dst_surface_id = u32::from_le_bytes(inband[4..8].try_into().ok()?);
    let event_port = u32::from_le_bytes(inband[120..124].try_into().ok()?);
    let ready_value = u64::from_le_bytes(inband[128..136].try_into().ok()?);
    let release_value = u64::from_le_bytes(inband[136..144].try_into().ok()?);
    if src_surface_id == 0 || dst_surface_id == 0 || src_surface_id == dst_surface_id {
        return None;
    }
    Some(ScalerTransformRequest { src_surface_id, dst_surface_id, event_port, ready_value, release_value })
}

/// Clean IOKit hook for `AppleM2ScalerCSCDriver` selector 1. Returns `None` when CarPlay is disabled.
pub fn iokit_handle_scaler_transform(selector: u32, async_call: bool, inband: &[u8]) -> Option<ScalerTransformRequest> {
    if !is_enabled() || async_call || selector != 1 {
        return None;
    }
    parse_scaler_transform(inband)
}

// ---- CarPlay HID Digitizer Parser, Contact Decoder, Touch Mapping & Report Queue ------------------------------------

/// One touch contact decoded from a CarPlay HID digitizer report (`kernel/hid_digitizer.h`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DigitizerContact {
    pub down: bool,
    pub x: u16,
    pub y: u16,
}

/// Parsed CarPlay HID touchscreen descriptor (`1..=2` Finger collections).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DigitizerScreen {
    pub count: u8,
    pub xmax: u16,
    pub ymax: u16,
}

impl DigitizerScreen {
    /// Decodes a `6 * count`-byte CarPlay HID digitizer report without mutating state on malformed input.
    pub fn decode(&self, data: &[u8]) -> Option<[DigitizerContact; 2]> {
        let count = usize::from(self.count);
        if count == 0 || count > 2 || data.len() != 6 * count {
            return None;
        }
        let mut staged = [DigitizerContact::default(); 2];
        let mut seen = 0u32;
        for off in (0..data.len()).step_by(6) {
            let chunk = &data[off..off + 6];
            let index = usize::from(chunk[0]);
            if index >= count || (seen & (1u32 << index)) != 0 || chunk[1] > 1 {
                return None;
            }
            seen |= 1u32 << index;
            let x = u16::from_le_bytes([chunk[2], chunk[3]]);
            let y = u16::from_le_bytes([chunk[4], chunk[5]]);
            if x > self.xmax || y > self.ymax {
                return None;
            }
            staged[index] = DigitizerContact { down: chunk[1] != 0, x, y };
        }
        Some(staged)
    }

    /// Maps one receiver contact coordinate into clamped normalized `[0.0, 1.0]` IOHIDEvent space.
    pub fn normalize(&self, contact: DigitizerContact) -> (f32, f32) {
        let nx = if self.xmax > 0 { (f32::from(contact.x) / f32::from(self.xmax)).clamp(0.0, 1.0) } else { 0.0 };
        let ny = if self.ymax > 0 { (f32::from(contact.y) / f32::from(self.ymax)).clamp(0.0, 1.0) } else { 0.0 };
        (nx, ny)
    }
}

/// Parses a USB HID 1.11 short-item report descriptor for a CarPlay digitizer (`kernel/hid_digitizer.h`).
///
/// Requires Digitizers Touchscreen (`0x0d0004`, Application collection) enclosing 1 or 2 Finger (`0x0d0022`, Logical)
/// collections with exact transducer layout: Index (8b), Touch (1b, max 1), 7b constant padding, X (16b), Y (16b).
pub fn parse_hid_digitizer(mut items: &[u8]) -> Option<DigitizerScreen> {
    const USAGES: [u32; 5] = [0x0d0038, 0x0d0033, 0, 0x010030, 0x010031];
    const WIDTHS: [u32; 5] = [8, 1, 1, 16, 16];

    let mut s = DigitizerScreen::default();
    let mut depth = 0u32;
    let mut page = 0u32;
    let mut usage = 0u32;
    let mut bits = 0u32;
    let mut count = 0u32;
    let mut maximum = 0u32;
    let mut field = 0usize;

    while !items.is_empty() {
        let tag = items[0];
        let mut n = usize::from(tag & 3);
        if n == 3 {
            n = 4;
        }
        if items.len() <= n {
            return None;
        }
        let mut value = 0u32;
        for i in 0..n {
            value |= u32::from(items[1 + i]) << (8 * i);
        }
        items = &items[n + 1..];

        match tag & 0xfc {
            0x04 => page = value,
            0x08 => {
                if usage != 0 || value > 65535 || page > 65535 {
                    return None;
                }
                usage = (page << 16) | value;
            }
            0x14 => {
                if value != 0 {
                    return None;
                }
            }
            0x24 => maximum = value,
            0x74 => bits = value,
            0x94 => count = value,
            0xa0 => {
                if depth == 0 {
                    if usage != 0x0d0004 || value != 1 {
                        return None;
                    }
                } else if depth != 1 || usage != 0x0d0022 || value != 2 || s.count >= 2 {
                    return None;
                }
                depth += 1;
                usage = 0;
                field = 0;
            }
            0xc0 => {
                if n != 0 || usage != 0 || depth == 0 {
                    return None;
                }
                depth -= 1;
                if depth == 0 {
                    return (items.is_empty() && s.count > 0).then_some(s);
                }
                if field != 5 {
                    return None;
                }
                s.count += 1;
            }
            0x80 => {
                if depth != 2 || field >= 5 {
                    return None;
                }
                let expected_count = if field == 2 { 7 } else { 1 };
                let expected_val = if field == 2 { 3 } else { 2 };
                if usage != USAGES[field] || bits != WIDTHS[field] || count != expected_count || value != expected_val {
                    return None;
                }
                if field == 1 && maximum != 1 {
                    return None;
                }
                if field >= 3 {
                    if maximum == 0 || maximum > 65535 {
                        return None;
                    }
                    let limit = if field == 3 { &mut s.xmax } else { &mut s.ymax };
                    if s.count > 0 && u32::from(*limit) != maximum {
                        return None;
                    }
                    *limit = maximum as u16;
                }
                usage = 0;
                field += 1;
            }
            _ => return None,
        }
    }
    None
}

/// Validates a HandleReport Mach absolute timestamp against receipt time (`< rate / 4`), falling back to `received`.
#[inline]
pub const fn sample_time(stamp: u64, received: u64, rate: u64) -> u64 {
    if stamp != 0 && stamp <= received && (received - stamp) < rate / 4 {
        stamp
    } else {
        received
    }
}

/// Unified user HID report queued between `IOHIDResource` and the event reader (`kernel/hid_digitizer.h`).
///
/// A report with `screen.count == 0` represents a consumer-control button press/release; `screen.count > 0`
/// represents a CarPlay external touchscreen report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DigitizerReport {
    pub timestamp: u64,
    pub down: bool,
    pub screen: DigitizerScreen,
    pub contacts: [DigitizerContact; 2],
    pub cancel: bool,
}

impl DigitizerReport {
    #[inline]
    pub const fn active_mask(&self) -> u32 {
        (self.contacts[0].down as u32) | ((self.contacts[1].down as u32) << 1)
    }

    #[inline]
    pub const fn same_contacts(&self, other: &Self) -> bool {
        !self.cancel
            && !other.cancel
            && self.screen.count > 0
            && self.screen.count == other.screen.count
            && self.screen.xmax == other.screen.xmax
            && self.screen.ymax == other.screen.ymax
            && self.active_mask() == other.active_mask()
    }
}

/// Bounded FIFO report queue that coalesces monotone drag backlogs while reserving space for lifts and cancels.
#[derive(Clone, Debug)]
pub struct DigitizerReportQueue {
    head: usize,
    count: usize,
    pending: [DigitizerReport; Self::CAPACITY],
}

impl Default for DigitizerReportQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl DigitizerReportQueue {
    pub const CAPACITY: usize = 32;

    pub const fn new() -> Self {
        Self {
            head: 0,
            count: 0,
            pending: [DigitizerReport {
                timestamp: 0,
                down: false,
                screen: DigitizerScreen { count: 0, xmax: 0, ymax: 0 },
                contacts: [DigitizerContact { down: false, x: 0, y: 0 }; 2],
                cancel: false,
            }; Self::CAPACITY],
        }
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.count
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn back(&self, n: usize) -> &DigitizerReport {
        &self.pending[(self.head + self.count - n) % Self::CAPACITY]
    }

    fn back_mut(&mut self, n: usize) -> &mut DigitizerReport {
        let idx = (self.head + self.count - n) % Self::CAPACITY;
        &mut self.pending[idx]
    }

    /// Pushes a report. When the reader lags behind on continuous movement, overwrites the latest move sample while
    /// keeping the initial press, first movement, direction reversals, finger transitions, lifts, and cancels.
    pub fn push(&mut self, r: DigitizerReport, has_screen: bool) -> bool {
        if self.count >= 3
            && r.active_mask() != 0
            && r.same_contacts(self.back(1))
            && r.same_contacts(self.back(2))
            && r.same_contacts(self.back(3))
        {
            let mut reverse = false;
            for (i, &c) in r.contacts.iter().enumerate().take(usize::from(r.screen.count)) {
                if !c.down {
                    continue;
                }
                let a = self.back(2).contacts[i];
                let b = self.back(1).contacts[i];
                let dot = (i64::from(b.x) - i64::from(a.x)) * (i64::from(c.x) - i64::from(b.x))
                    + (i64::from(b.y) - i64::from(a.y)) * (i64::from(c.y) - i64::from(b.y));
                if dot < 0 {
                    reverse = true;
                }
            }
            if !reverse {
                *self.back_mut(1) = r;
                return true;
            }
        }

        let reserved = if !has_screen || r.cancel {
            0
        } else if r.screen.count > 0 && r.active_mask() == 0 {
            1
        } else {
            2
        };
        if self.count >= Self::CAPACITY - reserved {
            return false;
        }
        let idx = (self.head + self.count) % Self::CAPACITY;
        self.pending[idx] = r;
        self.count += 1;
        true
    }

    pub fn pop(&mut self) -> Option<DigitizerReport> {
        if self.count == 0 {
            return None;
        }
        let r = self.pending[self.head];
        self.head = (self.head + 1) % Self::CAPACITY;
        self.count -= 1;
        Some(r)
    }
}

/// Phase emitted to `iokit::touch_from_host` for external CarPlay touches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    Began = 0,
    Moved = 1,
    Ended = 2,
    Cancelled = 3,
}

/// Mapped external touch transition ready for IOKit HID injection.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MappedExternalTouch {
    pub finger: u32,
    pub phase: TouchPhase,
    pub x: f32,
    pub y: f32,
    pub report_time: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct TrackedFinger {
    down: bool,
    x: f32,
    y: f32,
}

/// Tracks up to 5 external CarPlay touch contacts independently from the phone's primary panel contacts.
#[derive(Clone, Debug, Default)]
pub struct ExternalTouchTracker {
    fingers: [TrackedFinger; 5],
}

impl ExternalTouchTracker {
    pub const fn new() -> Self {
        Self { fingers: [TrackedFinger { down: false, x: 0.0, y: 0.0 }; 5] }
    }

    /// Converts a decoded `DigitizerReport` into concrete contact transitions (`Began`/`Moved`/`Ended`/`Cancelled`).
    pub fn apply_report(&mut self, report: &DigitizerReport) -> Vec<MappedExternalTouch> {
        let mut out = Vec::new();
        let count = usize::from(report.screen.count).min(2);
        for i in 0..count {
            let f = &mut self.fingers[i];
            let c = report.contacts[i];
            if !c.down && !f.down {
                continue;
            }
            let (x, y) = if c.down { report.screen.normalize(c) } else { (f.x, f.y) };
            if c.down && f.down && f.x == x && f.y == y {
                continue;
            }
            let phase = if c.down {
                if f.down {
                    TouchPhase::Moved
                } else {
                    TouchPhase::Began
                }
            } else if report.cancel {
                TouchPhase::Cancelled
            } else {
                TouchPhase::Ended
            };
            f.down = c.down;
            f.x = x;
            f.y = y;
            out.push(MappedExternalTouch { finger: i as u32, phase, x, y, report_time: report.timestamp });
        }
        out
    }

    /// Cancels all active external contacts (e.g. on CarPlay session disconnect or teardown).
    pub fn cancel_all(&mut self, timestamp: u64) -> Vec<MappedExternalTouch> {
        let mut out = Vec::new();
        for (i, f) in self.fingers.iter_mut().enumerate() {
            if f.down {
                f.down = false;
                out.push(MappedExternalTouch {
                    finger: i as u32,
                    phase: TouchPhase::Cancelled,
                    x: f.x,
                    y: f.y,
                    report_time: timestamp,
                });
            }
        }
        out
    }
}

/// Properties published on the virtual `external-touchscreen` `IOHIDEventDriver` node when CarPlay is enabled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalHidDeviceProperties {
    pub name: &'static str,
    pub transport: &'static str,
    pub product: &'static str,
    pub manufacturer: &'static str,
    pub display_uuid: String,
    pub built_in: bool,
    pub is_carplay_device: bool,
}

/// IOKit startup hook: returns external touchscreen node properties only when CarPlay is enabled and a valid
/// 36-byte display UUID is configured (`ONEIOS_IKERNEL_CARPLAY=1` + `ONEIOS_CARPLAY_DISPLAY_UUID=...`).
pub fn iokit_external_touch_props() -> Option<ExternalHidDeviceProperties> {
    if !is_enabled() {
        return None;
    }
    let uuid = current_config().display_uuid?;
    Some(ExternalHidDeviceProperties {
        name: "external-touchscreen",
        transport: "CarPlay",
        product: "External Touchscreen",
        manufacturer: "OneiOS",
        display_uuid: uuid,
        built_in: false,
        is_carplay_device: true,
    })
}

/// Hostlink/HID helper: maps a raw `(x, y)` coordinate on a CarPlay receiver of `width x height` to `[0.0, 1.0]`.
pub fn hostlink_map_external_touch(x: u16, y: u16, width: u32, height: u32) -> (f32, f32) {
    let nx = if width > 1 { (f32::from(x) / (width.saturating_sub(1)) as f32).clamp(0.0, 1.0) } else { 0.0 };
    let ny = if height > 1 { (f32::from(y) / (height.saturating_sub(1)) as f32).clamp(0.0, 1.0) } else { 0.0 };
    (nx, ny)
}

// ---- iAP2 / Accessory Session Bridge State, Accessory Route & Darwin TCP_INFO ---------------------------------------

/// Wire protocol magic for `<scratch>/carplay.sock` (`OCPL`: OneiOS CarPlay Link).
pub const CARPLAY_WIRE_MAGIC: [u8; 4] = *b"OCPL";
pub const CARPLAY_WIRE_HEADER_LEN: usize = 8;
pub const CARPLAY_WIRE_MAX_PAYLOAD: usize = 65536;

pub const WIRE_CP_HELLO: u16 = 0x0001;
pub const WIRE_CP_STATE: u16 = 0x0002;
pub const WIRE_CP_IAP_DATA: u16 = 0x0003;
pub const WIRE_CP_ROUTE_REGISTER: u16 = 0x0004;
pub const WIRE_CP_TOUCH_EVENT: u16 = 0x0005;
pub const WIRE_CP_UDP_RELAY: u16 = 0x0006;
pub const WIRE_CP_TCP_OPEN: u16 = 0x0007;
pub const WIRE_CP_TCP_DATA: u16 = 0x0008;
pub const WIRE_CP_TCP_CLOSE: u16 = 0x0009;
pub const WIRE_CP_TEARDOWN: u16 = 0x000A;

/// Encodes one `OCPL` wire frame (`[b'O', b'C', b'P', b'L', kind_lo, kind_hi, len_lo, len_hi, payload...]`).
pub fn encode_wire_frame(kind: u16, payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() > CARPLAY_WIRE_MAX_PAYLOAD {
        return None;
    }
    let mut out = Vec::with_capacity(CARPLAY_WIRE_HEADER_LEN + payload.len());
    out.extend_from_slice(&CARPLAY_WIRE_MAGIC);
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

/// Error returned when an `OCPL` wire frame header is malformed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireFrameError;

/// Decoded `OCPL` frame slice: `(kind, payload, consumed_bytes)`.
pub type DecodedWireFrame<'a> = (u16, &'a [u8], usize);

/// Decodes the first complete `OCPL` frame from `buf`, returning `(kind, payload_slice, consumed_bytes)`.
pub fn decode_wire_frame(buf: &[u8]) -> Result<Option<DecodedWireFrame<'_>>, WireFrameError> {
    if buf.len() < CARPLAY_WIRE_HEADER_LEN {
        return Ok(None);
    }
    if buf[0..4] != CARPLAY_WIRE_MAGIC {
        return Err(WireFrameError);
    }
    let kind = u16::from_le_bytes([buf[4], buf[5]]);
    let len = usize::from(u16::from_le_bytes([buf[6], buf[7]]));
    if len > CARPLAY_WIRE_MAX_PAYLOAD {
        return Err(WireFrameError);
    }
    let total = CARPLAY_WIRE_HEADER_LEN + len;
    if buf.len() < total {
        return Ok(None);
    }
    Ok(Some((kind, &buf[CARPLAY_WIRE_HEADER_LEN..total], total)))
}

/// Parses an SDP `ServiceSearchAttributeResponse` (`IapSdp.java::parse`) to extract the RFCOMM channel (`1..=30`)
/// advertised for the Wireless iAP2 phone service.
pub fn parse_iap_sdp_rfcomm_channel(p: &[u8]) -> Option<u8> {
    if p.len() < 12 || p[4] != 7 || p[5] != 0 || p[6] != 1 || p[p.len() - 1] != 0 {
        return None;
    }
    let bytes = usize::from(u16::from_be_bytes([p[9], p[10]]));
    let param_len = usize::from(u16::from_be_bytes([p[7], p[8]]));
    if bytes != p.len() - 12 || param_len != bytes + 3 {
        return None;
    }
    let end = p.len() - 1;
    let mut i = 11;
    while i + 6 < end {
        if p[i] == 0x35
            && p[i + 1] == 5
            && p[i + 2] == 0x19
            && p[i + 3] == 0
            && p[i + 4] == 3
            && p[i + 5] == 8
            && p[i + 6] > 0
            && p[i + 6] <= 30
        {
            return Some(p[i + 6]);
        }
        i += 1;
    }
    None
}

/// High-level wireless CarPlay / iAP2 accessory session lifecycle state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum AccessorySessionState {
    #[default]
    Idle = 0,
    Discovering = 1,
    IapHandshake = 2,
    WifiHandover = 3,
    Streaming = 4,
    TearingDown = 5,
}

impl AccessorySessionState {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Discovering,
            2 => Self::IapHandshake,
            3 => Self::WifiHandover,
            4 => Self::Streaming,
            5 => Self::TearingDown,
            _ => Self::Idle,
        }
    }
}

/// Confirmed on-link CarPlay receiver endpoint on `wlan0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessoryEndpoint {
    pub addr: IpAddr,
    pub port: u16,
    pub iface_index: u32,
    pub active: bool,
}

/// Parsed accessory route directive matching `kernel/accessory_route.h` (`IDR1` 63 bytes or `IDR2` 32 bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccessoryRouteDirective {
    /// Direct same-UID socket-bind route (`IDR1`, 63 bytes).
    DirectBind { addr: IpAddr, port: u16, iface_index: u32, abstract_socket: String },
    /// Loopback authenticated relay route (`IDR2`, 32 bytes).
    Relay { addr: IpAddr, port: u16, iface_index: u32, relay_port: u16 },
}

impl AccessoryRouteDirective {
    pub const IDR1_LEN: usize = 63;
    pub const IDR2_LEN: usize = 32;

    pub fn parse(raw: &[u8]) -> Option<Self> {
        if raw.len() == Self::IDR1_LEN && &raw[0..4] == b"IDR1" {
            let addr = parse_directive_ip(raw[4], &raw[5..21])?;
            let port = u16::from_be_bytes([raw[21], raw[22]]);
            let iface_index = u32::from_be_bytes([raw[23], raw[24], raw[25], raw[26]]);
            let socket_name = std::str::from_utf8(&raw[27..63]).ok()?.to_owned();
            if !is_valid_uuid(&socket_name) {
                return None;
            }
            return Some(Self::DirectBind { addr, port, iface_index, abstract_socket: socket_name });
        }
        if raw.len() == Self::IDR2_LEN && &raw[0..4] == b"IDR2" {
            let addr = parse_directive_ip(raw[4], &raw[5..21])?;
            let port = u16::from_be_bytes([raw[21], raw[22]]);
            let iface_index = u32::from_be_bytes([raw[23], raw[24], raw[25], raw[26]]);
            let relay_port = u16::from_be_bytes([raw[27], raw[28]]);
            return Some(Self::Relay { addr, port, iface_index, relay_port });
        }
        None
    }

    pub fn matches_destination(&self, dest: IpAddr, dest_port: u16) -> bool {
        if dest.is_loopback() || dest.is_unspecified() || dest.is_multicast() {
            return false;
        }
        match *self {
            Self::DirectBind { addr, port, .. } | Self::Relay { addr, port, .. } => addr == dest && port == dest_port,
        }
    }

    pub fn iface_index(&self) -> u32 {
        match *self {
            Self::DirectBind { iface_index, .. } | Self::Relay { iface_index, .. } => iface_index,
        }
    }

    pub fn is_withdrawn(&self) -> bool {
        self.iface_index() == 0
    }
}

fn parse_directive_ip(len: u8, bytes: &[u8]) -> Option<IpAddr> {
    match len {
        4 => Some(IpAddr::V4(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]))),
        16 => {
            let octets: [u8; 16] = bytes.try_into().ok()?;
            Some(IpAddr::V6(Ipv6Addr::from(octets)))
        }
        _ => None,
    }
}

/// Guest-side CarPlay / iAP2 session state tracker shared across `iokit`, `bsd_net`, and `hostlink` hooks.
#[derive(Clone, Debug, Default)]
pub struct CarPlaySessionState {
    pub state: AccessorySessionState,
    pub display: ExternalDisplayState,
    pub touch: ExternalTouchTracker,
    pub endpoint: Option<AccessoryEndpoint>,
    pub iap_rfcomm_channel: Option<u8>,
    pub iap_rx_bytes: u64,
    pub iap_tx_bytes: u64,
}

impl CarPlaySessionState {
    /// Checks whether an outbound TCP `connect()` in `bsd_net.rs` targets the registered on-link CarPlay receiver.
    pub fn should_route_connect(&self, dest: IpAddr, port: u16) -> Option<u32> {
        if !is_enabled() || dest.is_loopback() || dest.is_unspecified() || dest.is_multicast() {
            return None;
        }
        let ep = self.endpoint?;
        if ep.active && ep.addr == dest && ep.port == port && ep.iface_index != 0 {
            Some(ep.iface_index)
        } else {
            None
        }
    }

    /// Resets session state cleanly on disconnect / teardown.
    pub fn reset(&mut self, timestamp: u64) -> Vec<MappedExternalTouch> {
        self.state = AccessorySessionState::Idle;
        self.display.active = false;
        self.endpoint = None;
        self.iap_rfcomm_channel = None;
        self.touch.cancel_all(timestamp)
    }
}

/// Arm64 Darwin `TCP_INFO` (`0x200`) prefix matching XNU `bsd/netinet/tcp_private.h` and `kernel/tcp_info.h`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DarwinTcpInfo {
    pub state: u8,
    pub options: u8,
    pub snd_scale: u8,
    pub rcv_scale: u8,
    pub flags: u32,
    pub rto: u32,
    pub snd_mss: u32,
    pub rcv_mss: u32,
    pub rttcur: u32,
    pub srtt: u32,
    pub rttvar: u32,
    pub rttbest: u32,
    pub ssthresh: u32,
    pub cwnd: u32,
    pub rcv_space: u32,
    pub snd_wnd: u32,
    pub snd_nxt: u32,
    pub rcv_nxt: u32,
    pub last_outif: u32,
    pub snd_sbbytes: u32,
    pub pad: u32,
    pub txpackets: u64,
    pub txbytes: u64,
    pub txretransmitbytes: u64,
    pub txunacked: u64,
    pub rxpackets: u64,
    pub rxbytes: u64,
    pub rxduplicatebytes: u64,
    pub rxoutoforderbytes: u64,
    pub snd_bw: u64,
    pub reserved: [u64; 5],
    pub wifi_rxpackets: u64,
    pub wifi_rxbytes: u64,
    pub wifi_txpackets: u64,
    pub wifi_txbytes: u64,
    pub tail: [u64; 5],
}

const _: () = {
    assert!(offset_of!(DarwinTcpInfo, snd_sbbytes) == 64);
    assert!(offset_of!(DarwinTcpInfo, txunacked) == 96);
    assert!(offset_of!(DarwinTcpInfo, snd_bw) == 136);
    assert!(offset_of!(DarwinTcpInfo, wifi_rxpackets) == 184);
    assert!(size_of::<DarwinTcpInfo>() == 256);
};

/// Public arm64 tcp_connection_info (TCP_CONNECTION_INFO, 0x106). It is not
/// a prefix of the private TCP_INFO. Include both padding fields for copyout.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DarwinTcpConnectionInfo {
    state: u8,
    snd_scale: u8,
    rcv_scale: u8,
    pad: u8,
    options: u32,
    flags: u32,
    rto: u32,
    maxseg: u32,
    snd_ssthresh: u32,
    snd_cwnd: u32,
    snd_wnd: u32,
    snd_sbbytes: u32,
    rcv_wnd: u32,
    rttcur: u32,
    srtt: u32,
    rttvar: u32,
    pad2: u32,
    txpackets: u64,
    txbytes: u64,
    txretransmitbytes: u64,
    rxpackets: u64,
    rxbytes: u64,
    rxoutoforderbytes: u64,
    txretransmitpackets: u64,
}

const _: () = {
    assert!(offset_of!(DarwinTcpConnectionInfo, txpackets) == 56);
    assert!(size_of::<DarwinTcpConnectionInfo>() == 112);
};

impl DarwinTcpInfo {
    pub fn connection_info(&self, total_retransmits: u32) -> DarwinTcpConnectionInfo {
        DarwinTcpConnectionInfo {
            state: self.state,
            snd_scale: self.snd_scale,
            rcv_scale: self.rcv_scale,
            pad: 0,
            options: self.options.into(),
            flags: self.flags,
            rto: self.rto,
            maxseg: self.snd_mss,
            snd_ssthresh: self.ssthresh,
            snd_cwnd: self.cwnd,
            snd_wnd: self.snd_wnd,
            snd_sbbytes: self.snd_sbbytes,
            rcv_wnd: self.rcv_space,
            rttcur: self.rttcur,
            srtt: self.srtt,
            rttvar: self.rttvar,
            pad2: 0,
            txpackets: self.txpackets,
            txbytes: self.txbytes,
            txretransmitbytes: self.txretransmitbytes,
            rxpackets: self.rxpackets,
            rxbytes: self.rxbytes,
            rxoutoforderbytes: self.rxoutoforderbytes,
            txretransmitpackets: total_retransmits.into(),
        }
    }
}

/// Platform-independent snapshot of Linux `struct tcp_info` fields needed to build [`DarwinTcpInfo`].
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxTcpSnapshot {
    pub state: u8,
    pub ca_state: u8,
    pub options: u8,
    pub snd_wscale: u8,
    pub rcv_wscale: u8,
    pub rto_us: u32,
    pub snd_mss: u32,
    pub rcv_mss: u32,
    pub rtt_us: u32,
    pub rttvar_us: u32,
    pub min_rtt_us: u32,
    pub snd_ssthresh: u32,
    pub snd_cwnd: u32,
    pub rcv_space: u32,
    pub rcv_wnd: Option<u32>,
    pub snd_wnd: u32,
    pub segs_out: u64,
    pub segs_in: u64,
    pub bytes_sent: u64,
    pub bytes_retrans: u64,
    pub bytes_received: u64,
    pub notsent_bytes: u32,
    pub delivery_rate_bytes_per_sec: u64,
}

/// Translates Linux `TCP_INFO` metrics into Darwin `TCP_INFO` (`0x200`) (ported from `kernel/tcp_info.h`).
pub fn translate_tcp_info(t: &LinuxTcpSnapshot, queued_bytes: u32, darwin_iface: u32) -> DarwinTcpInfo {
    const STATES: [u8; 13] = [0, 4, 2, 3, 6, 9, 10, 0, 5, 8, 1, 7, 3];
    const TCP_CA_RECOVERY: u8 = 3;

    let window = |segments: u32| -> u32 {
        let bytes = u64::from(segments).saturating_mul(u64::from(t.snd_mss));
        bytes.min(u64::from(u32::MAX)) as u32
    };

    let srtt = (u64::from(t.rtt_us).saturating_add(999) / 1000) as u32;
    let txunacked = u64::from(queued_bytes.saturating_sub(t.notsent_bytes));
    let snd_bw = t.delivery_rate_bytes_per_sec.saturating_mul(8);

    let mut d = DarwinTcpInfo {
        state: STATES.get(usize::from(t.state)).copied().unwrap_or(0),
        options: t.options & 15,
        snd_scale: t.snd_wscale,
        rcv_scale: t.rcv_wscale,
        flags: u32::from(t.ca_state == TCP_CA_RECOVERY),
        rto: t.rto_us / 1000,
        snd_mss: t.snd_mss,
        rcv_mss: t.rcv_mss,
        rttcur: srtt,
        srtt,
        rttvar: t.rttvar_us / 1000,
        rttbest: t.min_rtt_us / 1000,
        ssthresh: window(t.snd_ssthresh),
        cwnd: window(t.snd_cwnd),
        rcv_space: t.rcv_wnd.unwrap_or(t.rcv_space),
        snd_wnd: t.snd_wnd,
        snd_nxt: t.bytes_sent.wrapping_sub(t.bytes_retrans) as u32,
        rcv_nxt: t.bytes_received as u32,
        last_outif: darwin_iface,
        snd_sbbytes: queued_bytes,
        pad: 0,
        txpackets: t.segs_out,
        txbytes: t.bytes_sent,
        txretransmitbytes: t.bytes_retrans,
        txunacked,
        rxpackets: t.segs_in,
        rxbytes: t.bytes_received,
        rxduplicatebytes: 0,
        rxoutoforderbytes: 0,
        snd_bw,
        reserved: [0; 5],
        wifi_rxpackets: 0,
        wifi_rxbytes: 0,
        wifi_txpackets: 0,
        wifi_txbytes: 0,
        tail: [0; 5],
    };
    if matches!(darwin_iface, crate::bsd_if::IFINDEX_WIFI | crate::bsd_if::IFINDEX_AWDL) {
        d.wifi_rxpackets = d.rxpackets;
        d.wifi_rxbytes = d.rxbytes;
        d.wifi_txpackets = d.txpackets;
        d.wifi_txbytes = d.txbytes;
    }
    d
}

// ---- Guest VideoToolbox / Hardware AVC Encoder Socket Client (`<scratch>/avc.sock`) ---------------------------------

/// Handshake magic sent by `xnuhost`'s `<scratch>/avc.sock` alongside the `SCM_RIGHTS` shared-memory memfd.
pub const AVC_HANDSHAKE_MAGIC: [u8; 4] = *b"OAVC";
pub const AVC_PROTOCOL_VERSION: u32 = 1;
pub const AVC_MAX_WIDTH: u32 = 4096;
pub const AVC_MAX_HEIGHT: u32 = 2160;
pub const AVC_INPUT_MAX: usize = (AVC_MAX_WIDTH as usize) * (AVC_MAX_HEIGHT as usize) * 3 / 2;
pub const AVC_OUTPUT_MAX: usize = 4 * 1024 * 1024;
pub const AVC_SHM_SIZE: usize = AVC_INPUT_MAX + AVC_OUTPUT_MAX;

/// Validates H.264 encode dimensions (`16..=4096` x `16..=2160`, both even; `kernel/avc_protocol.h`).
#[inline]
pub const fn avc_dims_valid(w: u32, h: u32) -> bool {
    w >= 16 && h >= 16 && (w & 1) == 0 && (h & 1) == 0 && w <= AVC_MAX_WIDTH && h <= AVC_MAX_HEIGHT
}

/// Handshake message sent by the host `avc.sock` server over `SOCK_SEQPACKET` with 1 `SCM_RIGHTS` memfd.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcHandshake {
    pub magic: [u8; 4],
    pub version: u32,
    pub input_cap: u32,
    pub output_cap: u32,
}

/// Per-frame encode request sent over `SOCK_SEQPACKET` (`kernel/avc_protocol.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AvcFrameRequest {
    pub pts_us: i64,
    pub width: u32,
    pub height: u32,
    pub idr: u32,
    pub sequence: u32,
}

/// Per-frame encode reply returned over `SOCK_SEQPACKET` (`kernel/avc_protocol.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AvcFrameReply {
    pub bytes: u32,
    pub sequence: u32,
}

/// Private guest<->ikernel ABI struct shared with `guest/vt_bridge.c` (`kernel/vt_bridge.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VtBridgeFrame {
    pub session: u64,
    pub width: u64,
    pub height: u64,
    pub y_stride: u64,
    pub uv_stride: u64,
    pub y: u64,
    pub uv: u64,
    pub pts_us: i64,
    pub force: u32,
    pub idr: u32,
    pub bytes: u64,
    pub sps_len: u64,
    pub pps_len: u64,
    pub sps: [u8; 1024],
    pub pps: [u8; 1024],
}

impl Default for VtBridgeFrame {
    fn default() -> Self {
        Self {
            session: 0,
            width: 0,
            height: 0,
            y_stride: 0,
            uv_stride: 0,
            y: 0,
            uv: 0,
            pts_us: 0,
            force: 0,
            idr: 0,
            bytes: 0,
            sps_len: 0,
            pps_len: 0,
            sps: [0u8; 1024],
            pps: [0u8; 1024],
        }
    }
}

const _: () = {
    assert!(size_of::<VtBridgeFrame>() == 2144);
    assert!(offset_of!(VtBridgeFrame, idr) == 68);
    assert!(offset_of!(VtBridgeFrame, sps) == 96);
    assert!(offset_of!(VtBridgeFrame, pps) == 1120);
};

/// Returns `true` only for guest processes permitted to invoke the screen-streaming VT bridge (`0x7f10`).
pub fn is_vt_bridge_caller(exe_path: &str) -> bool {
    matches!(exe_path, "/usr/libexec/backboardd" | "/usr/libexec/airplayd" | "/usr/sbin/airplayd")
}

/// Stateful Annex-B -> 4-byte AVCC length-prefixed access-unit converter (`kernel/vt_bridge.h`).
///
/// Extracts SPS (NAL type 7) and PPS (NAL type 8) for `CMVideoFormatDescription`, preserves emulation-prevention
/// bytes inside slices, detects IDR (type 5) vs non-IDR (type 1), and rejects malformed NAL headers.
#[derive(Clone, Debug, Default)]
pub struct VtStreamConverter {
    pub session: u64,
    pub width: u32,
    pub height: u32,
    pub last_pts: i64,
    pub disabled: bool,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

impl VtStreamConverter {
    pub fn reset_for(&mut self, session: u64, width: u32, height: u32) -> bool {
        let changed = self.session != session || self.width != width || self.height != height;
        if changed {
            self.session = session;
            self.width = width;
            self.height = height;
            self.disabled = false;
            self.sps.clear();
            self.pps.clear();
        }
        changed
    }

    /// Advances monotonically increasing microsecond PTS, guarding against `i64::MAX` overflow.
    pub fn next_pts(&mut self, requested_pts_us: i64) -> Option<i64> {
        if self.last_pts == i64::MAX {
            return None;
        }
        let next = requested_pts_us.max(self.last_pts + 1);
        self.last_pts = next;
        Some(next)
    }

    /// Converts an H.264 Annex-B access unit into 4-byte big-endian AVCC NAL units in `packet`, updating
    /// `frame.idr`, `frame.bytes`, `frame.sps*`, and `frame.pps*`.
    pub fn convert_annex_b(&mut self, annex: &[u8], frame: &mut VtBridgeFrame, packet: &mut Vec<u8>) -> bool {
        packet.clear();
        frame.idr = 0;

        let n = annex.len();
        let find_start = |from: usize| -> usize {
            let mut i = from + 2;
            while i < n {
                if annex[i] == 1 && annex[i - 1] == 0 && annex[i - 2] == 0 {
                    return i - 2;
                }
                i += 1;
            }
            n
        };

        let mut picture = false;
        let mut i = find_start(0);
        while i < n {
            let first = i + 3;
            i = find_start(first);
            let mut end = i;
            while end > first && annex[end - 1] == 0 {
                end -= 1;
            }
            if end <= first || (annex[first] & 0x80) != 0 {
                return false;
            }
            let nal_type = annex[first] & 31;
            let nal_len = end - first;
            if nal_type == 7 || nal_type == 8 {
                if nal_len > frame.sps.len() {
                    return false;
                }
                let dst = if nal_type == 7 { &mut self.sps } else { &mut self.pps };
                dst.clear();
                dst.extend_from_slice(&annex[first..end]);
            } else {
                picture |= nal_type == 1 || nal_type == 5;
                if nal_type == 5 {
                    frame.idr = 1;
                }
                if packet.len().saturating_add(4).saturating_add(nal_len) > AVC_OUTPUT_MAX {
                    return false;
                }
                packet.extend_from_slice(&(nal_len as u32).to_be_bytes());
                packet.extend_from_slice(&annex[first..end]);
            }
        }

        if !picture || self.sps.is_empty() || self.pps.is_empty() {
            return false;
        }
        frame.bytes = packet.len() as u64;
        frame.sps_len = self.sps.len() as u64;
        frame.pps_len = self.pps.len() as u64;
        frame.sps[..self.sps.len()].copy_from_slice(&self.sps);
        frame.pps[..self.pps.len()].copy_from_slice(&self.pps);
        true
    }
}

/// Verifies that the peer of an `AF_UNIX` socket runs under the same effective UID (`SO_PEERCRED`).
pub fn verify_same_uid(fd: RawFd) -> bool {
    // SAFETY: `libc::ucred` is a POD C struct valid when zero-initialized.
    let mut cred: libc::ucred = unsafe { MaybeUninit::zeroed().assume_init() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: valid fd and properly sized `ucred` out-parameter.
    let rc = unsafe {
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len)
    };
    // SAFETY: `getuid` has no preconditions.
    rc == 0 && len as usize == size_of::<libc::ucred>() && cred.uid == unsafe { libc::getuid() }
}

fn unix_sockaddr(path: &str) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let bytes = path.as_bytes();
    // SAFETY: `libc::sockaddr_un` is a POD C struct valid when zero-initialized.
    let mut addr: libc::sockaddr_un = unsafe { MaybeUninit::zeroed().assume_init() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let max_path = addr.sun_path.len();
    if let Some(abstract_name) = path.strip_prefix('@') {
        let ab = abstract_name.as_bytes();
        if ab.is_empty() || ab.len() + 1 > max_path {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid abstract unix socket name"));
        }
        addr.sun_path[0] = 0;
        // SAFETY: `ab.len() + 1 <= max_path`.
        unsafe {
            ptr::copy_nonoverlapping(ab.as_ptr(), addr.sun_path.as_mut_ptr().add(1).cast::<u8>(), ab.len());
        }
        let len = (offset_of!(libc::sockaddr_un, sun_path) + 1 + ab.len()) as libc::socklen_t;
        Ok((addr, len))
    } else {
        if bytes.is_empty() || bytes.len() >= max_path {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid unix socket path"));
        }
        // SAFETY: `bytes.len() < max_path` leaves room for the trailing NUL terminator.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), addr.sun_path.as_mut_ptr().cast::<u8>(), bytes.len());
        }
        let len = (offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
        Ok((addr, len))
    }
}

fn poll_fd(fd: RawFd, events: i16, timeout_ms: i32) -> io::Result<bool> {
    loop {
        let mut pfd = libc::pollfd { fd, events, revents: 0 };
        // SAFETY: single valid `pollfd` entry.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(false);
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 && (pfd.revents & events) == 0 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "socket peer closed"));
        }
        return Ok((pfd.revents & events) != 0);
    }
}

/// Guest-side client for `xnuhost`'s `<scratch>/avc.sock` (`SOCK_SEQPACKET` + `SCM_RIGHTS` shared memory).
pub struct AvcSocketClient {
    sock: OwnedFd,
    region: *mut u8,
    region_len: usize,
    input_cap: usize,
    output_cap: usize,
    sequence: u32,
}

// SAFETY: `AvcSocketClient` owns `region` exclusively for its lifetime and synchronizes external callers via `&mut self`.
unsafe impl Send for AvcSocketClient {}

impl AvcSocketClient {
    /// Connects to `<scratch>/avc.sock` (or `@abstract`), verifies same-UID `SO_PEERCRED`, and maps the shared frame
    /// buffer supplied via `SCM_RIGHTS`.
    pub fn connect(path: &str, timeout_ms: i32) -> io::Result<Self> {
        let (addr, addr_len) = unix_sockaddr(path)?;
        // SAFETY: creating a new `SOCK_SEQPACKET | SOCK_CLOEXEC` socket.
        let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a valid fresh fd.
        let sock = unsafe { OwnedFd::from_raw_fd(raw) };

        // SAFETY: valid sockaddr pointer and length.
        let rc = unsafe { libc::connect(sock.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), addr_len) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if !verify_same_uid(sock.as_raw_fd()) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "avc peer UID mismatch"));
        }
        if !poll_fd(sock.as_raw_fd(), libc::POLLIN, timeout_ms)? {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "avc handshake timed out"));
        }

        let mut hs = AvcHandshake { magic: [0; 4], version: 0, input_cap: 0, output_cap: 0 };
        let mut iov =
            libc::iovec { iov_base: (&mut hs as *mut AvcHandshake).cast(), iov_len: size_of::<AvcHandshake>() };
        // SAFETY: `CMSG_SPACE` returns a valid control buffer length for one `c_int` fd.
        let cmsg_space = unsafe { libc::CMSG_SPACE(size_of::<c_int>() as u32) } as usize;
        let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(size_of::<u64>())];
        // SAFETY: `libc::msghdr` is a POD C struct valid when zero-initialized.
        let mut msg: libc::msghdr = unsafe { MaybeUninit::zeroed().assume_init() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;

        // SAFETY: valid `msghdr` buffers; `MSG_CMSG_CLOEXEC` closes received fd on exec.
        let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n != size_of::<AvcHandshake>() as isize {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short avc handshake"));
        }
        if hs.magic != AVC_HANDSHAKE_MAGIC || hs.version != AVC_PROTOCOL_VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid avc handshake"));
        }

        // SAFETY: inspecting control message header returned by kernel.
        let shm_fd = unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            if c.is_null()
                || (*c).cmsg_level != libc::SOL_SOCKET
                || (*c).cmsg_type != libc::SCM_RIGHTS
                || (*c).cmsg_len as usize != libc::CMSG_LEN(size_of::<c_int>() as u32) as usize
            {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "missing avc shm fd"));
            }
            let mut fd: c_int = -1;
            ptr::copy_nonoverlapping(libc::CMSG_DATA(c), (&mut fd as *mut c_int).cast::<u8>(), size_of::<c_int>());
            if fd < 0 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "negative avc shm fd"));
            }
            OwnedFd::from_raw_fd(fd)
        };

        let input_cap = hs.input_cap as usize;
        let output_cap = hs.output_cap as usize;
        let region_len = input_cap
            .checked_add(output_cap)
            .filter(|&tot| input_cap >= 16 * 16 * 3 / 2 && output_cap >= 4096 && tot <= AVC_SHM_SIZE)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid avc shm capacities"))?;

        // SAFETY: `libc::stat` is a POD C struct valid when zero-initialized.
        let mut st: libc::stat = unsafe { MaybeUninit::zeroed().assume_init() };
        // SAFETY: valid `shm_fd`.
        if unsafe { libc::fstat(shm_fd.as_raw_fd(), &mut st) } != 0 || (st.st_size as usize) < region_len {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "avc shm too small"));
        }

        // SAFETY: mapping validated shared memory fd for `region_len` bytes.
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                region_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                shm_fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }

        Ok(Self { sock, region: mapped.cast::<u8>(), region_len, input_cap, output_cap, sequence: 0 })
    }

    /// Encodes one full-range NV12 frame via `xnuhost`'s `oneencoder` bridge, returning the H.264 Annex-B slice.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_nv12(
        &mut self,
        width: u32,
        height: u32,
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
        pts_us: i64,
        force_idr: bool,
        timeout_ms: i32,
    ) -> io::Result<&[u8]> {
        if !avc_dims_valid(width, height) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid AVC dimensions"));
        }
        let w = width as usize;
        let h = height as usize;
        let y_bytes = w * h;
        let uv_bytes = y_bytes / 2;
        if y_stride < w
            || uv_stride < w
            || y_bytes + uv_bytes > self.input_cap
            || y.len() < y_stride * h
            || uv.len() < uv_stride * (h / 2)
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "NV12 plane bounds exceeded"));
        }

        // SAFETY: `self.region` is uniquely owned and `y_bytes + uv_bytes <= self.input_cap <= self.region_len`.
        let input_slice = unsafe { core::slice::from_raw_parts_mut(self.region, y_bytes + uv_bytes) };
        if y_stride == w {
            input_slice[..y_bytes].copy_from_slice(&y[..y_bytes]);
        } else {
            for row in 0..h {
                input_slice[row * w..(row + 1) * w].copy_from_slice(&y[row * y_stride..row * y_stride + w]);
            }
        }
        if uv_stride == w {
            input_slice[y_bytes..y_bytes + uv_bytes].copy_from_slice(&uv[..uv_bytes]);
        } else {
            for row in 0..(h / 2) {
                let dst_off = y_bytes + row * w;
                let src_off = row * uv_stride;
                input_slice[dst_off..dst_off + w].copy_from_slice(&uv[src_off..src_off + w]);
            }
        }

        self.sequence = self.sequence.wrapping_add(1).max(1);
        let req = AvcFrameRequest { pts_us, width, height, idr: u32::from(force_idr), sequence: self.sequence };

        if !poll_fd(self.sock.as_raw_fd(), libc::POLLOUT, timeout_ms)? {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "avc send timed out"));
        }
        // SAFETY: sending `AvcFrameRequest` over `SOCK_SEQPACKET`.
        let sent = unsafe {
            libc::send(
                self.sock.as_raw_fd(),
                (&req as *const AvcFrameRequest).cast(),
                size_of::<AvcFrameRequest>(),
                libc::MSG_NOSIGNAL,
            )
        };
        if sent != size_of::<AvcFrameRequest>() as isize {
            return Err(io::Error::last_os_error());
        }

        if !poll_fd(self.sock.as_raw_fd(), libc::POLLIN, timeout_ms)? {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "avc reply timed out"));
        }
        let mut reply = AvcFrameReply::default();
        // SAFETY: receiving `AvcFrameReply` over `SOCK_SEQPACKET` with `MSG_TRUNC`.
        let got = unsafe {
            libc::recv(
                self.sock.as_raw_fd(),
                (&mut reply as *mut AvcFrameReply).cast(),
                size_of::<AvcFrameReply>(),
                libc::MSG_TRUNC,
            )
        };
        if got != size_of::<AvcFrameReply>() as isize {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short avc reply"));
        }
        if reply.sequence != req.sequence || reply.bytes == 0 || (reply.bytes as usize) > self.output_cap {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid avc reply"));
        }

        // SAFETY: server has finished writing `reply.bytes <= self.output_cap` at `self.region + self.input_cap`.
        let out = unsafe { core::slice::from_raw_parts(self.region.add(self.input_cap), reply.bytes as usize) };
        Ok(out)
    }
}

impl Drop for AvcSocketClient {
    fn drop(&mut self) {
        if !self.region.is_null() && self.region_len > 0 {
            // SAFETY: unmapping region mapped in `connect`.
            unsafe {
                libc::munmap(self.region.cast(), self.region_len);
            }
            self.region = ptr::null_mut();
        }
    }
}

/// Guest-side `OCPL` session client connected to `<scratch>/carplay.sock` (same-UID `SO_PEERCRED` verified).
pub struct CarPlayClient {
    sock: OwnedFd,
    rx_buf: Vec<u8>,
}

impl CarPlayClient {
    pub fn connect(path: &str) -> io::Result<Self> {
        let (addr, addr_len) = unix_sockaddr(path)?;
        // SAFETY: creating an `AF_UNIX` `SOCK_STREAM | SOCK_CLOEXEC` socket.
        let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fresh valid fd.
        let sock = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: valid sockaddr pointer and length.
        let rc = unsafe { libc::connect(sock.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), addr_len) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if !verify_same_uid(sock.as_raw_fd()) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "carplay peer UID mismatch"));
        }
        Ok(Self { sock, rx_buf: Vec::with_capacity(4096) })
    }

    pub fn send_frame(&mut self, kind: u16, payload: &[u8], timeout_ms: i32) -> io::Result<()> {
        let frame = encode_wire_frame(kind, payload)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "carplay payload too large"))?;
        let mut sent = 0usize;
        while sent < frame.len() {
            if !poll_fd(self.sock.as_raw_fd(), libc::POLLOUT, timeout_ms)? {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "carplay send timed out"));
            }
            // SAFETY: valid buffer slice and fd.
            let n = unsafe {
                libc::send(self.sock.as_raw_fd(), frame[sent..].as_ptr().cast(), frame.len() - sent, libc::MSG_NOSIGNAL)
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "carplay peer closed"));
            }
            sent += n as usize;
        }
        Ok(())
    }

    pub fn recv_frame(&mut self, timeout_ms: i32) -> io::Result<(u16, Vec<u8>)> {
        loop {
            match decode_wire_frame(&self.rx_buf) {
                Ok(Some((kind, payload, consumed))) => {
                    let out = payload.to_vec();
                    self.rx_buf.drain(..consumed);
                    return Ok((kind, out));
                }
                Ok(None) => {}
                Err(WireFrameError) => {
                    self.rx_buf.clear();
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid OCPL frame header"));
                }
            }
            if !poll_fd(self.sock.as_raw_fd(), libc::POLLIN, timeout_ms)? {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "carplay recv timed out"));
            }
            let mut tmp = [0u8; 4096];
            // SAFETY: valid buffer and fd.
            let n = unsafe { libc::recv(self.sock.as_raw_fd(), tmp.as_mut_ptr().cast(), tmp.len(), 0) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "carplay peer EOF"));
            }
            self.rx_buf.extend_from_slice(&tmp[..n as usize]);
        }
    }
}

/// Global session hook counter for diagnostic observability without per-frame logging overhead.
static VT_FRAMES_ENCODED: AtomicU64 = AtomicU64::new(0);

/// Returns total hardware-encoded CarPlay frames in this process.
pub fn vt_frames_encoded() -> u64 {
    VT_FRAMES_ENCODED.load(Ordering::Relaxed)
}

/// Top-level `bsd.rs` syscall hook for `0x7f10` (`vt_screen_encode` bridge).
///
/// Returns nonzero (`1`) immediately when CarPlay is disabled or the caller is not an allowed screen-streaming
/// daemon, instructing `guest/vt_bridge.c` to fall back cleanly to Apple's software VideoToolbox session.
pub fn bsd_vt_bridge_allowed(exe_path: &str) -> bool {
    is_enabled() && is_vt_bridge_caller(exe_path) && current_config().avc_socket.is_some()
}

// ---- Unit Tests -----------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn sample_carplay_hid_descriptor() -> Vec<u8> {
        let mut d = Vec::new();
        // Digitizers (0x0d), Touchscreen (0x04), Application Collection (0x01)
        d.extend_from_slice(&[0x05, 0x0d, 0x09, 0x04, 0xa1, 0x01]);
        // Two Finger collections (800x480) matching tests/host/hid_digitizer_test.cpp
        let finger: &[u8] = &[
            0x05, 0x0d, 0x09, 0x22, 0xa1, 0x02, 0x09, 0x38, 0x95, 0x01, 0x75, 0x08, 0x81, 0x02, 0x15, 0x00, 0x25, 0x01,
            0x09, 0x33, 0x75, 0x01, 0x81, 0x02, 0x95, 0x07, 0x81, 0x03, 0x05, 0x01, 0x26, 0x20, 0x03, 0x09, 0x30, 0x75,
            0x10, 0x95, 0x01, 0x81, 0x02, 0x26, 0xe0, 0x01, 0x09, 0x31, 0x81, 0x02, 0xc0,
        ];
        d.extend_from_slice(finger);
        d.extend_from_slice(finger);
        d.push(0xc0);
        d
    }

    #[test]
    fn opt_in_gate_defaults_off_and_validates_uuid_and_mac() {
        assert!(!is_valid_uuid("not-a-uuid"));
        assert!(is_valid_uuid("12345678-90ab-cdef-1234-567890abcdef"));
        assert!(!is_valid_uuid("12345678-90ab-cdef-1234-567890abcdeg"));

        assert_eq!(normalize_bt_mac("aa:bb:cc:dd:ee:ff"), Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]));
        assert_eq!(normalize_bt_mac("AA-BB-CC-DD-EE-FF"), Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]));
        assert_eq!(normalize_bt_mac("112233445566"), Some([0x11, 0x22, 0x33, 0x44, 0x55, 0x66]));
        assert_eq!(normalize_bt_mac("00:00:00:00:00:00"), None);
        assert_eq!(normalize_bt_mac("FF:FF:FF:FF:FF:FF"), None);
        assert_eq!(normalize_bt_mac("02:00:00:00:00:00"), None);
        assert_eq!(normalize_bt_mac("aa:bb-cc:dd:ee:ff"), None);

        set_enabled(false);
        assert!(!is_enabled());
        assert!(iokit_external_touch_props().is_none());
        assert!(!bsd_vt_bridge_allowed("/usr/libexec/backboardd"));
    }

    #[test]
    fn display_scale_matches_bt601_and_parallel_equals_rows() {
        let mut s = SurfaceLayout {
            width: 4,
            height: 4,
            bytes_per_row: 20,
            alloc_size: 80,
            pixel_format: PIXEL_FORMAT_BGRA,
            plane_count: 0,
            bytes_per_element: 4,
            planes: [SurfacePlane::default(); 2],
        };
        let mut d = SurfaceLayout {
            width: 2,
            height: 2,
            bytes_per_row: 0,
            alloc_size: 16,
            pixel_format: PIXEL_FORMAT_420F,
            plane_count: 2,
            bytes_per_element: 0,
            planes: [SurfacePlane { offset: 0, bytes_per_row: 4 }, SurfacePlane { offset: 12, bytes_per_row: 4 }],
        };
        assert!(can_scale(&s, &d));

        let mut src = [0u8; 80];
        let mut dst = [42u8; 16];
        assert!(scale_bgra_to_420f_parallel(&s, &src, &d, &mut dst));
        assert_eq!((dst[0], dst[12], dst[13]), (0, 128, 128));

        // Pure red pixels at sampled centers (matches tests/host/display_scale_test.cpp).
        for idx in [24usize, 32, 64, 72] {
            src[idx + 2] = 255;
        }
        assert!(scale_bgra_to_420f_parallel(&s, &src, &d, &mut dst));
        assert_eq!((dst[0], dst[1], dst[4], dst[5]), (77, 77, 77, 77));
        assert_eq!((dst[12], dst[13]), (85, 255));
        assert_eq!((dst[2], dst[10], dst[14]), (42, 42, 42));

        // Invalid layouts rejected.
        d.planes[1].offset = 6;
        assert!(!can_scale(&s, &d));
        d.planes[1].offset = 12;
        d.width = 3;
        assert!(!can_scale(&s, &d));

        // Large 1280x720 parallel path matches single-strip row path byte-for-byte.
        s.width = 1280;
        s.height = 720;
        s.bytes_per_row = 1280 * 4;
        s.alloc_size = s.bytes_per_row * u64::from(s.height);
        d.width = 1280;
        d.height = 720;
        d.planes[0] = SurfacePlane { offset: 0, bytes_per_row: 1280 };
        d.planes[1] = SurfacePlane { offset: 1280 * 720, bytes_per_row: 1280 };
        d.alloc_size = 1280 * 720 * 3 / 2;
        assert!(can_scale(&s, &d));
        let mut big_src = vec![0u8; s.alloc_size as usize];
        for (i, b) in big_src.iter_mut().enumerate() {
            *b = ((i * 37 + 13) & 0xff) as u8;
        }
        let mut expected = vec![0u8; d.alloc_size as usize];
        let mut actual = vec![0u8; d.alloc_size as usize];
        scale_bgra_to_420f_rows(&s, &big_src, &d, &mut expected, 0, d.height);
        assert!(scale_bgra_to_420f_parallel(&s, &big_src, &d, &mut actual));
        assert_eq!(actual, expected);
    }

    #[test]
    fn hid_digitizer_parse_decode_and_coalescing_queue() {
        let desc = sample_carplay_hid_descriptor();
        let screen = parse_hid_digitizer(&desc).expect("valid 2-finger 800x480 descriptor");
        assert_eq!(screen, DigitizerScreen { count: 2, xmax: 800, ymax: 480 });

        let raw = [1u8, 0, 0, 0, 0, 0, 0, 1, 0x20, 0x03, 0xe0, 0x01];
        let contacts = screen.decode(&raw).expect("valid report");
        assert!(contacts[0].down && contacts[0].x == 800 && contacts[0].y == 480 && !contacts[1].down);
        assert_eq!(screen.normalize(contacts[0]), (1.0, 1.0));
        // Duplicate index / out-of-range / truncated rejected.
        assert!(screen.decode(&[0, 0, 0, 0, 0, 0, 0, 1, 0x20, 3, 0xe0, 1]).is_none());
        assert!(screen.decode(&[1, 0, 0, 0, 0, 0, 0, 1, 0x21, 3, 0xe0, 1]).is_none());
        assert!(screen.decode(&raw[..11]).is_none());

        // Timestamp window check.
        let hz = 24_000_000u64;
        assert_eq!(sample_time(hz - hz / 60, hz, hz), hz - hz / 60);
        assert_eq!(sample_time(0, hz, hz), hz);
        assert_eq!(sample_time(hz + 1, hz, hz), hz);
        assert_eq!(sample_time(hz - hz / 4, hz, hz), hz);

        // Backlog coalescing preserves press, first move, latest move, and lift.
        let mut q = DigitizerReportQueue::new();
        for x in 0u16..=120 {
            let r = DigitizerReport {
                timestamp: hz + u64::from(x) * 24_000,
                down: false,
                screen,
                contacts: [DigitizerContact { down: true, x, y: 80 }, DigitizerContact::default()],
                cancel: false,
            };
            assert!(q.push(r, true));
        }
        let lift = DigitizerReport { timestamp: hz + 121 * 24_000, screen, ..DigitizerReport::default() };
        assert!(q.push(lift, true));
        assert_eq!(q.len(), 4);
        assert_eq!(q.pop().unwrap().contacts[0].x, 0);
        assert_eq!(q.pop().unwrap().contacts[0].x, 1);
        assert_eq!(q.pop().unwrap().contacts[0].x, 120);
        assert!(!q.pop().unwrap().contacts[0].down);
        assert!(q.is_empty());

        // ExternalTouchTracker transitions + cancel_all.
        let mut tracker = ExternalTouchTracker::new();
        let down = DigitizerReport {
            timestamp: 100,
            screen,
            contacts: [DigitizerContact { down: true, x: 400, y: 240 }, DigitizerContact::default()],
            ..DigitizerReport::default()
        };
        let evs = tracker.apply_report(&down);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].phase, TouchPhase::Began);
        assert!((evs[0].x - 0.5).abs() < 1e-5 && (evs[0].y - 0.5).abs() < 1e-5);
        let cancelled = tracker.cancel_all(200);
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].phase, TouchPhase::Cancelled);
    }

    #[test]
    fn vt_stream_converter_annex_b_to_avcc() {
        let mut conv = VtStreamConverter::default();
        let mut frame = VtBridgeFrame::default();
        let mut packet = Vec::new();

        // Mixed 4-byte / 3-byte start codes + SPS + PPS + two IDR slices.
        let annex = [0u8, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 1, 0x68, 4, 0, 0, 0, 1, 0x65, 5, 6, 0, 0, 1, 0x65, 7, 0, 0];
        assert!(conv.convert_annex_b(&annex, &mut frame, &mut packet));
        assert_eq!(frame.idr, 1);
        assert_eq!(frame.bytes, 13);
        assert_eq!((frame.sps_len, frame.pps_len), (4, 2));
        assert_eq!(&frame.sps[..4], &[0x67, 1, 2, 3]);
        assert_eq!(&frame.pps[..2], &[0x68, 4]);
        assert_eq!(packet, vec![0, 0, 0, 3, 0x65, 5, 6, 0, 0, 0, 2, 0x65, 7]);

        // Subsequent P-frame reuses SPS/PPS and preserves emulation prevention byte.
        let p_frame = [0u8, 0, 1, 0x41, 0, 0, 3, 1, 2];
        frame = VtBridgeFrame::default();
        assert!(conv.convert_annex_b(&p_frame, &mut frame, &mut packet));
        assert_eq!(frame.idr, 0);
        assert_eq!(frame.bytes, 10);
        assert_eq!(packet[3], 6);
        assert_eq!(packet[7], 3);

        // Forbidden zero bit (0x81) rejected.
        assert!(!conv.convert_annex_b(&[0, 0, 1, 0x81], &mut frame, &mut packet));
        // Missing SPS rejected.
        conv.sps.clear();
        assert!(!conv.convert_annex_b(&[0, 0, 1, 0x41], &mut frame, &mut packet));
    }

    #[test]
    fn accessory_route_iap_sdp_and_darwin_tcp_info() {
        // Parse Wireless iAP2 RFCOMM channel 12 from SDP response.
        let mut sdp = vec![0u8; 4]; // L2CAP header placeholder
        sdp.extend_from_slice(&[7, 0, 1, 0, 12, 0, 9]);
        sdp.extend_from_slice(&[0x35, 0x07, 0x35, 0x05, 0x19, 0x00, 0x03, 0x08, 12, 0x00]);
        assert_eq!(parse_iap_sdp_rfcomm_channel(&sdp), Some(12));

        // DirectBind IDR1 directive.
        let mut idr1 = vec![0u8; AccessoryRouteDirective::IDR1_LEN];
        idr1[0..4].copy_from_slice(b"IDR1");
        idr1[4] = 4;
        idr1[5..9].copy_from_slice(&[192, 168, 1, 55]);
        idr1[21..23].copy_from_slice(&7000u16.to_be_bytes());
        idr1[23..27].copy_from_slice(&14u32.to_be_bytes());
        idr1[27..63].copy_from_slice(b"12345678-90ab-cdef-1234-567890abcdef");
        let parsed = AccessoryRouteDirective::parse(&idr1).expect("valid IDR1");
        assert!(parsed.matches_destination(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 55)), 7000));
        assert!(!parsed.matches_destination(IpAddr::V4(Ipv4Addr::LOCALHOST), 7000));
        assert_eq!(parsed.iface_index(), 14);
        assert!(!parsed.is_withdrawn());

        // Darwin TCP_INFO translation (matches tests/host/tcp_info_test.cpp).
        let snap = LinuxTcpSnapshot {
            state: 1,
            rtt_us: 1701,
            rto_us: 201_000,
            snd_mss: 1448,
            snd_cwnd: 10,
            snd_ssthresh: 0x7fff_ffff,
            delivery_rate_bytes_per_sec: 1_234_567,
            bytes_sent: (1u64 << 32) + 7000,
            bytes_retrans: 1000,
            bytes_received: (2u64 << 32) + 912,
            notsent_bytes: 500,
            rcv_space: 65535,
            ..LinuxTcpSnapshot::default()
        };
        let d = translate_tcp_info(&snap, 4500, 4);
        assert_eq!((d.state, d.srtt, d.rto, d.cwnd, d.ssthresh), (4, 2, 201, 14480, u32::MAX));
        assert_eq!((d.snd_bw, d.snd_nxt, d.rcv_nxt, d.txunacked, d.snd_sbbytes), (9_876_536, 6000, 912, 4000, 4500));
        assert_eq!((d.wifi_txbytes, d.last_outif), (snap.bytes_sent, 4));
    }

    #[test]
    fn tcp_info_counts_only_infrastructure_and_peer_wifi_as_wifi() {
        use crate::bsd_if::{IFINDEX_AWDL, IFINDEX_CELL, IFINDEX_LO, IFINDEX_WIFI};
        let snap =
            LinuxTcpSnapshot { segs_in: 3, bytes_received: 400, segs_out: 5, bytes_sent: 600, ..Default::default() };
        for (index, wifi) in [
            (0, false),
            (IFINDEX_LO, false),
            (2, false),
            (IFINDEX_CELL, false),
            (IFINDEX_WIFI, true),
            (IFINDEX_AWDL, true),
        ] {
            let info = translate_tcp_info(&snap, 0, index);
            assert_eq!(info.last_outif, index);
            let totals = (info.rxpackets, info.rxbytes, info.txpackets, info.txbytes);
            assert_eq!(totals, (3, 400, 5, 600));
            assert_eq!(
                (info.wifi_rxpackets, info.wifi_rxbytes, info.wifi_txpackets, info.wifi_txbytes),
                if wifi { totals } else { (0, 0, 0, 0) }
            );
        }
    }

    #[test]
    fn scaler_transform_and_ocpl_wire_client_roundtrip() {
        let mut inband = vec![0u8; SCALER_TRANSFORM_INBAND_LEN];
        inband[0..4].copy_from_slice(&11u32.to_le_bytes());
        inband[4..8].copy_from_slice(&22u32.to_le_bytes());
        inband[120..124].copy_from_slice(&99u32.to_le_bytes());
        inband[128..136].copy_from_slice(&5u64.to_le_bytes());
        inband[136..144].copy_from_slice(&6u64.to_le_bytes());
        let req = parse_scaler_transform(&inband).expect("valid transform");
        assert_eq!(req.src_surface_id, 11);
        assert_eq!(req.dst_surface_id, 22);
        assert!(req.is_fenced());

        // Roundtrip OCPL wire client over a real AF_UNIX socket with SO_PEERCRED verification.
        let sock_path = std::env::temp_dir().join(format!("oneios-carplay-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            assert!(verify_same_uid(stream.as_raw_fd()));
            use std::io::{Read, Write};
            let mut s = stream;
            let mut buf = [0u8; 64];
            let n = s.read(&mut buf).expect("read");
            let (kind, payload, _) = decode_wire_frame(&buf[..n]).unwrap().unwrap();
            assert_eq!(kind, WIRE_CP_HELLO);
            assert_eq!(payload, b"hello-carplay");
            let reply = encode_wire_frame(WIRE_CP_STATE, b"ok").unwrap();
            s.write_all(&reply).expect("write");
        });

        let mut client = CarPlayClient::connect(sock_path.to_str().unwrap()).expect("connect");
        client.send_frame(WIRE_CP_HELLO, b"hello-carplay", 1000).expect("send");
        let (kind, payload) = client.recv_frame(1000).expect("recv");
        assert_eq!(kind, WIRE_CP_STATE);
        assert_eq!(payload, b"ok");
        server.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn avc_socket_client_roundtrip_with_strided_nv12_and_scm_rights() {
        let sock_path = std::env::temp_dir().join(format!("oneios-avc-client-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let (addr, addr_len) = unix_sockaddr(sock_path.to_str().unwrap()).unwrap();
        // SAFETY: creating a SOCK_SEQPACKET test listener.
        let lfd = unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
            assert!(fd >= 0);
            assert_eq!(libc::bind(fd, (&addr as *const libc::sockaddr_un).cast(), addr_len), 0);
            assert_eq!(libc::listen(fd, 1), 0);
            OwnedFd::from_raw_fd(fd)
        };

        let input_cap = 32 * 1024usize;
        let output_cap = 32 * 1024usize;
        let server = std::thread::spawn(move || {
            // SAFETY: accepting one test peer and sending a memfd via SCM_RIGHTS.
            unsafe {
                let peer = libc::accept4(lfd.as_raw_fd(), ptr::null_mut(), ptr::null_mut(), libc::SOCK_CLOEXEC);
                assert!(peer >= 0);
                let peer = OwnedFd::from_raw_fd(peer);
                assert!(verify_same_uid(peer.as_raw_fd()));

                let name = b"avc-test\0";
                let mfd =
                    libc::syscall(libc::SYS_memfd_create, name.as_ptr(), libc::MFD_CLOEXEC as libc::c_uint) as RawFd;
                assert!(mfd >= 0);
                let mfd = OwnedFd::from_raw_fd(mfd);
                assert_eq!(libc::ftruncate(mfd.as_raw_fd(), (input_cap + output_cap) as libc::off_t), 0);
                let mapped = libc::mmap(
                    ptr::null_mut(),
                    input_cap + output_cap,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    mfd.as_raw_fd(),
                    0,
                );
                assert_ne!(mapped, libc::MAP_FAILED);

                let hs = AvcHandshake {
                    magic: AVC_HANDSHAKE_MAGIC,
                    version: AVC_PROTOCOL_VERSION,
                    input_cap: input_cap as u32,
                    output_cap: output_cap as u32,
                };
                let mut iov = libc::iovec {
                    iov_base: (&hs as *const AvcHandshake).cast_mut().cast(),
                    iov_len: size_of::<AvcHandshake>(),
                };
                let cmsg_space = libc::CMSG_SPACE(size_of::<c_int>() as u32) as usize;
                let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(size_of::<u64>())];
                let mut msg: libc::msghdr = MaybeUninit::zeroed().assume_init();
                msg.msg_iov = &mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = cmsg_buf.as_mut_ptr().cast();
                msg.msg_controllen = cmsg_space as _;
                let c = libc::CMSG_FIRSTHDR(&msg);
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = libc::SCM_RIGHTS;
                (*c).cmsg_len = libc::CMSG_LEN(size_of::<c_int>() as u32) as _;
                let fd_val: c_int = mfd.as_raw_fd();
                ptr::copy_nonoverlapping(
                    (&fd_val as *const c_int).cast::<u8>(),
                    libc::CMSG_DATA(c),
                    size_of::<c_int>(),
                );
                assert_eq!(
                    libc::sendmsg(peer.as_raw_fd(), &msg, libc::MSG_NOSIGNAL),
                    size_of::<AvcHandshake>() as isize
                );

                let mut req = AvcFrameRequest::default();
                assert_eq!(
                    libc::recv(
                        peer.as_raw_fd(),
                        (&mut req as *mut AvcFrameRequest).cast(),
                        size_of::<AvcFrameRequest>(),
                        0
                    ),
                    size_of::<AvcFrameRequest>() as isize
                );
                assert_eq!((req.width, req.height, req.idr, req.sequence), (32, 32, 1, 1));
                let shm = core::slice::from_raw_parts_mut(mapped.cast::<u8>(), input_cap + output_cap);
                // Verify tightly-packed unstrided luma & chroma arrived intact.
                assert!(shm[..32 * 32].iter().all(|&b| b == 0xaa));
                assert!(shm[32 * 32..32 * 32 + 32 * 16].iter().all(|&b| b == 0x55));
                let annex = [0u8, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9];
                shm[input_cap..input_cap + annex.len()].copy_from_slice(&annex);
                let reply = AvcFrameReply { bytes: annex.len() as u32, sequence: req.sequence };
                assert_eq!(
                    libc::send(
                        peer.as_raw_fd(),
                        (&reply as *const AvcFrameReply).cast(),
                        size_of::<AvcFrameReply>(),
                        0
                    ),
                    size_of::<AvcFrameReply>() as isize
                );
                libc::munmap(mapped, input_cap + output_cap);
            }
        });

        let mut client = AvcSocketClient::connect(sock_path.to_str().unwrap(), 1000).expect("connect avc");
        // Strided NV12 (stride = 48 > width = 32) with sentinel padding bytes.
        let mut y = vec![0xffu8; 48 * 32];
        let mut uv = vec![0xeeu8; 48 * 16];
        for r in 0..32 {
            y[r * 48..r * 48 + 32].fill(0xaa);
        }
        for r in 0..16 {
            uv[r * 48..r * 48 + 32].fill(0x55);
        }
        let encoded = client.encode_nv12(32, 32, &y, 48, &uv, 48, 16_667, true, 1000).expect("encode");
        assert_eq!(&encoded[..5], &[0, 0, 0, 1, 0x67]);
        server.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }
}
