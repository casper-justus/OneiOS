// SPDX-License-Identifier: GPL-3.0-or-later

//! CoreGPS (`com.apple.gpsd`) protobuf wire codec & on-demand session state machine for `locationd`.
//!
//! Mirrors the frozen iOS 27.2.1 (`24B156`, `CoreGPS-367.0.2`) `proto::gpsd::Request` and
//! `proto::gpsd::Indication` wire formats spoken over `NSXPCConnection("com.apple.gpsd")`
//! (`@protocol GPSXPCProtocol { - (void)onData:(NSData *)data; }`) between `/usr/libexec/locationd`
//! (`CLGnssProvider` -> `CLCoreGPSClient` -> `CLGnssDaemonDevice`) and our guest daemon
//! `userland/ikernel-gpsd/` (`/usr/libexec/ikernel-gpsd`).
//!
//! Keeping a pure-Rust mirror here lets `ikernel` host unit tests verify the full end-to-end
//! `gnss.sock` -> `/dev/gnss` (`GnssFix`) -> CoreGPS `PVTM` `Indication` delivery path directly.

use crate::gnss::{
    GnssFix, HAS_ALTITUDE, HAS_BEARING, HAS_BEARING_ACCURACY, HAS_HORIZONTAL_ACCURACY, HAS_LAT_LONG, HAS_SPEED,
    HAS_SPEED_ACCURACY, HAS_VERTICAL_ACCURACY,
};

/// `proto::gpsd::Request::Type` (24B156 `CoreGPS-367.0.2`).
pub const REQ_DEFAULT: i32 = 0;
pub const REQ_START: i32 = 1;
pub const REQ_STOP: i32 = 2;
pub const REQ_RESET: i32 = 3;
pub const REQ_SET_PVTM_REPORT: i32 = 6;
pub const REQ_SET_NMEA_HANDLER: i32 = 7;
pub const REQ_PING: i32 = 32;
pub const REQ_BUILD_DEVICE: i32 = 34;
pub const REQ_TERMINATION_IMMINENT: i32 = 35;
pub const REQ_EXIT: i32 = 36;
pub const REQ_START_EMERGENCY_PREEMPTIVE: i32 = 51;
pub const REQ_STOP_EMERGENCY_PREEMPTIVE: i32 = 52;
pub const REQ_START_EMERGENCY_POSITION: i32 = 60;
pub const REQ_STOP_EMERGENCY_POSITION: i32 = 61;

/// `proto::gpsd::Indication::Type` (24B156 `CoreGPS-367.0.2`).
pub const IND_PVTM: i32 = 1;
pub const IND_STATUS: i32 = 2;
pub const IND_STOP_COMPLETED: i32 = 20;
pub const IND_START_COMPLETED: i32 = 22;

/// `proto::gnss::Result` (24B156 `CoreGPS-367.0.2`).
pub const RESULT_SUCCESS: i32 = 1;
pub const RESULT_UNAVAILABLE: i32 = 5;

/// `proto::gnss::Reliability` valid wire values (`Reliability_IsValid` set: {1, 10, 25, 50, 75}).
pub const RELIABILITY_LOW: i32 = 25;
pub const RELIABILITY_MEDIUM: i32 = 50;
pub const RELIABILITY_HIGH: i32 = 75;

/// `proto::gnss::Position::source` bitmask & active GNSS content / estimation technology.
pub const POSITION_SOURCE_GNSS: u32 = 1;
pub const GNSS_CONTENT_GNSS: i32 = 2;
pub const EST_TECH_GNSS: i32 = 2;

/// GPS epoch (`1980-01-06T00:00:00Z`) in Unix milliseconds and current GPS-UTC leap seconds.
pub const GPS_EPOCH_UNIX_MS: i64 = 315_964_800_000;
pub const GPS_LEAP_SECONDS: i32 = 18;

/// Decoded top-level header of a `proto::gpsd::Request` sent by `locationd`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RequestHeader {
    pub mach_continuous_time_ns: u64,
    pub transaction_id: u32,
    pub req_type: i32,
    pub has_type: bool,
}

