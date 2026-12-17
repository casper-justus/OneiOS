// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest-side brightness control (`AppleARMBacklight` / `IOMobileFramebuffer`) and Ambient Light Sensor (ALS) bridge
//! for `ikernel`.
//!
//! Mirrors hosted OneiOS (`drivers/brightness/OneiOSBacklight.cpp`, `drivers/brightness/oneios_bl_request.h`,
//! `drivers/brightness/OneiOSALSDevice.cpp`, `kernel/patches/oneios-hosted/hid/OneiOSALSEvents.cpp`) so iOS 27.2.1
//! (`24B156`) `backboardd` (`CoreBrightness` `BLControl`), `SpringBoard` (Control Center slider), and `Preferences`
//! (Settings -> Display & Brightness) control the real panel backlight through xnuhost's `<scratch>/brightness.sock`
//! (`runtime/xnuhost/src/ikernel_host/brightness_link.rs`) and receive live SPU ALS illuminance events.
//!
//! State lives in cross-process `shm` (allocated by [`init`] before the first fork) so `backboardd`, `SpringBoard`,
//! and `Preferences` always observe consistent brightness and ALS readings across processes, while each process opens
//! its own lazy `AF_UNIX` `SOCK_STREAM` connection (reset across `fork(2)` via [`before_fork`] / [`after_fork`]).

use core::ffi::{c_char, c_int, c_uint, CStr};
use core::mem::{offset_of, size_of};
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

use crate::global::{cbuf, copy_cstr, Global};
use crate::lock::{Hold, Lock};
use crate::{path, shm};

// ---- wire protocol (matches runtime/xnuhost/src/ikernel_host/brightness_link.rs) -----------------------------------

const WIRE_MAGIC: [u8; 4] = *b"OBL1";
const WIRE_FRAME_LEN: usize = 24;

const MSG_SET: u8 = 1;
const MSG_GET: u8 = 2;
const MSG_STATE: u8 = 3;
const MSG_ALS: u8 = 4;
const MSG_POWER: u8 = 6;

const FLAG_LINEAR: u8 = 1 << 0;
const STATE_DISPLAY_ON: u8 = 1 << 0;
const STATE_HAS_PANEL: u8 = 1 << 1;
const STATE_HAS_ALS: u8 = 1 << 2;

/// Display power states exchanged over `brightness.sock` (`MSG_POWER`) and `hostlink::power_mode`.
pub const DISPLAY_POWER_OFF: u8 = 0;
pub const DISPLAY_POWER_ON: u8 = 1;
pub const DISPLAY_POWER_AOD: u8 = 2;

// ---- brightness & ALS constants (matches drivers/brightness/OneiOSBacklight.cpp & oneios_bl_request.h) -------------

/// Bridge level scale (`0..=65535`).
pub const FULL: u16 = 65_535;
/// `IODisplayParameters.brightness.max`, matching hosted `OneiOSBacklight.cpp`.
pub const VALUE_MAX: u32 = 255;
/// Number of entries in `backlight-marketing-table` (17 points across 0..1 on the squared curve).
pub const TABLE_POINTS: usize = 17;
/// Default top luminance (nits) before the host answers `GET` (matches `ONEIOS_BRIGHT_NITS` default 500).
pub const DEFAULT_MAX_NITS: u32 = 500;
/// Maximum clamped luminance (nits), matching `OneiOSBacklight.cpp`.
pub const MAX_NITS_BOUND: u32 = 30_000;
/// Default minimum luminance in 16.16 nits (0.5 nit) when the host reports 0.
pub const DEFAULT_MIN_NITS16: u32 = 1 << 15;
/// Maximum fade duration in milliseconds (`Bright::set` clamp).
pub const MAX_FADE_MS: u16 = 10_000;
/// Resend deduplication window in milliseconds (matches `OBL_RESEND_MS` in `oneios_bl_request.h`).
pub const RESEND_MS: u64 = 1_000;
/// Maximum clamped ALS illuminance in lux (matches `thermal_link::MAX_ALS_LUX`).
pub const MAX_ALS_LUX: f32 = 100_000.0;

/// SPU ALS HID usage page (`0xff00`, Apple Vendor) and usage (`4`, Ambient Light Sensor).
pub const kUsagePageAppleVendor: u32 = 0xff00;
pub const kUsageAls: u32 = 0x04;
/// Panel-link `IDSN` sensor ID for ALS (matches `thermal_link::SENSOR_ALS`).
pub const kSensorAls: u32 = 6;
/// `kIOHIDEventTypeAmbientLightSensor`.
pub const kIOHIDEventTypeAmbientLightSensor: u32 = 12;

// Optional `IOMobileFramebuffer` brightness & AOD selectors (non-overlapping with existing `iokit.rs`
// 4, 5, 8, 12, 18, 25, 28, 29, 72).
/// iOS 27 (24B156) `IOMobileFramebuffer.framework` `_kern_SetParameter` selector (`0x44` = 68):
/// `IOConnectCallMethod(conn, 68, [param_id], 1, &values, sizeof(values), ...)`.
pub const IOMFB_SEL_SET_PARAMETER_24B156: u32 = 68;
/// Legacy `IOMobileFramebuffer` `set_parameter` selector.
pub const IOMFB_SEL_SET_PARAMETER: u32 = 76;
pub const IOMFB_SEL_GET_BRIGHTNESS_CAPABILITIES: u32 = 88;
pub const IOMFB_SEL_SET_BRIGHTNESS: u32 = 89;
pub const IOMFB_SEL_GET_BRIGHTNESS: u32 = 90;
/// `IOMobileFramebuffer` parameter key for display brightness when invoked via `set_parameter`.
pub const IOMFB_PARAM_BRIGHTNESS: u64 = 1;
/// `IOMobileFramebuffer` parameter key for Always-On Display power-saving mode (QuartzCore 24B156
/// `IOMFBDisplay::set_aot_power_saving_mode_enabled` -> `_IOMobileFramebufferSetParameter(fb, 20, 1, &enabled)`).
pub const IOMFB_PARAM_AOT_POWER_SAVING: u64 = 20;

const CONNECT_TIMEOUT_MS: c_int = 150;
const READ_TIMEOUT_MS: c_int = 200;
const RECONNECT_BACKOFF_MS: u64 = 2_000;
const DEFAULT_SCRATCH_SOCK: &[u8] = b"/data/data/ikernel-scratch/brightness.sock";

// ---- shared cross-process state ------------------------------------------------------------------------------------

/// Snapshot of current guest brightness and ALS state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub level_u16: u16,
    pub linear: bool,
    pub value_255: u32,
    pub nits16: u32,
    pub max_nits: u32,
    pub min_millinits: u32,
    pub min_nits16: u32,
    pub cap16: i32,
    pub als_millilux: u32,
    pub als_clear: u32,
    pub als_ir: u32,
    pub display_on: bool,
    /// Display power mode (`DISPLAY_POWER_OFF` = 0, `DISPLAY_POWER_ON` = 1, `DISPLAY_POWER_AOD` = 2).
    pub power_mode: u8,
    /// Whether QuartzCore's Always-On (`AOTEnable` / `SetParameter(20)`) power-saving state is active.
    pub aot_enabled: bool,
    pub has_panel: bool,
    pub has_als: bool,
}

/// QuartzCore's FlipBook lifetime and its optional power-saving hint have separate setters.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum AotSource {
    Service,
    PowerSaving,
}

#[repr(C)]
struct Shared {
    lock: shm::Lock,
    synced: bool,
    has_panel: bool,
    has_als: bool,
    display_on: bool,
    power_mode: u8,
    aot: Option<AotSource>,
    level_u16: u16,
    linear: bool,
    value_255: u32,
    nits16: u32,
    max_nits: u32,
    min_millinits: u32,
    min_nits16: u32,
    cap16: i32,
    nits_seen: bool,
    slider_ignored: u64,
    requests: u32,
    sent_valid: bool,
    sent_level: u16,
    sent_fade_ms: u16,
    sent_linear: bool,
    sent_at_ms: u64,
    sent_skipped: u64,
    als_seen: bool,
    als_millilux: u32,
    als_clear: u32,
    als_ir: u32,
}

impl Shared {
    const fn default_new() -> Self {
        let init_level: u16 = 32_768;
        let init_val: u32 = 128;
        let init_nits16: u32 = ((DEFAULT_MAX_NITS as u64) << 16) as u32 / 4;
        Self {
            lock: shm::Lock::new(),
            synced: false,
            has_panel: true,
            has_als: true,
            display_on: true,
            power_mode: DISPLAY_POWER_ON,
            aot: None,
            level_u16: init_level,
            linear: false,
            value_255: init_val,
            nits16: init_nits16,
            max_nits: DEFAULT_MAX_NITS,
            min_millinits: 500,
            min_nits16: DEFAULT_MIN_NITS16,
            cap16: 0,
            nits_seen: false,
            slider_ignored: 0,
            requests: 0,
            sent_valid: false,
            sent_level: 0,
            sent_fade_ms: 0,
            sent_linear: false,
            sent_at_ms: 0,
            sent_skipped: 0,
            als_seen: false,
            als_millilux: 0,
            als_clear: 0,
            als_ir: 0,
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            level_u16: self.level_u16,
            linear: self.linear,
            value_255: self.value_255,
            nits16: self.nits16,
            max_nits: self.max_nits,
            min_millinits: self.min_millinits,
            min_nits16: self.min_nits16,
            cap16: self.cap16,
            als_millilux: self.als_millilux,
            als_clear: self.als_clear,
            als_ir: self.als_ir,
            display_on: self.display_on,
            power_mode: self.power_mode,
            aot_enabled: self.aot.is_some(),
            has_panel: self.has_panel,
            has_als: self.has_als,
        }
    }
}

static SHARED: AtomicPtr<Shared> = AtomicPtr::new(ptr::null_mut());
/// Fallback process-local state when [`init`] has not been called (e.g. unit tests without `shm::init()`).
static LOCAL_SHARED: Global<Shared> = Global::new(Shared::default_new());

fn shared_ptr() -> *mut Shared {
    let p = SHARED.load(Ordering::Acquire);
    if !p.is_null() {
        p
    } else {
        LOCAL_SHARED.get()
    }
}

// Per-process socket state (never shared across fork).
static SOCKET_LOCK: Lock = Lock::new();
static SOCKET_PATH: Global<[u8; path::kMax]> = Global::new([0; path::kMax]);
static CONN_LOCK: Lock = Lock::new();
static CONN_FD: Global<c_int> = Global::new(-1);
static CONN_FAIL_AT_MS: Global<u64> = Global::new(0);

/// Allocates cross-process brightness/ALS shared state in `shm`. Call once in `main()` before the first fork.
pub fn init() {
    let p = shm::alloc(size_of::<Shared>()).cast::<Shared>();
    if p.is_null() {
        return;
    }
    // SAFETY: freshly allocated shm block of size_of::<Shared>() bytes, initialized once before fork.
    unsafe { p.write(Shared::default_new()) };
    SHARED.store(p, Ordering::Release);
}

/// Sets an explicit host `brightness.sock` path (e.g. from `--brightness-socket`).
pub fn set_socket(sock: &CStr) {
    let _hold = Hold::new(&SOCKET_LOCK);
    // SAFETY: guarded by SOCKET_LOCK.
    unsafe { copy_cstr(&mut *SOCKET_PATH.get(), sock.to_bytes()) };
    close_conn();
}

/// Prepares process-local locks before `fork(2)`.
pub fn before_fork() {
    SOCKET_LOCK.lock();
    CONN_LOCK.lock();
}

/// Restores process-local locks after `fork(2)` and detaches inherited socket fd in the child.
pub fn after_fork(child: bool) {
    if child {
        // SAFETY: CONN_LOCK is held across fork; child closes its inherited copy so peers do not interleave frames.
        unsafe {
            let fd = *CONN_FD.get();
            if fd >= 0 {
                libc::close(fd);
                *CONN_FD.get() = -1;
            }
            *CONN_FAIL_AT_MS.get() = 0;
        }
    }
    CONN_LOCK.unlock();
    SOCKET_LOCK.unlock();
}

// ---- pure conversions & curves (matching drivers/brightness/oneios_bl_request.h & OneiOSBacklight.cpp) -------------

/// Monotonic time in milliseconds for resend deduplication and reconnect backoff.
fn monotonic_ms() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime writes a valid local timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64).saturating_mul(1_000).saturating_add((ts.tv_nsec as u64) / 1_000_000)
}

