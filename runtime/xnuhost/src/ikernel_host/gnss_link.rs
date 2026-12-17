// SPDX-License-Identifier: MIT
//! Host GNSS/GPS HAL link for `ikernel` (`<scratch>/gnss.sock`, `AF_UNIX`, `SOCK_STREAM`).
//!
//! Connects lazily on guest client open to Android's Treble vendor GNSS HAL
//! (`android.hardware.gnss.IGnss/default`) directly over `/dev/binder` using OneiOS's pure-Rust
//! [`onebridges::hal::aidl`] layer — zero Android framework (`system_server`) dependency and zero
//! dynamic `libbinder_ndk.so` requirement, so it works during OneiOS takeover when Android's
//! framework is stopped and in statically linked `xnuhost` binaries.
//!
//! Wire protocol over `<scratch>/gnss.sock` (`OGNS` framed stream, little-endian):
//! - 8-byte header: `[b'O', b'G', b'N', b'S', kind, flags, len_lo, len_hi]` (`len <= 4096`).
//! - `kind = 1` (`WIRE_KIND_FIX`): 88-byte structured binary [`GnssFix`] record carrying flags,
//!   satellite counts, WGS-84 lat/lon/alt, speed, bearing, horizontal/vertical/speed/bearing
//!   accuracies, and UTC millisecond timestamp.
//! - `kind = 2` (`WIRE_KIND_NMEA`): standard NMEA-0183 ASCII sentence (`$GPGGA`, `$GPRMC`,
//!   `$GPVTG`, `$GPGSA`) terminated with `*XX\r\n` and a valid XOR checksum.
//! - `kind = 3` (`WIRE_KIND_STATUS`): 4-byte little-endian `IGnssCallback.GnssStatusValue` / engine
//!   state update.
//! - `kind = 4` (`WIRE_KIND_CTRL`, guest -> host): 4-byte little-endian `min_interval_ms` update.
//!
//! Lifecycle guarantees (the way back to One UI always works):
//! - Read-only `probe()` checks whether `android.hardware.gnss.IGnss/default` is registered without
//!   calling `setCallback()`.
//! - The GNSS HAL is started lazily only when a guest client connects to `<scratch>/gnss.sock`.
//! - When the last guest client disconnects, or when [`GnssServer::stop`] / `Drop` runs, the server
//!   wakes its `poll(2)` loop via `eventfd`, calls `IGnss::stop()`, `stopSvStatus()`, `stopNmea()`,
//!   and `close()`, releases the binder handle, joins its binder looper, and unlinks `gnss.sock` so
//!   One UI's `LocationManagerService` regains full GPS access immediately.

use std::collections::VecDeque;
use std::ffi::CString;
use std::fmt::Write as _;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use onebridges::hal::aidl::{self, Connection, Parcel, Reader};
use onebridges::hal::{self, SERVICE_MANAGER, SM_GET_SERVICE};
use xh_core::{loge, logi};

// ---- Android Stable AIDL `android.hardware.gnss` ABI (AOSP aidl_api/android.hardware.gnss/current) ----

pub const GNSS_DESCRIPTOR: &str = "android.hardware.gnss.IGnss";
pub const GNSS_INSTANCE: &str = "android.hardware.gnss.IGnss/default";
pub const GNSS_CALLBACK_DESCRIPTOR: &str = "android.hardware.gnss.IGnssCallback";

/// Frozen AOSP `android.hardware.gnss` interface hashes (v2 / v3 / v4).
pub const GNSS_V2_HASH: &str = "fc957f1d3d261d065ff5e5415f2d21caa79c310f";
pub const GNSS_V3_HASH: &str = "747fa8b8b4bb55d21f2c42446dd1b31de1dfbeaa";
pub const GNSS_V4_HASH: &str = "3552d3a7d21e743a59aa62eb395be44dddc0797e";

// IGnss transaction codes (FIRST_CALL_TRANSACTION = 1, declaration order in frozen AIDL v1..v4).
pub const IGNSS_SET_CALLBACK: u32 = 1;
pub const IGNSS_CLOSE: u32 = 2;
pub const IGNSS_START: u32 = 14;
pub const IGNSS_STOP: u32 = 15;
pub const IGNSS_INJECT_TIME: u32 = 16;
pub const IGNSS_SET_POSITION_MODE: u32 = 20;
pub const IGNSS_START_SV_STATUS: u32 = 23;
pub const IGNSS_STOP_SV_STATUS: u32 = 24;
pub const IGNSS_START_NMEA: u32 = 25;
pub const IGNSS_STOP_NMEA: u32 = 26;

// IGnssCallback transaction codes (FIRST_CALL_TRANSACTION = 1, declaration order in frozen AIDL).
pub const CB_SET_CAPABILITIES: u32 = 1;
pub const CB_STATUS: u32 = 2;
pub const CB_SV_STATUS: u32 = 3;
pub const CB_LOCATION: u32 = 4;
pub const CB_NMEA: u32 = 5;
pub const CB_ACQUIRE_WAKELOCK: u32 = 6;
pub const CB_RELEASE_WAKELOCK: u32 = 7;
pub const CB_SET_SYSTEM_INFO: u32 = 8;
pub const CB_REQUEST_TIME: u32 = 9;
pub const CB_REQUEST_LOCATION: u32 = 10;
pub const CB_SET_SIGNAL_TYPE_CAPABILITIES: u32 = 11;

// GnssLocation validity bitmask (`android.hardware.gnss.GnssLocation`).
pub const HAS_LAT_LONG: u32 = 0x0001;
pub const HAS_ALTITUDE: u32 = 0x0002;
pub const HAS_SPEED: u32 = 0x0004;
pub const HAS_BEARING: u32 = 0x0008;
pub const HAS_HORIZONTAL_ACCURACY: u32 = 0x0010;
pub const HAS_VERTICAL_ACCURACY: u32 = 0x0020;
pub const HAS_SPEED_ACCURACY: u32 = 0x0040;
pub const HAS_BEARING_ACCURACY: u32 = 0x0080;

// IGnssCallback.GnssSvFlags.
pub const SV_FLAG_USED_IN_FIX: i32 = 1 << 2;

// IGnss.GnssPositionMode / GnssPositionRecurrence.
pub const POSITION_MODE_STANDALONE: i32 = 0;
pub const POSITION_RECURRENCE_PERIODIC: i32 = 0;

/// Local binder cookie for our `IGnssCallback` object.
const OBJ_GNSS_CALLBACK: u64 = 0x4f47_4e53_0001; // "OGNS"

// ---- `<scratch>/gnss.sock` Wire Protocol (`OGNS`) ----

pub const WIRE_MAGIC: [u8; 4] = *b"OGNS";
pub const WIRE_HEADER_LEN: usize = 8;
pub const WIRE_MAX_PAYLOAD: usize = 4096;
pub const WIRE_FIX_LEN: usize = 88;

pub const WIRE_KIND_FIX: u8 = 1;
pub const WIRE_KIND_NMEA: u8 = 2;
pub const WIRE_KIND_STATUS: u8 = 3;
pub const WIRE_KIND_CTRL: u8 = 4;

const DEFAULT_MIN_INTERVAL_MS: i32 = 1000;
const MIN_INTERVAL_CLAMP_MS: i32 = 100;
const MAX_INTERVAL_CLAMP_MS: i32 = 60_000;
const DEFAULT_TIME_UNCERTAINTY_MS: i32 = 1000;
const FRESH_FIX_REPLAY_MAX_AGE_MS: i64 = 5_000;
const CLIENT_TX_QUEUE_MAX: usize = 256;
const RX_EVENT_QUEUE_MAX: usize = 256;
const MAX_CLIENTS: usize = 8;

/// Structured GNSS location fix decoded from `android.hardware.gnss.GnssLocation` (or mock backend).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GnssFix {
    pub flags: u32,
    pub satellites_used: u16,
    pub satellites_in_view: u16,
    pub latitude_deg: f64,
    pub longitude_deg: f64,
    pub altitude_m: f64,
    pub speed_mps: f64,
    pub bearing_deg: f64,
    pub h_accuracy_m: f64,
    pub v_accuracy_m: f64,
    pub speed_accuracy_mps: f64,
    pub bearing_accuracy_deg: f64,
    pub timestamp_ms: i64,
}

impl GnssFix {
    /// Encodes the fix into the canonical 88-byte little-endian `WIRE_KIND_FIX` payload.
    pub fn encode_wire(&self) -> [u8; WIRE_FIX_LEN] {
        let mut out = [0u8; WIRE_FIX_LEN];
        out[0..4].copy_from_slice(&self.flags.to_le_bytes());
        out[4..6].copy_from_slice(&self.satellites_used.to_le_bytes());
        out[6..8].copy_from_slice(&self.satellites_in_view.to_le_bytes());
        out[8..16].copy_from_slice(&self.latitude_deg.to_le_bytes());
        out[16..24].copy_from_slice(&self.longitude_deg.to_le_bytes());
        out[24..32].copy_from_slice(&self.altitude_m.to_le_bytes());
        out[32..40].copy_from_slice(&self.speed_mps.to_le_bytes());
        out[40..48].copy_from_slice(&self.bearing_deg.to_le_bytes());
        out[48..56].copy_from_slice(&self.h_accuracy_m.to_le_bytes());
        out[56..64].copy_from_slice(&self.v_accuracy_m.to_le_bytes());
        out[64..72].copy_from_slice(&self.speed_accuracy_mps.to_le_bytes());
        out[72..80].copy_from_slice(&self.bearing_accuracy_deg.to_le_bytes());
        out[80..88].copy_from_slice(&self.timestamp_ms.to_le_bytes());
        out
    }