/// Action required by the guest daemon in response to a decoded `proto::gpsd::Request`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionAction {
    /// Open `/dev/gnss` (lazily starting Android `IGnss/default`) and emit `START_COMPLETED` + `STATUS`.
    StartGnss,
    /// Close `/dev/gnss` (releasing Android `IGnss/default` for One UI) and emit `STOP_COMPLETED` + `STATUS`.
    StopGnss,
    /// Emit `STATUS` (`is_device_initialized = true`) without opening `/dev/gnss`.
    ReplyStatus,
    /// Ignore / acknowledge assistance or configuration requests without starting GNSS.
    NoOp,
}

/// Tracks the on-demand active state of a `com.apple.gpsd` session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpsdSessionState {
    pub active: bool,
    pub boot_time_ns: u64,
    pub device_start_ns: u64,
    pub fixes_sent: u64,
}

impl GpsdSessionState {
    pub fn new(boot_time_ns: u64) -> Self {
        Self { active: false, boot_time_ns, device_start_ns: boot_time_ns, fixes_sent: 0 }
    }

    /// Maps an incoming `proto::gpsd::Request` to its on-demand session action.
    pub fn classify_request(req_type: i32) -> SessionAction {
        match req_type {
            REQ_START | REQ_START_EMERGENCY_PREEMPTIVE | REQ_START_EMERGENCY_POSITION => SessionAction::StartGnss,
            REQ_STOP
            | REQ_STOP_EMERGENCY_PREEMPTIVE
            | REQ_STOP_EMERGENCY_POSITION
            | REQ_RESET
            | REQ_TERMINATION_IMMINENT
            | REQ_EXIT => SessionAction::StopGnss,
            REQ_PING | REQ_BUILD_DEVICE | REQ_SET_PVTM_REPORT | REQ_SET_NMEA_HANDLER => SessionAction::ReplyStatus,
            _ => SessionAction::NoOp,
        }
    }

    /// Handles a decoded `RequestHeader`, updating state and returning any `proto::gpsd::Indication`
    /// frames to transmit back to `locationd`. `gnss_available` controls whether `StartGnss` succeeds.
    pub fn handle_request(
        &mut self,
        req: RequestHeader,
        now_ns: u64,
        gnss_available: bool,
    ) -> (SessionAction, Vec<Vec<u8>>) {
        if !req.has_type {
            return (SessionAction::NoOp, Vec::new());
        }
        let action = Self::classify_request(req.req_type);
        let mut out = Vec::new();
        match action {
            SessionAction::StartGnss => {
                let rc = if gnss_available {
                    if !self.active {
                        self.active = true;
                        self.device_start_ns = now_ns;
                    }
                    RESULT_SUCCESS
                } else {
                    self.active = false;
                    RESULT_UNAVAILABLE
                };
                out.push(encode_start_completed(req.req_type, now_ns, rc));
                out.push(self.encode_status(req.req_type, now_ns));
            }
            SessionAction::StopGnss => {
                self.active = false;
                out.push(encode_stop_completed(req.req_type, now_ns, RESULT_SUCCESS));
                out.push(self.encode_status(req.req_type, now_ns));
            }
            SessionAction::ReplyStatus => {
                out.push(self.encode_status(req.req_type, now_ns));
            }
            SessionAction::NoOp => {}
        }
        (action, out)
    }

    pub fn encode_status(&self, req_type: i32, now_ns: u64) -> Vec<u8> {
        let gpsd_up = now_ns.saturating_sub(self.boot_time_ns);
        let dev_up = if self.active { now_ns.saturating_sub(self.device_start_ns) } else { 0 };
        encode_status_indication(req_type, now_ns, gpsd_up, dev_up, true, self.active)
    }

    pub fn encode_fix(&mut self, fix: &GnssFix, now_ns: u64, fallback_utc_ms: i64) -> Option<Vec<u8>> {
        if !self.active {
            return None;
        }
        let bytes = encode_pvtm_indication(fix, now_ns, fallback_utc_ms)?;
        self.fixes_sent += 1;
        Some(bytes)
    }
}

// ---- Minimal Protobuf Wire Primitives ----

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_tag(out: &mut Vec<u8>, field: u32, wire_type: u32) {
    put_varint(out, ((field as u64) << 3) | ((wire_type & 7) as u64));
}