/// Clamps a scaled fraction (`0..=FULL`) with +1% float overshoot tolerance, rejecting negative or out-of-range.
fn fraction_of(scaled: i64) -> Option<u16> {
    let top = i64::from(FULL);
    if scaled < 0 || scaled > top * 101 / 100 {
        return None;
    }
    Some(scaled.min(top) as u16)
}

/// Converts a signed 16.16 fixed-point fraction (`0..=0x10000`, e.g. `DisplayBrightnessSliderPosition`) to `0..=65535`.
pub fn fixed16_fraction_to_u16(raw: u64) -> Option<u16> {
    let v = (raw as u32) as i32;
    if v < 0 {
        return None;
    }
    fraction_of((i64::from(v) * i64::from(FULL) + 0x8000) >> 16)
}

/// Converts a floating-point fraction (`0.0..=1.0`, up to `1.01`) to `0..=65535`.
pub fn float_fraction_to_u16(val: f64) -> Option<u16> {
    if !val.is_finite() || val < 0.0 || val > 1.01 {
        return None;
    }
    let scaled = (val.min(1.0) * f64::from(FULL)).round() as i64;
    fraction_of(scaled)
}

/// Decodes a numeric `DisplayBrightness` value (`OSNumber` bits + width), matching `obl_number_fraction`.
///
/// Rejects `0`/`1` when `bits` is 31 or 63 (IOKit's `DoCFSerializeBinary` truncates Float32/Float64 to an integer),
/// and accepts genuine IEEE 754 float32/float64 bit patterns in `[2^-27, 1.01]`.
pub fn display_brightness_number_to_u16(raw: u64, bits: u32) -> Option<u16> {
    if raw <= 1 {
        return None;
    }
    if bits == 63 || (bits > 32 && raw > 0xffff_ffff) {
        let exp = ((raw >> 52) & 0x7ff) as u32;
        if !(1023 - 27..=1023).contains(&exp) {
            return None;
        }
        return float_fraction_to_u16(f64::from_bits(raw));
    }
    if raw <= 0xffff_ffff {
        let exp = ((raw >> 23) & 0xff) as u32;
        if (127 - 27..=127).contains(&exp) {
            return float_fraction_to_u16(f64::from(f32::from_bits(raw as u32)));
        }
    }
    None
}

/// Decodes a 4-byte (`f32`) or 8-byte (`f64`) little-endian `OSData` brightness fraction.
pub fn data_fraction_to_u16(bytes: &[u8]) -> Option<u16> {
    match bytes.len() {
        4 => float_fraction_to_u16(f64::from(f32::from_le_bytes(bytes.try_into().ok()?))),
        8 => float_fraction_to_u16(f64::from_le_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
}

/// Decodes a decimal string (`"0.5"`, `"1"`, `".25"`) to `0..=65535`.
pub fn string_fraction_to_u16(bytes: &[u8]) -> Option<u16> {
    let s = core::str::from_utf8(bytes).ok()?.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() {
        return None;
    }
    float_fraction_to_u16(s.parse::<f64>().ok()?)
}

/// Converts signed 16.16 nits (`brightness-nits` / `IOMFBBrightnessLevel`) against `max_nits` and optional 16.16 `cap16`
/// into a linear level `0..=65535` (exact port of `obl_nits_level`).
///
/// Returns `None` for `nits16 <= 0`: zero or negative nits is not a backlight level (only `RequestPowerChange(0)`
/// floors the panel and sleeps the touch IC).
pub fn nits16_to_linear_u16(nits16: i32, cap16: i32, max_nits: u32) -> Option<u16> {
    if nits16 <= 0 || max_nits == 0 {
        return None;
    }
    let mut n = nits16 as u64;
    let top = u64::from(max_nits) << 16;
    if cap16 > 0 && n > cap16 as u64 {
        n = cap16 as u64;
    }
    if n > top {
        n = top;
    }
    // Any positive luminance (including ultra-low CoreBrightness AOD nits) stays >= 1 so it is
    // never confused with 0/off; <= 0 returns None above.
    Some(((n * u64::from(FULL)) / top).clamp(1, u64::from(FULL)) as u16)
}

/// Converts millinits (`brightness-mil-nits` / `BrightnessMilliNits`) against `max_nits` and optional 16.16 `cap16`
/// into a linear level `0..=65535`.
pub fn millinits_to_linear_u16(millinits: i64, cap16: i32, max_nits: u32) -> Option<u16> {
    if millinits <= 0 || max_nits == 0 {
        return None;
    }
    let nits16 = (((millinits as u128) << 16) / 1_000).max(1);
    let clamped = i32::try_from(nits16.min(i32::MAX as u128)).unwrap_or(i32::MAX);
    nits16_to_linear_u16(clamped, cap16, max_nits)
}

/// Converts a perceived slider integer (`0..=255`, or `0..=65536` when a caller writes 16-bit/16.16 scale) to `0..=65535`.
pub fn slider_int_to_u16(value: i64) -> u16 {
    if value <= 0 {
        return 0;
    }
    if value <= i64::from(VALUE_MAX) {
        return ((value as u64 * u64::from(FULL)) / u64::from(VALUE_MAX)).min(u64::from(FULL)) as u16;
    }
    if value <= 0x10000 {
        return ((value as u64 * u64::from(FULL) + 0x8000) >> 16).min(u64::from(FULL)) as u16;
    }
    FULL
}

/// Converts `level_u16` (`0..=65535`) on the perceived slider scale to `0..=255` (rounded).
pub fn slider_u16_to_255(level: u16) -> u32 {
    ((u64::from(level) * u64::from(VALUE_MAX) + u64::from(FULL) / 2) / u64::from(FULL)).min(u64::from(VALUE_MAX)) as u32
}

/// Computes the luminance in 16.16 nits for a perceived slider value `0..=255` on the host's squared curve
/// (matches `OneiOSBacklight::nits16For`).
pub fn slider_255_to_nits16(value: u32, max_nits: u32, min_nits16: u32) -> u32 {
    let v = u64::from(value.min(VALUE_MAX));
    let n = ((u64::from(max_nits) << 16) * v * v) / (u64::from(VALUE_MAX) * u64::from(VALUE_MAX));
    n.max(u64::from(min_nits16)).min(u64::from(u32::MAX)) as u32
}

/// Undoes the host's squared curve to turn a linear level `0..=65535` into `IODisplayParameters.brightness.value` (`0..=255`).
pub fn linear_u16_to_slider_255(level: u16) -> u32 {
    let square = (u64::from(level) * u64::from(VALUE_MAX) * u64::from(VALUE_MAX)) / u64::from(FULL);
    let mut val = 0u64;
    while (val + 1) * (val + 1) <= square && val < u64::from(VALUE_MAX) {
        val += 1;
    }
    val as u32
}

/// Converts whole nits to signed 16.16 product luminance (matches `obl_product_nits16`, clamped `1..=32767`).
pub fn product_nits16(nits: u32) -> u32 {
    nits.clamp(1, 32_767) << 16
}

/// Builds the 17-point `backlight-marketing-table` (16.16 nits across `0..=16` on the host's squared curve).
pub fn marketing_table(max_nits: u32, min_nits16: u32) -> [u32; TABLE_POINTS] {
    let mut table = [0u32; TABLE_POINTS];
    let denom = ((TABLE_POINTS - 1) * (TABLE_POINTS - 1)) as u64;
    for (i, slot) in table.iter_mut().enumerate() {
        let idx = i as u64;
        let v = ((u64::from(max_nits) << 16) * idx * idx) / denom;
        *slot = v.max(u64::from(min_nits16)).min(u64::from(u32::MAX)) as u32;
    }
    table
}

/// Converts a `FadePeriod` (16.16 seconds) to milliseconds, clamped to `0..=10000`.
pub fn fade_fixed16_to_ms(raw: u64) -> u16 {
    let v = (raw as u32) as i32;
    if v <= 0 {
        return 0;
    }
    let ms = (u64::from(v as u32) * 1_000) >> 16;
    ms.min(u64::from(MAX_FADE_MS)) as u16
}

/// Converts a dictionary `Period` or `brightness-fade-period` (seconds as float32/float64 bits, 16.16, or whole
/// seconds) into milliseconds (`0..=10000`).
pub fn fade_period_to_ms(raw: u64, bits: u32) -> u16 {
    if raw == 0 {
        return 0;
    }
    if raw < 100 {
        return ((raw * 1_000).min(u64::from(MAX_FADE_MS))) as u16;
    }
    if bits == 63 || (bits > 32 && raw > 0xffff_ffff) {
        let s = f64::from_bits(raw);
        if s.is_finite() && (0.0..=10.0).contains(&s) {
            return (s * 1_000.0).round().clamp(0.0, f64::from(MAX_FADE_MS)) as u16;
        }
    }
    if raw <= 0xffff_ffff {
        let exp = ((raw >> 23) & 0xff) as u32;
        if (100..=135).contains(&exp) {
            let s = f32::from_bits(raw as u32);
            if s.is_finite() && (0.0..=10.0).contains(&s) {
                return (s * 1_000.0).round().clamp(0.0, f32::from(MAX_FADE_MS)) as u16;
            }
        }
        return fade_fixed16_to_ms(raw);
    }
    0
}

/// Converts millilux to clamped lux (`0.0..=100_000.0`).
pub fn millilux_to_lux(millilux: u32) -> f32 {
    (millilux as f32 / 1_000.0).clamp(0.0, MAX_ALS_LUX)
}

// ---- lazy AF_UNIX client to xnuhost's <scratch>/brightness.sock ----------------------------------------------------

fn file_exists(path_nul: &[u8]) -> bool {
    // SAFETY: path_nul is NUL-terminated.
    unsafe { libc::access(path_nul.as_ptr().cast(), libc::F_OK) == 0 }
}

/// Resolves the host `brightness.sock` path into `out`.
///
/// Order: explicit [`set_socket`], `$IDROID_SCRATCH/brightness.sock`, `<scratch>/brightness.sock` (parent of
/// `path::shm_dir()`), `/data/data/ikernel-scratch/brightness.sock` (if present), `<root>/../brightness.sock`.
pub fn socket_path(out: &mut [u8; path::kMax]) -> bool {
    {
        let _hold = Hold::new(&SOCKET_LOCK);
        // SAFETY: guarded by SOCKET_LOCK.
        let explicit = unsafe { cbuf(&*SOCKET_PATH.get()) };
        if !explicit.to_bytes().is_empty() {
            copy_cstr(out, explicit.to_bytes());
            return true;
        }
    }
    if let Ok(scratch) = std::env::var("IDROID_SCRATCH") {
        let s = scratch.trim_end_matches('/');
        if !s.is_empty() {
            let mut buf = Vec::with_capacity(s.len() + 20);
            buf.extend_from_slice(s.as_bytes());
            buf.extend_from_slice(b"/brightness.sock");
            if buf.len() < out.len() {
                copy_cstr(out, &buf);
                return true;
            }
        }
    }
    let shm = path::shm_dir().to_bytes();
    if let Some(slash) = shm.iter().rposition(|&b| b == b'/') {
        if slash > 0 {
            let mut buf = Vec::with_capacity(slash + 20);
            buf.extend_from_slice(&shm[..slash]);
            buf.extend_from_slice(b"/brightness.sock");
            if buf.len() < out.len() {
                copy_cstr(out, &buf);
                return true;
            }
        }
    }
    let mut fallback = [0u8; 64];
    fallback[..DEFAULT_SCRATCH_SOCK.len()].copy_from_slice(DEFAULT_SCRATCH_SOCK);
    if file_exists(&fallback) {
        copy_cstr(out, DEFAULT_SCRATCH_SOCK);
        return true;
    }
    let root = path::root().to_bytes();
    if let Some(slash) = root.iter().rposition(|&b| b == b'/') {
        if slash > 0 {
            let mut buf = Vec::with_capacity(slash + 20);
            buf.extend_from_slice(&root[..slash]);
            buf.extend_from_slice(b"/brightness.sock");
            if buf.len() < out.len() {
                copy_cstr(out, &buf);
                return true;
            }
        }
    }
    false
}

fn close_conn() {
    let _hold = Hold::new(&CONN_LOCK);
    // SAFETY: guarded by CONN_LOCK.
    unsafe {
        let fd = *CONN_FD.get();
        if fd >= 0 {
            libc::close(fd);
            *CONN_FD.get() = -1;
        }
        *CONN_FAIL_AT_MS.get() = 0;
    }
}

fn connect_locked() -> c_int {
    // SAFETY: caller holds CONN_LOCK.
    unsafe {
        let cur = *CONN_FD.get();
        if cur >= 0 {
            return cur;
        }
        let now = monotonic_ms();
        let failed_at = *CONN_FAIL_AT_MS.get();
        if failed_at != 0 && now.saturating_sub(failed_at) < RECONNECT_BACKOFF_MS {
            return -1;
        }
    }
    let mut spath = [0u8; path::kMax];
    if !socket_path(&mut spath) {
        return -1;
    }
    let bytes = cbuf(&spath).to_bytes_with_nul();
    // SAFETY: zero-initialized sockaddr_un POD struct.
    let mut addr: libc::sockaddr_un = unsafe { core::mem::zeroed() };
    if bytes.len() > addr.sun_path.len() {
        return -1;
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, &s) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *d = s as c_char;
    }
    // SAFETY: creates non-blocking AF_UNIX stream socket and connects with bounded poll(2) wait.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    if fd < 0 {
        return -1;
    }
    let len = (offset_of!(libc::sockaddr_un, sun_path) + bytes.len()) as libc::socklen_t;
    // SAFETY: addr is valid for len bytes.
    let r = unsafe { libc::connect(fd, (&raw const addr).cast(), len) };
    if r != 0 {
        let err = crate::sys::errno();
        if err != libc::EINPROGRESS && err != libc::EAGAIN {
            // SAFETY: closes our fresh fd on immediate connect failure.
            unsafe {
                libc::close(fd);
                *CONN_FAIL_AT_MS.get() = monotonic_ms();
            }
            return -1;
        }
        let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
        // SAFETY: event-driven bounded poll(2) waiting for connect completion.
        let pr = unsafe { libc::poll(&mut pfd, 1, CONNECT_TIMEOUT_MS) };
        let mut so_err: c_int = 0;
        let mut so_len = size_of::<c_int>() as libc::socklen_t;
        // SAFETY: reads SO_ERROR on our socket.
        let ok = pr > 0
            && unsafe {
                libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut so_err).cast(), &mut so_len) == 0
            }
            && so_err == 0;
        if !ok {
            // SAFETY: closes our fresh fd on connect error/timeout.
            unsafe {
                libc::close(fd);
                *CONN_FAIL_AT_MS.get() = monotonic_ms();
            }
            return -1;
        }
    }
    // SAFETY: caller holds CONN_LOCK.
    unsafe {
        *CONN_FD.get() = fd;
        *CONN_FAIL_AT_MS.get() = 0;
    }
    fd
}