    /// Decodes an 88-byte little-endian `WIRE_KIND_FIX` payload.
    pub fn decode_wire(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != WIRE_FIX_LEN {
            return None;
        }
        let u32_at = |o: usize| Some(u32::from_le_bytes(bytes[o..o + 4].try_into().ok()?));
        let u16_at = |o: usize| Some(u16::from_le_bytes(bytes[o..o + 2].try_into().ok()?));
        let f64_at = |o: usize| Some(f64::from_le_bytes(bytes[o..o + 8].try_into().ok()?));
        let i64_at = |o: usize| Some(i64::from_le_bytes(bytes[o..o + 8].try_into().ok()?));
        Some(Self {
            flags: u32_at(0)?,
            satellites_used: u16_at(4)?,
            satellites_in_view: u16_at(6)?,
            latitude_deg: f64_at(8)?,
            longitude_deg: f64_at(16)?,
            altitude_m: f64_at(24)?,
            speed_mps: f64_at(32)?,
            bearing_deg: f64_at(40)?,
            h_accuracy_m: f64_at(48)?,
            v_accuracy_m: f64_at(56)?,
            speed_accuracy_mps: f64_at(64)?,
            bearing_accuracy_deg: f64_at(72)?,
            timestamp_ms: i64_at(80)?,
        })
    }

    /// True if latitude and longitude are marked valid and finite within WGS-84 bounds.
    pub fn has_valid_position(&self) -> bool {
        (self.flags & HAS_LAT_LONG) != 0
            && self.latitude_deg.is_finite()
            && self.longitude_deg.is_finite()
            && (-90.0..=90.0).contains(&self.latitude_deg)
            && (-180.0..=180.0).contains(&self.longitude_deg)
    }
}

/// Summary of visible and fix-contributing satellites from `IGnssCallback::gnssSvStatusCb`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SvSummary {
    pub in_view: u16,
    pub used: u16,
    /// Up to 12 satellite PRN/SVIDs currently used in fix (for `$GPGSA`).
    pub used_svids: Vec<i32>,
}

/// Events pushed asynchronously from a [`GnssBackend`] into [`GnssServer`].
#[derive(Clone, Debug, PartialEq)]
pub enum GnssEvent {
    Location(GnssFix),
    SvStatus(SvSummary),
    Status(i32),
    Capabilities(i32),
    RawNmea(String),
    RequestTime,
    HalDied,
}

/// Callback invoked by a [`GnssBackend`] on binder/driver threads whenever a GNSS event arrives.
pub type GnssEventCallback = Arc<dyn Fn(GnssEvent) + Send + Sync>;

/// Encodes one `OGNS` framed wire packet (`8`-byte header + `payload`).
pub fn encode_wire_frame(kind: u8, flags: u8, payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() > WIRE_MAX_PAYLOAD {
        return None;
    }
    let mut out = Vec::with_capacity(WIRE_HEADER_LEN + payload.len());
    out.extend_from_slice(&WIRE_MAGIC);
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

/// Incremental `OGNS` stream parser used for guest->host control frames and host tests.
#[derive(Debug, Default)]
pub struct WireFramer {
    buf: Vec<u8>,
}

impl WireFramer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds arbitrary bytes and returns every complete `(kind, flags, payload)` frame.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<(u8, u8, Vec<u8>)> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            if self.buf.len() < WIRE_HEADER_LEN {
                break;
            }
            if self.buf[0..4] != WIRE_MAGIC {
                if let Some(pos) = self.buf[1..].windows(4).position(|w| w == WIRE_MAGIC) {
                    self.buf.drain(..pos + 1);
                } else {
                    let keep = self.buf.len().min(3);
                    let drop_n = self.buf.len() - keep;
                    self.buf.drain(..drop_n);
                }
                continue;
            }
            let kind = self.buf[4];
            let flags = self.buf[5];
            let len = u16::from_le_bytes([self.buf[6], self.buf[7]]) as usize;
            if len > WIRE_MAX_PAYLOAD {
                self.buf.drain(..4);
                continue;
            }
            if self.buf.len() < WIRE_HEADER_LEN + len {
                break;
            }
            let payload = self.buf[WIRE_HEADER_LEN..WIRE_HEADER_LEN + len].to_vec();
            self.buf.drain(..WIRE_HEADER_LEN + len);
            out.push((kind, flags, payload));
        }
        out
    }
}

// ---- NMEA-0183 Sentence Formatting (Pure, Zero Dependencies) ----

/// Computes the standard NMEA-0183 XOR checksum of `body` (everything between `$` and `*`).
pub fn nmea_checksum(body: &str) -> u8 {
    body.bytes().fold(0u8, |acc, b| acc ^ b)
}

/// Wraps an NMEA sentence body as `$<body>*<XX>\r\n`.
pub fn format_nmea(body: &str) -> String {
    format!("${body}*{:02X}\r\n", nmea_checksum(body))
}

/// Verifies a complete NMEA sentence (`$...*XX` with optional trailing `\r\n`).
pub fn verify_nmea_checksum(sentence: &str) -> bool {
    let trimmed = sentence.trim_end_matches(['\r', '\n']);
    let Some(rest) = trimmed.strip_prefix('$') else {
        return false;
    };
    let Some((body, hex)) = rest.split_once('*') else {
        return false;
    };
    if hex.len() != 2 {
        return false;
    }
    let Ok(expected) = u8::from_str_radix(hex, 16) else {
        return false;
    };
    nmea_checksum(body) == expected
}

/// Converts signed decimal latitude degrees to NMEA `(ddmm.mmmm, 'N'|'S')`.
pub fn format_lat_nmea(lat_deg: f64) -> (String, char) {
    let hemi = if lat_deg < 0.0 { 'S' } else { 'N' };
    let abs = lat_deg.abs().clamp(0.0, 90.0);
    let mut deg = abs.floor() as u32;
    let mut min_ten_thousandths = ((abs - f64::from(deg)) * 60.0 * 10_000.0).round() as u32;
    if min_ten_thousandths >= 600_000 {
        min_ten_thousandths -= 600_000;
        deg = (deg + 1).min(90);
    }
    let min_whole = min_ten_thousandths / 10_000;
    let min_frac = min_ten_thousandths % 10_000;
    (format!("{deg:02}{min_whole:02}.{min_frac:04}"), hemi)
}

/// Converts signed decimal longitude degrees to NMEA `(dddmm.mmmm, 'E'|'W')`.
pub fn format_lon_nmea(lon_deg: f64) -> (String, char) {
    let hemi = if lon_deg < 0.0 { 'W' } else { 'E' };
    let abs = lon_deg.abs().clamp(0.0, 180.0);
    let mut deg = abs.floor() as u32;
    let mut min_ten_thousandths = ((abs - f64::from(deg)) * 60.0 * 10_000.0).round() as u32;
    if min_ten_thousandths >= 600_000 {
        min_ten_thousandths -= 600_000;
        deg = (deg + 1).min(180);
    }
    let min_whole = min_ten_thousandths / 10_000;
    let min_frac = min_ten_thousandths % 10_000;
    (format!("{deg:03}{min_whole:02}.{min_frac:04}"), hemi)
}

/// UTC calendar breakdown `(year, month, day, hour, minute, second, centisecond)` from Unix ms.
/// Uses Howard Hinnant's civil-from-days algorithm so dates are exact across all leap years.
pub fn utc_from_unix_ms(timestamp_ms: i64) -> (i32, u32, u32, u32, u32, u32, u32) {
    let clamped = timestamp_ms.max(0);
    let total_secs = clamped / 1000;
    let millis = (clamped % 1000) as u32;
    let days = total_secs / 86_400;
    let sod = (total_secs % 86_400) as u32;
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    let centisec = millis / 10;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m as u32, d as u32, hour, minute, second, centisec)
}

fn estimate_hdop(fix: &GnssFix) -> f64 {
    if (fix.flags & HAS_HORIZONTAL_ACCURACY) != 0 && fix.h_accuracy_m.is_finite() && fix.h_accuracy_m > 0.0 {
        (fix.h_accuracy_m / 5.0).clamp(0.5, 99.9)
    } else {
        1.0
    }
}

fn estimate_vdop(fix: &GnssFix) -> f64 {
    if (fix.flags & HAS_VERTICAL_ACCURACY) != 0 && fix.v_accuracy_m.is_finite() && fix.v_accuracy_m > 0.0 {
        (fix.v_accuracy_m / 5.0).clamp(0.5, 99.9)
    } else {
        estimate_hdop(fix)
    }
}

/// Formats `$GPGGA` (Global Positioning System Fix Data) with valid XOR checksum.
pub fn format_gpgga(fix: &GnssFix) -> String {
    let (_, _, _, hh, mm, ss, cs) = utc_from_unix_ms(fix.timestamp_ms);
    let valid = fix.has_valid_position();
    let quality = u8::from(valid);
    let sats = fix.satellites_used.min(99);
    let hdop = estimate_hdop(fix);
    let alt = if (fix.flags & HAS_ALTITUDE) != 0 && fix.altitude_m.is_finite() { fix.altitude_m } else { 0.0 };
    let body = if valid {
        let (lat, ns) = format_lat_nmea(fix.latitude_deg);
        let (lon, ew) = format_lon_nmea(fix.longitude_deg);
        format!("GPGGA,{hh:02}{mm:02}{ss:02}.{cs:02},{lat},{ns},{lon},{ew},{quality},{sats:02},{hdop:.1},{alt:.1},M,0.0,M,,")
    } else {
        format!("GPGGA,{hh:02}{mm:02}{ss:02}.{cs:02},,,,,0,{sats:02},{hdop:.1},0.0,M,0.0,M,,")
    };
    format_nmea(&body)
}