fn put_uint64(out: &mut Vec<u8>, field: u32, v: u64) {
    put_tag(out, field, 0);
    put_varint(out, v);
}

fn put_uint32(out: &mut Vec<u8>, field: u32, v: u32) {
    put_tag(out, field, 0);
    put_varint(out, v as u64);
}

fn put_int32(out: &mut Vec<u8>, field: u32, v: i32) {
    put_tag(out, field, 0);
    put_varint(out, v as i64 as u64);
}

fn put_bool(out: &mut Vec<u8>, field: u32, v: bool) {
    put_tag(out, field, 0);
    out.push(u8::from(v));
}

fn put_double(out: &mut Vec<u8>, field: u32, v: f64) {
    put_tag(out, field, 1);
    out.extend_from_slice(&v.to_bits().to_le_bytes());
}

fn put_float(out: &mut Vec<u8>, field: u32, v: f32) {
    put_tag(out, field, 5);
    out.extend_from_slice(&v.to_bits().to_le_bytes());
}

fn put_submsg(out: &mut Vec<u8>, field: u32, msg: &[u8]) {
    put_tag(out, field, 2);
    put_varint(out, msg.len() as u64);
    out.extend_from_slice(msg);
}

fn read_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    let mut shift = 0u32;
    while *pos < data.len() && shift < 64 {
        let b = data[*pos];
        *pos += 1;
        v |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Some(v);
        }
        shift += 7;
    }
    None
}

fn skip_field(data: &[u8], pos: &mut usize, wire_type: u32) -> Option<()> {
    match wire_type {
        0 => {
            read_varint(data, pos)?;
            Some(())
        }
        1 => {
            if *pos + 8 > data.len() {
                return None;
            }
            *pos += 8;
            Some(())
        }
        2 => {
            let len = read_varint(data, pos)? as usize;
            if len > data.len() - *pos {
                return None;
            }
            *pos += len;
            Some(())
        }
        5 => {
            if *pos + 4 > data.len() {
                return None;
            }
            *pos += 4;
            Some(())
        }
        _ => None,
    }
}

/// Converts Unix UTC milliseconds to GPS nanoseconds since 1980-01-06T00:00:00Z (with leap seconds).
pub fn unix_ms_to_gps_ns(unix_ms: i64) -> u64 {
    let leap_ns = (GPS_LEAP_SECONDS as u64) * 1_000_000_000;
    if unix_ms <= GPS_EPOCH_UNIX_MS {
        return leap_ns;
    }
    ((unix_ms - GPS_EPOCH_UNIX_MS) as u64).saturating_mul(1_000_000).saturating_add(leap_ns)
}

/// Decodes top-level fields (`1: mach_continuous_time_ns`, `2: transaction_id`, `3: type`) of `proto::gpsd::Request`.
pub fn decode_request(data: &[u8]) -> Option<RequestHeader> {
    let mut out = RequestHeader::default();
    let mut pos = 0usize;
    while pos < data.len() {
        let tag = read_varint(data, &mut pos)?;
        let field = (tag >> 3) as u32;
        let wire = (tag & 7) as u32;
        if field == 0 {
            return None;
        }
        match (field, wire) {
            (1, 0) => out.mach_continuous_time_ns = read_varint(data, &mut pos)?,
            (2, 0) => out.transaction_id = read_varint(data, &mut pos)? as u32,
            (3, 0) => {
                out.req_type = read_varint(data, &mut pos)? as i32;
                out.has_type = true;
            }
            _ => skip_field(data, &mut pos, wire)?,
        }
    }
    Some(out)
}

/// Encodes `proto::gpsd::Indication` with `type = START_COMPLETED (22)` and `start_status` (field 22).
pub fn encode_start_completed(req_type: i32, mach_cont_ns: u64, result_code: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    put_int32(&mut out, 1, IND_START_COMPLETED);
    if req_type > 0 {
        put_int32(&mut out, 2, req_type);
    }
    put_uint64(&mut out, 3, mach_cont_ns);
    put_int32(&mut out, 22, result_code);
    out
}