fn send_frame_fd(fd: c_int, frame: &[u8; WIRE_FRAME_LEN]) -> bool {
    let mut off = 0usize;
    while off < WIRE_FRAME_LEN {
        // SAFETY: sends frame bytes with MSG_NOSIGNAL so host close never delivers SIGPIPE.
        let n = unsafe {
            libc::send(
                fd,
                frame.as_ptr().add(off).cast(),
                WIRE_FRAME_LEN - off,
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        if n > 0 {
            off += n as usize;
        } else if n < 0 {
            let err = crate::sys::errno();
            if err == libc::EINTR {
                continue;
            }
            if err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
                // SAFETY: bounded poll(2) wait for socket send space.
                if unsafe { libc::poll(&mut pfd, 1, READ_TIMEOUT_MS) } > 0 && (pfd.revents & libc::POLLOUT) != 0 {
                    continue;
                }
            }
            return false;
        } else {
            return false;
        }
    }
    true
}

fn recv_frame_fd(fd: c_int, out: &mut [u8; WIRE_FRAME_LEN]) -> bool {
    let mut off = 0usize;
    while off < WIRE_FRAME_LEN {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: bounded event-driven poll(2) wait for host reply.
        let pr = unsafe { libc::poll(&mut pfd, 1, READ_TIMEOUT_MS) };
        if pr < 0 {
            if crate::sys::errno() == libc::EINTR {
                continue;
            }
            return false;
        }
        if pr == 0 || (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            return false;
        }
        // SAFETY: reads remaining frame bytes into out.
        let n = unsafe { libc::read(fd, out.as_mut_ptr().add(off).cast(), WIRE_FRAME_LEN - off) };
        if n > 0 {
            off += n as usize;
        } else if n < 0 {
            let err = crate::sys::errno();
            if err == libc::EINTR || err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                continue;
            }
            return false;
        } else {
            return false;
        }
    }
    true
}

fn send_wire(frame: &[u8; WIRE_FRAME_LEN]) -> bool {
    let _hold = Hold::new(&CONN_LOCK);
    for attempt in 0..2 {
        let fd = connect_locked();
        if fd < 0 {
            return false;
        }
        if send_frame_fd(fd, frame) {
            return true;
        }
        // Drop broken connection and retry once.
        // SAFETY: guarded by CONN_LOCK.
        unsafe {
            libc::close(fd);
            *CONN_FD.get() = -1;
            if attempt == 1 {
                *CONN_FAIL_AT_MS.get() = monotonic_ms();
            }
        }
    }
    false
}

fn query_host_state() -> Option<HostState> {
    let mut req = [0u8; WIRE_FRAME_LEN];
    req[0..4].copy_from_slice(&WIRE_MAGIC);
    req[4] = MSG_GET;

    let _hold = Hold::new(&CONN_LOCK);
    for attempt in 0..2 {
        let fd = connect_locked();
        if fd < 0 {
            return None;
        }
        if send_frame_fd(fd, &req) {
            // Drain any interleaved MSG_ALS frames before reading MSG_STATE.
            for _ in 0..4 {
                let mut reply = [0u8; WIRE_FRAME_LEN];
                if !recv_frame_fd(fd, &mut reply) {
                    break;
                }
                if reply[0..4] != WIRE_MAGIC {
                    break;
                }
                if reply[4] == MSG_ALS {
                    let mlx = u32::from_le_bytes([reply[8], reply[9], reply[10], reply[11]]);
                    let clear = u32::from_le_bytes([reply[12], reply[13], reply[14], reply[15]]);
                    let ir = u32::from_le_bytes([reply[16], reply[17], reply[18], reply[19]]);
                    on_als_sample(mlx, clear, ir);
                    continue;
                }
                if reply[4] == MSG_STATE {
                    let flags = reply[5];
                    return Some(HostState {
                        level_u16: u16::from_le_bytes([reply[8], reply[9]]),
                        max_nits: u16::from_le_bytes([reply[10], reply[11]]),
                        min_millinits: u32::from_le_bytes([reply[20], reply[21], reply[22], reply[23]]),
                        als_millilux: u32::from_le_bytes([reply[16], reply[17], reply[18], reply[19]]),
                        display_on: (flags & STATE_DISPLAY_ON) != 0,
                        has_panel: (flags & STATE_HAS_PANEL) != 0,
                        has_als: (flags & STATE_HAS_ALS) != 0,
                    });
                }
                break;
            }
        }
        // SAFETY: guarded by CONN_LOCK.
        unsafe {
            libc::close(fd);
            *CONN_FD.get() = -1;
            if attempt == 1 {
                *CONN_FAIL_AT_MS.get() = monotonic_ms();
            }
        }
    }
    None
}

#[derive(Clone, Copy, Debug)]
struct HostState {
    level_u16: u16,
    max_nits: u16,
    min_millinits: u32,
    als_millilux: u32,
    display_on: bool,
    has_panel: bool,
    has_als: bool,
}

/// Lazily synchronizes initial panel bounds and level from xnuhost over `brightness.sock`.
pub fn ensure_synced() {
    let sh = shared_ptr();
    // SAFETY: sh points to valid Shared (shm or LOCAL_SHARED).
    let already = unsafe {
        let _hold = shm::Hold::new(&(*sh).lock);
        (*sh).synced
    };
    if already {
        return;
    }
    let Some(st) = query_host_state() else { return };
    // SAFETY: sh points to valid Shared; mutated under shm::Lock.
    unsafe {
        let _hold = shm::Hold::new(&(*sh).lock);
        if (*sh).synced {
            return;
        }
        let max_nits = u32::from(st.max_nits).clamp(1, MAX_NITS_BOUND);
        let mut min_nits16 = ((u64::from(st.min_millinits) << 16) / 1_000) as u32;
        if min_nits16 == 0 || min_nits16 >= (max_nits << 16) {
            min_nits16 = DEFAULT_MIN_NITS16;
        }
        (*sh).synced = true;
        (*sh).has_panel = st.has_panel;
        (*sh).has_als = st.has_als;
        (*sh).display_on = st.display_on;
        if !st.display_on {
            (*sh).power_mode = DISPLAY_POWER_OFF;
        } else if (*sh).power_mode == DISPLAY_POWER_OFF {
            (*sh).power_mode = DISPLAY_POWER_ON;
        }
        (*sh).max_nits = max_nits;
        (*sh).min_millinits = st.min_millinits.max(((u64::from(min_nits16) * 1_000) >> 16) as u32);
        (*sh).min_nits16 = min_nits16;
        (*sh).level_u16 = st.level_u16;
        (*sh).linear = false;
        (*sh).value_255 = slider_u16_to_255(st.level_u16);
        (*sh).nits16 = slider_255_to_nits16((*sh).value_255, max_nits, min_nits16);
        if st.als_millilux != 0 && !(*sh).als_seen {
            (*sh).als_millilux = st.als_millilux;
            (*sh).als_seen = true;
        }
    }
    logf!(
        "ikernel: brightness: synced from host (level=%u, max_nits=%u, min_millinits=%u, als=%u mlx)",
        c_uint::from(st.level_u16),
        c_uint::from(st.max_nits),
        st.min_millinits as c_uint,
        st.als_millilux as c_uint
    );
}

// ---- self-contained OSSerializeBinary & XML property parser/encoder ------------------------------------------------

/// Minimal IOKit OSObject property value used by [`on_set_properties`] and [`get_property`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropVal {
    Number { value: u64, bits: u32 },
    Bool(bool),
    String(Vec<u8>),
    Data(Vec<u8>),
    Dict(Vec<(Vec<u8>, PropVal)>),
    Array(Vec<PropVal>),
}