/// Formats `$GPRMC` (Recommended Minimum Specific GNSS Data) with valid XOR checksum.
pub fn format_gprmc(fix: &GnssFix) -> String {
    let (year, month, day, hh, mm, ss, cs) = utc_from_unix_ms(fix.timestamp_ms);
    let yy = year.rem_euclid(100);
    let valid = fix.has_valid_position();
    let status = if valid { 'A' } else { 'V' };
    let mode = if valid { 'A' } else { 'N' };
    let knots = if (fix.flags & HAS_SPEED) != 0 && fix.speed_mps.is_finite() && fix.speed_mps >= 0.0 {
        fix.speed_mps * (3600.0 / 1852.0)
    } else {
        0.0
    };
    let track = if (fix.flags & HAS_BEARING) != 0 && fix.bearing_deg.is_finite() {
        fix.bearing_deg.rem_euclid(360.0)
    } else {
        0.0
    };
    let body = if valid {
        let (lat, ns) = format_lat_nmea(fix.latitude_deg);
        let (lon, ew) = format_lon_nmea(fix.longitude_deg);
        format!(
            "GPRMC,{hh:02}{mm:02}{ss:02}.{cs:02},{status},{lat},{ns},{lon},{ew},{knots:.2},{track:.2},{day:02}{month:02}{yy:02},,,{mode}"
        )
    } else {
        format!("GPRMC,{hh:02}{mm:02}{ss:02}.{cs:02},V,,,,,0.00,0.00,{day:02}{month:02}{yy:02},,,N")
    };
    format_nmea(&body)
}

/// Formats `$GPVTG` (Course Over Ground and Ground Speed) with valid XOR checksum.
pub fn format_gpvtg(fix: &GnssFix) -> String {
    let valid = fix.has_valid_position();
    let mode = if valid { 'A' } else { 'N' };
    let track = if (fix.flags & HAS_BEARING) != 0 && fix.bearing_deg.is_finite() {
        fix.bearing_deg.rem_euclid(360.0)
    } else {
        0.0
    };
    let speed = if (fix.flags & HAS_SPEED) != 0 && fix.speed_mps.is_finite() && fix.speed_mps >= 0.0 {
        fix.speed_mps
    } else {
        0.0
    };
    let knots = speed * (3600.0 / 1852.0);
    let kmh = speed * 3.6;
    let body = format!("GPVTG,{track:.2},T,,M,{knots:.2},N,{kmh:.2},K,{mode}");
    format_nmea(&body)
}

/// Formats `$GPGSA` (GNSS DOP and Active Satellites) with valid XOR checksum.
pub fn format_gpgsa(fix: &GnssFix, sv: &SvSummary) -> String {
    let fix_mode = if !fix.has_valid_position() {
        1
    } else if (fix.flags & HAS_ALTITUDE) != 0 {
        3
    } else {
        2
    };
    let hdop = estimate_hdop(fix);
    let vdop = estimate_vdop(fix);
    let pdop = (hdop * hdop + vdop * vdop).sqrt().clamp(0.5, 99.9);
    let mut body = format!("GPGSA,A,{fix_mode}");
    for i in 0..12 {
        body.push(',');
        if let Some(&svid) = sv.used_svids.get(i) {
            if svid > 0 && svid <= 999 {
                let _ = write!(&mut body, "{svid:02}");
            }
        }
    }
    let _ = write!(&mut body, ",{pdop:.1},{hdop:.1},{vdop:.1}");
    format_nmea(&body)
}

/// Generates the full NMEA-0183 sentence burst (`$GPGGA`, `$GPRMC`, `$GPVTG`, `$GPGSA`) for one fix.
pub fn format_nmea_burst(fix: &GnssFix, sv: &SvSummary) -> [String; 4] {
    [format_gpgga(fix), format_gprmc(fix), format_gpvtg(fix), format_gpgsa(fix, sv)]
}

// ---- AIDL Parcel Decoders / Encoders for `android.hardware.gnss` ----

fn read_f64(r: &mut Reader<'_>) -> f64 {
    f64::from_bits(r.i64() as u64)
}

#[cfg(test)]
fn put_f64(p: &mut Parcel, v: f64) {
    p.put_i64(v.to_bits() as i64);
}

/// Sanitizes a raw NMEA string read through [`aidl::Reader::string`] (which maps `\r`/`\n` control
/// characters to `'?'`), returning a clean `$<body>*XX` sentence if checksum-valid.
pub fn sanitize_raw_nmea(raw: &str) -> Option<String> {
    let trimmed = raw.trim_matches(|c: char| matches!(c, '\r' | '\n' | '?' | ' ' | '\t'));
    let start = trimmed.find('$')?;
    let candidate = &trimmed[start..];
    let star = candidate.find('*')?;
    if candidate.len() < star + 3 {
        return None;
    }
    let clean = &candidate[..star + 3];
    if verify_nmea_checksum(clean) {
        Some(format!("{clean}\r\n"))
    } else {
        None
    }
}

/// Encodes `IGnss.PositionModeOptions` parcelable for `IGnss::setPositionMode` (AIDL v2..v4).
pub fn encode_position_mode_options(min_interval_ms: i32, low_power_mode: bool) -> Parcel {
    let mut p = hal::parcel(GNSS_DESCRIPTOR);
    p.put_parcelable(|p| {
        p.put_i32(POSITION_MODE_STANDALONE);
        p.put_i32(POSITION_RECURRENCE_PERIODIC);
        p.put_i32(min_interval_ms.clamp(MIN_INTERVAL_CLAMP_MS, MAX_INTERVAL_CLAMP_MS));
        p.put_i32(0); // preferredAccuracyMeters (best available)
        p.put_i32(0); // preferredTimeMs (default TTFF)
        p.put_i32(i32::from(low_power_mode));
    });
    p
}

/// Encodes flat scalar arguments for `IGnss::setPositionMode` on legacy AIDL v1 HALs.
pub fn encode_position_mode_v1(min_interval_ms: i32, low_power_mode: bool) -> Parcel {
    let mut p = hal::parcel(GNSS_DESCRIPTOR);
    p.put_i32(POSITION_MODE_STANDALONE);
    p.put_i32(POSITION_RECURRENCE_PERIODIC);
    p.put_i32(min_interval_ms.clamp(MIN_INTERVAL_CLAMP_MS, MAX_INTERVAL_CLAMP_MS));
    p.put_i32(0); // preferredAccuracyMeters
    p.put_i32(0); // preferredTimeMs
    p.put_i32(i32::from(low_power_mode));
    p
}

/// Encodes `IGnss::injectTime(long timeMs, long timeReferenceMs, int uncertaintyMs)`.
pub fn encode_inject_time(time_ms: i64, time_reference_ms: i64, uncertainty_ms: i32) -> Parcel {
    let mut p = hal::parcel(GNSS_DESCRIPTOR);
    p.put_i64(time_ms);
    p.put_i64(time_reference_ms);
    p.put_i32(uncertainty_ms.max(1));
    p
}

/// Returns current `(utc_ms, elapsed_realtime_ms)` from Linux `CLOCK_REALTIME` and `CLOCK_BOOTTIME`.
pub fn host_gnss_time_ms() -> (i64, i64) {
    let read_clock_ms = |clk: libc::clockid_t| -> i64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: valid timespec out pointer.
        if unsafe { libc::clock_gettime(clk, &raw mut ts) } == 0 {
            ts.tv_sec.saturating_mul(1000).saturating_add(ts.tv_nsec / 1_000_000)
        } else {
            0
        }
    };
    (read_clock_ms(libc::CLOCK_REALTIME), read_clock_ms(libc::CLOCK_BOOTTIME))
}

/// Returns the frozen AOSP `android.hardware.gnss` interface hash for AIDL version `v`.
pub fn gnss_interface_hash(version: i32) -> &'static str {
    match version {
        4.. => GNSS_V4_HASH,
        3 => GNSS_V3_HASH,
        _ => GNSS_V2_HASH,
    }
}

/// Decodes `android.hardware.gnss.GnssLocation` parcelable (exact AOSP AIDL v1..v4 layout).
pub fn decode_gnss_location(r: &mut Reader<'_>) -> Result<GnssFix, i32> {
    let end = r.parcelable().ok_or(aidl::BAD_TYPE)?;
    let flags = r.i32() as u32;
    let latitude_deg = read_f64(r);
    let longitude_deg = read_f64(r);
    let altitude_m = read_f64(r);
    let speed_mps = read_f64(r);
    let bearing_deg = read_f64(r);
    let h_accuracy_m = read_f64(r);
    let v_accuracy_m = read_f64(r);
    let speed_accuracy_mps = read_f64(r);
    let bearing_accuracy_deg = read_f64(r);
    let timestamp_ms = r.i64();
    // Skip nested ElapsedRealtime parcelable (and any future AIDL fields) cleanly.
    if r.is_bad() || r.position() > end {
        return Err(aidl::BAD_TYPE);
    }
    r.set_position(end);
    Ok(GnssFix {
        flags,
        satellites_used: 0,
        satellites_in_view: 0,
        latitude_deg,
        longitude_deg,
        altitude_m,
        speed_mps,
        bearing_deg,
        h_accuracy_m,
        v_accuracy_m,
        speed_accuracy_mps,
        bearing_accuracy_deg,
        timestamp_ms,
    })
}