/// Encodes `proto::gpsd::Indication` with `type = STOP_COMPLETED (20)` and `stop_status` (field 20).
pub fn encode_stop_completed(req_type: i32, mach_cont_ns: u64, result_code: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    put_int32(&mut out, 1, IND_STOP_COMPLETED);
    if req_type > 0 {
        put_int32(&mut out, 2, req_type);
    }
    put_uint64(&mut out, 3, mach_cont_ns);
    put_int32(&mut out, 20, result_code);
    out
}

/// Encodes `proto::gpsd::Indication` with `type = STATUS (2)` and nested `proto::gpsd::Status` (field 9).
pub fn encode_status_indication(
    req_type: i32,
    mach_cont_ns: u64,
    gpsd_uptime_ns: u64,
    device_uptime_ns: u64,
    initialized: bool,
    active: bool,
) -> Vec<u8> {
    let mut st = Vec::with_capacity(32);
    put_uint64(&mut st, 1, gpsd_uptime_ns);
    put_uint64(&mut st, 2, device_uptime_ns);
    put_bool(&mut st, 3, initialized);
    put_bool(&mut st, 4, false);
    put_bool(&mut st, 5, active);

    let mut out = Vec::with_capacity(64);
    put_int32(&mut out, 1, IND_STATUS);
    if req_type > 0 {
        put_int32(&mut out, 2, req_type);
    }
    put_uint64(&mut out, 3, mach_cont_ns);
    put_submsg(&mut out, 9, &st);
    out
}