impl PropVal {
    pub fn dict_get(&self, key: &[u8]) -> Option<&PropVal> {
        match self {
            PropVal::Dict(entries) => entries.iter().find(|(k, _)| k.as_slice() == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<(u64, u32)> {
        match *self {
            PropVal::Number { value, bits } => Some((value, bits)),
            _ => None,
        }
    }
}

/// Decodes an OSSerializeBinary (`0xd3`/`0xd4` magic) or IOKit XML `<dict>...</dict>` property payload.
pub fn parse_properties(raw: &[u8]) -> Option<PropVal> {
    if raw.len() >= 4 && (raw[0] == 0xd3 || raw[0] == 0xd4) {
        let mut pos = 4usize;
        let mut objs: Vec<PropVal> = Vec::new();
        let mut end = false;
        return parse_bin_one(raw, &mut pos, &mut objs, &mut end);
    }
    let trimmed = skip_ws(raw);
    if trimmed.starts_with(b"<") {
        let mut pos = 0usize;
        return parse_xml_one(trimmed, &mut pos);
    }
    None
}

fn parse_bin_one(p: &[u8], pos: &mut usize, objs: &mut Vec<PropVal>, end: &mut bool) -> Option<PropVal> {
    if *pos + 4 > p.len() {
        return None;
    }
    let key = u32::from_le_bytes(p[*pos..*pos + 4].try_into().ok()?);
    *pos += 4;
    let kind = key & 0x7f00_0000;
    let len = key & 0x00ff_ffff;
    *end = (key & 0x8000_0000) != 0;
    let padded = ((len + 3) & !3) as usize;
    let my_idx = objs.len();
    objs.push(PropVal::Bool(false));

    let val = match kind {
        0x0100_0000 => {
            let mut entries = Vec::new();
            let mut done = len == 0;
            while !done {
                let mut ke = false;
                let k = parse_bin_one(p, pos, objs, &mut ke)?;
                let v = parse_bin_one(p, pos, objs, &mut done)?;
                let mut ks = match k {
                    PropVal::String(s) | PropVal::Data(s) => s,
                    _ => return None,
                };
                if ks.last() == Some(&0) {
                    ks.pop();
                }
                entries.push((ks, v));
            }
            PropVal::Dict(entries)
        }
        0x0200_0000 | 0x0300_0000 => {
            let mut arr = Vec::new();
            let mut done = len == 0;
            while !done {
                arr.push(parse_bin_one(p, pos, objs, &mut done)?);
            }
            PropVal::Array(arr)
        }
        0x0400_0000 => {
            if *pos + 8 > p.len() {
                return None;
            }
            let num = u64::from_le_bytes(p[*pos..*pos + 8].try_into().ok()?);
            *pos += 8;
            PropVal::Number { value: num, bits: len }
        }
        0x0800_0000 => {
            if *pos + padded > p.len() {
                return None;
            }
            let l = if len != 0 { len as usize - 1 } else { 0 };
            let s = p[*pos..*pos + l].to_vec();
            *pos += padded;
            PropVal::String(s)
        }
        0x0900_0000 | 0x0a00_0000 => {
            if *pos + padded > p.len() {
                return None;
            }
            let s = p[*pos..*pos + len as usize].to_vec();
            *pos += padded;
            if kind == 0x0900_0000 {
                PropVal::String(s)
            } else {
                PropVal::Data(s)
            }
        }
        0x0b00_0000 => PropVal::Bool(len != 0),
        0x0c00_0000 => {
            let ridx = len as usize;
            if ridx >= my_idx {
                return None;
            }
            let referenced = objs[ridx].clone();
            objs.pop();
            return Some(referenced);
        }
        _ => return None,
    };
    objs[my_idx] = val.clone();
    Some(val)
}

fn skip_ws(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if b.is_ascii_whitespace() || b == 0 {
            s = &s[1..];
        } else {
            break;
        }
    }
    s
}

fn parse_xml_tag<'a>(p: &'a [u8], pos: &mut usize) -> Option<(&'a [u8], bool, bool, &'a [u8])> {
    while *pos < p.len() && (p[*pos].is_ascii_whitespace() || p[*pos] == 0) {
        *pos += 1;
    }
    if *pos >= p.len() || p[*pos] != b'<' {
        return None;
    }
    *pos += 1;
    let close = if *pos < p.len() && p[*pos] == b'/' {
        *pos += 1;
        true
    } else {
        false
    };
    let start = *pos;
    while *pos < p.len() && p[*pos] != b'>' {
        *pos += 1;
    }
    if *pos >= p.len() {
        return None;
    }
    let mut tag_end = *pos;
    *pos += 1;
    let empty = tag_end > start && p[tag_end - 1] == b'/';
    if empty {
        tag_end -= 1;
    }
    let full = &p[start..tag_end];
    let name_end = full.iter().position(|b| b.is_ascii_whitespace()).unwrap_or(full.len());
    Some((&full[..name_end], close, empty, &full[name_end..]))
}

fn parse_xml_text<'a>(p: &'a [u8], pos: &mut usize) -> &'a [u8] {
    let start = *pos;
    while *pos < p.len() && p[*pos] != b'<' {
        *pos += 1;
    }
    &p[start..*pos]
}

fn parse_xml_one(p: &[u8], pos: &mut usize) -> Option<PropVal> {
    let (name, close, empty, attrs) = parse_xml_tag(p, pos)?;
    if close {
        return None;
    }
    match name {
        b"true" => Some(PropVal::Bool(true)),
        b"false" => Some(PropVal::Bool(false)),
        b"dict" => {
            let mut entries = Vec::new();
            if empty {
                return Some(PropVal::Dict(entries));
            }
            loop {
                let save = *pos;
                let (tname, tclose, _, _) = parse_xml_tag(p, pos)?;
                if tclose && tname == b"dict" {
                    break;
                }
                if tname != b"key" {
                    *pos = save;
                    return None;
                }
                let key = parse_xml_text(p, pos).to_vec();
                let (kn, kc, _, _) = parse_xml_tag(p, pos)?;
                if !kc || kn != b"key" {
                    return None;
                }
                let val = parse_xml_one(p, pos)?;
                entries.push((key, val));
            }
            Some(PropVal::Dict(entries))
        }
        b"array" | b"set" => {
            let mut arr = Vec::new();
            if empty {
                return Some(PropVal::Array(arr));
            }
            loop {
                let save = *pos;
                let (tname, tclose, _, _) = parse_xml_tag(p, pos)?;
                if tclose && tname == name {
                    break;
                }
                *pos = save;
                arr.push(parse_xml_one(p, pos)?);
            }
            Some(PropVal::Array(arr))
        }
        b"integer" => {
            let mut bits = 64u32;
            if let Ok(a) = core::str::from_utf8(attrs) {
                if let Some(rest) = a.split("size=\"").nth(1) {
                    if let Some(num) = rest.split('"').next() {
                        if let Ok(b) = num.parse::<u32>() {
                            bits = b;
                        }
                    }
                }
            }
            let txt = core::str::from_utf8(parse_xml_text(p, pos)).ok()?.trim();
            let (en, ec, _, _) = parse_xml_tag(p, pos)?;
            if !ec || en != b"integer" {
                return None;
            }
            let value = if let Some(hex) = txt.strip_prefix("0x").or_else(|| txt.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16).ok()?
            } else if let Some(neg) = txt.strip_prefix('-') {
                (neg.parse::<i64>().ok()?.wrapping_neg()) as u64
            } else {
                txt.parse::<u64>().ok()?
            };
            Some(PropVal::Number { value, bits })
        }
        b"string" => {
            if empty {
                return Some(PropVal::String(Vec::new()));
            }
            let txt = parse_xml_text(p, pos).to_vec();
            let (en, ec, _, _) = parse_xml_tag(p, pos)?;
            if !ec || en != b"string" {
                return None;
            }
            Some(PropVal::String(txt))
        }
        _ => None,
    }
}

/// Encodes a [`PropVal`] as OSSerializeBinary (`0xd3 0x00 0x00 0x00` header), matching `iokit.rs::serialize()`.
pub fn encode_bin(v: &PropVal) -> Vec<u8> {
    let mut out = vec![0xd3, 0, 0, 0];
    encode_bin_one(&mut out, v, true);
    out
}

fn encode_bin_one(out: &mut Vec<u8>, v: &PropVal, last: bool) {
    fn word(o: &mut Vec<u8>, w: u32) {
        o.extend_from_slice(&w.to_le_bytes());
    }
    fn padded(o: &mut Vec<u8>, p: &[u8]) {
        o.extend_from_slice(p);
        while o.len() & 3 != 0 {
            o.push(0);
        }
    }
    let end = if last { 0x8000_0000u32 } else { 0 };
    match v {
        PropVal::Dict(entries) => {
            word(out, 0x0100_0000 | end | entries.len() as u32);
            for (i, (k, val)) in entries.iter().enumerate() {
                word(out, 0x0800_0000 | (k.len() as u32 + 1));
                let mut kn = k.clone();
                kn.push(0);
                padded(out, &kn);
                encode_bin_one(out, val, i + 1 == entries.len());
            }
        }
        PropVal::Array(arr) => {
            word(out, 0x0200_0000 | end | arr.len() as u32);
            for (i, x) in arr.iter().enumerate() {
                encode_bin_one(out, x, i + 1 == arr.len());
            }
        }
        PropVal::Number { value, bits } => {
            word(out, 0x0400_0000 | end | (*bits & 0x00ff_ffff));
            padded(out, &value.to_le_bytes());
        }
        PropVal::String(s) => {
            word(out, 0x0900_0000 | end | s.len() as u32);
            padded(out, s);
        }
        PropVal::Data(d) => {
            word(out, 0x0a00_0000 | end | d.len() as u32);
            padded(out, d);
        }
        PropVal::Bool(b) => {
            word(out, 0x0b00_0000 | end | u32::from(*b));
        }
    }
}

// ---- guest property set & get handlers (AppleARMBacklight + IOMobileFramebuffer) -----------------------------------

fn apply_level(level_u16: u16, fade_ms: u16, linear: bool, key_name: &CStr) {
    let sh = shared_ptr();
    let now = monotonic_ms();
    // SAFETY: sh points to valid Shared; guarded by shm::Lock.
    let (should_send, req_num, max_nits) = unsafe {
        let _hold = shm::Hold::new(&(*sh).lock);
        (*sh).requests = (*sh).requests.wrapping_add(1);
        let max_nits = (*sh).max_nits;
        let min_nits16 = (*sh).min_nits16;
        (*sh).level_u16 = level_u16;
        (*sh).linear = linear;
        if linear {
            let nits16 = ((u64::from(level_u16) * (u64::from(max_nits) << 16)) / u64::from(FULL)) as u32;
            (*sh).nits16 = nits16.max(min_nits16);
            (*sh).value_255 = linear_u16_to_slider_255(level_u16);
        } else {
            let val255 = slider_u16_to_255(level_u16);
            (*sh).value_255 = val255;
            (*sh).nits16 = slider_255_to_nits16(val255, max_nits, min_nits16);
        }
        let dup = (*sh).sent_valid
            && (*sh).sent_level == level_u16
            && (*sh).sent_fade_ms == fade_ms
            && (*sh).sent_linear == linear
            && now.saturating_sub((*sh).sent_at_ms) < RESEND_MS;
        if dup {
            (*sh).sent_skipped = (*sh).sent_skipped.wrapping_add(1);
            (false, (*sh).requests, max_nits)
        } else {
            (*sh).sent_valid = true;
            (*sh).sent_level = level_u16;
            (*sh).sent_fade_ms = fade_ms;
            (*sh).sent_linear = linear;
            (*sh).sent_at_ms = now;
            (true, (*sh).requests, max_nits)
        }
    };
    if !should_send {
        return;
    }
    let mut frame = [0u8; WIRE_FRAME_LEN];
    frame[0..4].copy_from_slice(&WIRE_MAGIC);
    frame[4] = MSG_SET;
    frame[5] = if linear { FLAG_LINEAR } else { 0 };
    frame[8..10].copy_from_slice(&level_u16.to_le_bytes());
    frame[10..12].copy_from_slice(&fade_ms.to_le_bytes());
    let _ = send_wire(&frame);
    if req_num <= 16 || req_num % 64 == 0 {
        let mode = if linear { c"linear" } else { c"slider" };
        logf!(
            "ikernel: brightness: %s -> level %u/65535 (%s, fade %u ms, max %u nits)",
            key_name.as_ptr(),
            c_uint::from(level_u16),
            mode.as_ptr(),
            c_uint::from(fade_ms),
            max_nits as c_uint
        );
    }
}

fn extract_brightness_int(val: &PropVal) -> Option<i64> {
    match val {
        PropVal::Number { value, .. } => Some(*value as i64),
        PropVal::Dict(_) => val.dict_get(b"value").and_then(extract_brightness_int),
        _ => None,
    }
}

fn parse_display_brightness_val(val: &PropVal, fade_ms: &mut u16) -> Option<u16> {
    let pos = if let PropVal::Dict(_) = val {
        if let Some((p_raw, p_bits)) = val.dict_get(b"Period").and_then(PropVal::as_number) {
            let ms = fade_period_to_ms(p_raw, p_bits);
            if ms > 0 || p_raw == 0 {
                *fade_ms = ms;
            }
        }
        val.dict_get(b"Brightness")?
    } else {
        val
    };
    match pos {
        PropVal::Number { value, bits } => display_brightness_number_to_u16(*value, *bits),
        PropVal::Data(bytes) => data_fraction_to_u16(bytes),
        PropVal::String(bytes) => string_fraction_to_u16(bytes),
        _ => None,
    }
}

/// Processes a serialized `IORegistryEntrySetCFProperties` / `IOConnectSetCFProperties` payload for
/// `AppleARMBacklight` or `IOMobileFramebufferShim`. Returns `true` if a brightness property was recognized.
pub fn on_set_properties(raw: &[u8]) -> bool {
    let Some(PropVal::Dict(entries)) = parse_properties(raw) else {
        return false;
    };
    on_set_properties_dict(&entries)
}