/// Decodes `IGnssCallback.GnssSvInfo[]` into a compact [`SvSummary`].
pub fn decode_sv_status_list(r: &mut Reader<'_>) -> Result<SvSummary, i32> {
    let count = r.i32();
    if r.is_bad() {
        return Err(aidl::BAD_TYPE);
    }
    if count <= 0 {
        return Ok(SvSummary::default());
    }
    if count > 256 {
        return Err(aidl::BAD_TYPE);
    }
    let mut summary = SvSummary { in_view: count as u16, used: 0, used_svids: Vec::new() };
    for _ in 0..count {
        let end = r.parcelable().ok_or(aidl::BAD_TYPE)?;
        let svid = r.i32();
        let _constellation = r.i32();
        let _cn0 = r.f32();
        let _baseband_cn0 = r.f32();
        let _elev = r.f32();
        let _azim = r.f32();
        let _carrier_hz = r.i64();
        let sv_flag = r.i32();
        if r.is_bad() || r.position() > end {
            return Err(aidl::BAD_TYPE);
        }
        r.set_position(end);
        if (sv_flag & SV_FLAG_USED_IN_FIX) != 0 {
            summary.used = summary.used.saturating_add(1);
            if summary.used_svids.len() < 12 {
                summary.used_svids.push(svid);
            }
        }
    }
    Ok(summary)
}

/// Dispatches an incoming binder transaction on our `IGnssCallback` local object.
pub fn dispatch_gnss_callback(
    code: u32,
    cb_version: i32,
    r: &mut Reader<'_>,
    on_event: &GnssEventCallback,
) -> Result<Parcel, i32> {
    let hash = gnss_interface_hash(cb_version);
    if let Some(reply) = aidl::standard(code, GNSS_CALLBACK_DESCRIPTOR, cb_version, hash) {
        return Ok(reply);
    }
    if !r.token(GNSS_CALLBACK_DESCRIPTOR) {
        return Err(aidl::BAD_TYPE);
    }
    match code {
        CB_SET_CAPABILITIES => {
            let caps = r.i32();
            if r.is_bad() {
                return Err(aidl::BAD_TYPE);
            }
            on_event(GnssEvent::Capabilities(caps));
        }
        CB_STATUS => {
            let status = r.i32();
            if r.is_bad() {
                return Err(aidl::BAD_TYPE);
            }
            on_event(GnssEvent::Status(status));
        }
        CB_SV_STATUS => {
            let sv = decode_sv_status_list(r)?;
            on_event(GnssEvent::SvStatus(sv));
        }
        CB_LOCATION => {
            let fix = decode_gnss_location(r)?;
            on_event(GnssEvent::Location(fix));
        }
        CB_NMEA => {
            let _timestamp = r.i64();
            let sentence = r.string(256).ok_or(aidl::BAD_TYPE)?;
            if let Some(clean) = sanitize_raw_nmea(&sentence) {
                on_event(GnssEvent::RawNmea(clean));
            }
        }
        CB_REQUEST_TIME => {
            // Defer IGnss::injectTime to serve_loop so we never make a synchronous binder call
            // back into the vendor HAL from its callback thread.
            on_event(GnssEvent::RequestTime);
        }
        // Acknowledge wakelock / system-info / location / signal-cap callbacks cleanly without
        // touching `/sys/power` or failing the vendor HAL's synchronous binder call.
        CB_ACQUIRE_WAKELOCK
        | CB_RELEASE_WAKELOCK
        | CB_SET_SYSTEM_INFO
        | CB_REQUEST_LOCATION
        | CB_SET_SIGNAL_TYPE_CAPABILITIES => {}
        _ => return Err(aidl::UNKNOWN_TRANSACTION),
    }
    let mut reply = Parcel::new();
    reply.put_ok();
    Ok(reply)
}

// ---- Pluggable GNSS Backend Trait & Real Android AIDL HAL Implementation ----

/// Backend abstraction so [`GnssServer`] can run against Android's real AIDL `IGnss/default` HAL
/// on the phone and against deterministic mock backends in host unit tests.
pub trait GnssBackend: Send + Sync {
    fn label(&self) -> &'static str;
    fn start(&self, min_interval_ms: i32, on_event: GnssEventCallback) -> Result<(), String>;
    fn stop(&self);
    fn set_interval_ms(&self, _min_interval_ms: i32) -> Result<(), String> {
        Ok(())
    }
    fn inject_time(&self, _time_ms: i64, _time_reference_ms: i64, _uncertainty_ms: i32) -> Result<(), String> {
        Ok(())
    }
}

struct ActiveAidlSession {
    conn: Connection,
    handle: u32,
    version: i32,
    sv_started: bool,
    nmea_started: bool,
}

impl ActiveAidlSession {
    fn teardown(&mut self) {
        if self.handle == 0 {
            return;
        }
        let h = self.handle;
        self.handle = 0;
        let _ = self.conn.call_void(h, IGNSS_STOP, &hal::parcel(GNSS_DESCRIPTOR));
        if self.sv_started {
            let _ = self.conn.call_void(h, IGNSS_STOP_SV_STATUS, &hal::parcel(GNSS_DESCRIPTOR));
            self.sv_started = false;
        }
        if self.nmea_started {
            let _ = self.conn.call_void(h, IGNSS_STOP_NMEA, &hal::parcel(GNSS_DESCRIPTOR));
            self.nmea_started = false;
        }
        let _ = self.conn.call_void(h, IGNSS_CLOSE, &hal::parcel(GNSS_DESCRIPTOR));
        self.conn.release(h);
    }
}

impl Drop for ActiveAidlSession {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// Real Android Treble AIDL GNSS HAL backend (`android.hardware.gnss.IGnss/default` over `/dev/binder`).
pub struct AidlGnssBackend {
    device: Option<String>,
    session: Mutex<Option<ActiveAidlSession>>,
}

impl AidlGnssBackend {
    pub fn new(device: Option<String>) -> Self {
        Self { device, session: Mutex::new(None) }
    }

    /// Read-only HAL probe: checks that `android.hardware.gnss.IGnss/default` is registered and answers
    /// the expected descriptor, returning its AIDL interface version. Safe beside One UI (never calls
    /// `setCallback`, `start`, or `close`).
    pub fn probe(device: Option<&str>) -> Result<i32, String> {
        let hal = hal::Hal::open(device, GNSS_INSTANCE, GNSS_DESCRIPTOR)?;
        Ok(hal.version())
    }
}

impl GnssBackend for AidlGnssBackend {
    fn label(&self) -> &'static str {
        "AIDL IGnss/default"
    }

    fn start(&self, min_interval_ms: i32, on_event: GnssEventCallback) -> Result<(), String> {
        // Ensure any prior session is cleanly closed before opening a new one.
        self.stop();

        let cb_version = Arc::new(std::sync::atomic::AtomicI32::new(2));
        let cb_ver_in = Arc::clone(&cb_version);
        let on_ev_in = Arc::clone(&on_event);
        let on_ev_dead = Arc::clone(&on_event);

        let conn = Connection::open(
            self.device.as_deref(),
            Some(Box::new(move |obj, code, _one_way, r| {
                if obj != OBJ_GNSS_CALLBACK {
                    return Err(aidl::UNKNOWN_TRANSACTION);
                }
                let ver = cb_ver_in.load(Ordering::Acquire);
                dispatch_gnss_callback(code, ver, r, &on_ev_in)
            })),
            Some(Box::new(move |_cookie| {
                on_ev_dead(GnssEvent::HalDied);
            })),
        )
        .map_err(|e| {
            let path = self.device.as_deref().map_or_else(aidl::default_device, str::to_owned);
            format!("gnss binder open {path}: {}", onebridges::hal::binder::strerror(e.errno()))
        })?;

        let mut sm_p = hal::parcel(SERVICE_MANAGER);
        sm_p.put_str(GNSS_INSTANCE);
        let handle = conn
            .call(0, SM_GET_SERVICE, &sm_p, |r| aidl::take_handle(&conn, r))
            .map_err(|e| format!("{GNSS_INSTANCE}: {}", hal::error_text(e.rc)))?;

        let desc = conn.call(handle, aidl::INTERFACE, &Parcel::new(), |r| r.string(127).ok_or(-libc::EPROTO)).map_err(
            |e| {
                conn.release(handle);
                format!("{GNSS_INSTANCE} descriptor: {}", hal::error_text(e.rc))
            },
        )?;
        if desc != GNSS_DESCRIPTOR {
            conn.release(handle);
            return Err(format!("{GNSS_INSTANCE}: unexpected descriptor {desc}"));
        }

        let version = conn.call(handle, aidl::GET_VERSION, &hal::parcel(GNSS_DESCRIPTOR), aidl::take_i32).unwrap_or(2);
        cb_version.store(version.clamp(1, 4), Ordering::Release);
        let _ = conn.watch(handle, OBJ_GNSS_CALLBACK);

        // 1. Register IGnssCallback.
        let mut cb_p = hal::parcel(GNSS_DESCRIPTOR);
        cb_p.put_local(OBJ_GNSS_CALLBACK);
        if let Err(e) = conn.call_void(handle, IGNSS_SET_CALLBACK, &cb_p) {
            conn.release(handle);
            return Err(format!("IGnss.setCallback failed: {} (specific {})", hal::error_text(e.rc), e.specific));
        }

        // 2. Inject host UTC time before start() so Qualcomm/vendor GNSS achieves fast TTFF while
        //    Android's framework (system_server) is paused.
        let (utc_ms, boot_ms) = host_gnss_time_ms();
        let time_injected = if utc_ms > 0 {
            let tp = encode_inject_time(utc_ms, boot_ms, DEFAULT_TIME_UNCERTAINTY_MS);
            conn.call_void(handle, IGNSS_INJECT_TIME, &tp).is_ok()
        } else {
            false
        };

        // 3. Configure periodic standalone positioning mode (v2+ parcelable, v1 flat fallback).
        let mode_p = if version >= 2 {
            encode_position_mode_options(min_interval_ms, false)
        } else {
            encode_position_mode_v1(min_interval_ms, false)
        };
        if let Err(e) = conn.call_void(handle, IGNSS_SET_POSITION_MODE, &mode_p) {
            logi!("ikernel: gnss: setPositionMode({min_interval_ms}ms) returned rc={} (continuing)", e.rc);
        }

        // 4. Request satellite status updates so $GPGGA/$GPGSA carry real satellite counts & PRNs.
        let sv_started = conn.call_void(handle, IGNSS_START_SV_STATUS, &hal::parcel(GNSS_DESCRIPTOR)).is_ok();

        // 5. Start location fixes.
        if let Err(e) = conn.call_void(handle, IGNSS_START, &hal::parcel(GNSS_DESCRIPTOR)) {
            if sv_started {
                let _ = conn.call_void(handle, IGNSS_STOP_SV_STATUS, &hal::parcel(GNSS_DESCRIPTOR));
            }
            let _ = conn.call_void(handle, IGNSS_CLOSE, &hal::parcel(GNSS_DESCRIPTOR));
            conn.release(handle);
            return Err(format!("IGnss.start failed: {} (specific {})", hal::error_text(e.rc), e.specific));
        }

        logi!(
            "ikernel: gnss: {} v{} active (interval={}ms, sv_status={}, time_injected={})",
            GNSS_INSTANCE,
            version,
            min_interval_ms,
            sv_started,
            time_injected
        );

        let mut guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(ActiveAidlSession { conn, handle, version, sv_started, nmea_started: false });
        Ok(())
    }