/// Encodes a [`GnssFix`] into a `proto::gpsd::Indication` (`PVTM`, field 4 = `proto::gnss::Fix`)
/// satisfying every `gnss::Position::isValid()` and `gnss::Velocity::isValid()` invariant verified
/// against iOS 27.2.1 (`24B156`) `locationd` / `CoreGPS-367.0.2`.
pub fn encode_pvtm_indication(fix: &GnssFix, mach_cont_ns: u64, fallback_utc_ms: i64) -> Option<Vec<u8>> {
    if (fix.flags & HAS_LAT_LONG) == 0
        || !fix.latitude_deg.is_finite()
        || !fix.longitude_deg.is_finite()
        || !(-90.0..=90.0).contains(&fix.latitude_deg)
        || !(-180.0..=180.0).contains(&fix.longitude_deg)
    {
        return None;
    }

    // gnss::Position::isValid() enforces -180.0 < longitude <= 180.0.
    let lon = if fix.longitude_deg == -180.0 { 180.0 } else { fix.longitude_deg };

    let alt = if (fix.flags & HAS_ALTITUDE) != 0 && fix.altitude_m.is_finite() && fix.altitude_m >= -1000.0 {
        fix.altitude_m
    } else {
        0.0
    };

    let h_acc = if (fix.flags & HAS_HORIZONTAL_ACCURACY) != 0 && fix.h_accuracy_m.is_finite() && fix.h_accuracy_m > 0.0
    {
        fix.h_accuracy_m
    } else {
        10.0
    };

    let v_acc = if (fix.flags & HAS_VERTICAL_ACCURACY) != 0 && fix.v_accuracy_m.is_finite() && fix.v_accuracy_m > 0.0 {
        fix.v_accuracy_m
    } else {
        (h_acc * 1.5).max(10.0)
    };

    let reliability = if h_acc <= 25.0 {
        RELIABILITY_HIGH
    } else if h_acc <= 100.0 {
        RELIABILITY_MEDIUM
    } else {
        RELIABILITY_LOW
    };

    let utc_ms = if fix.timestamp_ms > GPS_EPOCH_UNIX_MS { fix.timestamp_ms } else { fallback_utc_ms };
    let gps_ns = unix_ms_to_gps_ns(utc_ms);
    let mach_sec = ((mach_cont_ns as f64) / 1e9).max(0.001);

    // 1. proto::gnss::Time
    let mut time_buf = Vec::with_capacity(64);
    put_uint64(&mut time_buf, 1, gps_ns);
    put_float(&mut time_buf, 2, 10_000_000.0);
    put_bool(&mut time_buf, 3, true);
    put_int32(&mut time_buf, 4, GPS_LEAP_SECONDS);
    put_uint64(&mut time_buf, 5, gps_ns);
    put_double(&mut time_buf, 6, mach_sec);
    put_double(&mut time_buf, 7, 0.01);

    // 2. proto::gnss::Position
    let mut pos_buf = Vec::with_capacity(128);
    put_double(&mut pos_buf, 1, fix.latitude_deg);
    put_double(&mut pos_buf, 2, lon);
    put_double(&mut pos_buf, 3, alt);
    put_double(&mut pos_buf, 4, 0.0);
    put_double(&mut pos_buf, 5, v_acc);
    put_double(&mut pos_buf, 6, h_acc);
    put_double(&mut pos_buf, 7, h_acc);
    put_double(&mut pos_buf, 8, 0.0);
    put_uint32(&mut pos_buf, 9, POSITION_SOURCE_GNSS);
    put_int32(&mut pos_buf, 10, reliability);
    put_uint64(&mut pos_buf, 11, 0);
    put_int32(&mut pos_buf, 12, GNSS_CONTENT_GNSS);

    // 3. proto::gnss::Velocity
    let speed = if (fix.flags & HAS_SPEED) != 0 && fix.speed_mps.is_finite() && fix.speed_mps >= 0.0 {
        fix.speed_mps
    } else {
        0.0
    };
    let speed_unc = if (fix.flags & HAS_SPEED_ACCURACY) != 0
        && fix.speed_accuracy_mps.is_finite()
        && fix.speed_accuracy_mps > 0.0
    {
        fix.speed_accuracy_mps
    } else {
        1.0
    };
    let (course, course_unc) = if (fix.flags & HAS_BEARING) != 0 && fix.bearing_deg.is_finite() {
        let mut c = fix.bearing_deg.rem_euclid(360.0);
        if c >= 360.0 {
            c = 0.0;
        }
        let u = if (fix.flags & HAS_BEARING_ACCURACY) != 0
            && fix.bearing_accuracy_deg.is_finite()
            && fix.bearing_accuracy_deg > 0.0
        {
            fix.bearing_accuracy_deg
        } else {
            15.0
        };
        (c, u)
    } else {
        (-1.0, -1.0)
    };

    let mut vel_buf = Vec::with_capacity(64);
    put_double(&mut vel_buf, 1, speed);
    put_double(&mut vel_buf, 2, speed_unc);
    put_double(&mut vel_buf, 3, 0.0);
    put_double(&mut vel_buf, 4, 2.0);
    put_double(&mut vel_buf, 5, course);
    put_double(&mut vel_buf, 6, course_unc);

    // 4. proto::gnss::Fix
    let mut fix_buf = Vec::with_capacity(288);
    put_submsg(&mut fix_buf, 1, &time_buf);
    put_submsg(&mut fix_buf, 2, &pos_buf);
    put_submsg(&mut fix_buf, 3, &vel_buf);
    put_uint64(&mut fix_buf, 4, 0);
    put_int32(&mut fix_buf, 5, EST_TECH_GNSS);

    // 5. proto::gpsd::Indication
    let mut out = Vec::with_capacity(320);
    put_int32(&mut out, 1, IND_PVTM);
    put_uint64(&mut out, 3, mach_cont_ns);
    put_submsg(&mut out, 4, &fix_buf);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gnss::{
        close_fd, encode_wire_frame, open_device_to, poll_fd, read_fd, GnssMode, WIRE_FIX_LEN, WIRE_KIND_FIX,
    };
    use std::ffi::CString;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn read_f64_le(data: &[u8], pos: &mut usize) -> f64 {
        let b: [u8; 8] = data[*pos..*pos + 8].try_into().unwrap();
        *pos += 8;
        f64::from_bits(u64::from_le_bytes(b))
    }

    fn read_f32_le(data: &[u8], pos: &mut usize) -> f32 {
        let b: [u8; 4] = data[*pos..*pos + 4].try_into().unwrap();
        *pos += 4;
        f32::from_bits(u32::from_le_bytes(b))
    }

    fn read_submsg<'a>(data: &'a [u8], pos: &mut usize) -> &'a [u8] {
        let len = read_varint(data, pos).unwrap() as usize;
        let s = &data[*pos..*pos + len];
        *pos += len;
        s
    }

    fn encode_test_request(req_type: i32, tx_id: u32, mct_ns: u64) -> Vec<u8> {
        let mut out = Vec::new();
        put_uint64(&mut out, 1, mct_ns);
        put_uint32(&mut out, 2, tx_id);
        put_int32(&mut out, 3, req_type);
        // Append an unknown length-delimited submessage (field 28 = StartContext) to verify skipping.
        put_submsg(&mut out, 28, &[0x08, 0x01]);
        out
    }

    #[test]
    fn session_lifecycle_starts_on_demand_and_stops_cleanly() {
        let mut state = GpsdSessionState::new(1_000_000_000);
        assert!(!state.active);

        // BUILD_DEVICE replies STATUS with initialized=true, active=false (must NOT start GNSS).
        let req_build = decode_request(&encode_test_request(REQ_BUILD_DEVICE, 1, 2_000_000_000)).unwrap();
        let (act, msgs) = state.handle_request(req_build, 2_000_000_000, true);
        assert_eq!(act, SessionAction::ReplyStatus);
        assert!(!state.active);
        assert_eq!(msgs.len(), 1);

        // START activates GNSS and emits START_COMPLETED (result=1) + STATUS (active=true).
        let req_start = decode_request(&encode_test_request(REQ_START, 2, 3_000_000_000)).unwrap();
        let (act, msgs) = state.handle_request(req_start, 3_000_000_000, true);
        assert_eq!(act, SessionAction::StartGnss);
        assert!(state.active);
        assert_eq!(msgs.len(), 2);

        // Verify START_COMPLETED fields (1=22, 2=1, 3=mct, 22=1).
        let mut p = 0;
        let mut fields = Vec::new();
        while p < msgs[0].len() {
            let tag = read_varint(&msgs[0], &mut p).unwrap();
            let val = read_varint(&msgs[0], &mut p).unwrap();
            fields.push(((tag >> 3) as u32, val));
        }
        assert_eq!(fields, vec![(1, IND_START_COMPLETED as u64), (2, REQ_START as u64), (3, 3_000_000_000), (22, 1)]);

        // STOP deactivates GNSS and emits STOP_COMPLETED (result=1) + STATUS (active=false).
        let req_stop = decode_request(&encode_test_request(REQ_STOP, 3, 4_000_000_000)).unwrap();
        let (act, msgs) = state.handle_request(req_stop, 4_000_000_000, true);
        assert_eq!(act, SessionAction::StopGnss);
        assert!(!state.active);
        assert_eq!(msgs.len(), 2);

        let mut p = 0;
        let mut stop_fields = Vec::new();
        while p < msgs[0].len() {
            let tag = read_varint(&msgs[0], &mut p).unwrap();
            let val = read_varint(&msgs[0], &mut p).unwrap();
            stop_fields.push(((tag >> 3) as u32, val));
        }
        assert_eq!(
            stop_fields,
            vec![(1, IND_STOP_COMPLETED as u64), (2, REQ_STOP as u64), (3, 4_000_000_000), (20, 1)]
        );
    }

    #[test]
    fn end_to_end_gnss_sock_to_dev_gnss_to_coregps_pvtm_indication() {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let sock_path = std::env::temp_dir().join(format!(
            "ikernel-gnss-locd-{}-{}.sock",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&sock_path);
        let sock_c = CString::new(sock_path.display().to_string()).unwrap();
        let listener = UnixListener::bind(&sock_path).unwrap();

        let fix = GnssFix {
            flags: HAS_LAT_LONG
                | HAS_ALTITUDE
                | HAS_SPEED
                | HAS_BEARING
                | HAS_HORIZONTAL_ACCURACY
                | HAS_VERTICAL_ACCURACY
                | HAS_SPEED_ACCURACY
                | HAS_BEARING_ACCURACY,
            satellites_used: 10,
            satellites_in_view: 16,
            latitude_deg: 37.3346,
            longitude_deg: -122.0090,
            altitude_m: 62.5,
            speed_mps: 5.5,
            bearing_deg: 135.25,
            h_accuracy_m: 3.2,
            v_accuracy_m: 4.8,
            speed_accuracy_mps: 0.25,
            bearing_accuracy_deg: 2.5,
            timestamp_ms: 1_797_172_245_500,
        };

        let host_thread = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let frame = encode_wire_frame(WIRE_KIND_FIX, 0, &fix.encode_wire()).unwrap();
            conn.write_all(&frame).unwrap();
            let mut sink = [0u8; 16];
            let _ = conn.read(&mut sink);
        });

        let mut session = GpsdSessionState::new(1_000_000_000);
        let req_start = decode_request(&encode_test_request(REQ_START, 1, 10_000_000_000)).unwrap();
        let (act, _) = session.handle_request(req_start, 10_000_000_000, true);
        assert_eq!(act, SessionAction::StartGnss);

        let fd = open_device_to(&sock_c, GnssMode::Binary, 0).expect("open /dev/gnss");
        assert_ne!(poll_fd(fd, libc::POLLIN, 2000).unwrap().unwrap() & libc::POLLIN, 0);

        let mut raw = [0u8; WIRE_FIX_LEN];
        let mut got = 0usize;
        while got < WIRE_FIX_LEN {
            let r = read_fd(fd, raw[got..].as_mut_ptr(), WIRE_FIX_LEN - got).unwrap();
            assert_eq!(r.err, 0);
            got += r.v0 as usize;
        }
        let decoded_fix = GnssFix::decode_wire(&raw).unwrap();
        assert_eq!(decoded_fix, fix);

        let pvtm = session.encode_fix(&decoded_fix, 12_500_000_000, 0).expect("PVTM indication");
        assert_eq!(session.fixes_sent, 1);

        // Strictly verify wire bytes match 24B156 proto::gpsd::Indication -> Fix -> {Time, Position, Velocity}.
        let mut pos = 0usize;
        let mut ind_type = 0i32;
        let mut fix_msg: &[u8] = &[];
        while pos < pvtm.len() {
            let tag = read_varint(&pvtm, &mut pos).unwrap();
            match ((tag >> 3) as u32, (tag & 7) as u32) {
                (1, 0) => ind_type = read_varint(&pvtm, &mut pos).unwrap() as i32,
                (3, 0) => assert_eq!(read_varint(&pvtm, &mut pos).unwrap(), 12_500_000_000),
                (4, 2) => fix_msg = read_submsg(&pvtm, &mut pos),
                other => panic!("unexpected Indication tag {other:?}"),
            }
        }
        assert_eq!(ind_type, IND_PVTM);
        assert!(!fix_msg.is_empty());

        let mut fp = 0usize;
        let mut time_msg: &[u8] = &[];
        let mut pos_msg: &[u8] = &[];
        let mut vel_msg: &[u8] = &[];
        let mut est_tech = 0i32;
        while fp < fix_msg.len() {
            let tag = read_varint(fix_msg, &mut fp).unwrap();
            match ((tag >> 3) as u32, (tag & 7) as u32) {
                (1, 2) => time_msg = read_submsg(fix_msg, &mut fp),
                (2, 2) => pos_msg = read_submsg(fix_msg, &mut fp),
                (3, 2) => vel_msg = read_submsg(fix_msg, &mut fp),
                (4, 0) => assert_eq!(read_varint(fix_msg, &mut fp).unwrap(), 0),
                (5, 0) => est_tech = read_varint(fix_msg, &mut fp).unwrap() as i32,
                other => panic!("unexpected Fix tag {other:?}"),
            }
        }
        assert_eq!(est_tech, EST_TECH_GNSS);

        // Verify Time fields
        let mut tp = 0usize;
        let mut gps_ns = 0u64;
        let mut gps_unc = 0f32;
        let mut mach_s = 0f64;
        while tp < time_msg.len() {
            let tag = read_varint(time_msg, &mut tp).unwrap();
            match ((tag >> 3) as u32, (tag & 7) as u32) {
                (1, 0) => gps_ns = read_varint(time_msg, &mut tp).unwrap(),
                (2, 5) => gps_unc = read_f32_le(time_msg, &mut tp),
                (3, 0) => assert_eq!(read_varint(time_msg, &mut tp).unwrap(), 1),
                (4, 0) => assert_eq!(read_varint(time_msg, &mut tp).unwrap(), GPS_LEAP_SECONDS as u64),
                (5, 0) => assert_eq!(read_varint(time_msg, &mut tp).unwrap(), gps_ns),
                (6, 1) => mach_s = read_f64_le(time_msg, &mut tp),
                (7, 1) => assert!(read_f64_le(time_msg, &mut tp) > 0.0),
                other => panic!("unexpected Time tag {other:?}"),
            }
        }
        assert_eq!(gps_ns, unix_ms_to_gps_ns(fix.timestamp_ms));
        assert!(gps_unc > 0.0);
        assert!((mach_s - 12.5).abs() < 1e-6);

        // Verify Position fields
        let mut pp = 0usize;
        let mut lat = 0.0;
        let mut lon = 0.0;
        let mut alt = 0.0;
        let mut rel = 0i32;
        while pp < pos_msg.len() {
            let tag = read_varint(pos_msg, &mut pp).unwrap();
            match ((tag >> 3) as u32, (tag & 7) as u32) {
                (1, 1) => lat = read_f64_le(pos_msg, &mut pp),
                (2, 1) => lon = read_f64_le(pos_msg, &mut pp),
                (3, 1) => alt = read_f64_le(pos_msg, &mut pp),
                (4, 1) => assert_eq!(read_f64_le(pos_msg, &mut pp), 0.0),
                (5, 1) => assert!((read_f64_le(pos_msg, &mut pp) - 4.8).abs() < 1e-9),
                (6, 1) => assert!((read_f64_le(pos_msg, &mut pp) - 3.2).abs() < 1e-9),
                (7, 1) => assert!((read_f64_le(pos_msg, &mut pp) - 3.2).abs() < 1e-9),
                (8, 1) => assert_eq!(read_f64_le(pos_msg, &mut pp), 0.0),
                (9, 0) => assert_eq!(read_varint(pos_msg, &mut pp).unwrap(), POSITION_SOURCE_GNSS as u64),
                (10, 0) => rel = read_varint(pos_msg, &mut pp).unwrap() as i32,
                (11, 0) => assert_eq!(read_varint(pos_msg, &mut pp).unwrap(), 0),
                (12, 0) => assert_eq!(read_varint(pos_msg, &mut pp).unwrap(), GNSS_CONTENT_GNSS as u64),
                other => panic!("unexpected Position tag {other:?}"),
            }
        }
        assert!((lat - 37.3346).abs() < 1e-9);
        assert!((lon - (-122.0090)).abs() < 1e-9);
        assert!((alt - 62.5).abs() < 1e-9);
        assert_eq!(rel, RELIABILITY_HIGH);

        // Verify Velocity fields
        let mut vp = 0usize;
        let mut speed = 0.0;
        let mut course = 0.0;
        while vp < vel_msg.len() {
            let tag = read_varint(vel_msg, &mut vp).unwrap();
            match ((tag >> 3) as u32, (tag & 7) as u32) {
                (1, 1) => speed = read_f64_le(vel_msg, &mut vp),
                (2, 1) => assert!((read_f64_le(vel_msg, &mut vp) - 0.25).abs() < 1e-9),
                (3, 1) => assert_eq!(read_f64_le(vel_msg, &mut vp), 0.0),
                (4, 1) => assert!(read_f64_le(vel_msg, &mut vp) > 0.0),
                (5, 1) => course = read_f64_le(vel_msg, &mut vp),
                (6, 1) => assert!((read_f64_le(vel_msg, &mut vp) - 2.5).abs() < 1e-9),
                other => panic!("unexpected Velocity tag {other:?}"),
            }
        }
        assert!((speed - 5.5).abs() < 1e-9);
        assert!((course - 135.25).abs() < 1e-9);

        close_fd(fd);
        // SAFETY: fd is exclusively owned by this test.
        unsafe { libc::close(fd) };
        host_thread.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn rejects_invalid_fixes_and_handles_boundary_longitude() {
        let bad = GnssFix { flags: 0, latitude_deg: 37.0, longitude_deg: -122.0, ..Default::default() };
        assert!(encode_pvtm_indication(&bad, 1000, 1_797_172_245_500).is_none());

        let boundary = GnssFix {
            flags: HAS_LAT_LONG,
            latitude_deg: -90.0,
            longitude_deg: -180.0,
            timestamp_ms: 0,
            ..Default::default()
        };
        assert!(encode_pvtm_indication(&boundary, 0, 1_797_172_245_500).is_some());
    }
}