/// Processes a parsed property dictionary for `AppleARMBacklight` or `IOMobileFramebufferShim`.
pub fn on_set_properties_dict(entries: &[(Vec<u8>, PropVal)]) -> bool {
    ensure_synced();
    let get = |k: &[u8]| entries.iter().find(|(ek, _)| ek.as_slice() == k).map(|(_, v)| v);

    // 1. Fade duration: `FadePeriod` (16.16 seconds) or `brightness-fade-period`.
    let mut fade_ms = 0u16;
    if let Some((raw, _)) = get(b"FadePeriod").and_then(PropVal::as_number) {
        fade_ms = fade_fixed16_to_ms(raw);
    } else if let Some((raw, bits)) = get(b"brightness-fade-period").and_then(PropVal::as_number) {
        fade_ms = fade_period_to_ms(raw, bits);
    }

    // 2. Cap: `brightness-nits-cap` (signed 16.16 nits; <= 0 clears cap).
    let mut handled = false;
    if let Some((raw, _)) = get(b"brightness-nits-cap").and_then(PropVal::as_number) {
        let cap16 = (raw as u32) as i32;
        let sh = shared_ptr();
        // SAFETY: sh points to valid Shared; mutated under shm::Lock.
        unsafe {
            let _hold = shm::Hold::new(&(*sh).lock);
            (*sh).cap16 = cap16;
        }
        handled = true;
    }

    // 2b. QuartzCore 24B156 Always-On Display state (`IOMFBDisplay::set_aot_service_property` -> `AOTEnable`).
    if let Some(aot_val) = get(b"AOTEnable") {
        let enabled = match *aot_val {
            PropVal::Bool(b) => Some(b),
            PropVal::Number { value, .. } => Some(value != 0),
            _ => None,
        };
        if let Some(enabled) = enabled {
            on_aot_enabled(enabled, AotSource::Service);
            handled = true;
        }
    }

    // 3. Direct perceived `brightness` (integer 0..255 or 0..65536 or { value = N }).
    if let Some(bval) = get(b"brightness") {
        if let Some(v) = extract_brightness_int(bval) {
            apply_level(slider_int_to_u16(v), fade_ms, false, c"brightness");
            return true;
        }
    }

    // 4. Nested `IODisplayParameters` ({ brightness = ..., BrightnessMilliNits = ... }).
    if let Some(params) = get(b"IODisplayParameters") {
        if let Some(bval) = params.dict_get(b"brightness") {
            if let Some(v) = extract_brightness_int(bval) {
                apply_level(slider_int_to_u16(v), fade_ms, false, c"IODisplayParameters.brightness");
                return true;
            }
        }
        if let Some(mval) = params.dict_get(b"BrightnessMilliNits") {
            if let Some(mn) = extract_brightness_int(mval) {
                let (cap16, max_nits) = {
                    let s = current_snapshot();
                    (s.cap16, s.max_nits)
                };
                if let Some(level) = millinits_to_linear_u16(mn, cap16, max_nits) {
                    mark_nits_seen();
                    apply_level(level, fade_ms, true, c"IODisplayParameters.BrightnessMilliNits");
                }
                return true;
            }
        }
    }

    // 5. Linear `brightness-nits` (signed 16.16 nits) — CoreBrightness BLControl's primary iOS 27 path.
    if let Some((raw, _)) = get(b"brightness-nits").and_then(PropVal::as_number) {
        let nits16 = (raw as u32) as i32;
        let (cap16, max_nits) = {
            let s = current_snapshot();
            (s.cap16, s.max_nits)
        };
        if let Some(level) = nits16_to_linear_u16(nits16, cap16, max_nits) {
            mark_nits_seen();
            apply_level(level, fade_ms, true, c"brightness-nits");
        }
        return true;
    }

    // 6. Linear `brightness-mil-nits` / `BrightnessMilliNits` (millinits).
    if let Some(mval) = get(b"brightness-mil-nits").or_else(|| get(b"BrightnessMilliNits")) {
        if let Some(mn) = extract_brightness_int(mval) {
            let (cap16, max_nits) = {
                let s = current_snapshot();
                (s.cap16, s.max_nits)
            };
            if let Some(level) = millinits_to_linear_u16(mn, cap16, max_nits) {
                mark_nits_seen();
                apply_level(level, fade_ms, true, c"brightness-mil-nits");
            }
            return true;
        }
    }

    // 7. `IOMobileFramebuffer` property `IOMFBBrightnessLevel` (signed 16.16 nits).
    if let Some((raw, _)) = get(b"IOMFBBrightnessLevel").and_then(PropVal::as_number) {
        let nits16 = (raw as u32) as i32;
        let (cap16, max_nits) = {
            let s = current_snapshot();
            (s.cap16, s.max_nits)
        };
        if let Some(level) = nits16_to_linear_u16(nits16, cap16, max_nits) {
            mark_nits_seen();
            apply_level(level, fade_ms, true, c"IOMFBBrightnessLevel");
        }
        return true;
    }

    // 8. `DisplayBrightnessSliderPosition` (signed 16.16 0..1; ignored once `brightness-nits` has arrived).
    if let Some((raw, _)) = get(b"DisplayBrightnessSliderPosition").and_then(PropVal::as_number) {
        if let Some(level) = fixed16_fraction_to_u16(raw) {
            if slider_position_allowed() {
                apply_level(level, fade_ms, false, c"DisplayBrightnessSliderPosition");
            }
            return true;
        }
    }

    // 9. `DisplayBrightness` (float/double/data/string or dict { Brightness, Period, Commit }).
    if let Some(db) = get(b"DisplayBrightness") {
        if let Some(level) = parse_display_brightness_val(db, &mut fade_ms) {
            if slider_position_allowed() {
                apply_level(level, fade_ms, false, c"DisplayBrightness");
            }
        }
        return true;
    }

    // 10. Commit-only requests (`commit` / `Commit`).
    if get(b"commit").is_some() || get(b"Commit").is_some() {
        return true;
    }

    handled
}

fn mark_nits_seen() {
    let sh = shared_ptr();
    // SAFETY: sh points to valid Shared; guarded by shm::Lock.
    unsafe {
        let _hold = shm::Hold::new(&(*sh).lock);
        (*sh).nits_seen = true;
    }
}

fn slider_position_allowed() -> bool {
    let sh = shared_ptr();
    // SAFETY: sh points to valid Shared; guarded by shm::Lock.
    unsafe {
        let _hold = shm::Hold::new(&(*sh).lock);
        if (*sh).nits_seen {
            (*sh).slider_ignored = (*sh).slider_ignored.wrapping_add(1);
            false
        } else {
            true
        }
    }
}

fn build_display_parameters(s: &Snapshot) -> PropVal {
    let cur_millinits = ((u64::from(s.nits16) * 1_000) >> 16) as u32;
    let min_millinits = ((u64::from(s.min_nits16) * 1_000) >> 16) as u32;
    let max_millinits = s.max_nits.saturating_mul(1_000);
    let range = |min: u32, max: u32, value: u32| {
        PropVal::Dict(vec![
            (b"min".to_vec(), PropVal::Number { value: u64::from(min), bits: 32 }),
            (b"max".to_vec(), PropVal::Number { value: u64::from(max), bits: 32 }),
            (b"value".to_vec(), PropVal::Number { value: u64::from(value), bits: 32 }),
        ])
    };
    PropVal::Dict(vec![
        (b"brightness".to_vec(), range(0, VALUE_MAX, s.value_255)),
        (b"BrightnessMilliNits".to_vec(), range(min_millinits, max_millinits, cur_millinits)),
    ])
}

fn build_calibration_dict(table: &[u32; TABLE_POINTS]) -> PropVal {
    let lmax = table[TABLE_POINTS - 1];
    let lmid = table[(TABLE_POINTS - 1) / 2];
    let lmin = table[0];
    PropVal::Dict(vec![
        (b"lMaxProduct".to_vec(), PropVal::Number { value: u64::from(lmax), bits: 32 }),
        (b"lMidProduct".to_vec(), PropVal::Number { value: u64::from(lmid), bits: 32 }),
        (b"lMinProduct".to_vec(), PropVal::Number { value: u64::from(lmin), bits: 32 }),
        (b"lMaxPanel".to_vec(), PropVal::Number { value: u64::from(lmax), bits: 32 }),
        (b"lMidPanel".to_vec(), PropVal::Number { value: u64::from(lmid), bits: 32 }),
        (b"lMinPanel".to_vec(), PropVal::Number { value: u64::from(lmin), bits: 32 }),
        (b"current-for-max-backlight".to_vec(), PropVal::Number { value: 0, bits: 32 }),
        (b"current-for-mid-backlight".to_vec(), PropVal::Number { value: 0, bits: 32 }),
        (b"hardware-max-current-limit".to_vec(), PropVal::Number { value: 0, bits: 32 }),
    ])
}

fn build_marketing_table_data(table: &[u32; TABLE_POINTS]) -> PropVal {
    let mut bytes = Vec::with_capacity(TABLE_POINTS * 4);
    for &entry in table {
        bytes.extend_from_slice(&entry.to_le_bytes());
    }
    PropVal::Data(bytes)
}

fn build_als_curve(max_nits: u32) -> PropVal {
    let l2 = max_nits.max(150);
    PropVal::Dict(vec![
        (b"E0a".to_vec(), PropVal::Number { value: 0, bits: 32 }),
        (b"E0b".to_vec(), PropVal::Number { value: 10, bits: 32 }),
        (b"E1".to_vec(), PropVal::Number { value: 150, bits: 32 }),
        (b"E2".to_vec(), PropVal::Number { value: 1_500, bits: 32 }),
        (b"L0a".to_vec(), PropVal::Number { value: 3, bits: 32 }),
        (b"L0b".to_vec(), PropVal::Number { value: 30, bits: 32 }),
        (b"L1".to_vec(), PropVal::Number { value: 150, bits: 32 }),
        (b"L2".to_vec(), PropVal::Number { value: u64::from(l2), bits: 32 }),
        (b"Prefs".to_vec(), PropVal::Dict(vec![(b"thirdSlope".to_vec(), PropVal::Number { value: 0, bits: 32 })])),
    ])
}

/// Looks up one dynamic `AppleARMBacklight` / `IOMobileFramebuffer` / ALS property and returns it as
/// OSSerializeBinary bytes (parsable by `iokit.rs::BinParser` or returned directly for binary property queries).
pub fn get_property(key: &[u8]) -> Option<Vec<u8>> {
    ensure_synced();
    let s = current_snapshot();
    let table = marketing_table(s.max_nits, s.min_nits16);
    let val = match key {
        b"backlight-control" => PropVal::Bool(true),
        b"AOTEnable" => PropVal::Bool(s.aot_enabled),
        b"IODisplayParameters" => build_display_parameters(&s),
        b"brightness-nits" | b"IOMFBBrightnessLevel" => PropVal::Number { value: u64::from(s.nits16), bits: 32 },
        b"brightness-nits-cap" => PropVal::Number { value: u64::from(s.cap16 as u32), bits: 32 },
        b"max-nits" => PropVal::Number { value: u64::from(s.max_nits), bits: 32 },
        b"min-nits" => PropVal::Number { value: u64::from((s.min_nits16.saturating_add(0xffff)) >> 16), bits: 32 },
        b"LmaxProduct" => PropVal::Data(table[TABLE_POINTS - 1].to_le_bytes().to_vec()),
        b"LmidProduct" => {
            PropVal::Number { value: u64::from(product_nits16(table[(TABLE_POINTS - 1) / 2] >> 16)), bits: 32 }
        }
        b"LminProduct" => {
            PropVal::Number { value: u64::from(product_nits16((s.min_nits16.saturating_add(0xffff)) >> 16)), bits: 32 }
        }
        b"backlight-calibration-parameters" => build_calibration_dict(&table),
        b"backlight-marketing-table" => build_marketing_table_data(&table),
        b"oneios-als-millilux" => PropVal::Number { value: u64::from(s.als_millilux), bits: 32 },
        b"oneios-als-clear" => PropVal::Number { value: u64::from(s.als_clear), bits: 32 },
        b"oneios-als-ir" => PropVal::Number { value: u64::from(s.als_ir), bits: 32 },
        b"ALSCurveInfo" => build_als_curve(s.max_nits),
        b"OneiOSBacklight" => PropVal::String(b"Galaxy S24 Ultra panel via xnuhost brightness.sock".to_vec()),
        _ => return None,
    };
    Some(encode_bin(&val))
}