    fn stop(&self) {
        let session = self.session.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(mut s) = session {
            let ver = s.version;
            s.teardown();
            drop(s);
            logi!("ikernel: gnss: {} v{} stopped and closed (released for One UI)", GNSS_INSTANCE, ver);
        }
    }

    fn set_interval_ms(&self, min_interval_ms: i32) -> Result<(), String> {
        let guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(s) = guard.as_ref() else {
            return Ok(());
        };
        let mode_p = if s.version >= 2 {
            encode_position_mode_options(min_interval_ms, false)
        } else {
            encode_position_mode_v1(min_interval_ms, false)
        };
        s.conn
            .call_void(s.handle, IGNSS_SET_POSITION_MODE, &mode_p)
            .map_err(|e| format!("IGnss.setPositionMode: {}", hal::error_text(e.rc)))
    }

    fn inject_time(&self, time_ms: i64, time_reference_ms: i64, uncertainty_ms: i32) -> Result<(), String> {
        let guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(s) = guard.as_ref() else {
            return Ok(());
        };
        let tp = encode_inject_time(time_ms, time_reference_ms, uncertainty_ms);
        s.conn
            .call_void(s.handle, IGNSS_INJECT_TIME, &tp)
            .map_err(|e| format!("IGnss.injectTime: {}", hal::error_text(e.rc)))
    }
}

impl Drop for AidlGnssBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---- Unix Socket & Eventfd Helpers ----

fn bind_stream(path: &str) -> io::Result<OwnedFd> {
    let cpath = CString::new(path).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: sockaddr_un is POD and zero-initialized before setting family and path.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = cpath.as_bytes_with_nul();
    if bytes.len() > addr.sun_path.len() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    for (d, &s) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *d = s as libc::c_char;
    }
    // SAFETY: unlinks stale socket and creates/binds/listens on AF_UNIX SOCK_STREAM.
    unsafe {
        let _ = libc::unlink(cpath.as_ptr());
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len()) as libc::socklen_t;
        if libc::bind(owned.as_raw_fd(), (&raw const addr).cast(), len) != 0 || libc::listen(owned.as_raw_fd(), 8) != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(owned)
    }
}

fn same_uid(fd: RawFd) -> bool {
    // SAFETY: getsockopt(SO_PEERCRED) fills ucred with the peer's credentials.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) == 0
            && cred.uid == libc::getuid()
    }
}

fn make_eventfd() -> io::Result<OwnedFd> {
    // SAFETY: creates a fresh non-blocking CLOEXEC eventfd.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd was just returned by eventfd(2) and is exclusively owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn wake_eventfd(fd: RawFd) {
    let one: u64 = 1;
    // SAFETY: writes 8 bytes to a valid eventfd.
    let _ = unsafe { libc::write(fd, (&raw const one).cast(), 8) };
}

fn drain_eventfd(fd: RawFd) {
    let mut val: u64 = 0;
    // SAFETY: reads 8 bytes from a non-blocking eventfd.
    let _ = unsafe { libc::read(fd, (&raw mut val).cast(), 8) };
}

// ---- `GnssServer` (Event-Driven `poll(2)` Multi-Client Server) ----

/// Configuration for [`GnssServer`].
#[derive(Clone, Debug)]
pub struct GnssConfig {
    /// Host-side Unix stream socket path (typically `<scratch>/gnss.sock`).
    pub socket_path: String,
    /// Requested GNSS fix update interval in milliseconds (default 1000 ms = 1 Hz).
    pub min_interval_ms: i32,
}

impl GnssConfig {
    pub fn new(socket_path: String) -> Self {
        Self { socket_path, min_interval_ms: DEFAULT_MIN_INTERVAL_MS }
    }
}

struct ClientConn {
    fd: OwnedFd,
    tx_queue: VecDeque<Vec<u8>>,
    tx_offset: usize,
    rx_framer: WireFramer,
    dropped_frames: u64,
}

impl ClientConn {
    fn new(fd: OwnedFd) -> Self {
        Self { fd, tx_queue: VecDeque::new(), tx_offset: 0, rx_framer: WireFramer::new(), dropped_frames: 0 }
    }

    fn enqueue(&mut self, frame: Vec<u8>) {
        if self.tx_queue.len() >= CLIENT_TX_QUEUE_MAX {
            // Never pop a partially written head frame; drop the oldest unsent frame after it.
            if self.tx_offset > 0 && self.tx_queue.len() > 1 {
                self.tx_queue.remove(1);
            } else {
                self.tx_queue.pop_front();
                self.tx_offset = 0;
            }
            self.dropped_frames += 1;
        }
        self.tx_queue.push_back(frame);
    }

    /// Flushes pending TX frames non-blockingly. Returns `false` if the peer disconnected or errored.
    fn flush_nonblocking(&mut self) -> bool {
        while let Some(front) = self.tx_queue.front() {
            let slice = &front[self.tx_offset..];
            // SAFETY: non-blocking send on an open AF_UNIX SOCK_STREAM fd.
            let n = unsafe {
                libc::send(
                    self.fd.as_raw_fd(),
                    slice.as_ptr().cast(),
                    slice.len(),
                    libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    return true;
                }
                return false;
            }
            if n == 0 {
                return false;
            }
            self.tx_offset += n as usize;
            if self.tx_offset >= front.len() {
                self.tx_queue.pop_front();
                self.tx_offset = 0;
            }
        }
        true
    }
}

/// Active `<scratch>/gnss.sock` server backed by Android's `IGnss/default` HAL (or a test backend).
pub struct GnssServer {
    cfg: GnssConfig,
    stop: OwnedFd,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl GnssServer {
    /// Probes Android's `android.hardware.gnss.IGnss/default` HAL and starts listening on `socket_path`.
    /// Returns `None` if no GNSS HAL is registered on `/dev/binder`.
    pub fn start(socket_path: String) -> Option<Self> {
        let ver = match AidlGnssBackend::probe(None) {
            Ok(v) => v,
            Err(why) => {
                logi!("ikernel: gnss: off ({})", why);
                return None;
            }
        };
        logi!("ikernel: gnss: probed {} v{}", GNSS_INSTANCE, ver);
        Self::start_with(GnssConfig::new(socket_path), Arc::new(AidlGnssBackend::new(None)))
    }

    /// Starts listening with an explicit [`GnssBackend`] (used by [`Self::start`] and host unit tests).
    pub fn start_with(cfg: GnssConfig, backend: Arc<dyn GnssBackend>) -> Option<Self> {
        let listener = match bind_stream(&cfg.socket_path) {
            Ok(fd) => fd,
            Err(e) => {
                loge!("ikernel: gnss: cannot listen on {}: {}", cfg.socket_path, e);
                return None;
            }
        };
        let stop = match make_eventfd() {
            Ok(fd) => fd,
            Err(e) => {
                loge!("ikernel: gnss: eventfd: {}", e);
                return None;
            }
        };
        let Ok(stop_rx) = stop.try_clone() else {
            return None;
        };
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_t = Arc::clone(&stopped);
        let cfg_t = cfg.clone();
        logi!(
            "ikernel: gnss: listening on {} ({}); HAL opened lazily on client connect",
            cfg.socket_path,
            backend.label()
        );
        let thread = std::thread::Builder::new()
            .name("xh-ik-gnss".into())
            .spawn(move || serve_loop(listener, stop_rx, stopped_t, backend, cfg_t))
            .map_err(|e| loge!("ikernel: gnss: worker thread: {}", e))
            .ok()?;
        Some(Self { cfg, stop, stopped, thread: Some(thread) })
    }

    /// Stops the listener, stops and closes the GNSS HAL if active so One UI regains GPS immediately,
    /// and unlinks `<scratch>/gnss.sock`. Safe to call more than once.
    pub fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        wake_eventfd(self.stop.as_raw_fd());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Ok(cpath) = CString::new(self.cfg.socket_path.as_str()) {
            // SAFETY: unlinks our socket path on shutdown.
            unsafe { libc::unlink(cpath.as_ptr()) };
        }
    }
}

impl Drop for GnssServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn broadcast_frame(clients: &mut Vec<ClientConn>, frame: Vec<u8>) {
    let mut i = 0;
    while i < clients.len() {
        clients[i].enqueue(frame.clone());
        if !clients[i].flush_nonblocking() {
            clients.swap_remove(i);
        } else {
            i += 1;
        }
    }
}