/// Serializes the full live `AppleARMBacklight` property dictionary as OSSerializeBinary bytes (for `iokit.rs`
/// `add_backlight()` and live `read_backlight()` overlays).
pub fn all_backlight_properties_bin() -> Vec<u8> {
    ensure_synced();
    let s = current_snapshot();
    let table = marketing_table(s.max_nits, s.min_nits16);
    let dict = PropVal::Dict(vec![
        (b"IOClass".to_vec(), PropVal::String(b"AppleARMBacklight".to_vec())),
        (b"IOProviderClass".to_vec(), PropVal::String(b"AppleARMIODevice".to_vec())),
        (b"backlight-control".to_vec(), PropVal::Bool(true)),
        (b"AOTEnable".to_vec(), PropVal::Bool(s.aot_enabled)),
        (b"max-nits".to_vec(), PropVal::Number { value: u64::from(s.max_nits), bits: 32 }),
        (
            b"min-nits".to_vec(),
            PropVal::Number { value: u64::from((s.min_nits16.saturating_add(0xffff)) >> 16), bits: 32 },
        ),
        (b"brightness-nits".to_vec(), PropVal::Number { value: u64::from(s.nits16), bits: 32 }),
        (b"IODisplayParameters".to_vec(), build_display_parameters(&s)),
        (b"backlight-calibration-parameters".to_vec(), build_calibration_dict(&table)),
        (b"backlight-marketing-table".to_vec(), build_marketing_table_data(&table)),
        (b"LmaxProduct".to_vec(), PropVal::Data(table[TABLE_POINTS - 1].to_le_bytes().to_vec())),
        (
            b"LmidProduct".to_vec(),
            PropVal::Number { value: u64::from(product_nits16(table[(TABLE_POINTS - 1) / 2] >> 16)), bits: 32 },
        ),
        (
            b"LminProduct".to_vec(),
            PropVal::Number { value: u64::from(product_nits16((s.min_nits16.saturating_add(0xffff)) >> 16)), bits: 32 },
        ),
        (b"oneios-als-millilux".to_vec(), PropVal::Number { value: u64::from(s.als_millilux), bits: 32 }),
        (b"oneios-als-clear".to_vec(), PropVal::Number { value: u64::from(s.als_clear), bits: 32 }),
        (b"oneios-als-ir".to_vec(), PropVal::Number { value: u64::from(s.als_ir), bits: 32 }),
        (b"OneiOSBacklight".to_vec(), PropVal::String(b"Galaxy S24 Ultra panel via xnuhost brightness.sock".to_vec())),
    ]);
    encode_bin(&dict)
}

/// Serializes the SPU ALS service's `ALSCurveInfo` dictionary as OSSerializeBinary bytes.
pub fn als_curve_info_bin() -> Vec<u8> {
    ensure_synced();
    let s = current_snapshot();
    encode_bin(&build_als_curve(s.max_nits))
}

fn set_parameter_u64(scalars: &[u64], inband: &[u8]) -> Option<u64> {
    if inband.len() >= 8 {
        Some(u64::from_le_bytes(inband[0..8].try_into().ok()?))
    } else if inband.len() >= 4 {
        Some(u64::from(u32::from_le_bytes(inband[0..4].try_into().ok()?)))
    } else {
        scalars.get(1).copied()
    }
}

/// Handles `IOMobileFramebufferShim` brightness & Always-On Display user-client selectors (`IOConnectCallMethod`).
///
/// Returns `Some(ior_return)` when handled here, or `None` for all non-brightness selectors so `iokit.rs`'s existing
/// `IOMobileFramebufferShim` dispatch continues untouched.
pub fn on_iomfb_brightness_method(
    selector: u32,
    scalars: &[u64],
    inband: &[u8],
    oscal: &mut [u64],
    obytes: &mut [u8],
) -> Option<i32> {
    match selector {
        IOMFB_SEL_SET_PARAMETER_24B156 | IOMFB_SEL_SET_PARAMETER => {
            let param = *scalars.first()?;
            if param == IOMFB_PARAM_BRIGHTNESS {
                let raw = set_parameter_u64(scalars, inband)?;
                ensure_synced();
                let s = current_snapshot();
                if let Some(level) = nits16_to_linear_u16((raw as u32) as i32, s.cap16, s.max_nits) {
                    mark_nits_seen();
                    apply_level(level, 0, true, c"IOMFB.set_parameter");
                }
                return Some(0);
            }
            if param == IOMFB_PARAM_AOT_POWER_SAVING {
                let raw = set_parameter_u64(scalars, inband)?;
                on_aot_enabled(raw != 0, AotSource::PowerSaving);
                return Some(0);
            }
            None
        }
        IOMFB_SEL_GET_BRIGHTNESS_CAPABILITIES => {
            ensure_synced();
            let s = current_snapshot();
            let max_nits16 = s.max_nits << 16;
            let edr_headroom16 = 1u32 << 16; // 1.0x SDR headroom matching OneiOSDisplay.cpp
            if obytes.len() >= 16 {
                obytes[0..4].copy_from_slice(&s.min_nits16.to_le_bytes());
                obytes[4..8].copy_from_slice(&max_nits16.to_le_bytes());
                obytes[8..12].copy_from_slice(&max_nits16.to_le_bytes());
                obytes[12..16].copy_from_slice(&edr_headroom16.to_le_bytes());
            }
            if oscal.len() >= 2 {
                oscal[0] = u64::from(s.min_nits16);
                oscal[1] = u64::from(max_nits16);
            }
            Some(0)
        }
        IOMFB_SEL_SET_BRIGHTNESS => {
            if let Some(&raw) = scalars.first() {
                // On iOS 27 (24B156) IOMobileFramebuffer.framework, selector 89 is `_kern_SetClamshellState(bool)`
                // passing a single boolean scalar (0 or 1). Ignore boolean clamshell values (`<= 1`, which would be
                // < 0.00002 nits in 16.16) so clamshell notifications cannot floor the panel backlight to 0.
                if scalars.len() == 1 && raw <= 1 {
                    return Some(0);
                }
                ensure_synced();
                let fade_ms = scalars.get(1).copied().map_or(0, fade_fixed16_to_ms);
                let s = current_snapshot();
                if let Some(level) = nits16_to_linear_u16((raw as u32) as i32, s.cap16, s.max_nits) {
                    mark_nits_seen();
                    apply_level(level, fade_ms, true, c"IOMFB.set_brightness");
                }
                return Some(0);
            }
            Some(0)
        }
        IOMFB_SEL_GET_BRIGHTNESS => {
            ensure_synced();
            let s = current_snapshot();
            if !oscal.is_empty() {
                oscal[0] = u64::from(s.nits16);
            }
            if oscal.len() >= 2 {
                oscal[1] = u64::from(s.level_u16);
            }
            if obytes.len() >= 4 {
                obytes[0..4].copy_from_slice(&s.nits16.to_le_bytes());
            }
            Some(0)
        }
        _ => None,
    }
}

/// Send the same resolved mode as the IDPW panel link.
fn send_power_wire(mode: u8) {
    let mut frame = [0u8; WIRE_FRAME_LEN];
    frame[0..4].copy_from_slice(&WIRE_MAGIC);
    frame[4] = MSG_POWER;
    frame[8] = mode.min(DISPLAY_POWER_AOD);
    let _ = send_wire(&frame);
}

/// Processes QuartzCore's Always-On Display transition (`AOTEnable` property or `_kern_SetParameter` selector 68
/// parameter 20 `IOMFB_PARAM_AOT_POWER_SAVING`).
///
/// When the display is powered on, entering AOT switches both the panel link (`hostlink::power_mode(2)` -> `IDPW`
/// 1 Hz LTPO) and `brightness.sock` (`MSG_POWER(2)` -> OLED AOD dim) without blanking the panel or sleeping the touch
/// IC; exiting AOT restores active `DISPLAY_POWER_ON (1)`.
fn on_aot_enabled(enabled: bool, source: AotSource) {
    let sh = shared_ptr();
    // SAFETY: sh points to valid Shared; guarded by shm::Lock.
    let transition = unsafe {
        let _hold = shm::Hold::new(&(*sh).lock);
        // On 24B156 FlipBook sets AOTEnable on enter/resume and clears it on exit/suspend.
        // Parameter 20 can be zero during that lifetime (Boot 31). Keep parameter-only clients
        // working, but let their zero cancel only an AOD request made by the parameter itself.
        if source == AotSource::PowerSaving
            && ((*sh).aot == Some(AotSource::Service) || (!enabled && (*sh).aot.is_none()))
        {
            return;
        }
        (*sh).aot = enabled.then_some(source);
        let next_mode = if enabled { DISPLAY_POWER_AOD } else { DISPLAY_POWER_ON };
        // While off, only arm the next wake. A change of source alone needs no power frame.
        if !(*sh).display_on || (*sh).power_mode == next_mode {
            None
        } else {
            (*sh).power_mode = next_mode;
            (*sh).sent_valid = false;
            Some(next_mode)
        }
    };
    if let Some(mode) = transition {
        crate::hostlink::power_mode(mode);
        send_power_wire(mode);
        let label = if mode == DISPLAY_POWER_AOD { c"AOD" } else { c"ON" };
        let source = match source {
            AotSource::Service => c"AOTEnable",
            AotSource::PowerSaving => c"IOMFB.set_parameter(AOT)",
        };
        logf!("ikernel: brightness: %s -> display power %s", source.as_ptr(), label.as_ptr());
    }
}

/// Notifies brightness state of an `IOMobileFramebuffer` `RequestPowerChange` transition (selector 12).
///
/// `mode` is `DISPLAY_POWER_OFF` (0), `DISPLAY_POWER_ON` (1), or `DISPLAY_POWER_AOD` (2).
/// Sends the same effective state to the panel and brightness drivers.
/// Clears the resend-dedup cache (matching `obl_sent_stale` in `OneiOSBacklight.cpp`) so the next level after display
/// wake is always transmitted to the host.
pub fn on_display_power_mode(mode: u8) {
    let req_mode = mode.min(DISPLAY_POWER_AOD);
    let sh = shared_ptr();
    // SAFETY: sh points to valid Shared; guarded by shm::Lock.
    let effective_mode = unsafe {
        let _hold = shm::Hold::new(&(*sh).lock);
        let eff = match req_mode {
            DISPLAY_POWER_OFF => {
                (*sh).aot = None;
                DISPLAY_POWER_OFF
            }
            // QuartzCore can keep RequestPowerChange(1) while AOTEnable requests AOD.
            DISPLAY_POWER_ON if (*sh).aot.is_some() => DISPLAY_POWER_AOD,
            _ => req_mode,
        };
        (*sh).power_mode = eff;
        (*sh).display_on = eff != DISPLAY_POWER_OFF;
        (*sh).sent_valid = false;
        eff
    };
    crate::hostlink::power_mode(effective_mode);
    send_power_wire(effective_mode);
}

/// Boolean wrapper around [`on_display_power_mode`] (`false` -> `DISPLAY_POWER_OFF`, `true` -> `DISPLAY_POWER_ON`).
pub fn on_display_power(on: bool) {
    on_display_power_mode(if on { DISPLAY_POWER_ON } else { DISPLAY_POWER_OFF });
}

/// Current display power mode (`DISPLAY_POWER_OFF`, `DISPLAY_POWER_ON`, or `DISPLAY_POWER_AOD`).
pub fn display_power_mode() -> u8 {
    current_snapshot().power_mode
}

/// Returns `true` when the display is currently in Always-On Display (`DISPLAY_POWER_AOD`) mode.
pub fn is_aod_active() -> bool {
    current_snapshot().power_mode == DISPLAY_POWER_AOD
}

// ---- Ambient Light Sensor (ALS) state & IOHIDEvent binary builder --------------------------------------------------

/// Records a live ambient light reading (millilux + optional clear/IR counts) from the panel link `IDSN(SENSOR_ALS=6)`
/// or from `brightness.sock` `MSG_ALS`.
pub fn on_als_sample(millilux: u32, clear: u32, ir: u32) {
    let sh = shared_ptr();
    // SAFETY: sh points to valid Shared; guarded by shm::Lock.
    let first = unsafe {
        let _hold = shm::Hold::new(&(*sh).lock);
        let first = !(*sh).als_seen;
        (*sh).als_seen = true;
        (*sh).has_als = true;
        (*sh).als_millilux = millilux;
        (*sh).als_clear = clear;
        (*sh).als_ir = ir;
        first
    };
    if first {
        logf!(
            "ikernel: brightness/als: first ALS reading %u.%03u lux (clear=%u, ir=%u)",
            (millilux / 1_000) as c_uint,
            (millilux % 1_000) as c_uint,
            clear as c_uint,
            ir as c_uint
        );
    }
}

/// Current backlight level (`0..=65535`).
pub fn current_level_u16() -> u16 {
    ensure_synced();
    current_snapshot().level_u16
}

/// Current ambient light reading in lux (`0.0..=100_000.0`).
pub fn current_als_lux() -> f32 {
    millilux_to_lux(current_als_millilux())
}

/// Current ambient light reading in millilux.
pub fn current_als_millilux() -> u32 {
    ensure_synced();
    current_snapshot().als_millilux
}

/// Full atomic snapshot of the current brightness and ALS state.
pub fn current_snapshot() -> Snapshot {
    let sh = shared_ptr();
    // SAFETY: sh points to valid Shared; guarded by shm::Lock.
    unsafe {
        let _hold = shm::Hold::new(&(*sh).lock);
        (*sh).snapshot()
    }
}

/// `IOHIDSystemQueueElement` header (28 bytes packed), matching `iokit.rs::HidEventHeader`.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct HidAlsHeader {
    pub timestamp: u64,
    pub sender: u64,
    pub options: u32,
    pub attribute_length: u32,
    pub event_count: u32,
}

/// `IOHIDAmbientLightSensorEventData` (80 bytes, verified against iOS 27.2.1 `24B156` `IOKit.framework`
/// `_IOHIDEventCreateAmbientLightSensorEvent` (`size = 80`, `type = 12`, `level` at `+16`) and
/// `_IOHIDEventGetDoubleValueWithOptions` (`illuminance` `f64` at `+72`)).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HidAlsEventData {
    pub size: u32,
    pub type_: u32,
    pub options: u32,
    pub depth: u8,
    pub reserved: [u8; 3],
    pub level: u32,
    pub ch0: u32,
    pub ch1: u32,
    pub ch2: u32,
    pub ch3: u32,
    pub brightness_changed: u8,
    pub color_space: u8,
    pub pad: [u8; 2],
    pub color_component0: f64,
    pub color_component1: f64,
    pub color_component2: f64,
    pub color_temperature: f64,
    pub illuminance: f64,
}

/// Complete `IOHIDEvent` queue entry for `kIOHIDEventTypeAmbientLightSensor` (`108` bytes), ready for `hid_enqueue`.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct HidAlsEvent {
    pub header: HidAlsHeader,
    pub data: HidAlsEventData,
}

const _: () = assert!(size_of::<HidAlsHeader>() == 28);
const _: () = assert!(size_of::<HidAlsEventData>() == 80);
const _: () = assert!(size_of::<HidAlsEvent>() == 108);
const _: () = assert!(offset_of!(HidAlsEventData, level) == 16);
const _: () = assert!(offset_of!(HidAlsEventData, ch0) == 20);
const _: () = assert!(offset_of!(HidAlsEventData, color_component0) == 40);
const _: () = assert!(offset_of!(HidAlsEventData, color_temperature) == 64);
const _: () = assert!(offset_of!(HidAlsEventData, illuminance) == 72);

/// Builds a `kIOHIDEventTypeAmbientLightSensor` (type 12) queue event for CoreBrightness (`CBALSService`).
///
/// Sets `kIsBuiltIn` (`0x4`) + `kIOHIDEventOptionIsAbsolute` (`0x1`), `level` = whole lux, `ch0` = clear (or lux when
/// clear is 0, matching `OneiOSALSEvents.cpp`), `ch1` = ir, and `illuminance` = exact lux (`millilux / 1000.0`).
pub fn build_als_hid_event(timestamp: u64, sender_id: u64, millilux: u32, clear: u32, ir: u32) -> HidAlsEvent {
    let lux_f64 = f64::from(millilux_to_lux(millilux));
    let lux_u32 = (millilux / 1_000).min(100_000);
    let ch0 = if clear != 0 { clear } else { lux_u32 };
    const OPT_BUILT_IN: u32 = 0x4;
    const OPT_ABSOLUTE: u32 = 0x1;
    HidAlsEvent {
        header: HidAlsHeader {
            timestamp,
            sender: sender_id,
            options: OPT_BUILT_IN,
            attribute_length: 0,
            event_count: 1,
        },
        data: HidAlsEventData {
            size: size_of::<HidAlsEventData>() as u32,
            type_: kIOHIDEventTypeAmbientLightSensor,
            options: OPT_BUILT_IN | OPT_ABSOLUTE,
            depth: 0,
            reserved: [0; 3],
            level: lux_u32,
            ch0,
            ch1: ir,
            ch2: 0,
            ch3: 0,
            brightness_changed: 0,
            color_space: 0,
            pad: [0; 2],
            color_component0: 0.0,
            color_component1: 0.0,
            color_component2: 0.0,
            color_temperature: 0.0,
            illuminance: lux_f64,
        },
    }
}

/// Returns the raw byte slice of a [`HidAlsEvent`] for `iokit.rs::hid_enqueue`.
pub fn hid_als_event_bytes(ev: &HidAlsEvent) -> &[u8] {
    // SAFETY: HidAlsEvent is #[repr(C, packed)] plain data with all fields initialized.
    unsafe { core::slice::from_raw_parts((ev as *const HidAlsEvent).cast::<u8>(), size_of::<HidAlsEvent>()) }
}