fn serve_loop(
    listener: OwnedFd,
    stop: OwnedFd,
    stopped: Arc<AtomicBool>,
    backend: Arc<dyn GnssBackend>,
    cfg: GnssConfig,
) {
    let Ok(rx_wake) = make_eventfd() else {
        loge!("ikernel: gnss: rx eventfd failed");
        return;
    };
    let rx_wake_fd = rx_wake.as_raw_fd();
    let rx_events: Arc<Mutex<VecDeque<GnssEvent>>> = Arc::new(Mutex::new(VecDeque::new()));

    let mut clients: Vec<ClientConn> = Vec::new();
    let mut hal_active = false;
    let mut sv_summary = SvSummary::default();
    let mut last_fix: Option<(GnssFix, i64)> = None;
    let mut fixes_emitted: u64 = 0;
    let mut current_interval_ms = cfg.min_interval_ms.clamp(MIN_INTERVAL_CLAMP_MS, MAX_INTERVAL_CLAMP_MS);
    let mut read_buf = [0u8; 1024];

    let make_callback = |rx_events: &Arc<Mutex<VecDeque<GnssEvent>>>, rx_wake_fd: RawFd| -> GnssEventCallback {
        let q = Arc::clone(rx_events);
        Arc::new(move |ev: GnssEvent| {
            let mut g = q.lock().unwrap_or_else(PoisonError::into_inner);
            if g.len() >= RX_EVENT_QUEUE_MAX {
                g.pop_front();
            }
            g.push_back(ev);
            drop(g);
            wake_eventfd(rx_wake_fd);
        })
    };

    while !stopped.load(Ordering::Acquire) {
        let mut fds = Vec::with_capacity(3 + clients.len());
        fds.push(libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: rx_wake_fd, events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        for c in &clients {
            let mut ev = libc::POLLIN;
            if !c.tx_queue.is_empty() {
                ev |= libc::POLLOUT;
            }
            fds.push(libc::pollfd { fd: c.fd.as_raw_fd(), events: ev, revents: 0 });
        }

        // SAFETY: blocks in poll(2) until a client connects/sends/disconnects, a HAL event arrives, or stop fires.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[2].revents != 0 || stopped.load(Ordering::Acquire) {
            break;
        }

        // 1. Accept new guest clients (same UID only) and lazily start the GNSS HAL on 0 -> 1 transition.
        if fds[0].revents & libc::POLLIN != 0 {
            loop {
                // SAFETY: non-blocking accept4 with SOCK_CLOEXEC | SOCK_NONBLOCK.
                let peer_fd = unsafe {
                    libc::accept4(
                        listener.as_raw_fd(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                    )
                };
                if peer_fd < 0 {
                    break;
                }
                // SAFETY: fresh descriptor owned here.
                let peer = unsafe { OwnedFd::from_raw_fd(peer_fd) };
                if !same_uid(peer.as_raw_fd()) || clients.len() >= MAX_CLIENTS {
                    continue;
                }
                if !hal_active {
                    let cb = make_callback(&rx_events, rx_wake_fd);
                    match backend.start(current_interval_ms, cb) {
                        Ok(()) => {
                            hal_active = true;
                            sv_summary = SvSummary::default();
                            last_fix = None;
                            fixes_emitted = 0;
                        }
                        Err(why) => {
                            loge!("ikernel: gnss: HAL start failed on client open: {}", why);
                            continue;
                        }
                    }
                }
                let mut conn = ClientConn::new(peer);
                if let Some((cached, recorded_boot_ms)) = last_fix {
                    let (_, now_boot_ms) = host_gnss_time_ms();
                    if now_boot_ms.saturating_sub(recorded_boot_ms) <= FRESH_FIX_REPLAY_MAX_AGE_MS {
                        if let Some(frame) = encode_wire_frame(WIRE_KIND_FIX, 0, &cached.encode_wire()) {
                            conn.enqueue(frame);
                        }
                        for sentence in format_nmea_burst(&cached, &sv_summary) {
                            if let Some(frame) = encode_wire_frame(WIRE_KIND_NMEA, 0, sentence.as_bytes()) {
                                conn.enqueue(frame);
                            }
                        }
                        if !conn.flush_nonblocking() {
                            continue;
                        }
                    }
                }
                clients.push(conn);
                logi!("ikernel: gnss: guest client connected (clients={})", clients.len());
            }
        }

        // 2. Drain asynchronous HAL events and broadcast structured fix + NMEA sentences to all clients.
        if fds[1].revents != 0 {
            drain_eventfd(rx_wake_fd);
            let pending: Vec<GnssEvent> = {
                let mut g = rx_events.lock().unwrap_or_else(PoisonError::into_inner);
                g.drain(..).collect()
            };
            for ev in pending {
                match ev {
                    GnssEvent::SvStatus(sv) => {
                        sv_summary = sv;
                    }
                    GnssEvent::Status(code) => {
                        if let Some(frame) = encode_wire_frame(WIRE_KIND_STATUS, 0, &code.to_le_bytes()) {
                            broadcast_frame(&mut clients, frame);
                        }
                    }
                    GnssEvent::Capabilities(caps) => {
                        logi!("ikernel: gnss: HAL capabilities=0x{:x}", caps as u32);
                    }
                    GnssEvent::RawNmea(sentence) => {
                        if let Some(clean) = sanitize_raw_nmea(&sentence) {
                            if let Some(frame) = encode_wire_frame(WIRE_KIND_NMEA, 1, clean.as_bytes()) {
                                broadcast_frame(&mut clients, frame);
                            }
                        }
                    }
                    GnssEvent::RequestTime => {
                        if hal_active {
                            let (utc_ms, boot_ms) = host_gnss_time_ms();
                            if utc_ms > 0 {
                                if let Err(why) = backend.inject_time(utc_ms, boot_ms, DEFAULT_TIME_UNCERTAINTY_MS) {
                                    loge!("ikernel: gnss: injectTime on HAL request failed: {}", why);
                                }
                            }
                        }
                    }
                    GnssEvent::Location(mut fix) => {
                        if fix.timestamp_ms <= 0 {
                            let (utc_ms, _) = host_gnss_time_ms();
                            if utc_ms > 0 {
                                fix.timestamp_ms = utc_ms;
                            }
                        }
                        if fix.satellites_used == 0 {
                            fix.satellites_used = sv_summary.used;
                        }
                        if fix.satellites_in_view == 0 {
                            fix.satellites_in_view = sv_summary.in_view;
                        }
                        if fix.has_valid_position() {
                            let (_, now_boot_ms) = host_gnss_time_ms();
                            last_fix = Some((fix, now_boot_ms));
                        }
                        fixes_emitted += 1;
                        if fixes_emitted == 1 {
                            logi!(
                                "ikernel: gnss: first fix flags=0x{:x} h_acc={:.1}m v_acc={:.1}m sats={}/{}",
                                fix.flags,
                                fix.h_accuracy_m,
                                fix.v_accuracy_m,
                                fix.satellites_used,
                                fix.satellites_in_view
                            );
                        }
                        if let Some(frame) = encode_wire_frame(WIRE_KIND_FIX, 0, &fix.encode_wire()) {
                            broadcast_frame(&mut clients, frame);
                        }
                        for sentence in format_nmea_burst(&fix, &sv_summary) {
                            if let Some(frame) = encode_wire_frame(WIRE_KIND_NMEA, 0, sentence.as_bytes()) {
                                broadcast_frame(&mut clients, frame);
                            }
                        }
                    }
                    GnssEvent::HalDied => {
                        loge!("ikernel: gnss: Android GNSS HAL died; disconnecting {} client(s)", clients.len());
                        backend.stop();
                        hal_active = false;
                        last_fix = None;
                        clients.clear();
                    }
                }
            }
        }

        // 3. Service per-client readability (control frames / EOF) and writability (pending TX drain).
        let polled_clients = fds.len().saturating_sub(3);
        let mut remove_indices = Vec::new();
        for idx in 0..polled_clients.min(clients.len()) {
            let rev = fds[3 + idx].revents;
            if rev == 0 {
                continue;
            }
            let mut drop_client = false;
            if rev & libc::POLLOUT != 0 && !clients[idx].flush_nonblocking() {
                drop_client = true;
            }
            if !drop_client && (rev & libc::POLLIN != 0) {
                // SAFETY: non-blocking read on guest client stream fd.
                let n =
                    unsafe { libc::read(clients[idx].fd.as_raw_fd(), read_buf.as_mut_ptr().cast(), read_buf.len()) };
                if n == 0 {
                    drop_client = true;
                } else if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::WouldBlock && err.kind() != io::ErrorKind::Interrupted {
                        drop_client = true;
                    }
                } else {
                    let frames = clients[idx].rx_framer.feed(&read_buf[..n as usize]);
                    for (kind, _flags, payload) in frames {
                        if kind == WIRE_KIND_CTRL && payload.len() >= 4 {
                            let req = i32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
                                .clamp(MIN_INTERVAL_CLAMP_MS, MAX_INTERVAL_CLAMP_MS);
                            if req != current_interval_ms {
                                current_interval_ms = req;
                                if hal_active {
                                    if let Err(why) = backend.set_interval_ms(current_interval_ms) {
                                        loge!("ikernel: gnss: interval update failed: {}", why);
                                    }
                                }
                            }
                        }
                    }
                }
            } else if !drop_client && (rev & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0) {
                drop_client = true;
            }
            if drop_client {
                remove_indices.push(idx);
            }
        }

        for idx in remove_indices.into_iter().rev() {
            clients.remove(idx);
        }

        // 4. Cleanly stop & close Android GNSS HAL as soon as the last guest disconnects.
        if hal_active && clients.is_empty() {
            backend.stop();
            hal_active = false;
            last_fix = None;
            logi!("ikernel: gnss: all guest clients disconnected (fixes={}); HAL closed", fixes_emitted);
        }
    }

    if hal_active {
        backend.stop();
    }
    clients.clear();
    logi!("ikernel: gnss: stopped ({})", cfg.socket_path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicU32, AtomicUsize};
    use std::sync::Condvar;
    use std::time::{Duration, Instant};

    struct MockGnssBackend {
        starts: AtomicUsize,
        stops: AtomicUsize,
        time_injects: AtomicUsize,
        last_interval: AtomicU32,
        cb: Mutex<Option<GnssEventCallback>>,
        state_cv: Condvar,
        active: Mutex<bool>,
    }

    impl MockGnssBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                starts: AtomicUsize::new(0),
                stops: AtomicUsize::new(0),
                time_injects: AtomicUsize::new(0),
                last_interval: AtomicU32::new(0),
                cb: Mutex::new(None),
                state_cv: Condvar::new(),
                active: Mutex::new(false),
            })
        }

        fn wait_time_injects(&self, want: usize, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut g = self.active.lock().unwrap();
            while self.time_injects.load(Ordering::SeqCst) < want {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let (ng, res) = self.state_cv.wait_timeout(g, rem).unwrap();
                g = ng;
                if res.timed_out() && self.time_injects.load(Ordering::SeqCst) < want {
                    return false;
                }
            }
            true
        }

        fn wait_active(&self, want: bool, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut g = self.active.lock().unwrap();
            while *g != want {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let (ng, res) = self.state_cv.wait_timeout(g, rem).unwrap();
                g = ng;
                if res.timed_out() && *g != want {
                    return false;
                }
            }
            true
        }

        fn emit(&self, ev: GnssEvent) {
            if let Some(cb) = self.cb.lock().unwrap().as_ref() {
                cb(ev);
            }
        }
    }

    impl GnssBackend for MockGnssBackend {
        fn label(&self) -> &'static str {
            "mock-gnss"
        }

        fn start(&self, min_interval_ms: i32, on_event: GnssEventCallback) -> Result<(), String> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.last_interval.store(min_interval_ms as u32, Ordering::SeqCst);
            *self.cb.lock().unwrap() = Some(on_event);
            *self.active.lock().unwrap() = true;
            self.state_cv.notify_all();
            Ok(())
        }

        fn stop(&self) {
            self.stops.fetch_add(1, Ordering::SeqCst);
            *self.cb.lock().unwrap() = None;
            *self.active.lock().unwrap() = false;
            self.state_cv.notify_all();
        }

        fn set_interval_ms(&self, min_interval_ms: i32) -> Result<(), String> {
            self.last_interval.store(min_interval_ms as u32, Ordering::SeqCst);
            Ok(())
        }

        fn inject_time(&self, time_ms: i64, time_reference_ms: i64, uncertainty_ms: i32) -> Result<(), String> {
            assert!(time_ms > 0);
            assert!(time_reference_ms >= 0);
            assert!(uncertainty_ms > 0);
            let _g = self.active.lock().unwrap();
            self.time_injects.fetch_add(1, Ordering::SeqCst);
            self.state_cv.notify_all();
            Ok(())
        }
    }

    fn temp_sock(tag: &str) -> String {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("xnuhost-gnss-{tag}-{}-{n}.sock", std::process::id())).display().to_string()
    }

    fn sample_fix_ne() -> GnssFix {
        // 2026-12-13 14:30:45.500 UTC -> Unix ms = 1797172245500
        GnssFix {
            flags: HAS_LAT_LONG
                | HAS_ALTITUDE
                | HAS_SPEED
                | HAS_BEARING
                | HAS_HORIZONTAL_ACCURACY
                | HAS_VERTICAL_ACCURACY,
            satellites_used: 9,
            satellites_in_view: 14,
            latitude_deg: 37.7749,
            longitude_deg: -122.4194,
            altitude_m: 15.6,
            speed_mps: 10.0,
            bearing_deg: 270.5,
            h_accuracy_m: 4.5,
            v_accuracy_m: 7.5,
            speed_accuracy_mps: 0.5,
            bearing_accuracy_deg: 3.0,
            timestamp_ms: 1_797_172_245_500,
        }
    }

    #[test]
    fn nmea_coordinate_conversion_all_hemispheres_and_carry() {
        assert_eq!(format_lat_nmea(37.7749), ("3746.4940".to_owned(), 'N'));
        assert_eq!(format_lat_nmea(-33.8688), ("3352.1280".to_owned(), 'S'));
        assert_eq!(format_lon_nmea(151.2093), ("15112.5580".to_owned(), 'E'));
        assert_eq!(format_lon_nmea(-122.4194), ("12225.1640".to_owned(), 'W'));
        // Rounding near 60.0000 minutes must carry cleanly into the next whole degree.
        assert_eq!(format_lat_nmea(12.9999999), ("1300.0000".to_owned(), 'N'));
        assert_eq!(format_lon_nmea(-0.9999999), ("00100.0000".to_owned(), 'W'));
    }

    #[test]
    fn nmea_sentences_and_xor_checksums_are_valid() {
        let fix = sample_fix_ne();
        let sv = SvSummary { in_view: 14, used: 9, used_svids: vec![3, 7, 11, 17, 22, 24, 28, 30, 32] };
        let [gga, rmc, vtg, gsa] = format_nmea_burst(&fix, &sv);

        for s in [&gga, &rmc, &vtg, &gsa] {
            assert!(s.starts_with('$'), "missing $: {s}");
            assert!(s.ends_with("\r\n"), "missing CRLF: {s}");
            assert!(verify_nmea_checksum(s), "invalid checksum: {s}");
        }

        assert!(gga.starts_with("$GPGGA,143045.50,3746.4940,N,12225.1640,W,1,09,0.9,15.6,M,0.0,M,,*"), "gga={gga}");
        assert!(rmc.starts_with("$GPRMC,143045.50,A,3746.4940,N,12225.1640,W,19.44,270.50,131226,,,A*"), "rmc={rmc}");
        assert!(vtg.starts_with("$GPVTG,270.50,T,,M,19.44,N,36.00,K,A*"), "vtg={vtg}");
        assert!(gsa.starts_with("$GPGSA,A,3,03,07,11,17,22,24,28,30,32,,,,"), "gsa={gsa}");
    }

    #[test]
    fn utc_calendar_handles_leap_days() {
        // 2024-02-29 23:59:59.990 UTC
        let ms = 1_709_251_199_990;
        assert_eq!(utc_from_unix_ms(ms), (2024, 2, 29, 23, 59, 59, 99));
        // 2026-12-13 14:30:45.500 UTC
        assert_eq!(utc_from_unix_ms(1_797_172_245_500), (2026, 12, 13, 14, 30, 45, 50));
    }

    #[test]
    fn aidl_gnss_location_and_sv_status_roundtrip() {
        let mut p = Parcel::new();
        p.put_parcelable(|p| {
            p.put_i32((HAS_LAT_LONG | HAS_ALTITUDE | HAS_SPEED | HAS_BEARING | HAS_HORIZONTAL_ACCURACY) as i32);
            put_f64(p, -33.8688);
            put_f64(p, 151.2093);
            put_f64(p, 42.25);
            put_f64(p, 3.5);
            put_f64(p, 180.0);
            put_f64(p, 6.0);
            put_f64(p, 10.0);
            put_f64(p, 0.2);
            put_f64(p, 1.5);
            p.put_i64(1_797_172_245_500);
            // Nested ElapsedRealtime parcelable
            p.put_parcelable(|p| {
                p.put_i32(3);
                p.put_i64(99_000_000_000);
                put_f64(p, 500.0);
            });
        });
        let mut r = p.reader();
        let fix = decode_gnss_location(&mut r).expect("decode GnssLocation");
        assert_eq!(fix.latitude_deg, -33.8688);
        assert_eq!(fix.longitude_deg, 151.2093);
        assert_eq!(fix.altitude_m, 42.25);
        assert_eq!(fix.speed_mps, 3.5);
        assert_eq!(fix.bearing_deg, 180.0);
        assert_eq!(fix.h_accuracy_m, 6.0);
        assert_eq!(fix.timestamp_ms, 1_797_172_245_500);

        let mut svp = Parcel::new();
        svp.put_i32(2);
        for (svid, used) in [(5, SV_FLAG_USED_IN_FIX), (12, 0)] {
            svp.put_parcelable(|p| {
                p.put_i32(svid);
                p.put_i32(1); // GPS
                p.put_f32(38.5);
                p.put_f32(35.0);
                p.put_f32(45.0);
                p.put_f32(120.0);
                p.put_i64(1_575_420_000);
                p.put_i32(used);
            });
        }
        let mut svr = svp.reader();
        let summary = decode_sv_status_list(&mut svr).expect("decode GnssSvInfo[]");
        assert_eq!(summary, SvSummary { in_view: 2, used: 1, used_svids: vec![5] });
    }

    #[test]
    fn lazy_start_emits_binary_and_nmea_then_stops_on_disconnect_and_drop() {
        let sock = temp_sock("lifecycle");
        let backend = MockGnssBackend::new();
        let mut server = GnssServer::start_with(GnssConfig::new(sock.clone()), backend.clone()).expect("start server");

        // Lazy guarantee: HAL must NOT start until a guest client actually connects.
        assert_eq!(backend.starts.load(Ordering::SeqCst), 0);
        assert_eq!(backend.stops.load(Ordering::SeqCst), 0);

        let mut client = UnixStream::connect(&sock).expect("connect gnss.sock");
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert!(backend.wait_active(true, Duration::from_secs(2)), "HAL did not start lazily on client connect");
        assert_eq!(backend.starts.load(Ordering::SeqCst), 1);

        // Emit SV status followed by a real fix.
        backend.emit(GnssEvent::SvStatus(SvSummary {
            in_view: 12,
            used: 7,
            used_svids: vec![1, 4, 8, 12, 16, 20, 25],
        }));
        let mut expected_fix = sample_fix_ne();
        expected_fix.satellites_used = 0;
        expected_fix.satellites_in_view = 0;
        backend.emit(GnssEvent::Location(expected_fix));

        // Read 1 binary fix + 4 NMEA sentences from the socket.
        let mut framer = WireFramer::new();
        let mut received = Vec::new();
        let mut buf = [0u8; 2048];
        while received.len() < 5 {
            let n = client.read(&mut buf).expect("read from gnss.sock");
            assert!(n > 0, "unexpected EOF");
            received.extend(framer.feed(&buf[..n]));
        }

        assert_eq!(received[0].0, WIRE_KIND_FIX);
        let decoded = GnssFix::decode_wire(&received[0].2).expect("decode binary fix");
        assert_eq!(decoded.latitude_deg, 37.7749);
        assert_eq!(decoded.longitude_deg, -122.4194);
        assert_eq!(decoded.satellites_used, 7);
        assert_eq!(decoded.satellites_in_view, 12);

        let nmea: Vec<String> = received[1..5]
            .iter()
            .map(|(k, _, payload)| {
                assert_eq!(*k, WIRE_KIND_NMEA);
                let s = String::from_utf8(payload.clone()).unwrap();
                assert!(verify_nmea_checksum(&s), "bad checksum: {s}");
                s
            })
            .collect();
        assert!(nmea[0].starts_with("$GPGGA,"));
        assert!(nmea[1].starts_with("$GPRMC,"));
        assert!(nmea[2].starts_with("$GPVTG,"));
        assert!(nmea[3].starts_with("$GPGSA,A,3,01,04,08,12,16,20,25,"));

        // Guest sends a control frame updating interval to 500 ms.
        let ctrl = encode_wire_frame(WIRE_KIND_CTRL, 0, &500i32.to_le_bytes()).unwrap();
        client.write_all(&ctrl).unwrap();

        // Disconnect client: HAL must stop cleanly so One UI regains GPS immediately.
        drop(client);
        assert!(backend.wait_active(false, Duration::from_secs(2)), "HAL did not stop on client disconnect");
        assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
        assert_eq!(backend.last_interval.load(Ordering::SeqCst), 500);

        // Reconnect, then drop server while client is still connected: HAL must still stop & socket unlink!
        let _client2 = UnixStream::connect(&sock).expect("reconnect gnss.sock");
        assert!(backend.wait_active(true, Duration::from_secs(2)), "HAL did not restart on second client");
        assert_eq!(backend.starts.load(Ordering::SeqCst), 2);

        server.stop();
        assert!(!*backend.active.lock().unwrap(), "HAL remained active after server.stop()");
        assert_eq!(backend.stops.load(Ordering::SeqCst), 2);
        assert!(!std::path::Path::new(&sock).exists(), "gnss.sock was not unlinked on stop");
    }

    #[test]
    fn aidl_v3_v4_parcel_encoding_and_callback_dispatch() {
        // PositionModeOptions v2..v4 parcelable encoding
        let p_v3 = encode_position_mode_options(250, true);
        let mut r = p_v3.reader();
        assert!(r.token(GNSS_DESCRIPTOR));
        let end = r.parcelable().expect("PositionModeOptions parcelable");
        assert_eq!(r.i32(), POSITION_MODE_STANDALONE);
        assert_eq!(r.i32(), POSITION_RECURRENCE_PERIODIC);
        assert_eq!(r.i32(), 250);
        assert_eq!(r.i32(), 0);
        assert_eq!(r.i32(), 0);
        assert_eq!(r.i32(), 1);
        assert_eq!(r.position(), end);

        // Flat v1 encoding
        let p_v1 = encode_position_mode_v1(50, false);
        let mut r1 = p_v1.reader();
        assert!(r1.token(GNSS_DESCRIPTOR));
        assert_eq!(r1.i32(), POSITION_MODE_STANDALONE);
        assert_eq!(r1.i32(), POSITION_RECURRENCE_PERIODIC);
        assert_eq!(r1.i32(), MIN_INTERVAL_CLAMP_MS);
        assert_eq!(r1.i32(), 0);
        assert_eq!(r1.i32(), 0);
        assert_eq!(r1.i32(), 0);

        // IGnss::injectTime encoding
        let pt = encode_inject_time(1_797_172_245_500, 123_456, 1000);
        let mut rt = pt.reader();
        assert!(rt.token(GNSS_DESCRIPTOR));
        assert_eq!(rt.i64(), 1_797_172_245_500);
        assert_eq!(rt.i64(), 123_456);
        assert_eq!(rt.i32(), 1000);

        // Standard v3 / v4 interface hashes
        let events = Arc::new(Mutex::new(Vec::<GnssEvent>::new()));
        let ev_out = Arc::clone(&events);
        let cb: GnssEventCallback = Arc::new(move |ev| ev_out.lock().unwrap().push(ev));

        for (ver, expected_hash) in [(2, GNSS_V2_HASH), (3, GNSS_V3_HASH), (4, GNSS_V4_HASH)] {
            let empty = Parcel::new();
            let mut er = empty.reader();
            let reply = dispatch_gnss_callback(aidl::GET_HASH, ver, &mut er, &cb).expect("GET_HASH");
            let mut rr = reply.reader();
            assert!(rr.status().is_ok());
            assert_eq!(rr.string(64).as_deref(), Some(expected_hash));
        }

        // CB_NMEA with trailing \r\n (which Reader::string maps to "??") must sanitize cleanly!
        let valid_nmea = format_nmea("GPGGA,000000.00,,,,,0,00,1.0,0.0,M,0.0,M,,");
        let mut nmea_p = hal::parcel(GNSS_CALLBACK_DESCRIPTOR);
        nmea_p.put_i64(1_797_172_245_500);
        nmea_p.put_str(&valid_nmea);
        let mut nr = nmea_p.reader();
        let reply = dispatch_gnss_callback(CB_NMEA, 3, &mut nr, &cb).expect("CB_NMEA");
        assert!(reply.reader().status().is_ok());

        // Corrupted checksum in CB_NMEA must be dropped silently (still returns OK to HAL).
        let mut bad_nmea_p = hal::parcel(GNSS_CALLBACK_DESCRIPTOR);
        bad_nmea_p.put_i64(1_797_172_245_500);
        bad_nmea_p.put_str("$GPGGA,000000.00,,,,,0,00,1.0,0.0,M,0.0,M,,*00\r\n");
        let mut bnr = bad_nmea_p.reader();
        let reply = dispatch_gnss_callback(CB_NMEA, 3, &mut bnr, &cb).expect("CB_NMEA bad checksum");
        assert!(reply.reader().status().is_ok());

        // CB_REQUEST_TIME emits GnssEvent::RequestTime (deferred out of binder thread)
        let req_p = hal::parcel(GNSS_CALLBACK_DESCRIPTOR);
        let mut qtr = req_p.reader();
        let reply = dispatch_gnss_callback(CB_REQUEST_TIME, 3, &mut qtr, &cb).expect("CB_REQUEST_TIME");
        assert!(reply.reader().status().is_ok());

        let got = events.lock().unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], GnssEvent::RawNmea(valid_nmea));
        assert_eq!(got[1], GnssEvent::RequestTime);
    }

    #[test]
    fn request_time_injects_utc_and_second_client_gets_fresh_fix_replay() {
        let sock = temp_sock("replay");
        let backend = MockGnssBackend::new();
        let mut server = GnssServer::start_with(GnssConfig::new(sock.clone()), backend.clone()).expect("start server");

        let mut c1 = UnixStream::connect(&sock).expect("connect c1");
        c1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert!(backend.wait_active(true, Duration::from_secs(2)));

        // HAL asks for UTC time -> serve_loop must call backend.inject_time asynchronously.
        backend.emit(GnssEvent::RequestTime);
        assert!(backend.wait_time_injects(1, Duration::from_secs(2)), "serve_loop did not call inject_time");

        // Emit a fix with timestamp_ms == 0 -> server must fill in host UTC timestamp.
        let mut fix = sample_fix_ne();
        fix.timestamp_ms = 0;
        backend.emit(GnssEvent::Location(fix));

        let mut f1 = WireFramer::new();
        let mut rx1 = Vec::new();
        let mut buf = [0u8; 2048];
        while rx1.len() < 5 {
            let n = c1.read(&mut buf).unwrap();
            assert!(n > 0);
            rx1.extend(f1.feed(&buf[..n]));
        }
        let d1 = GnssFix::decode_wire(&rx1[0].2).unwrap();
        assert!(d1.timestamp_ms > 1_700_000_000_000, "zero timestamp should be filled from host UTC");

        // Second client connects while fix is fresh -> immediately receives replayed binary + NMEA!
        let mut c2 = UnixStream::connect(&sock).expect("connect c2");
        c2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut f2 = WireFramer::new();
        let mut rx2 = Vec::new();
        while rx2.len() < 5 {
            let n = c2.read(&mut buf).unwrap();
            assert!(n > 0);
            rx2.extend(f2.feed(&buf[..n]));
        }
        assert_eq!(rx2[0].0, WIRE_KIND_FIX);
        let d2 = GnssFix::decode_wire(&rx2[0].2).unwrap();
        assert_eq!(d2.latitude_deg, d1.latitude_deg);
        assert_eq!(d2.longitude_deg, d1.longitude_deg);

        drop(c1);
        drop(c2);
        assert!(backend.wait_active(false, Duration::from_secs(2)));
        server.stop();
    }
}