/// Helper to reset process-local state in unit tests (no effect in production binaries).
#[cfg(test)]
fn reset_test_state() {
    close_conn();
    {
        let _hold = Hold::new(&SOCKET_LOCK);
        // SAFETY: guarded by SOCKET_LOCK.
        unsafe { (*SOCKET_PATH.get())[0] = 0 };
    }
    let sh = shared_ptr();
    // SAFETY: test-only reset under shm::Lock.
    unsafe {
        let _hold = shm::Hold::new(&(*sh).lock);
        *sh = Shared::default_new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Mutex;

    /// Serializes tests that touch the global brightness state.
    static TEST_GUARD: Mutex<()> = Mutex::new(());

    #[test]
    fn fixed_float_nits_and_curve_conversions_match_hosted_oneios() {
        // 16.16 slider fraction
        assert_eq!(fixed16_fraction_to_u16(0), Some(0));
        assert_eq!(fixed16_fraction_to_u16(0x8000), Some(32_768));
        assert_eq!(fixed16_fraction_to_u16(0x10000), Some(FULL));
        assert_eq!(fixed16_fraction_to_u16(0x10100), Some(FULL)); // within +1% tolerance
        assert_eq!(fixed16_fraction_to_u16(0x20000), None);
        assert_eq!(fixed16_fraction_to_u16((-1i32) as u32 as u64), None);

        // Float / DisplayBrightness number decoding (including 31/63-bit truncated floats)
        assert_eq!(display_brightness_number_to_u16(0, 31), None);
        assert_eq!(display_brightness_number_to_u16(1, 31), None);
        assert_eq!(display_brightness_number_to_u16(u64::from(0.5f32.to_bits()), 32), Some(32_768));
        assert_eq!(display_brightness_number_to_u16(0.75f64.to_bits(), 63), Some(49_151));
        assert_eq!(data_fraction_to_u16(&0.25f32.to_le_bytes()), Some(16_384));
        assert_eq!(string_fraction_to_u16(b"0.5"), Some(32_768));

        // Linear nits with and without cap; nits <= 0 rejected (panel stays on until RequestPowerChange)
        assert_eq!(nits16_to_linear_u16(0, 0, 500), None);
        assert_eq!(nits16_to_linear_u16(-10, 0, 500), None);
        assert_eq!(nits16_to_linear_u16(250 << 16, 0, 500), Some(32_767));
        assert_eq!(nits16_to_linear_u16(500 << 16, 250 << 16, 500), Some(32_767)); // held under cap
        assert_eq!(nits16_to_linear_u16(2_000 << 16, 0, 2_000), Some(FULL));
        assert_eq!(millinits_to_linear_u16(250_000, 0, 500), Some(32_767));
        assert_eq!(millinits_to_linear_u16(0, 0, 500), None);

        // Squared curve & inverse
        assert_eq!(slider_255_to_nits16(255, 500, DEFAULT_MIN_NITS16), 500 << 16);
        assert_eq!(slider_255_to_nits16(0, 500, DEFAULT_MIN_NITS16), DEFAULT_MIN_NITS16);
        assert_eq!(linear_u16_to_slider_255(FULL), 255);
        assert_eq!(linear_u16_to_slider_255(16_384), 127); // sqrt(0.25) = 0.5 -> ~127.5

        // 17-point marketing table and product luminances
        let tbl = marketing_table(500, DEFAULT_MIN_NITS16);
        assert_eq!(tbl[0], DEFAULT_MIN_NITS16);
        assert_eq!(tbl[8], 125 << 16);
        assert_eq!(tbl[16], 500 << 16);
        assert_eq!(product_nits16(0), 1 << 16);
        assert_eq!(product_nits16(125), 125 << 16);

        // Fade periods
        assert_eq!(fade_fixed16_to_ms(0x8000), 500);
        assert_eq!(fade_period_to_ms(u64::from(0.25f32.to_bits()), 32), 250);
        assert_eq!(fade_period_to_ms(2, 32), 2_000);
        assert_eq!(fade_period_to_ms(50, 32), MAX_FADE_MS);

        // ALS conversion
        assert_eq!(millilux_to_lux(0), 0.0);
        assert!((millilux_to_lux(250_500) - 250.5).abs() < 0.01);
        assert_eq!(millilux_to_lux(u32::MAX), MAX_ALS_LUX);
    }

    #[test]
    fn set_properties_handles_all_ios27_keys_and_nits_precedence() {
        let _g = TEST_GUARD.lock().unwrap();
        reset_test_state();

        // 1. Classic `brightness` (0..255) + `FadePeriod` via OSSerializeBinary
        let bin = encode_bin(&PropVal::Dict(vec![
            (b"brightness".to_vec(), PropVal::Number { value: 255, bits: 32 }),
            (b"FadePeriod".to_vec(), PropVal::Number { value: 0x4000, bits: 32 }), // 0.25 s
        ]));
        assert!(on_set_properties(&bin));
        assert_eq!(current_level_u16(), FULL);
        assert_eq!(current_snapshot().value_255, 255);

        // 2. `DisplayBrightnessSliderPosition` works before `brightness-nits` arrives
        let slider_bin = encode_bin(&PropVal::Dict(vec![(
            b"DisplayBrightnessSliderPosition".to_vec(),
            PropVal::Number { value: 0x8000, bits: 32 },
        )]));
        assert!(on_set_properties(&slider_bin));
        assert_eq!(current_level_u16(), 32_768);

        // 3. `brightness-nits-cap` bounds `brightness-nits`, and `brightness-nits` wins over slider position
        let cap_and_nits = encode_bin(&PropVal::Dict(vec![
            (b"brightness-nits-cap".to_vec(), PropVal::Number { value: 250 << 16, bits: 32 }),
            (b"brightness-nits".to_vec(), PropVal::Number { value: 500 << 16, bits: 32 }),
        ]));
        assert!(on_set_properties(&cap_and_nits));
        assert_eq!(current_level_u16(), 32_767); // capped at 250/500 nits
        assert!(current_snapshot().linear);

        // 4. Subsequent `DisplayBrightnessSliderPosition` = 0 does NOT drop the panel after `brightness-nits` came
        let zero_slider = encode_bin(&PropVal::Dict(vec![(
            b"DisplayBrightnessSliderPosition".to_vec(),
            PropVal::Number { value: 0, bits: 32 },
        )]));
        assert!(on_set_properties(&zero_slider));
        assert_eq!(current_level_u16(), 32_767);

        // 5. `brightness-nits = 0` is ignored (display stays on until RequestPowerChange)
        let zero_nits =
            encode_bin(&PropVal::Dict(vec![(b"brightness-nits".to_vec(), PropVal::Number { value: 0, bits: 32 })]));
        assert!(on_set_properties(&zero_nits));
        assert_eq!(current_level_u16(), 32_767);

        // 6. XML `IOMFBBrightnessLevel` clears cap first, then sets 125 nits (= 25% linear)
        let xml = b"<dict><key>brightness-nits-cap</key><integer size=\"32\">0</integer><key>IOMFBBrightnessLevel</key><integer size=\"32\">0x7d0000</integer></dict>";
        assert!(on_set_properties(xml));
        assert_eq!(current_level_u16(), 16_383);

        // 7. `get_property` returns valid OSSerializeBinary for calibration + live display parameters
        let params_raw = get_property(b"IODisplayParameters").unwrap();
        let params = parse_properties(&params_raw).unwrap();
        assert!(params.dict_get(b"brightness").is_some());
        assert!(params.dict_get(b"BrightnessMilliNits").is_some());

        let mkt_raw = get_property(b"backlight-marketing-table").unwrap();
        match parse_properties(&mkt_raw).unwrap() {
            PropVal::Data(bytes) => assert_eq!(bytes.len(), TABLE_POINTS * 4),
            other => panic!("expected Data, got {other:?}"),
        }

        // 8. `on_iomfb_brightness_method` selectors
        let mut oscal = [0u64; 2];
        let mut obytes = [0u8; 16];
        assert_eq!(
            on_iomfb_brightness_method(IOMFB_SEL_GET_BRIGHTNESS_CAPABILITIES, &[], &[], &mut oscal, &mut obytes),
            Some(0)
        );
        assert_eq!(oscal[1], u64::from(DEFAULT_MAX_NITS << 16));
        assert_eq!(
            on_iomfb_brightness_method(IOMFB_SEL_SET_BRIGHTNESS, &[250 << 16, 0x4000], &[], &mut oscal, &mut obytes),
            Some(0)
        );
        assert_eq!(current_level_u16(), 32_767);
        // Selector 89 is `_kern_SetClamshellState(bool)` in 24B156 IOMobileFramebuffer: single scalar 0/1 must not
        // floor brightness to 0.
        assert_eq!(on_iomfb_brightness_method(IOMFB_SEL_SET_BRIGHTNESS, &[1], &[], &mut oscal, &mut obytes), Some(0));
        assert_eq!(current_level_u16(), 32_767);
        assert_eq!(on_iomfb_brightness_method(IOMFB_SEL_GET_BRIGHTNESS, &[], &[], &mut oscal, &mut obytes), Some(0));
        assert_eq!(oscal[1], 32_767);
        assert_eq!(on_iomfb_brightness_method(12, &[1], &[], &mut oscal, &mut obytes), None);

        // 9. `on_display_power` updates display_on and clears resend-dedup cache
        on_display_power(false);
        assert!(!current_snapshot().display_on);
        on_display_power(true);
        assert!(current_snapshot().display_on);
    }

    #[test]
    fn als_hid_event_matches_ios27_layout_and_roundtrips_socket() {
        let _g = TEST_GUARD.lock().unwrap();
        reset_test_state();

        // Verify HID ALS event structure
        let ev = build_als_hid_event(123_456, 0x1000_0042, 420_500, 900, 33);
        let bytes = hid_als_event_bytes(&ev);
        assert_eq!(bytes.len(), 108);
        assert_eq!(u32::from_le_bytes(bytes[28..32].try_into().unwrap()), 80); // data.size
        assert_eq!(u32::from_le_bytes(bytes[32..36].try_into().unwrap()), 12); // kIOHIDEventTypeAmbientLightSensor
        assert_eq!(u32::from_le_bytes(bytes[44..48].try_into().unwrap()), 420); // level (lux)
        assert_eq!(u32::from_le_bytes(bytes[48..52].try_into().unwrap()), 900); // ch0 (clear)
        let illum = f64::from_le_bytes(bytes[100..108].try_into().unwrap());
        assert!((illum - 420.5).abs() < 1e-3);

        // End-to-end mock host socket test (GET sync + SET delivery)
        let dir = std::env::temp_dir().join(format!("oneios-ik-guest-bright-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("brightness.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let mut req = [0u8; WIRE_FRAME_LEN];
            peer.read_exact(&mut req).unwrap();
            assert_eq!(&req[0..4], &WIRE_MAGIC);
            assert_eq!(req[4], MSG_GET);
            // Reply with max_nits=2000, level=40000, als=150_000 mlx
            let mut st = [0u8; WIRE_FRAME_LEN];
            st[0..4].copy_from_slice(&WIRE_MAGIC);
            st[4] = MSG_STATE;
            st[5] = STATE_DISPLAY_ON | STATE_HAS_PANEL | STATE_HAS_ALS;
            st[8..10].copy_from_slice(&40_000u16.to_le_bytes());
            st[10..12].copy_from_slice(&2_000u16.to_le_bytes());
            st[12..14].copy_from_slice(&1u16.to_le_bytes());
            st[16..20].copy_from_slice(&150_000u32.to_le_bytes());
            st[20..24].copy_from_slice(&500u32.to_le_bytes());
            peer.write_all(&st).unwrap();

            // Expect SET from on_set_properties
            let mut set_req = [0u8; WIRE_FRAME_LEN];
            peer.read_exact(&mut set_req).unwrap();
            assert_eq!(set_req[4], MSG_SET);
            assert_eq!(set_req[5] & FLAG_LINEAR, FLAG_LINEAR);
            let lvl = u16::from_le_bytes([set_req[8], set_req[9]]);
            let fade = u16::from_le_bytes([set_req[10], set_req[11]]);
            (lvl, fade)
        });

        let cs = CString::new(sock_path.display().to_string()).unwrap();
        set_socket(&cs);
        assert_eq!(current_level_u16(), 40_000);
        assert!((current_als_lux() - 150.0).abs() < 0.01);
        assert_eq!(current_snapshot().max_nits, 2_000);

        // Set 1000 nits on 2000-nit panel (~50% linear) with 0.5 s fade
        let set_bin = encode_bin(&PropVal::Dict(vec![
            (b"brightness-nits".to_vec(), PropVal::Number { value: 1_000 << 16, bits: 32 }),
            (b"FadePeriod".to_vec(), PropVal::Number { value: 0x8000, bits: 32 }),
        ]));
        assert!(on_set_properties(&set_bin));

        let (lvl, fade) = server.join().unwrap();
        assert_eq!(lvl, 32_767);
        assert_eq!(fade, 500);

        close_conn();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aod_aot_enable_and_set_parameter_68_drive_3_state_power_wire() {
        let _g = TEST_GUARD.lock().unwrap();
        reset_test_state();

        // Low CoreBrightness AOD nits (0.5 nits and 1 millinit on 2000-nit panel) stay positive >= 1.
        assert_eq!(nits16_to_linear_u16(1 << 15, 0, 2_000), Some(16));
        assert_eq!(nits16_to_linear_u16(1, 0, 2_000), Some(1));
        assert_eq!(millinits_to_linear_u16(1, 0, 2_000), Some(1));
        assert_eq!(millinits_to_linear_u16(0, 0, 2_000), None);

        let dir = std::env::temp_dir().join(format!("oneios-ik-guest-aod-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("brightness.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let mut power_modes = Vec::new();
            let mut req = [0u8; WIRE_FRAME_LEN];
            while peer.read_exact(&mut req).is_ok() {
                assert_eq!(&req[0..4], &WIRE_MAGIC);
                if req[4] == MSG_GET {
                    let mut st = [0u8; WIRE_FRAME_LEN];
                    st[0..4].copy_from_slice(&WIRE_MAGIC);
                    st[4] = MSG_STATE;
                    st[5] = STATE_DISPLAY_ON | STATE_HAS_PANEL | STATE_HAS_ALS;
                    st[8..10].copy_from_slice(&32_768u16.to_le_bytes());
                    st[10..12].copy_from_slice(&2_000u16.to_le_bytes());
                    st[20..24].copy_from_slice(&500u32.to_le_bytes());
                    peer.write_all(&st).unwrap();
                } else if req[4] == MSG_POWER {
                    power_modes.push(req[8]);
                }
            }
            power_modes
        });

        let cs = CString::new(sock_path.display().to_string()).unwrap();
        set_socket(&cs);
        ensure_synced();
        assert_eq!(display_power_mode(), DISPLAY_POWER_ON);
        assert!(!is_aod_active());

        // 1. QuartzCore 24B156 `_kern_SetParameter` (selector 68, param 20, inband u64 = 1) enters AOD.
        let mut oscal = [0u64; 2];
        let mut obytes = [0u8; 16];
        let mut power_saving = |enabled: bool| {
            assert_eq!(
                on_iomfb_brightness_method(
                    IOMFB_SEL_SET_PARAMETER_24B156,
                    &[IOMFB_PARAM_AOT_POWER_SAVING],
                    &u64::from(enabled).to_le_bytes(),
                    &mut oscal,
                    &mut obytes,
                ),
                Some(0)
            );
        };
        power_saving(true);
        assert_eq!(display_power_mode(), DISPLAY_POWER_AOD);
        assert!(is_aod_active());
        assert!(current_snapshot().display_on);
        assert!(current_snapshot().aot_enabled);
        assert_eq!(parse_properties(&get_property(b"AOTEnable").unwrap()), Some(PropVal::Bool(true)));

        // Parameter-only clients can still exit and re-enter AOD.
        power_saving(false);
        assert_eq!(display_power_mode(), DISPLAY_POWER_ON);
        power_saving(true);

        // AOTEnable=true takes ownership without another MSG_POWER frame.
        let aot_on = encode_bin(&PropVal::Dict(vec![(b"AOTEnable".to_vec(), PropVal::Bool(true))]));
        assert!(on_set_properties(&aot_on));
        power_saving(false);
        assert!(is_aod_active());

        // 2. RequestPowerChange(1) while AOTEnable is active preserves AOD (sends MSG_POWER(2)).
        on_display_power(true);
        assert_eq!(display_power_mode(), DISPLAY_POWER_AOD);

        // 3. Exiting AOT via `AOTEnable = false` restores active ON (sends MSG_POWER(1)).
        let aot_off = encode_bin(&PropVal::Dict(vec![(b"AOTEnable".to_vec(), PropVal::Bool(false))]));
        assert!(on_set_properties(&aot_off));
        assert_eq!(display_power_mode(), DISPLAY_POWER_ON);
        assert!(!is_aod_active());
        assert_eq!(parse_properties(&get_property(b"AOTEnable").unwrap()), Some(PropVal::Bool(false)));

        // 4. Boot 31 lock: AOTEnable=true followed by parameter 20 = 0. Only the service exit wakes.
        assert!(on_set_properties(&aot_on));
        power_saving(false);
        assert_eq!(display_power_mode(), DISPLAY_POWER_AOD);
        assert_eq!(parse_properties(&get_property(b"AOTEnable").unwrap()), Some(PropVal::Bool(true)));
        power_saving(true);
        power_saving(false);
        assert!(is_aod_active());
        assert!(on_set_properties(&aot_off));
        assert_eq!(display_power_mode(), DISPLAY_POWER_ON);

        // 5. Re-enter AOD via AOTEnable=true, then full Off via RequestPowerChange(0) clears aot_enabled.
        assert!(on_set_properties(&aot_on));
        assert_eq!(display_power_mode(), DISPLAY_POWER_AOD);
        on_display_power_mode(DISPLAY_POWER_OFF);
        assert_eq!(display_power_mode(), DISPLAY_POWER_OFF);
        assert!(!current_snapshot().display_on);
        assert!(!current_snapshot().aot_enabled);

        // While off, AOT only arms the next wake. No transient ON frame may reach the panel.
        assert!(on_set_properties(&aot_on));
        power_saving(false);
        assert_eq!(display_power_mode(), DISPLAY_POWER_OFF);
        assert!(current_snapshot().aot_enabled);
        on_display_power(true);
        assert_eq!(display_power_mode(), DISPLAY_POWER_AOD);
        on_display_power(false);
        on_display_power(true);
        assert_eq!(display_power_mode(), DISPLAY_POWER_ON);

        // Read through EOF so missing or extra frames fail the assertion instead of hanging or being ignored.
        close_conn();
        let wire_modes = server.join().unwrap();
        assert_eq!(
            wire_modes,
            vec![
                DISPLAY_POWER_AOD, // SetParameter(68, 20, 1)
                DISPLAY_POWER_ON,  // parameter-only exit
                DISPLAY_POWER_AOD, // parameter-only re-entry
                DISPLAY_POWER_AOD, // RequestPowerChange(1) while AOT active
                DISPLAY_POWER_ON,  // AOTEnable=false
                DISPLAY_POWER_AOD, // Boot 31 lock, including the power-saving hint toggles
                DISPLAY_POWER_ON,  // service exit
                DISPLAY_POWER_AOD, // AOTEnable=true
                DISPLAY_POWER_OFF, // RequestPowerChange(0)
                DISPLAY_POWER_AOD, // wake with AOT armed while off
                DISPLAY_POWER_OFF, // clear AOT again
                DISPLAY_POWER_ON,  // ordinary wake
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
