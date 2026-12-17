// SPDX-License-Identifier: MIT
//! Host camera stream link for `ikernel` (`<parent of ikernel-root>/camera.sock`, `SOCK_STREAM`).
//!
//! `ikernel`'s `/dev/idroid-camera-stream` (mode byte `5`, rear) and `/dev/idroid-camera-front-stream` (mode byte `7`,
//! front), opened by `cameracaptured` via `ISP.mediacapture`, connect here. On demand, this server spawns OneiOS's
//! `bin/oneios-camera` helper ([`onecamera::link::Camera`], which automatically selects Android AIDL `ICameraProvider`
//! HAL or Camera2 NDK with fallback), sends the 16-byte `[preview_w, preview_h, still_w, still_h]` LE header, and
//! streams NV12 frames (`[tag: u8 (0=preview, 1=still), ts_ns: u64 LE, Y, UV]`) on `Event::Frame` via `poll(2)` +
//! `eventfd` (zero polling loops).
//!
//! Rotation matches Android `SENSOR_ORIENTATION` to iOS landscape-right (`(orientation + 270) % 360`):
//! - `0°` (standard rear `90°` mount) with `stride == width`: send the ring reader's snapshot without repacking.
//! - `90°` / `180°` (standard front `270°` mount) / `270°` (or row-padded `stride > width`): parallel multi-threaded
//!   row-strip packing/rotation on a persistent pool. Short writes retain the original buffer and a byte offset.

use std::collections::VecDeque;
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::strips::Strips;
use onecamera::link::{Camera, Event};
use onecamera::meta::{CAM_STILL_MAX_HEIGHT, CAM_STILL_MAX_WIDTH};
use onecamera::msg::{CameraControl, ControlState, ManualFocus, MeteringRegion};
use onecamera::proto::{
    OcCamera, OcFrame, OC_FACING_BACK, OC_FACING_FRONT, OC_FRAME_BYTES_MAX, OC_MAX_HEIGHT, OC_MAX_WIDTH, OC_ROLE_FRONT,
    OC_ROLE_TELE3, OC_ROLE_TELE5, OC_ROLE_ULTRAWIDE, OC_ROLE_WIDE,
};
use xh_core::{loge, logi};

pub const MODE_BACK: u8 = 5;
pub const MODE_FRONT: u8 = 7;
pub const MODE_ULTRAWIDE: u8 = 0x11;
pub const MODE_TELE3: u8 = 0x12;
pub const MODE_TELE5: u8 = 0x13;

pub const CMD_STILL: u8 = 1;
pub const OP_SELECT_ROLE: u8 = 0x10;
pub const OP_AF_MODE: u8 = 0x14;
pub const OP_AF_TRIGGER: u8 = 0x15;
pub const OP_AF_REGION: u8 = 0x16;
pub const OP_FOCUS_DISTANCE: u8 = 0x17;
pub const OP_AE_MODE: u8 = 0x18;
pub const OP_AE_LOCK: u8 = 0x19;
pub const OP_AE_BIAS: u8 = 0x1a;
pub const OP_AE_REGION: u8 = 0x1b;
pub const OP_ISO: u8 = 0x1c;
pub const OP_EXPOSURE_DURATION: u8 = 0x1d;
pub const OP_ZOOM: u8 = 0x1e;
pub const OP_FLASH_MODE: u8 = 0x1f;
pub const OP_TORCH_LEVEL: u8 = 0x20;
pub const OP_RESET_CONTROLS: u8 = 0x21;
/// Optional pre-start preview target resolution `[width: u32 LE, height: u32 LE]`.
pub const OP_SET_SIZE: u8 = 0x22;
pub const OP_FOCUS_POSITION: u8 = 0x23;

const MAX_CTRL_PAYLOAD: usize = 64;
const DEFAULT_W: u32 = 1920;
const DEFAULT_H: u32 = 1080;
const DEFAULT_FPS: u32 = 30;
const HEADER_LEN: usize = 9; // tag (1) + timestamp_ns (8)
const START_ACK_TIMEOUT_MS: i32 = 8_000;
const STOP_ACK_TIMEOUT_MS: i32 = 2_000;
/// Maximum time a peer may make zero forward progress reading a frame before closing `camera.sock`.
/// Software H.264 video recording (`H264SW.videocodec`) and QuickTime writer setup can stall the synchronous guest
/// `pump()` thread for several seconds; a short 2 s blocking `SO_SNDTIMEO` prematurely killed active recordings.
const WRITE_STALL_TIMEOUT_MS: i32 = 15_000;
const PEER_SNDBUF_BYTES: libc::c_int = 4 * 1024 * 1024;

/// Decoded command sent by `ISP.mediacapture` over `camera.sock`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GuestCommand {
    /// Legacy 1-byte still shutter trigger (`0x01`).
    Still,
    /// Multi-lens role selection (`OC_ROLE_*`).
    SelectRole(u32),
    /// Live capture control (AF, AE, exposure bias, ISO, duration, zoom, flash, reset).
    Control(CameraControl),
    /// Torch brightness in milli-units (`0..=1000`).
    Torch(u32),
    /// Guest-requested preview stream resolution `(width, height)`.
    SetSize(u32, u32),
}

/// Stateful stream parser for mixed legacy 1-byte shutter (`0x01`) and extended length-prefixed
/// `[opcode >= 0x10, len <= 64, payload...]` camera control packets over `SOCK_STREAM`.
#[derive(Default)]
pub struct ControlStreamParser {
    opcode: Option<u8>,
    expected_len: Option<usize>,
    buf: Vec<u8>,
}

impl ControlStreamParser {
    // Each byte can finish at most one command. Leave excess bytes in the
    // level-triggered socket and retain only the current partial payload.
    fn read_batch(&mut self, fd: RawFd, out: &mut Vec<GuestCommand>) -> bool {
        const MAX_COMMANDS: usize = 64;
        let mut buf = [0u8; MAX_COMMANDS];
        let mut remaining = 4096usize;
        while remaining > 0 && out.len() < MAX_COMMANDS {
            let size = remaining.min(MAX_COMMANDS - out.len());
            // SAFETY: size never exceeds the writable buffer.
            let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), size, libc::MSG_DONTWAIT) };
            if n < 0 {
                return matches!(
                    io::Error::last_os_error().kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                );
            }
            if n == 0 || self.feed(&buf[..n as usize], out).is_err() {
                return false;
            }
            remaining -= n as usize;
        }
        true
    }

    fn feed(&mut self, bytes: &[u8], out: &mut Vec<GuestCommand>) -> Result<(), ()> {
        for &b in bytes {
            match (self.opcode, self.expected_len) {
                (None, _) => {
                    if b == CMD_STILL {
                        out.push(GuestCommand::Still);
                    } else if b >= 0x10 {
                        self.opcode = Some(b);
                        self.expected_len = None;
                        self.buf.clear();
                    }
                }
                (Some(op), None) => {
                    let len = b as usize;
                    if len > MAX_CTRL_PAYLOAD {
                        return Err(());
                    } else if len == 0 {
                        out.push(decode_extended_command(op, &[]).ok_or(())?);
                        self.opcode = None;
                    } else {
                        self.expected_len = Some(len);
                    }
                }
                (Some(op), Some(len)) => {
                    self.buf.push(b);
                    if self.buf.len() >= len {
                        out.push(decode_extended_command(op, &self.buf[..len]).ok_or(())?);
                        self.opcode = None;
                        self.expected_len = None;
                        self.buf.clear();
                    }
                }
            }
        }
        Ok(())
    }
}

fn read_i32_le(p: &[u8], off: usize) -> i32 {
    i32::from_le_bytes(p[off..off + 4].try_into().unwrap())
}

fn read_u32_le(p: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(p[off..off + 4].try_into().unwrap())
}

fn read_f32_le(p: &[u8], off: usize) -> f32 {
    f32::from_le_bytes(p[off..off + 4].try_into().unwrap())
}

fn read_i64_le(p: &[u8], off: usize) -> i64 {
    i64::from_le_bytes(p[off..off + 8].try_into().unwrap())
}

fn decode_region(p: &[u8]) -> Option<MeteringRegion> {
    if p.len() != 20 {
        return None;
    }
    Some(MeteringRegion {
        x0: read_i32_le(p, 0),
        y0: read_i32_le(p, 4),
        x1: read_i32_le(p, 8),
        y1: read_i32_le(p, 12),
        weight: read_i32_le(p, 16),
    })
}

fn decode_extended_command(opcode: u8, payload: &[u8]) -> Option<GuestCommand> {
    match opcode {
        OP_SELECT_ROLE if payload.len() == 1 => {
            let role = u32::from(payload[0]);
            matches!(role, OC_ROLE_WIDE | OC_ROLE_FRONT | OC_ROLE_ULTRAWIDE | OC_ROLE_TELE3 | OC_ROLE_TELE5)
                .then_some(GuestCommand::SelectRole(role))
        }
        OP_AF_MODE if payload.len() == 1 => Some(GuestCommand::Control(CameraControl::AfMode(payload[0]))),
        OP_AF_TRIGGER if payload.len() == 1 => Some(GuestCommand::Control(CameraControl::AfTrigger(payload[0]))),
        OP_AF_REGION => decode_region(payload).map(|r| GuestCommand::Control(CameraControl::AfRegion(r))),
        OP_FOCUS_DISTANCE if payload.len() == 4 => {
            Some(GuestCommand::Control(CameraControl::FocusDistance(read_f32_le(payload, 0))))
        }
        OP_FOCUS_POSITION if payload.len() == 4 => {
            let position = read_f32_le(payload, 0);
            (0.0..=1.0).contains(&position).then_some(GuestCommand::Control(CameraControl::FocusPosition(position)))
        }
        OP_AE_MODE if payload.len() == 1 => Some(GuestCommand::Control(CameraControl::AeMode(payload[0]))),
        OP_AE_LOCK if payload.len() == 1 => Some(GuestCommand::Control(CameraControl::AeLock(payload[0] != 0))),
        OP_AE_BIAS if payload.len() == 4 => {
            Some(GuestCommand::Control(CameraControl::AeBiasMilliEv(read_i32_le(payload, 0))))
        }
        OP_AE_REGION => decode_region(payload).map(|r| GuestCommand::Control(CameraControl::AeRegion(r))),
        OP_ISO if payload.len() == 4 => Some(GuestCommand::Control(CameraControl::Iso(read_i32_le(payload, 0)))),
        OP_EXPOSURE_DURATION if payload.len() == 8 => {
            Some(GuestCommand::Control(CameraControl::ExposureDurationNs(read_i64_le(payload, 0))))
        }
        OP_ZOOM if payload.len() == 4 => {
            let zoom_milli = read_u32_le(payload, 0);
            (zoom_milli > 0).then_some(GuestCommand::Control(CameraControl::ZoomRatio(zoom_milli as f32 / 1000.0)))
        }
        OP_FLASH_MODE if payload.len() == 1 => Some(GuestCommand::Control(CameraControl::FlashMode(payload[0]))),
        OP_TORCH_LEVEL if payload.len() == 4 => Some(GuestCommand::Torch(read_u32_le(payload, 0).min(1000))),
        OP_RESET_CONTROLS if payload.is_empty() => Some(GuestCommand::Control(CameraControl::Reset)),
        OP_SET_SIZE if payload.len() == 8 => {
            let w = read_u32_le(payload, 0);
            let h = read_u32_le(payload, 4);
            (w >= 320 && h >= 240 && w <= 4096 && h <= 4096)
                .then_some(GuestCommand::SetSize(w.min(OC_MAX_WIDTH) & !1, h.min(OC_MAX_HEIGHT) & !1))
        }
        _ => None,
    }
}

fn bind_stream(path: &str) -> io::Result<OwnedFd> {
    let cpath = CString::new(path).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: sockaddr_un contains only an integer family and a byte array, both valid when zeroed.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = cpath.as_bytes_with_nul();
    if bytes.len() > addr.sun_path.len() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    for (d, &s) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *d = s as libc::c_char;
    }
    // SAFETY: unlinks stale socket path, binds AF_UNIX SOCK_STREAM listener.
    unsafe {
        let _ = libc::unlink(cpath.as_ptr());
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len()) as libc::socklen_t;
        if libc::bind(owned.as_raw_fd(), (&raw const addr).cast(), len) != 0 || libc::listen(owned.as_raw_fd(), 4) != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(owned)
    }
}

fn new_eventfd() -> io::Result<OwnedFd> {
    // SAFETY: creates a non-blocking, CLOEXEC eventfd.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn signal_eventfd(fd: RawFd) {
    let one: u64 = 1;
    // SAFETY: writes 8 bytes to our eventfd.
    unsafe { libc::write(fd, (&raw const one).cast(), 8) };
}

fn drain_eventfd(fd: RawFd) {
    let mut val: u64 = 0;
    // SAFETY: non-blocking 8-byte read from eventfd.
    unsafe { libc::read(fd, (&raw mut val).cast(), 8) };
}

fn set_send_buffer_size(fd: RawFd, bytes: libc::c_int) {
    // SAFETY: best-effort SO_SNDBUF increase so a 1920x1080 NV12 frame fits without stalling on the
    // default 212 KiB Linux AF_UNIX buffer.
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const bytes).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

fn monotonic_now_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime(CLOCK_MONOTONIC) fills ts.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
        (ts.tv_sec as u64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec as u64).max(1)
    } else {
        1
    }
}

/// Ensures frame timestamps delivered to `ISP.mediacapture` / `BWQuickTimeMovieFileSinkNode` are non-zero and strictly
/// monotonic even across dynamic lens switches (`SelectRole`) or backend timestamp glitches.
pub fn monotonic_frame_ts(raw_ts_ns: u64, last_ts_ns: &mut u64) -> u64 {
    let ts = if raw_ts_ns > 0 { raw_ts_ns } else { monotonic_now_ns() };
    let clamped = if *last_ts_ns > 0 && ts <= *last_ts_ns { last_ts_ns.saturating_add(1) } else { ts };
    *last_ts_ns = clamped;
    clamped
}

fn same_uid(fd: RawFd) -> bool {
    // SAFETY: getsockopt(SO_PEERCRED) fills ucred.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) == 0
            && cred.uid == libc::getuid()
    }
}

/// Non-blocking, framing-preserving stream transmitter for `camera.sock`.
///
/// Keep the current frame in its original buffer until the guest drains it. The
/// socket may stall in the middle of the dimensions, tag, timestamp, or pixels.
/// Only offsets change on a short write. The helper's ring coalesces new preview
/// frames while controls, camera switches and shutdown remain responsive.
struct StreamTx {
    prefix: Vec<u8>,
    raw: Vec<u8>,
    packet: Vec<u8>,
    packed: bool,
    bytes: usize,
    off: usize,
    last_progress: Instant,
}

impl StreamTx {
    fn new() -> Self {
        Self {
            prefix: Vec::with_capacity(16 + HEADER_LEN),
            raw: vec![0; OC_FRAME_BYTES_MAX as usize],
            packet: Vec::new(),
            packed: false,
            bytes: 0,
            off: 0,
            last_progress: Instant::now(),
        }
    }

    fn is_busy(&self) -> bool {
        self.off < self.prefix.len() + self.bytes
    }

    fn remaining_ms(&self, stall_timeout_ms: i32) -> i32 {
        let limit = Duration::from_millis(stall_timeout_ms.max(1) as u64);
        limit.saturating_sub(self.last_progress.elapsed()).as_millis().clamp(0, i32::MAX as u128) as i32
    }

    fn timed_out(&self, stall_timeout_ms: i32) -> bool {
        self.is_busy() && self.last_progress.elapsed() >= Duration::from_millis(stall_timeout_ms.max(1) as u64)
    }

    fn send_frame(&mut self, fd: RawFd, frame: &OcFrame, tag: u8, ts_ns: u64, target: (u32, u32)) -> Result<(), ()> {
        let rotation = sensor_to_guest_rotation(frame.orientation);
        let dims = rotated_dimensions(frame.width, frame.height, rotation);
        let used = (frame.bytes as usize).min(self.raw.len());
        let tight = frame.width as usize * frame.height as usize * 3 / 2;
        if dims == target && rotation == 0 && frame.stride == frame.width && used >= tight && tight > 0 {
            self.prefix.push(tag);
            self.prefix.extend_from_slice(&ts_ns.to_le_bytes());
            self.packed = false;
            self.bytes = tight;
        } else if pack_nv12_rotated_resized(
            tag,
            ts_ns,
            frame.width,
            frame.height,
            frame.stride,
            rotation,
            target.0,
            target.1,
            &self.raw[..used],
            &mut self.packet,
        ) {
            self.packed = true;
            self.bytes = self.packet.len();
        } else {
            return Err(());
        }
        self.last_progress = Instant::now();
        self.flush(fd)
    }

    fn flush(&mut self, fd: RawFd) -> Result<(), ()> {
        let data = if self.packed { &self.packet } else { &self.raw };
        while self.is_busy() {
            let first = &self.prefix[self.off.min(self.prefix.len())..];
            let second = &data[self.off.saturating_sub(self.prefix.len())..self.bytes];
            let mut iovs = [
                libc::iovec { iov_base: first.as_ptr().cast_mut().cast(), iov_len: first.len() },
                libc::iovec { iov_base: second.as_ptr().cast_mut().cast(), iov_len: second.len() },
            ];
            // SAFETY: a zeroed msghdr has no optional address or ancillary data.
            let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
            hdr.msg_iov = iovs.as_mut_ptr();
            hdr.msg_iovlen = iovs.len() as _;
            // SAFETY: both slices stay live during the nonblocking send.
            let n = unsafe { libc::sendmsg(fd, &hdr, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
            if n < 0 {
                match io::Error::last_os_error().kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => return Ok(()),
                    _ => return Err(()),
                }
            }
            if n == 0 {
                return Err(());
            }
            self.off += n as usize;
            self.last_progress = Instant::now();
        }
        self.prefix.clear();
        self.off = 0;
        self.bytes = 0;
        Ok(())
    }
}

/// Maps Android `SENSOR_ORIENTATION` (`0`, `90`, `180`, `270`) to the clockwise rotation needed to match iOS's
/// landscape-right camera sensor convention (identical to iDroid `CameraLink.java`: `(mount + 270) % 360`).
/// Standard rear (`90°`) -> `0°` (zero-copy); standard front (`270°`) -> `180°`.
pub fn sensor_to_guest_rotation(sensor_orientation: u32) -> u32 {
    let snapped = (sensor_orientation / 90 * 90) % 360;
    (snapped + 270) % 360
}

/// Output `(width, height)` after applying a clockwise `rotation` (`0`, `90`, `180`, `270`).
pub fn rotated_dimensions(width: u32, height: u32, rotation: u32) -> (u32, u32) {
    if rotation == 90 || rotation == 270 {
        (height, width)
    } else {
        (width, height)
    }
}

/// Selects the best camera role, target capture resolution, and initial sensor orientation for a requested
/// `OC_ROLE_*`. Falls back cleanly to wide/telephoto/facing match if the device lacks a secondary rear lens.
pub fn select_camera_for_role(primary_role: u32, cameras: &[OcCamera]) -> Option<(u32, u32, u32, u32)> {
    let wanted_facing = match primary_role {
        OC_ROLE_FRONT => OC_FACING_FRONT as u32,
        OC_ROLE_WIDE | OC_ROLE_ULTRAWIDE | OC_ROLE_TELE3 | OC_ROLE_TELE5 => OC_FACING_BACK as u32,
        _ => return None,
    };
    let chosen = cameras
        .iter()
        .find(|c| c.role == primary_role)
        .or_else(|| {
            // If Tele5 was requested on a phone with only Tele3 (or vice versa), prefer the other telephoto before Wide.
            match primary_role {
                OC_ROLE_TELE5 => cameras.iter().find(|c| c.role == OC_ROLE_TELE3),
                OC_ROLE_TELE3 => cameras.iter().find(|c| c.role == OC_ROLE_TELE5),
                _ => None,
            }
        })
        .or_else(|| {
            if wanted_facing == OC_FACING_BACK as u32 {
                cameras.iter().find(|c| c.role == OC_ROLE_WIDE)
            } else {
                None
            }
        })
        .or_else(|| cameras.iter().find(|c| c.facing == wanted_facing));
    let (role, req_w, req_h, orientation) = match chosen {
        Some(c) => {
            let (w, h) = if c.max_width >= 2 && c.max_height >= 2 {
                (c.max_width.clamp(320, DEFAULT_W) & !1, c.max_height.clamp(240, DEFAULT_H) & !1)
            } else {
                (DEFAULT_W, DEFAULT_H)
            };
            (c.role, w, h, c.orientation)
        }
        None => {
            let default_orient = if primary_role == OC_ROLE_FRONT { 270 } else { 90 };
            (primary_role, DEFAULT_W, DEFAULT_H, default_orient)
        }
    };
    Some((role, req_w, req_h, orientation))
}

/// Selects the target still capture dimensions `(width, height)` for `role`, targeting the full high-resolution
/// still lane (`CAM_STILL_MAX_WIDTH x CAM_STILL_MAX_HEIGHT`, 4096x3072) so `oneios-camera` picks the highest
/// HAL-advertised YUV_420_888 still size (e.g. 4000x3000 12 MP or 3840x2160 4K on S24 Ultra, with automatic
/// fallback down to 1920x1080 if a secondary lens refuses higher still sizes).
pub fn select_still_size_for_role(role: u32, cameras: &[OcCamera]) -> Option<(u32, u32)> {
    let _cam = cameras.iter().find(|c| c.role == role)?;
    Some((CAM_STILL_MAX_WIDTH, CAM_STILL_MAX_HEIGHT))
}

/// Keeps metering in normalized preview coordinates and undoes `rotation_cw` (`0`, `90`,
/// `180`, `270`), ensuring tap-to-focus and tap-to-expose on rotated sensors (e.g. 180° front camera) hit the
/// tapped point rather than the diagonally opposite corner.
pub fn orient_control(ctrl: CameraControl, rotation_cw: u32) -> CameraControl {
    match ctrl {
        CameraControl::AfRegion(r) => CameraControl::AfRegion(r.rotate_from_guest(rotation_cw)),
        CameraControl::AeRegion(r) => CameraControl::AeRegion(r.rotate_from_guest(rotation_cw)),
        other => other,
    }
}

/// Zoom animations can send the same rounded ratio on successive frames. Avoid
/// rebuilding an identical HAL request, but never swallow a trigger or a reset.
fn forward_control(camera: &Camera, controls: &mut ControlState, ctrl: CameraControl, rotation: u32) {
    if matches!(ctrl, CameraControl::ZoomRatio(z) if controls.zoom_ratio == Some(z)) {
        return;
    }
    if camera.set_control(orient_control(ctrl, rotation)).is_ok() {
        controls.apply(ctrl);
    }
}

/// Replays active user controls (AF mode/region, AE mode/lock/EV bias/region, ISO, duration, flash) onto the
/// newly selected lens after a live `SelectRole` switch so exposure bias / AE lock / AF settings persist across
/// 0.6x / 1x / 3x / 5x lens switches. Digital zoom is intentionally not carried across distinct optical lenses.
fn replay_controls_for_role(camera: &Camera, controls: &ControlState, rotation_cw: u32) {
    if let Some(m) = controls.af_mode.filter(|_| controls.manual_focus.is_none()) {
        let _ = camera.set_control(CameraControl::AfMode(m));
    }
    if let Some(r) = controls.af_region {
        let _ = camera.set_control(orient_control(CameraControl::AfRegion(r), rotation_cw));
    }
    if let Some(focus) = controls.manual_focus {
        let control = match focus {
            ManualFocus::Distance(distance) => CameraControl::FocusDistance(distance),
            ManualFocus::Position(position) => CameraControl::FocusPosition(position),
        };
        let _ = camera.set_control(control);
    }
    if let Some(m) = controls.ae_mode {
        let _ = camera.set_control(CameraControl::AeMode(m));
    }
    if let Some(locked) = controls.ae_lock {
        let _ = camera.set_control(CameraControl::AeLock(locked));
    }
    if let Some(ev) = controls.ae_bias_milli_ev {
        let _ = camera.set_control(CameraControl::AeBiasMilliEv(ev));
    }
    if let Some(r) = controls.ae_region {
        let _ = camera.set_control(orient_control(CameraControl::AeRegion(r), rotation_cw));
    }
    if let Some(iso) = controls.iso {
        let _ = camera.set_control(CameraControl::Iso(iso));
    }
    if let Some(ns) = controls.exposure_duration_ns {
        let _ = camera.set_control(CameraControl::ExposureDurationNs(ns));
    }
    if let Some(fm) = controls.flash_mode {
        let _ = camera.set_control(CameraControl::FlashMode(fm));
    }
}

/// Selects the best camera role, target capture resolution, and initial sensor orientation for `mode`
/// (`MODE_BACK`, `MODE_FRONT`, `MODE_ULTRAWIDE`, `MODE_TELE3`, or `MODE_TELE5`). Falls back by lens facing if a
/// non-standard Android device assigned a different focal-length role to its rear camera.
pub fn select_camera(mode: u8, cameras: &[OcCamera]) -> Option<(u32, u32, u32, u32)> {
    let primary_role = match mode {
        MODE_BACK => OC_ROLE_WIDE,
        MODE_FRONT => OC_ROLE_FRONT,
        MODE_ULTRAWIDE => OC_ROLE_ULTRAWIDE,
        MODE_TELE3 => OC_ROLE_TELE3,
        MODE_TELE5 => OC_ROLE_TELE5,
        _ => return None,
    };
    select_camera_for_role(primary_role, cameras)
}

/// One pool for the camera server's lifetime. Reopening a lens must not leave a new
/// set of sleeping workers behind, or create fresh threads for each preview frame.
static CAMERA_STRIPS: LazyLock<Strips> = LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    Strips::for_cpus("xh-cam", cpus.max(2))
});

fn parallel_rows(dst: &mut [u8], rows: usize, row_bytes: usize, fill_strip: &(impl Fn(usize, &mut [u8]) + Sync)) {
    assert_eq!(rows.checked_mul(row_bytes), Some(dst.len()));
    let base = dst.as_mut_ptr() as usize;
    CAMERA_STRIPS.run(rows, &|range| {
        // SAFETY: run partitions the checked destination into disjoint row ranges
        // and joins every worker before the caller can reuse the packet.
        let strip = unsafe {
            std::slice::from_raw_parts_mut((base as *mut u8).add(range.start * row_bytes), range.len() * row_bytes)
        };
        fill_strip(range.start, strip);
    });
}

/// Packs and optionally rotates (`0`, `90`, `180`, `270` degrees clockwise) an NV12 frame (possibly row-padded with
/// `stride > width`) from source dimensions `(width, height)` into iDroid's tightly packed wire packet:
/// `[tag: u8, ts_ns: u64 LE, Y (out_w * out_h), UV (out_w * out_h / 2)]`.
/// Preserves Cb/Cr byte order in UV pairs under all rotations and executes multi-threaded row-strip transforms for
/// full frames.
pub fn pack_nv12_rotated(
    tag: u8,
    ts_ns: u64,
    (width, height): (u32, u32),
    stride: u32,
    rotation: u32,
    src: &[u8],
    out: &mut Vec<u8>,
) -> bool {
    let w = width as usize;
    let h = height as usize;
    let s = stride as usize;
    let rot = (rotation / 90 * 90) % 360;
    if w < 2 || h < 2 || s < w || (w & 1) != 0 || (h & 1) != 0 {
        return false;
    }
    let y_src_bytes = s * h;
    let uv_rows = h / 2;
    let uv_src_bytes = s * uv_rows;
    if src.len() < y_src_bytes + uv_src_bytes {
        return false;
    }
    let src_y = &src[..y_src_bytes];
    let src_uv = &src[y_src_bytes..y_src_bytes + uv_src_bytes];
    let payload = w * h + w * uv_rows;
    out.resize(HEADER_LEN + payload, 0);
    out[0] = tag;
    out[1..HEADER_LEN].copy_from_slice(&ts_ns.to_le_bytes());

    let cw = w / 2;
    let ch = h / 2;

    // The two planes have the same row pitch. Dispatch both together, including
    // the S24 Ultra's 180-degree front preview. UV is reversed in pairs.
    if rot == 0 || rot == 180 {
        parallel_rows(&mut out[HEADER_LEN..], h + ch, w, &|start, strip| {
            for (i, dst) in strip.chunks_exact_mut(w).enumerate() {
                let row = start + i;
                let sy = match (rot, row < h) {
                    (180, true) => h - 1 - row,
                    (180, false) => h + ch - 1 - (row - h),
                    _ => row,
                };
                let src_row = &src[sy * s..sy * s + w];
                if rot == 0 {
                    dst.copy_from_slice(src_row);
                } else if row < h {
                    for (d, &v) in dst.iter_mut().zip(src_row.iter().rev()) {
                        *d = v;
                    }
                } else {
                    for (d, &uv) in dst.as_chunks_mut::<2>().0.iter_mut().zip(src_row.as_chunks::<2>().0.iter().rev()) {
                        *d = uv;
                    }
                }
            }
        });
        return true;
    }

    let (dst_y, dst_uv) = out[HEADER_LEN..].split_at_mut(w * h);
    match rot {
        90 => {
            // 90 deg CW: out_w = h, out_h = w; dst(dx, dy) = src(dy, h - 1 - dx).
            parallel_rows(dst_y, w, h, &|start_dy, strip| {
                for (local_dy, dst_row) in strip.chunks_exact_mut(h).enumerate() {
                    let sx = start_dy + local_dy;
                    for (dx, d) in dst_row.iter_mut().enumerate() {
                        let sy = h - 1 - dx;
                        *d = src_y[sy * s + sx];
                    }
                }
            });
            // UV out has out_ch = cw rows of out_w = h bytes (ch UV pairs per row).
            parallel_rows(dst_uv, cw, h, &|start_dcy, strip| {
                for (local_dcy, dst_row) in strip.chunks_exact_mut(h).enumerate() {
                    let scx = start_dcy + local_dcy;
                    for (dcx, pair) in dst_row.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                        let scy = ch - 1 - dcx;
                        let off = scy * s + scx * 2;
                        pair[0] = src_uv[off];
                        pair[1] = src_uv[off + 1];
                    }
                }
            });
        }
        270 => {
            // 270 deg CW (90 deg CCW): out_w = h, out_h = w; dst(dx, dy) = src(w - 1 - dy, dx).
            parallel_rows(dst_y, w, h, &|start_dy, strip| {
                for (local_dy, dst_row) in strip.chunks_exact_mut(h).enumerate() {
                    let sx = w - 1 - (start_dy + local_dy);
                    for (dx, d) in dst_row.iter_mut().enumerate() {
                        *d = src_y[dx * s + sx];
                    }
                }
            });
            parallel_rows(dst_uv, cw, h, &|start_dcy, strip| {
                for (local_dcy, dst_row) in strip.chunks_exact_mut(h).enumerate() {
                    let scx = cw - 1 - (start_dcy + local_dcy);
                    for (dcx, pair) in dst_row.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                        let off = dcx * s + scx * 2;
                        pair[0] = src_uv[off];
                        pair[1] = src_uv[off + 1];
                    }
                }
            });
        }
        _ => return false,
    }
    true
}

/// Rotates (`0`, `90`, `180`, `270` deg CW) and scales an NV12 frame into exact `(dst_w, dst_h)` wire packet dimensions
/// using multi-threaded row strips (`parallel_rows`, never single-threaded). Used when a mid-stream `SelectRole` lens
/// switch negotiates a different still or preview size than the already-sent `camera.sock` header so photos are never
/// dropped and stream framing never drifts.
#[allow(clippy::too_many_arguments)]
pub fn pack_nv12_rotated_resized(
    tag: u8,
    ts_ns: u64,
    src_w: u32,
    src_h: u32,
    stride: u32,
    rotation: u32,
    dst_w: u32,
    dst_h: u32,
    src: &[u8],
    out: &mut Vec<u8>,
) -> bool {
    let rot = (rotation / 90 * 90) % 360;
    if rotated_dimensions(src_w, src_h, rot) == (dst_w, dst_h) {
        return pack_nv12_rotated(tag, ts_ns, (src_w, src_h), stride, rot, src, out);
    }
    let (sw, sh, s) = (src_w as usize, src_h as usize, stride as usize);
    let (dw, dh) = (dst_w as usize, dst_h as usize);
    if sw < 2 || sh < 2 || dw < 2 || dh < 2 || s < sw || ((sw | sh | dw | dh) & 1) != 0 {
        return false;
    }
    let src_ch = sh / 2;
    let y_src_bytes = s * sh;
    let uv_src_bytes = s * src_ch;
    if src.len() < y_src_bytes + uv_src_bytes {
        return false;
    }
    let src_y = &src[..y_src_bytes];
    let src_uv = &src[y_src_bytes..y_src_bytes + uv_src_bytes];
    let (rot_w, rot_h) = if rot == 90 || rot == 270 { (sh, sw) } else { (sw, sh) };
    let (rot_cw, rot_ch) = (rot_w / 2, rot_h / 2);
    let (dst_cw, dst_ch) = (dw / 2, dh / 2);
    let payload = dw * dh + dw * dst_ch;
    out.resize(HEADER_LEN + payload, 0);
    out[0] = tag;
    out[1..HEADER_LEN].copy_from_slice(&ts_ns.to_le_bytes());

    let (dst_y, dst_uv) = out[HEADER_LEN..].split_at_mut(dw * dh);
    let (src_cw_max, src_ch_max) = (sw / 2 - 1, src_ch - 1);
    parallel_rows(dst_y, dh, dw, &|start_dy, strip| {
        for (local_dy, dst_row) in strip.chunks_exact_mut(dw).enumerate() {
            let dy = start_dy + local_dy;
            let ry = dy * rot_h / dh;
            for (dx, px) in dst_row.iter_mut().enumerate() {
                let rx = dx * rot_w / dw;
                let (sx, sy) = match rot {
                    180 => (sw - 1 - rx, sh - 1 - ry),
                    90 => (ry, sh - 1 - rx),
                    270 => (sw - 1 - ry, rx),
                    _ => (rx, ry),
                };
                *px = src_y[sy * s + sx];
            }
        }
    });
    parallel_rows(dst_uv, dst_ch, dw, &|start_dcy, strip| {
        for (local_dcy, dst_row) in strip.chunks_exact_mut(dw).enumerate() {
            let dcy = start_dcy + local_dcy;
            let rcy = (dcy * rot_ch / dst_ch).min(rot_ch - 1);
            for (dcx, pair) in dst_row.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let rcx = (dcx * rot_cw / dst_cw).min(rot_cw - 1);
                let (scx, scy) = match rot {
                    180 => (src_cw_max - rcx, src_ch_max - rcy),
                    90 => (rcy, src_ch_max - rcx),
                    270 => (src_cw_max - rcy, rcx),
                    _ => (rcx, rcy),
                };
                let off = scy * s + scx * 2;
                pair[0] = src_uv[off];
                pair[1] = src_uv[off + 1];
            }
        }
    });
    true
}

/// Packs an unrotated NV12 frame (possibly row-padded with `stride > width`) into iDroid's tightly packed wire packet:
/// `[tag: u8, ts_ns: u64 LE, Y (width*height), UV (width*height/2)]`.
pub fn pack_nv12_packet(
    tag: u8,
    ts_ns: u64,
    width: u32,
    height: u32,
    stride: u32,
    src: &[u8],
    out: &mut Vec<u8>,
) -> bool {
    pack_nv12_rotated(tag, ts_ns, (width, height), stride, 0, src, out)
}

type HelperFactory = Box<dyn Fn() -> Option<Camera> + Send + 'static>;

/// The flashlight and camera have separate guest sockets but must use one HAL client.
/// Only creation is serialized. No lock spans a Binder call, frame delivery or torch reply.
#[derive(Clone)]
pub(super) struct SharedCamera(Arc<Mutex<HelperSlot>>);

struct HelperSlot {
    factory: HelperFactory,
    camera: Option<Arc<Camera>>,
}

impl SharedCamera {
    pub(super) fn new(factory: HelperFactory) -> Self {
        Self(Arc::new(Mutex::new(HelperSlot { factory, camera: None })))
    }

    pub(super) fn from_path(path: String) -> Self {
        Self::new(Box::new(move || {
            std::path::Path::new(&path).is_file().then(|| Camera::helper(&path, None)).flatten()
        }))
    }

    pub(super) fn acquire(&self) -> Option<Arc<Camera>> {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if slot.camera.as_ref().is_some_and(|cam| cam.is_gone()) {
            if let Some(old) = slot.camera.take() {
                old.close();
            }
        }
        if slot.camera.is_none() {
            slot.camera = (slot.factory)().map(Arc::new);
        }
        slot.camera.clone()
    }

    fn close(&self) {
        let camera = self.0.lock().unwrap_or_else(|e| e.into_inner()).camera.take();
        if let Some(camera) = camera {
            camera.close();
        }
    }
}

#[derive(Clone, Copy)]
struct ServerTimeouts {
    start_ack_ms: i32,
    stop_ack_ms: i32,
    write_stall_ms: i32,
}

impl Default for ServerTimeouts {
    fn default() -> Self {
        Self {
            start_ack_ms: START_ACK_TIMEOUT_MS,
            stop_ack_ms: STOP_ACK_TIMEOUT_MS,
            write_stall_ms: WRITE_STALL_TIMEOUT_MS,
        }
    }
}

/// Active `camera.sock` listener backed by `bin/oneios-camera`.
pub struct CameraServer {
    pub(super) helper: SharedCamera,
    path: String,
    stop: OwnedFd,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl CameraServer {
    pub fn start(path: String, helper_path: String) -> Option<Self> {
        if !std::path::Path::new(&helper_path).is_file() {
            logi!("ikernel: camera: helper {} not present (camera.sock disabled)", helper_path);
            return None;
        }
        let helper_for_log = helper_path.clone();
        let factory: HelperFactory = Box::new(move || Camera::helper(&helper_path, None));
        let server = Self::start_with_factory(path.clone(), factory, ServerTimeouts::default())?;
        logi!("ikernel: camera: listening on {} (helper {})", path, helper_for_log);
        Some(server)
    }

    fn start_with_factory(path: String, factory: HelperFactory, timeouts: ServerTimeouts) -> Option<Self> {
        let listener = match bind_stream(&path) {
            Ok(fd) => fd,
            Err(e) => {
                loge!("ikernel: camera: cannot listen on {}: {}", path, e);
                return None;
            }
        };
        let stop = new_eventfd().ok()?;
        let Ok(stop_rx) = stop.try_clone() else { return None };
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_t = stopped.clone();
        let path_t = path.clone();
        let helper = SharedCamera::new(factory);
        let source = helper.clone();
        let thread = std::thread::Builder::new()
            .name("xh-ik-camera".into())
            .spawn(move || serve_loop(listener, stop_rx, stopped_t, source, timeouts, &path_t))
            .ok()?;
        Some(Self { helper, path, stop, stopped, thread: Some(thread) })
    }

    pub fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        signal_eventfd(self.stop.as_raw_fd());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // The torch may have warmed the helper without ever starting a capture stream.
        self.helper.close();
        if let Ok(cpath) = CString::new(self.path.as_str()) {
            // SAFETY: unlinks our socket path on shutdown.
            unsafe { libc::unlink(cpath.as_ptr()) };
        }
    }
}

impl Drop for CameraServer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct HelperSession {
    camera: Arc<Camera>,
    cameras: Vec<OcCamera>,
}

/// Like iDroid, accept and validate a replacement before disconnecting the
/// current lens. A connect alone (including a cancelled open) is not a switch.
struct Incoming {
    listener: OwnedFd,
    pending: Option<OwnedFd>,
}

impl Incoming {
    fn accept(&mut self) {
        // SAFETY: nonblocking listener, no address requested.
        let fd = unsafe {
            libc::accept4(self.listener.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC)
        };
        if fd >= 0 {
            // SAFETY: accept4 returned a fresh descriptor.
            let peer = unsafe { OwnedFd::from_raw_fd(fd) };
            if same_uid(fd) {
                self.pending = Some(peer);
            }
        }
    }

    fn valid_replacement(&mut self, events: i16) -> bool {
        let Some(peer) = &self.pending else { return false };
        if events & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0 {
            let mut mode = 0u8;
            // SAFETY: leave the selector queued for read_mode_byte after Stop.
            let n =
                unsafe { libc::recv(peer.as_raw_fd(), (&raw mut mode).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
            if n == 1 && valid_mode(mode) {
                return true;
            }
            if n < 0
                && matches!(io::Error::last_os_error().kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock)
            {
                return false;
            }
        }
        self.pending = None;
        false
    }
}

fn valid_mode(mode: u8) -> bool {
    matches!(mode, MODE_BACK | MODE_FRONT | MODE_ULTRAWIDE | MODE_TELE3 | MODE_TELE5)
}

fn serve_loop(
    listener: OwnedFd,
    stop: OwnedFd,
    stopped: Arc<AtomicBool>,
    source: SharedCamera,
    timeouts: ServerTimeouts,
    path: &str,
) {
    // Keep a single persistent `oneios-camera` helper across connections (it holds a camera HAL session only between
    // START and STOP) so Back <-> Front switches never spawn competing helpers against Samsung's AIDL HAL. Any wedged
    // or crashed helper is killed and reaped immediately via `Camera::close()`.
    let mut helper: Option<HelperSession> = None;
    let mut incoming = Incoming { listener, pending: None };
    while !stopped.load(Ordering::Acquire) {
        if let Some(peer) = incoming.pending.take() {
            stream_peer(peer, &mut incoming, &stop, &stopped, &source, timeouts, &mut helper);
            continue;
        }
        let mut fds = [
            libc::pollfd { fd: incoming.listener.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: blocks until a camera stream client connects or stop fires.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if r <= 0 {
            continue;
        }
        if fds[1].revents != 0 || stopped.load(Ordering::Acquire) {
            break;
        }
        incoming.accept();
    }
    if let Some(h) = helper.take() {
        let _ = h.camera.stop();
        h.camera.close();
    }
    logi!("ikernel: camera: stopped ({})", path);
}

struct StreamNotify {
    frame_ready: AtomicBool,
    still_ready: AtomicBool,
    stream_err: AtomicI32,
    state_seq: AtomicU64,
    wake_fd: OwnedFd,
}

fn read_mode_byte(peer: RawFd, stop: RawFd, stopped: &AtomicBool) -> Option<u8> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if stopped.load(Ordering::Acquire) {
            return None;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return None;
        }
        let mut pfd = [
            libc::pollfd { fd: peer, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stop, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: bounded poll waiting for 1-byte stream selector or stop.
        let r = unsafe { libc::poll(pfd.as_mut_ptr(), 2, rem.as_millis().clamp(1, i32::MAX as u128) as i32) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if r == 0 || pfd[1].revents != 0 {
            return None;
        }
        let mut mode = 0u8;
        loop {
            // SAFETY: reads 1 byte from peer.
            let n = unsafe { libc::read(peer, (&raw mut mode).cast(), 1) };
            if n == 1 {
                return valid_mode(mode).then_some(mode);
            }
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
    }
}

fn peer_already_closed(peer: RawFd) -> bool {
    let mut pfd = libc::pollfd { fd: peer, events: libc::POLLIN | libc::POLLHUP, revents: 0 };
    // SAFETY: zero-timeout check for premature peer hangup before opening HAL.
    let r = unsafe { libc::poll(&mut pfd, 1, 0) };
    r > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
}

fn wait_stop_ack(
    camera: &Camera,
    notify: &StreamNotify,
    stop: &OwnedFd,
    stopped: &AtomicBool,
    target_seq: u64,
    timeout_ms: i32,
) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1) as u64);
    while !stopped.load(Ordering::Acquire) {
        if camera.is_gone() {
            return false;
        }
        if notify.state_seq.load(Ordering::Acquire) >= target_seq && !camera.is_running() {
            return true;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let mut fds = [
            libc::pollfd { fd: notify.wake_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: bounded poll waiting for helper's Kind::State stop acknowledgement.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, rem.as_millis().clamp(1, i32::MAX as u128) as i32) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if r == 0 || fds[1].revents != 0 {
            break;
        }
        if fds[0].revents != 0 {
            drain_eventfd(notify.wake_fd.as_raw_fd());
        }
    }
    !camera.is_gone() && !camera.is_running() && notify.state_seq.load(Ordering::Acquire) >= target_seq
}

fn close_helper(helper: &mut Option<HelperSession>) {
    if let Some(h) = helper.take() {
        h.camera.listen(None);
        h.camera.close();
    }
}

fn stream_peer(
    peer: OwnedFd,
    incoming: &mut Incoming,
    stop: &OwnedFd,
    stopped: &AtomicBool,
    source: &SharedCamera,
    timeouts: ServerTimeouts,
    helper: &mut Option<HelperSession>,
) {
    set_send_buffer_size(peer.as_raw_fd(), PEER_SNDBUF_BYTES);
    // Read the 1-byte stream selector (5 = back, 7 = front).
    let Some(mode) = read_mode_byte(peer.as_raw_fd(), stop.as_raw_fd(), stopped) else {
        return;
    };

    if helper.as_ref().is_some_and(|h| h.camera.is_gone()) {
        logi!("ikernel: camera: previous helper exited; respawning");
        close_helper(helper);
    }
    if helper.is_none() {
        let Some(camera) = source.acquire() else {
            loge!("ikernel: camera: failed to start helper");
            return;
        };
        let cameras = camera.list(8, Duration::from_secs(3));
        if camera.is_gone() {
            loge!("ikernel: camera: helper exited before listing cameras");
            camera.close();
            return;
        }
        if cameras.is_empty() {
            loge!("ikernel: camera: helper pid {} listed 0 cameras; recycling helper", camera.pid());
            camera.close();
            return;
        }
        *helper = Some(HelperSession { camera, cameras });
    }
    let Some(session) = helper.as_ref() else {
        return;
    };
    // Drain any immediately-queued extended control packets (e.g. OP_SELECT_ROLE for Ultrawide/Telephoto or initial
    // AF/AE/Zoom overrides sent right after open("/dev/idroid-camera-stream")) before opening the HAL stream.
    let mut parser = ControlStreamParser::default();
    let mut initial_cmds = Vec::new();
    if !parser.read_batch(peer.as_raw_fd(), &mut initial_cmds) {
        return;
    }
    let mut selected = select_camera(mode, &session.cameras);
    let mut requested_size: Option<(u32, u32)> = None;
    let mut initial_controls = Vec::new();
    let mut initial_torch: Option<u32> = None;
    let mut initial_stills = 0u32;
    for cmd in initial_cmds {
        match cmd {
            GuestCommand::SelectRole(r) => {
                if let Some(sel) = select_camera_for_role(r, &session.cameras) {
                    if selected.is_some_and(|old| old.0 != sel.0) {
                        initial_controls.retain(|c| !matches!(c, CameraControl::ZoomRatio(_)));
                    }
                    selected = Some(sel);
                }
            }
            GuestCommand::SetSize(w, h) => requested_size = Some((w, h)),
            GuestCommand::Control(c) => initial_controls.push(c),
            GuestCommand::Torch(lvl) => initial_torch = Some(lvl),
            GuestCommand::Still => initial_stills = initial_stills.saturating_add(1),
        }
    }
    let Some((mut role, mut req_w, mut req_h, default_orientation)) = selected else {
        return;
    };
    if let Some((sw, sh)) = requested_size {
        // OP_SET_SIZE was validated, bounded and aligned by the parser.
        (req_w, req_h) = (sw, sh);
    }
    if peer_already_closed(peer.as_raw_fd()) {
        return;
    }

    let Ok(wake_fd) = new_eventfd() else {
        return;
    };
    let notify = Arc::new(StreamNotify {
        frame_ready: AtomicBool::new(false),
        still_ready: AtomicBool::new(false),
        stream_err: AtomicI32::new(0),
        state_seq: AtomicU64::new(0),
        wake_fd,
    });
    let notify_cb = notify.clone();
    session.camera.listen(Some(Arc::new(move |ev| {
        match ev {
            Event::Frame => notify_cb.frame_ready.store(true, Ordering::Release),
            Event::StillFrame(_) => notify_cb.still_ready.store(true, Ordering::Release),
            Event::State(code) => {
                if code != 0 {
                    notify_cb.stream_err.store(code, Ordering::Release);
                }
                notify_cb.state_seq.fetch_add(1, Ordering::AcqRel);
            }
        }
        signal_eventfd(notify_cb.wake_fd.as_raw_fd());
    })));
    let mut active_rotation = sensor_to_guest_rotation(default_orientation);
    let mut active_controls = ControlState::default();
    let still_req = select_still_size_for_role(role, &session.cameras);
    logi!(
        "ikernel: camera: mode {} -> starting role {} {}x{}@{} still={:?} (helper pid {})",
        mode,
        role,
        req_w,
        req_h,
        DEFAULT_FPS,
        still_req,
        session.camera.pid()
    );
    if let Err(e) = session.camera.start_with_still(role, req_w, req_h, DEFAULT_FPS, still_req) {
        loge!("ikernel: camera: start role {} failed (errno {}); recycling helper", role, e);
        close_helper(helper);
        return;
    }
    // As with a live lens switch, queue controls behind Start so they reach
    // the selected backend even if opening it required a teardown and retry.
    for ctrl in initial_controls {
        forward_control(&session.camera, &mut active_controls, ctrl, active_rotation);
    }
    // Send after Start on the ordered helper socket so the HAL patches the active
    // capture request instead of engaging an idle torch lock before opening the lens.
    if let Some(lvl) = initial_torch {
        let _ = session.camera.set_torch(role, lvl);
    }

    let mut frame = OcFrame::default();
    let mut still_frame = OcFrame::default();
    let mut tx = StreamTx::new();
    let mut last_preview_ts_ns = 0u64;
    let mut last_still_ts_ns = 0u64;
    let mut header_sent = false;
    let mut header_prev_dims = (0u32, 0u32);
    let mut header_still_dims = (0u32, 0u32);
    let mut stream_started = false;
    let mut negotiated_still: Option<(u32, u32)> = None;
    let mut recycle_helper = false;
    let mut expected_start_seq = 1u64;
    let mut deferred_stills = initial_stills;
    let mut fallback_still_pending = 0u32;
    let mut next_still_tag = 1u32;
    let mut pending_still_tags: VecDeque<u32> = VecDeque::new();
    let mut start_deadline = Instant::now() + Duration::from_millis(timeouts.start_ack_ms.max(1) as u64);
    let mut cmds = Vec::new();

    const MAX_PENDING_STILLS: usize = 16;
    let enqueue_still = |camera: &Camera,
                         role: u32,
                         negotiated: Option<(u32, u32)>,
                         header_prev: (u32, u32),
                         header_still: (u32, u32),
                         next_tag: &mut u32,
                         pending: &mut VecDeque<u32>,
                         fallback: &mut u32| {
        if negotiated.is_some() {
            let tag = *next_tag;
            *next_tag = tag.wrapping_add(1).max(1);
            if camera.request_still(role, 0, tag).is_ok() {
                if pending.len() >= MAX_PENDING_STILLS {
                    pending.pop_front();
                }
                pending.push_back(tag);
                return;
            }
        }
        // Explicit preview fallback when no dedicated still stream was negotiated (or request_still failed and
        // still header dimensions match preview).
        if negotiated.is_none() || header_still == header_prev {
            *fallback = fallback.saturating_add(1);
        }
    };

    while !stopped.load(Ordering::Acquire) {
        let mut poll_timeout_ms = if stream_started {
            -1
        } else {
            let rem = start_deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                loge!(
                    "ikernel: camera: role {} start timed out after {} ms (helper pid {} wedged); recycling helper",
                    role,
                    timeouts.start_ack_ms,
                    session.camera.pid()
                );
                recycle_helper = true;
                break;
            }
            rem.as_millis().clamp(1, i32::MAX as u128) as i32
        };
        if tx.is_busy() {
            if tx.timed_out(timeouts.write_stall_ms) {
                loge!(
                    "ikernel: camera: role {} peer write stalled for {} ms; closing stream",
                    role,
                    timeouts.write_stall_ms
                );
                break;
            }
            let tx_rem = tx.remaining_ms(timeouts.write_stall_ms).max(1);
            poll_timeout_ms = if poll_timeout_ms < 0 { tx_rem } else { poll_timeout_ms.min(tx_rem) };
        }
        let peer_events = libc::POLLIN | libc::POLLHUP | if tx.is_busy() { libc::POLLOUT } else { 0 };
        let mut fds = [
            libc::pollfd { fd: peer.as_raw_fd(), events: peer_events, revents: 0 },
            libc::pollfd { fd: incoming.listener.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: notify.wake_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd {
                fd: incoming.pending.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: blocks event-driven until frame arrival, socket drain, control command, camera switch, disconnect,
        // stop, or timeout.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, poll_timeout_ms) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if r == 0 {
            if !stream_started && Instant::now() >= start_deadline {
                loge!(
                    "ikernel: camera: role {} start timed out after {} ms (helper pid {} wedged); recycling helper",
                    role,
                    timeouts.start_ack_ms,
                    session.camera.pid()
                );
                recycle_helper = true;
                break;
            }
            if tx.timed_out(timeouts.write_stall_ms) {
                loge!(
                    "ikernel: camera: role {} peer write stalled for {} ms; closing stream",
                    role,
                    timeouts.write_stall_ms
                );
                break;
            }
            continue;
        }
        if fds[2].revents != 0 || stopped.load(Ordering::Acquire) {
            break;
        }
        if fds[4].revents != 0 && incoming.valid_replacement(fds[4].revents) {
            logi!("ikernel: camera: preempting role {} for incoming stream request", role);
            break;
        }
        if fds[1].revents & libc::POLLIN != 0 {
            incoming.accept();
        }
        if fds[0].revents != 0 {
            let mut peer_closed = (fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0;
            cmds.clear();
            if fds[0].revents & libc::POLLIN != 0 && !parser.read_batch(peer.as_raw_fd(), &mut cmds) {
                break;
            }
            for cmd in cmds.drain(..) {
                match cmd {
                    GuestCommand::Still => {
                        if stream_started {
                            enqueue_still(
                                &session.camera,
                                role,
                                negotiated_still,
                                header_prev_dims,
                                header_still_dims,
                                &mut next_still_tag,
                                &mut pending_still_tags,
                                &mut fallback_still_pending,
                            );
                        } else {
                            deferred_stills = deferred_stills.saturating_add(1).min(MAX_PENDING_STILLS as u32);
                        }
                    }
                    GuestCommand::Control(ctrl) => {
                        forward_control(&session.camera, &mut active_controls, ctrl, active_rotation);
                    }
                    GuestCommand::SetSize(sw, sh) => {
                        // Resolution changes only apply before the 16-byte wire header is committed.
                        if !header_sent {
                            requested_size = Some((sw, sh));
                            (req_w, req_h) = (sw, sh);
                        }
                    }
                    GuestCommand::Torch(lvl) => {
                        let _ = session.camera.set_torch(role, lvl);
                    }
                    GuestCommand::SelectRole(wanted_role) => {
                        if let Some((new_role, new_w, new_h, new_orient)) =
                            select_camera_for_role(wanted_role, &session.cameras)
                        {
                            if new_role != role {
                                let new_rot = sensor_to_guest_rotation(new_orient);
                                let (target_w, target_h) =
                                    if header_sent { (req_w, req_h) } else { requested_size.unwrap_or((new_w, new_h)) };
                                // The wire header stays fixed for this connection. The sensor selection does
                                // not. Capping a 4080x3060 lens at the previous lens's 4000x3000 can make
                                // Camera3 choose a preview-sized source, then enlarge it to the wire dimensions.
                                let target_still = select_still_size_for_role(new_role, &session.cameras);
                                logi!(
                                    "ikernel: camera: switching active role {} -> {} ({}x{}@{} still={:?})",
                                    role,
                                    new_role,
                                    target_w,
                                    target_h,
                                    DEFAULT_FPS,
                                    target_still
                                );
                                role = new_role;
                                req_w = target_w;
                                req_h = target_h;
                                active_rotation = new_rot;
                                active_controls.zoom_ratio = None;
                                stream_started = false;
                                negotiated_still = None;
                                pending_still_tags.clear();
                                // Each queued Start owns one reply, even when multiple selectors
                                // arrived before the first HAL open finished. An earlier reply
                                // must not release shutters with that lens's still dimensions.
                                expected_start_seq += 1;
                                start_deadline =
                                    Instant::now() + Duration::from_millis(timeouts.start_ack_ms.max(1) as u64);
                                if let Err(e) =
                                    session.camera.start_with_still(role, req_w, req_h, DEFAULT_FPS, target_still)
                                {
                                    loge!(
                                        "ikernel: camera: switch to role {} failed (errno {}); recycling helper",
                                        role,
                                        e
                                    );
                                    recycle_helper = true;
                                    peer_closed = true;
                                    break;
                                }
                                // Start stops the old lens and resets its controls before opening the new one.
                                replay_controls_for_role(&session.camera, &active_controls, active_rotation);
                            }
                        }
                    }
                }
            }
            if peer_closed {
                break;
            }
            if (fds[0].revents & libc::POLLOUT) != 0 && tx.is_busy() && tx.flush(peer.as_raw_fd()).is_err() {
                break;
            }
        }
        if fds[3].revents != 0 {
            drain_eventfd(notify.wake_fd.as_raw_fd());
        }
        let err = notify.stream_err.load(Ordering::Acquire);
        if err != 0 {
            loge!("ikernel: camera: role {} stream error (errno {}, helper pid {})", role, err, session.camera.pid());
            if err == libc::EPIPE {
                recycle_helper = true;
            }
            break;
        }
        if !stream_started
            && session.camera.is_running()
            && notify.state_seq.load(Ordering::Acquire) >= expected_start_seq
        {
            stream_started = true;
            let (aw, ah, afps) = session.camera.active_mode();
            negotiated_still = session.camera.still_mode();
            logi!(
                "ikernel: camera: role {} started ({}x{}@{}, still={:?}, helper pid {})",
                role,
                aw,
                ah,
                afps,
                negotiated_still,
                session.camera.pid()
            );
            while deferred_stills > 0 {
                deferred_stills -= 1;
                enqueue_still(
                    &session.camera,
                    role,
                    negotiated_still,
                    header_prev_dims,
                    header_still_dims,
                    &mut next_still_tag,
                    &mut pending_still_tags,
                    &mut fallback_still_pending,
                );
            }
        }
        // While a frame is still draining into `peer`, leave `notify.frame_ready` / `notify.still_ready` armed so
        // redundant preview frames coalesce in the ring (latest-frame-wins) and framing stays intact.
        if tx.is_busy() {
            continue;
        }
        // Deliver any completed dedicated still frame matched by request tag before preview frames.
        if stream_started && header_sent && notify.still_ready.swap(false, Ordering::AcqRel) {
            let needed_still_bytes = (session.camera.still_slot_bytes() as usize).max(OC_FRAME_BYTES_MAX as usize);
            if tx.raw.len() < needed_still_bytes {
                tx.raw.resize(needed_still_bytes, 0);
            }
            if session.camera.still_frame_for_role(role, &mut still_frame, &mut tx.raw).is_ok()
                && still_frame.status == 0
                && still_frame.bytes > 0
            {
                let tag = still_frame.still_tag();
                let matched = if let Some(pos) = pending_still_tags.iter().position(|&t| t == tag) {
                    pending_still_tags.remove(pos);
                    true
                } else {
                    false
                };
                if matched {
                    let ts_ns = monotonic_frame_ts(still_frame.timestamp_ns, &mut last_still_ts_ns);
                    if tx.send_frame(peer.as_raw_fd(), &still_frame, 1, ts_ns, header_still_dims).is_err() {
                        break;
                    }
                }
            }
            if tx.is_busy() {
                continue;
            }
        }
        if !notify.frame_ready.swap(false, Ordering::AcqRel) {
            continue;
        }
        if !stream_started {
            // Wait for Kind::State so negotiated still dimensions are known before emitting the 16-byte header.
            notify.frame_ready.store(true, Ordering::Release);
            continue;
        }
        if session.camera.frame_for_role(role, &mut frame, &mut tx.raw).is_err() {
            continue;
        }
        if frame.status != 0 || frame.bytes == 0 {
            continue;
        }
        if !header_sent {
            active_rotation = sensor_to_guest_rotation(frame.orientation);
            let (out_w, out_h) = rotated_dimensions(frame.width, frame.height, active_rotation);
            let (still_out_w, still_out_h) =
                negotiated_still.map_or((out_w, out_h), |(sw, sh)| rotated_dimensions(sw, sh, active_rotation));
            header_prev_dims = (out_w, out_h);
            header_still_dims = (still_out_w, still_out_h);
            let mut dims = [0u8; 16];
            dims[0..4].copy_from_slice(&out_w.to_le_bytes());
            dims[4..8].copy_from_slice(&out_h.to_le_bytes());
            dims[8..12].copy_from_slice(&still_out_w.to_le_bytes());
            dims[12..16].copy_from_slice(&still_out_h.to_le_bytes());
            // Send dimensions and first frame together, even if the first write is short.
            tx.prefix.extend_from_slice(&dims);
            header_sent = true;
            logi!(
                "ikernel: camera: role {} streaming {}x{} NV12 (sensor {}°, rotate {}° -> preview {}x{}, still {}x{})",
                role,
                frame.width,
                frame.height,
                frame.orientation,
                active_rotation,
                out_w,
                out_h,
                still_out_w,
                still_out_h
            );
        }
        let tag = if fallback_still_pending > 0 {
            fallback_still_pending -= 1;
            1u8
        } else {
            0u8
        };
        let ts_ns = monotonic_frame_ts(
            frame.timestamp_ns,
            if tag == 1 { &mut last_still_ts_ns } else { &mut last_preview_ts_ns },
        );
        let target_dims = if tag == 1 { header_still_dims } else { header_prev_dims };
        if tx.send_frame(peer.as_raw_fd(), &frame, tag, ts_ns, target_dims).is_err() {
            break;
        }
    }

    // Stop Android camera capture and wait for helper's stop acknowledgement before reusing or closing so
    // HAL/NDK releases the device cleanly before a Back <-> Front switch or return to One UI. If the helper
    // is wedged (timed out on start or stop) or gone, kill and reap it immediately so HAL sessions never leak.
    if recycle_helper || session.camera.is_gone() {
        close_helper(helper);
        return;
    }
    let before_stop = notify.state_seq.load(Ordering::Acquire);
    // Account for any in-flight Kind::Start reply (initial or dynamic SelectRole switch) so a delayed Start ack
    // is never mistaken for Stop and never leaks into the next connection.
    let target_seq = before_stop.max(expected_start_seq) + 1;
    let stop_ok = session.camera.stop().is_ok()
        && wait_stop_ack(&session.camera, &notify, stop, stopped, target_seq, timeouts.stop_ack_ms);
    let pid = session.camera.pid();
    session.camera.listen(None);
    if !stop_ok {
        loge!("ikernel: camera: helper pid {} did not acknowledge stop cleanly; killing and reaping", pid);
        close_helper(helper);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onecamera::proto::OC_ROLE_ULTRAWIDE;
    use std::os::fd::AsFd;
    use xh_core::fd::{poll_one, recv_with_fds};

    #[test]
    fn pack_nv12_strips_row_padding() {
        // 4x2 NV12 with stride 6 (Y: 2 rows of 6, UV: 1 row of 6).
        let mut src = vec![0u8; 6 * 2 + 6];
        src[0..4].copy_from_slice(&[1, 2, 3, 4]);
        src[6..10].copy_from_slice(&[5, 6, 7, 8]);
        src[12..16].copy_from_slice(&[9, 10, 11, 12]);
        let mut out = Vec::new();
        assert!(pack_nv12_packet(1, 0x1122_3344_5566_7788, 4, 2, 6, &src, &mut out));
        assert_eq!(out.len(), HEADER_LEN + 4 * 2 + 4);
        assert_eq!(out[0], 1);
        assert_eq!(u64::from_le_bytes(out[1..9].try_into().unwrap()), 0x1122_3344_5566_7788);
        assert_eq!(&out[9..], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn sensor_rotation_matches_android_mounts() {
        assert_eq!(sensor_to_guest_rotation(90), 0); // standard rear -> zero-copy
        assert_eq!(sensor_to_guest_rotation(270), 180); // standard front -> 180 deg
        assert_eq!(sensor_to_guest_rotation(180), 90);
        assert_eq!(sensor_to_guest_rotation(0), 270);
        assert_eq!(rotated_dimensions(1280, 720, 0), (1280, 720));
        assert_eq!(rotated_dimensions(1280, 720, 180), (1280, 720));
        assert_eq!(rotated_dimensions(1280, 720, 90), (720, 1280));
        assert_eq!(rotated_dimensions(1280, 720, 270), (720, 1280));
    }

    #[test]
    fn pack_nv12_rotated_180_preserves_uv_pairs() {
        // 4x2 NV12: Y rows [1,2,3,4], [5,6,7,8]; UV row [(10,20), (30,40)].
        let src = [1u8, 2, 3, 4, 5, 6, 7, 8, 10, 20, 30, 40];
        let mut out = Vec::new();
        assert!(pack_nv12_rotated(0, 99, (4, 2), 4, 180, &src, &mut out));
        assert_eq!(out[0], 0);
        assert_eq!(u64::from_le_bytes(out[1..9].try_into().unwrap()), 99);
        // Y reversed: [8,7,6,5], [4,3,2,1]; UV pairs reversed without swapping U/V: [(30,40), (10,20)].
        assert_eq!(&out[9..], &[8, 7, 6, 5, 4, 3, 2, 1, 30, 40, 10, 20]);
    }

    #[test]
    fn pack_nv12_rotated_90_and_270_swap_dims_and_preserve_uv_pairs() {
        // 4x2 NV12 -> rotated 90 or 270 gives 2x4 NV12 (UV is 1 pair x 2 rows = 4 bytes).
        let src = [1u8, 2, 3, 4, 5, 6, 7, 8, 10, 20, 30, 40];
        let mut out90 = Vec::new();
        assert!(pack_nv12_rotated(1, 7, (4, 2), 4, 90, &src, &mut out90));
        // 90 deg CW: dst(dx, dy) = src(dy, 1 - dx)
        // dy=0: [5, 1], dy=1: [6, 2], dy=2: [7, 3], dy=3: [8, 4]
        // UV: dcy=0 -> (10,20), dcy=1 -> (30,40)
        assert_eq!(&out90[9..], &[5, 1, 6, 2, 7, 3, 8, 4, 10, 20, 30, 40]);

        let mut out270 = Vec::new();
        assert!(pack_nv12_rotated(1, 7, (4, 2), 4, 270, &src, &mut out270));
        // 270 deg CW: dst(dx, dy) = src(3 - dy, dx)
        // dy=0: [4, 8], dy=1: [3, 7], dy=2: [2, 6], dy=3: [1, 5]
        // UV: dcy=0 -> (30,40), dcy=1 -> (10,20)
        assert_eq!(&out270[9..], &[4, 8, 3, 7, 2, 6, 1, 5, 30, 40, 10, 20]);
    }

    #[test]
    fn pack_nv12_parallel_strip_path_matches_expected_for_large_frame() {
        // 64x64 exercises the multi-threaded strip path (>= 32 rows) for both Y (64 rows) and UV (32 rows).
        let (w, h) = (64usize, 64usize);
        let mut src = vec![0u8; w * h * 3 / 2];
        for y in 0..h {
            for x in 0..w {
                src[y * w + x] = ((x + y * 3) & 0xff) as u8;
            }
        }
        for r in 0..h / 2 {
            for p in 0..w / 2 {
                let off = w * h + r * w + p * 2;
                src[off] = (r * 2 + p) as u8; // U
                src[off + 1] = (200u8).wrapping_sub((r + p) as u8); // V
            }
        }
        let mut out = Vec::new();
        assert!(pack_nv12_rotated(0, 1234, (w as u32, h as u32), w as u32, 180, &src, &mut out));
        assert_eq!(out.len(), HEADER_LEN + src.len());
        // Check corners of Y and UV after 180 deg rotation.
        assert_eq!(out[HEADER_LEN], src[(h - 1) * w + (w - 1)]);
        assert_eq!(out[HEADER_LEN + w * h - 1], src[0]);
        let uv_dst = &out[HEADER_LEN + w * h..];
        let last_uv = w * h + (h / 2 - 1) * w + (w / 2 - 1) * 2;
        assert_eq!(&uv_dst[0..2], &src[last_uv..last_uv + 2]);
        assert_eq!(&uv_dst[w * (h / 2) - 2..w * (h / 2)], &src[w * h..w * h + 2]);
    }

    #[test]
    fn select_camera_falls_back_by_facing_and_handles_zero_max_size() {
        let uw_only = [OcCamera {
            role: OC_ROLE_ULTRAWIDE,
            facing: OC_FACING_BACK as u32,
            orientation: 90,
            max_width: 1920,
            max_height: 1080,
            ..Default::default()
        }];
        assert_eq!(select_camera(MODE_BACK, &uw_only), Some((OC_ROLE_ULTRAWIDE, 1920, 1080, 90)));

        let front_zero =
            [OcCamera { role: OC_ROLE_FRONT, facing: OC_FACING_FRONT as u32, orientation: 270, ..Default::default() }];
        assert_eq!(select_camera(MODE_FRONT, &front_zero), Some((OC_ROLE_FRONT, 1920, 1080, 270)));

        assert_eq!(select_camera(99, &uw_only), None);
    }

    #[test]
    fn stream_tx_streams_zero_copy_and_drains_partial_writes() {
        use std::io::Read;
        let (tx_fd, mut rx_fd) = std::os::unix::net::UnixStream::pair().unwrap();
        set_send_buffer_size(tx_fd.as_raw_fd(), 64 * 1024);

        let mut tx = StreamTx::new();
        let mut hdr = [0u8; HEADER_LEN];
        hdr[0] = 1;
        hdr[1..HEADER_LEN].copy_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        let payload = [10u8, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120];
        let mut frame = OcFrame { width: 4, height: 2, stride: 4, bytes: 12, orientation: 90, ..Default::default() };
        tx.raw[..payload.len()].copy_from_slice(&payload);
        let timestamp = 0x0102_0304_0506_0708;
        tx.send_frame(tx_fd.as_raw_fd(), &frame, 1, timestamp, (4, 2)).unwrap();
        assert!(!tx.is_busy(), "small frame must finish without buffering");

        // A full preview is bigger than the default socket buffer. Only the
        // header and cursor are needed to continue from the original storage.
        let big_len = tx.raw.len();
        tx.raw.fill(0x5a);
        frame.width = OC_MAX_WIDTH;
        frame.stride = OC_MAX_WIDTH;
        frame.height = OC_MAX_HEIGHT;
        frame.bytes = big_len as u32;
        tx.send_frame(tx_fd.as_raw_fd(), &frame, 1, timestamp, (OC_MAX_WIDTH, OC_MAX_HEIGHT)).unwrap();
        assert!(tx.is_busy());
        assert!(tx.packet.is_empty());
        assert_eq!(tx.prefix.len(), HEADER_LEN);

        let reader = std::thread::spawn(move || {
            let mut first = vec![0u8; HEADER_LEN + payload.len()];
            rx_fd.read_exact(&mut first).unwrap();
            let mut second = vec![0u8; HEADER_LEN + big_len];
            rx_fd.read_exact(&mut second).unwrap();
            (first, second)
        });

        while tx.is_busy() {
            let mut pfd = libc::pollfd { fd: tx_fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
            // SAFETY: one writable pollfd referring to the live sender.
            assert!(unsafe { libc::poll(&mut pfd, 1, 2_000) } > 0);
            tx.flush(tx_fd.as_raw_fd()).unwrap();
        }
        drop(tx_fd);
        let (first, second) = reader.join().unwrap();
        assert_eq!(first[0], 1);
        assert_eq!(u64::from_le_bytes(first[1..9].try_into().unwrap()), 0x0102_0304_0506_0708);
        assert_eq!(&first[9..], &payload);
        assert_eq!(&second[..9], &hdr);
        assert!(second[9..].iter().all(|&b| b == 0x5a));
    }

    #[test]
    fn monotonic_frame_ts_never_regresses_or_returns_zero() {
        let mut last = 0u64;
        let t0 = monotonic_frame_ts(0, &mut last);
        assert!(t0 > 0);
        let t1 = monotonic_frame_ts(100, &mut last);
        assert!(t1 > t0, "regression below last timestamp must clamp forward");
        let t2 = monotonic_frame_ts(t1, &mut last);
        assert_eq!(t2, t1 + 1, "duplicate timestamp must increment by 1 ns");
        let t3 = monotonic_frame_ts(t2 + 33_333_333, &mut last);
        assert_eq!(t3, t2 + 33_333_333);
    }

    fn spawn_inproc_helper(
        hang_on_start: bool,
        spawns: Arc<AtomicU64>,
        live: Arc<AtomicU64>,
        joins: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>>,
    ) -> Option<Camera> {
        spawn_inproc_helper_opts(hang_on_start, |_| true, spawns, live, joins, None, None)
    }

    type ControlLog = Arc<Mutex<Vec<(u32, CameraControl)>>>;
    type TorchLog = Arc<Mutex<Vec<(u32, u32)>>>;

    fn spawn_inproc_helper_with_log(
        hang_on_start: bool,
        spawns: Arc<AtomicU64>,
        live: Arc<AtomicU64>,
        joins: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>>,
        controls_log: Option<ControlLog>,
        torch_log: Option<TorchLog>,
    ) -> Option<Camera> {
        spawn_inproc_helper_opts(hang_on_start, |_| true, spawns, live, joins, controls_log, torch_log)
    }

    fn spawn_inproc_helper_opts(
        hang_on_start: bool,
        allow_still: fn(u32) -> bool,
        spawns: Arc<AtomicU64>,
        live: Arc<AtomicU64>,
        joins: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>>,
        controls_log: Option<ControlLog>,
        torch_log: Option<TorchLog>,
    ) -> Option<Camera> {
        use onecamera::core::Core;
        use onecamera::msg::{self, Kind, Msg};
        use onecamera::pod::Pod;
        use onecamera::proto::{Role, OC_MAX_CAMERAS};
        use onecamera::ring::CAM_RING_VERSION;

        let (ours, theirs) = xh_core::fd::socket_pair(libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC).ok()?;
        let camera = Camera::from_socket(ours, 0)?;
        spawns.fetch_add(1, Ordering::AcqRel);
        live.fetch_add(1, Ordering::AcqRel);
        let live_t = live.clone();
        let handle = std::thread::spawn(move || {
            let fd = theirs.as_raw_fd();
            let on_frame = Box::new(move |seq: u64| {
                // SAFETY: `theirs` stays alive until this helper thread returns after Core::stop().
                let ch = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
                let _ = msg::send(ch, &Msg { seq, ..Msg::new(Kind::Frame) }, &[], None);
            });
            let mut core = Core::new(Some("test"), Some(on_frame), None).expect("test core");
            core.set_on_still(Some(Box::new(move |seq: u64, tag: u32| {
                // SAFETY: `theirs` stays alive until this helper thread returns after Core::stop().
                let ch = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
                let _ = msg::send(ch, &Msg { a: tag, seq, ..Msg::new(Kind::StillFrame) }, &[], None);
            })));
            core.list().expect("test list");
            let ring = core.ring_fd().expect("ring fd");
            msg::send(theirs.as_fd(), &Msg { a: CAM_RING_VERSION, ..Msg::new(Kind::Hello) }, &[], Some(ring.as_fd()))
                .expect("hello");
            drop(ring);
            let list: Vec<OcCamera> = core
                .cameras()
                .iter()
                .filter(|c| c.role != Role::Other && c.role != Role::None)
                .take(OC_MAX_CAMERAS as usize)
                .map(|c| c.to_wire())
                .collect();
            let payload: Vec<u8> = list.iter().flat_map(|c| c.as_bytes().to_vec()).collect();
            msg::send(theirs.as_fd(), &Msg { a: list.len() as u32, ..Msg::new(Kind::Cameras) }, &payload, None)
                .expect("cameras");

            while poll_one(theirs.as_fd(), libc::POLLIN, -1, false).is_ok() {
                let mut m = Msg::default();
                let Ok(packet) = recv_with_fds(theirs.as_fd(), m.as_bytes_mut(), 0, libc::MSG_DONTWAIT) else {
                    break;
                };
                if packet.length == 0 {
                    break;
                }
                match Kind::from_wire(m.kind) {
                    Some(Kind::Start) => {
                        if hang_on_start {
                            // Simulate a helper wedged inside HalBackend::open until its socket closes.
                            while let Ok(events) = poll_one(theirs.as_fd(), libc::POLLIN, -1, false) {
                                if (events & (libc::POLLHUP | libc::POLLERR)) != 0 {
                                    break;
                                }
                                let mut drain = [0u8; 64];
                                let Ok(packet) = recv_with_fds(theirs.as_fd(), &mut drain, 0, libc::MSG_DONTWAIT)
                                else {
                                    break;
                                };
                                if packet.length == 0 {
                                    break;
                                }
                            }
                            break;
                        }
                        let still = if allow_still(m.a) {
                            // Each physical lens negotiates against the full still lane.
                            // A 4000x3000 header from the previous lens must not constrain it.
                            assert_eq!(msg::unpack_dims(m.status), Some((CAM_STILL_MAX_WIDTH, CAM_STILL_MAX_HEIGHT)));
                            msg::unpack_dims(m.status).map(|(w, h)| (w as i32, h as i32))
                        } else {
                            None
                        };
                        let rc = match core.by_role(m.a) {
                            Some(i) => core.start_with_still(i, m.b as i32, m.c as i32, m.d as i32, still),
                            None => Err(libc::ENODEV),
                        };
                        let still_packed = core.still_size().map_or(0, |(w, h)| msg::pack_dims(w as u32, h as u32));
                        let st = Msg {
                            status: rc.err().unwrap_or(0) as u32,
                            a: u32::from(core.running()),
                            b: core.width() as u32,
                            c: core.height() as u32,
                            d: core.fps() as u32,
                            seq: u64::from(still_packed),
                            ..Msg::new(Kind::State)
                        };
                        let _ = msg::send(theirs.as_fd(), &st, &[], None);
                    }
                    Some(Kind::Stop) => {
                        core.stop();
                        let st = Msg { status: 0, a: 0, ..Msg::new(Kind::State) };
                        let _ = msg::send(theirs.as_fd(), &st, &[], None);
                    }
                    Some(Kind::Control) => {
                        if let Some(ctrl) = onecamera::msg::CameraControl::from_msg(&m) {
                            let _ = core.set_control(ctrl);
                            if let Some(ref log) = controls_log {
                                log.lock().unwrap().push((core.camera().map_or(0, |c| c.role as u32), ctrl));
                            }
                        }
                    }
                    Some(Kind::Torch) => {
                        if let Some(ref log) = torch_log {
                            log.lock().unwrap().push((m.a, m.b));
                        }
                    }
                    Some(Kind::Still) => {
                        let _ = core.request_still(m.b as i32, m.c);
                    }
                    _ => {}
                }
            }
            core.stop();
            drop(theirs);
            live_t.fetch_sub(1, Ordering::AcqRel);
        });
        joins.lock().unwrap().push(handle);
        Some(camera)
    }

    fn connect_unix_client(path: &str) -> std::os::unix::net::UnixStream {
        let s = std::os::unix::net::UnixStream::connect(path).expect("connect camera.sock");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        s
    }

    #[test]
    fn camera_server_handshake_streams_and_reuses_single_helper_across_back_and_front_switch() {
        use std::io::{Read, Write};

        let sock_path = format!("/tmp/oneios-cam-link-test-{}-reuse.sock", std::process::id());
        let spawns = Arc::new(AtomicU64::new(0));
        let live = Arc::new(AtomicU64::new(0));
        let joins = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (spawns_f, live_f, joins_f) = (spawns.clone(), live.clone(), joins.clone());

        let mut server = CameraServer::start_with_factory(
            sock_path.clone(),
            Box::new(move || spawn_inproc_helper(false, spawns_f.clone(), live_f.clone(), joins_f.clone())),
            ServerTimeouts::default(),
        )
        .expect("start CameraServer");

        // 1. Back camera (mode 5): 16-byte header advertises 1920x1080 preview AND full 4000x3000 still dimensions.
        let mut back = connect_unix_client(&sock_path);
        back.write_all(&[MODE_BACK]).unwrap();
        let mut hdr = [0u8; 16];
        back.read_exact(&mut hdr).unwrap();
        let pw = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let ph = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let sw = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let sh = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
        assert_eq!((pw, ph, sw, sh), (1920, 1080, 4000, 3000));

        let read_tagged_frame =
            |stream: &mut std::os::unix::net::UnixStream, pw: u32, ph: u32, sw: u32, sh: u32| -> (u8, u64, Vec<u8>) {
                let mut frame_hdr = [0u8; HEADER_LEN];
                stream.read_exact(&mut frame_hdr).unwrap();
                let tag = frame_hdr[0];
                let ts = u64::from_le_bytes(frame_hdr[1..HEADER_LEN].try_into().unwrap());
                let (fw, fh) = if tag == 1 { (sw, sh) } else { (pw, ph) };
                let mut payload = vec![0u8; (fw as usize) * (fh as usize) * 3 / 2];
                stream.read_exact(&mut payload).unwrap();
                (tag, ts, payload)
            };

        let (tag, ts, preview_payload) = read_tagged_frame(&mut back, pw, ph, sw, sh);
        assert_eq!(tag, 0); // preview tag
        assert_ne!(ts, 0);
        assert_eq!(preview_payload.len(), 1920 * 1080 * 3 / 2);

        back.write_all(&[1u8]).unwrap();
        let mut saw_still = false;
        for _ in 0..12 {
            let (tag, ts, payload) = read_tagged_frame(&mut back, pw, ph, sw, sh);
            if tag == 1 {
                assert_ne!(ts, 0);
                assert_eq!(payload.len(), 4000 * 3000 * 3 / 2, "still must carry negotiated 4000x3000 payload");
                let marker = payload[..4000].iter().position(|&v| v == 255);
                assert!(marker.is_some(), "still payload must be valid 4000x3000 NV12 test picture");
                saw_still = true;
                break;
            }
        }
        assert!(saw_still, "expected still frame with tag 1 and 4000x3000 payload after shutter byte");
        assert_eq!(spawns.load(Ordering::Acquire), 1);

        // An abandoned or invalid open must not interrupt an active rear preview.
        let mut invalid = connect_unix_client(&sock_path);
        invalid.write_all(&[0xff]).unwrap();
        match invalid.read(&mut [0]) {
            Ok(n) => assert_eq!(n, 0),
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::ConnectionReset),
        }
        assert_eq!(read_tagged_frame(&mut back, pw, ph, sw, sh).0, 0);

        // 2. Front camera (mode 7) connects while back is still open: preempts back and REUSES the same helper.
        let mut front = connect_unix_client(&sock_path);
        front.write_all(&[MODE_FRONT]).unwrap();
        front.read_exact(&mut hdr).unwrap();
        let fw = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let fh = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let fsw = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let fsh = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
        assert_eq!((fw, fh, fsw, fsh), (1920, 1080, 4000, 3000));
        let (ftag, _, _) = read_tagged_frame(&mut front, fw, fh, fsw, fsh);
        assert_eq!(ftag, 0);
        assert_eq!(spawns.load(Ordering::Acquire), 1, "Back <-> Front switch must reuse single persistent helper");

        // 3. Switch from the 180-degree front preview back to the rear on the same helper.
        let mut rear = connect_unix_client(&sock_path);
        rear.write_all(&[MODE_BACK]).unwrap();
        rear.read_exact(&mut hdr).unwrap();
        assert_eq!(read_tagged_frame(&mut rear, pw, ph, sw, sh).0, 0);
        assert_eq!(spawns.load(Ordering::Acquire), 1);
        drop(rear);
        drop(back);
        drop(front);
        server.stop();
        for h in joins.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        assert_eq!(live.load(Ordering::Acquire), 0, "zero leaked helpers after CameraServer::stop()");
    }

    #[test]
    fn camera_server_kills_wedged_helper_on_start_timeout_and_recovers_on_next_open() {
        use std::io::{Read, Write};

        let sock_path = format!("/tmp/oneios-cam-link-test-{}-wedge.sock", std::process::id());
        let spawns = Arc::new(AtomicU64::new(0));
        let live = Arc::new(AtomicU64::new(0));
        let joins = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (spawns_f, live_f, joins_f) = (spawns.clone(), live.clone(), joins.clone());

        let mut server = CameraServer::start_with_factory(
            sock_path.clone(),
            Box::new(move || {
                // First helper wedges on Kind::Start (reproducing Boot #15 pid 929); second helper works normally.
                let is_first = spawns_f.load(Ordering::Acquire) == 0;
                spawn_inproc_helper(is_first, spawns_f.clone(), live_f.clone(), joins_f.clone())
            }),
            ServerTimeouts { start_ack_ms: 150, stop_ack_ms: 150, write_stall_ms: WRITE_STALL_TIMEOUT_MS },
        )
        .expect("start CameraServer");

        // First client hits wedged helper -> server times out start, closes/kills wedged helper, closes peer.
        let mut first = connect_unix_client(&sock_path);
        first.write_all(&[MODE_BACK]).unwrap();
        let mut hdr = [0u8; 16];
        assert!(first.read_exact(&mut hdr).is_err(), "wedged helper must fail cleanly after start timeout");
        drop(first);

        // Second client immediately spawns a fresh helper and streams frames cleanly.
        let mut second = connect_unix_client(&sock_path);
        second.write_all(&[MODE_BACK]).unwrap();
        second.read_exact(&mut hdr).unwrap();
        let pw = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let ph = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        assert_eq!((pw, ph), (1920, 1080));
        let mut pkt = vec![0u8; HEADER_LEN + (pw as usize) * (ph as usize) * 3 / 2];
        second.read_exact(&mut pkt).unwrap();
        assert_eq!(pkt[0], 0);
        assert_eq!(spawns.load(Ordering::Acquire), 2, "wedged helper must be replaced by a fresh one");

        drop(second);
        server.stop();
        for h in joins.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        assert_eq!(live.load(Ordering::Acquire), 0, "zero leaked helpers after wedged recovery + stop");
    }

    #[test]
    fn camera_server_reopens_cleanly_after_stop_and_recycles_empty_list_helper() {
        use onecamera::msg::{self, Kind, Msg};
        use onecamera::ring::CAM_RING_VERSION;
        use std::io::{Read, Write};

        let sock_path = format!("/tmp/oneios-cam-link-test-{}-reopen.sock", std::process::id());
        let spawns = Arc::new(AtomicU64::new(0));
        let live = Arc::new(AtomicU64::new(0));
        let joins = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (spawns_f, live_f, joins_f) = (spawns.clone(), live.clone(), joins.clone());

        let mut server = CameraServer::start_with_factory(
            sock_path.clone(),
            Box::new(move || {
                // First helper lists 0 cameras (must be recycled); second helper serves Back -> Stop -> Front -> Back.
                if spawns_f.load(Ordering::Acquire) == 0 {
                    let (ours, theirs) = xh_core::fd::socket_pair(libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC).ok()?;
                    let camera = Camera::from_socket(ours, 0)?;
                    spawns_f.fetch_add(1, Ordering::AcqRel);
                    live_f.fetch_add(1, Ordering::AcqRel);
                    let live_t = live_f.clone();
                    let handle = std::thread::spawn(move || {
                        let ring = onecamera::ring::RingWriter::create(4, OC_FRAME_BYTES_MAX).unwrap();
                        let rfd = ring.fd().try_clone_to_owned().unwrap();
                        let _ = msg::send(
                            theirs.as_fd(),
                            &Msg { a: CAM_RING_VERSION, ..Msg::new(Kind::Hello) },
                            &[],
                            Some(rfd.as_fd()),
                        );
                        let _ = msg::send(theirs.as_fd(), &Msg { a: 0, ..Msg::new(Kind::Cameras) }, &[], None);
                        let mut buf = [0u8; 32];
                        let _ = msg::recv(theirs.as_fd(), &mut buf);
                        drop(theirs);
                        live_t.fetch_sub(1, Ordering::AcqRel);
                    });
                    joins_f.lock().unwrap().push(handle);
                    return Some(camera);
                }
                spawn_inproc_helper(false, spawns_f.clone(), live_f.clone(), joins_f.clone())
            }),
            ServerTimeouts::default(),
        )
        .expect("start CameraServer");

        // Attempt 1 hits 0-camera helper -> closed cleanly and helper recycled.
        let mut empty_client = connect_unix_client(&sock_path);
        empty_client.write_all(&[MODE_BACK]).unwrap();
        let mut hdr = [0u8; 16];
        assert!(empty_client.read_exact(&mut hdr).is_err());
        drop(empty_client);

        // Attempt 2..4: Back -> clean Stop -> Front -> clean Stop -> Back, all reusing the second helper.
        for mode in [MODE_BACK, MODE_FRONT, MODE_BACK] {
            let mut client = connect_unix_client(&sock_path);
            client.write_all(&[mode]).unwrap();
            client.read_exact(&mut hdr).unwrap();
            let w = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let h = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
            assert_eq!((w, h), (1920, 1080));
            let mut pkt = vec![0u8; HEADER_LEN + (w as usize) * (h as usize) * 3 / 2];
            client.read_exact(&mut pkt).unwrap();
            assert_eq!(pkt[0], 0);
            drop(client);
        }
        assert_eq!(
            spawns.load(Ordering::Acquire),
            2,
            "empty helper recycled once; persistent helper reused across reopen"
        );

        server.stop();
        for h in joins.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        assert_eq!(live.load(Ordering::Acquire), 0);
    }

    fn push_ext(buf: &mut Vec<u8>, op: u8, payload: &[u8]) {
        buf.push(op);
        buf.push(payload.len() as u8);
        buf.extend_from_slice(payload);
    }

    #[test]
    fn control_stream_parser_handles_legacy_extended_fragmented() {
        let mut stream = Vec::new();
        stream.push(1u8); // legacy still
        push_ext(&mut stream, OP_SELECT_ROLE, &[OC_ROLE_ULTRAWIDE as u8]);
        push_ext(&mut stream, OP_AF_MODE, &[1]);
        push_ext(&mut stream, OP_AF_TRIGGER, &[1]);
        let mut reg = Vec::new();
        for v in [4000i32, 2000, 6000, 4000, 1000] {
            reg.extend_from_slice(&v.to_le_bytes());
        }
        push_ext(&mut stream, OP_AF_REGION, &reg);
        push_ext(&mut stream, OP_FOCUS_DISTANCE, &2.5f32.to_le_bytes());
        push_ext(&mut stream, OP_FOCUS_POSITION, &0.6f32.to_le_bytes());
        assert!(decode_extended_command(OP_FOCUS_POSITION, &f32::NAN.to_le_bytes()).is_none());
        assert!(decode_extended_command(OP_FOCUS_POSITION, &1.25f32.to_le_bytes()).is_none());
        push_ext(&mut stream, OP_AE_MODE, &[1]);
        push_ext(&mut stream, OP_AE_LOCK, &[1]);
        push_ext(&mut stream, OP_AE_BIAS, &(-1250i32).to_le_bytes());
        push_ext(&mut stream, OP_AE_REGION, &reg);
        push_ext(&mut stream, OP_ISO, &800i32.to_le_bytes());
        push_ext(&mut stream, OP_EXPOSURE_DURATION, &16_666_666i64.to_le_bytes());
        push_ext(&mut stream, OP_ZOOM, &3250u32.to_le_bytes());
        push_ext(&mut stream, OP_FLASH_MODE, &[2]);
        push_ext(&mut stream, OP_TORCH_LEVEL, &750u32.to_le_bytes());
        push_ext(&mut stream, OP_RESET_CONTROLS, &[]);
        stream.push(1u8); // trailing legacy still

        let region = MeteringRegion { x0: 4000, y0: 2000, x1: 6000, y1: 4000, weight: 1000 };
        let expected = vec![
            GuestCommand::Still,
            GuestCommand::SelectRole(OC_ROLE_ULTRAWIDE),
            GuestCommand::Control(CameraControl::AfMode(1)),
            GuestCommand::Control(CameraControl::AfTrigger(1)),
            GuestCommand::Control(CameraControl::AfRegion(region)),
            GuestCommand::Control(CameraControl::FocusDistance(2.5)),
            GuestCommand::Control(CameraControl::FocusPosition(0.6)),
            GuestCommand::Control(CameraControl::AeMode(1)),
            GuestCommand::Control(CameraControl::AeLock(true)),
            GuestCommand::Control(CameraControl::AeBiasMilliEv(-1250)),
            GuestCommand::Control(CameraControl::AeRegion(region)),
            GuestCommand::Control(CameraControl::Iso(800)),
            GuestCommand::Control(CameraControl::ExposureDurationNs(16_666_666)),
            GuestCommand::Control(CameraControl::ZoomRatio(3.25)),
            GuestCommand::Control(CameraControl::FlashMode(2)),
            GuestCommand::Torch(750),
            GuestCommand::Control(CameraControl::Reset),
            GuestCommand::Still,
        ];

        // Coalesced delivery.
        let mut p1 = ControlStreamParser::default();
        let mut out1 = Vec::new();
        p1.feed(&stream, &mut out1).unwrap();
        assert_eq!(out1, expected);

        // Byte-by-byte fragmented delivery.
        let mut p2 = ControlStreamParser::default();
        let mut out2 = Vec::new();
        for &b in &stream {
            p2.feed(&[b], &mut out2).unwrap();
        }
        assert_eq!(out2, expected);
    }

    #[test]
    fn malformed_controls_end_batch_without_interpreting_payload_as_shutters() {
        use std::io::Write;
        for len in [0, 2, 65, 255] {
            let (mut tx, rx) = std::os::unix::net::UnixStream::pair().unwrap();
            tx.write_all(&[OP_AF_MODE, len, 1, 1, 1]).unwrap();
            let mut cmds = Vec::new();
            assert!(!ControlStreamParser::default().read_batch(rx.as_raw_fd(), &mut cmds));
            assert!(cmds.is_empty());
        }
    }

    #[test]
    fn camera_server_stops_under_continuous_commands() {
        use std::io::{Read, Write};
        let path = format!("/tmp/oneios-cam-link-test-{}-flood.sock", std::process::id());
        let joins = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handles = joins.clone();
        let mut server = CameraServer::start_with_factory(
            path.clone(),
            Box::new(move || spawn_inproc_helper(false, Arc::default(), Arc::default(), handles.clone())),
            ServerTimeouts::default(),
        )
        .unwrap();
        let mut client = connect_unix_client(&path);
        client.write_all(&[MODE_BACK]).unwrap();
        client.read_exact(&mut [0; 16]).unwrap();
        let mut reader = client.try_clone().unwrap();
        let drain = std::thread::spawn(move || std::io::copy(&mut reader, &mut std::io::sink()));
        let (ready, started) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let batch = [CMD_STILL; 4096];
            client.write_all(&batch).unwrap();
            ready.send(()).unwrap();
            while client.write_all(&batch).is_ok() {}
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let start = Instant::now();
        server.stop();
        assert!(start.elapsed() < Duration::from_secs(1));
        writer.join().unwrap();
        let _ = drain.join().unwrap();
        for h in joins.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
    }

    #[test]
    fn select_camera_supports_multi_lens_and_fallbacks() {
        let cam = |role, facing, orient| OcCamera {
            role,
            facing: facing as u32,
            orientation: orient,
            max_width: 1920,
            max_height: 1080,
            ..Default::default()
        };
        let full = [
            cam(OC_ROLE_WIDE, OC_FACING_BACK, 90),
            cam(OC_ROLE_FRONT, OC_FACING_FRONT, 270),
            cam(OC_ROLE_ULTRAWIDE, OC_FACING_BACK, 90),
            cam(OC_ROLE_TELE3, OC_FACING_BACK, 90),
            cam(OC_ROLE_TELE5, OC_FACING_BACK, 90),
        ];
        assert_eq!(select_camera(MODE_BACK, &full).unwrap().0, OC_ROLE_WIDE);
        assert_eq!(select_camera(MODE_FRONT, &full).unwrap().0, OC_ROLE_FRONT);
        assert_eq!(select_camera(MODE_ULTRAWIDE, &full).unwrap().0, OC_ROLE_ULTRAWIDE);
        assert_eq!(select_camera(MODE_TELE3, &full).unwrap().0, OC_ROLE_TELE3);
        assert_eq!(select_camera(MODE_TELE5, &full).unwrap().0, OC_ROLE_TELE5);

        // Phone without ultrawide/telephoto falls back to Wide for secondary rear roles.
        let dual = [cam(OC_ROLE_WIDE, OC_FACING_BACK, 90), cam(OC_ROLE_FRONT, OC_FACING_FRONT, 270)];
        assert_eq!(select_camera(MODE_ULTRAWIDE, &dual).unwrap().0, OC_ROLE_WIDE);
        assert_eq!(select_camera(MODE_TELE3, &dual).unwrap().0, OC_ROLE_WIDE);
        assert_eq!(select_camera(MODE_TELE5, &dual).unwrap().0, OC_ROLE_WIDE);

        // Phone with Tele3 but no Tele5 falls back Tele5 -> Tele3.
        let with_tele3 = [cam(OC_ROLE_WIDE, OC_FACING_BACK, 90), cam(OC_ROLE_TELE3, OC_FACING_BACK, 90)];
        assert_eq!(select_camera_for_role(OC_ROLE_TELE5, &with_tele3).unwrap().0, OC_ROLE_TELE3);
    }

    #[test]
    fn camera_server_forwards_extended_controls_and_multi_lens_switches() {
        use std::io::{Read, Write};

        let sock_path = format!("/tmp/oneios-cam-link-test-{}-controls.sock", std::process::id());
        let spawns = Arc::new(AtomicU64::new(0));
        let live = Arc::new(AtomicU64::new(0));
        let joins = Arc::new(std::sync::Mutex::new(Vec::new()));
        let controls_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let torch_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (spawns_f, live_f, joins_f, ctrl_f, torch_f) =
            (spawns.clone(), live.clone(), joins.clone(), controls_log.clone(), torch_log.clone());

        let mut server = CameraServer::start_with_factory(
            sock_path.clone(),
            Box::new(move || {
                spawn_inproc_helper_with_log(
                    false,
                    spawns_f.clone(),
                    live_f.clone(),
                    joins_f.clone(),
                    Some(ctrl_f.clone()),
                    Some(torch_f.clone()),
                )
            }),
            ServerTimeouts::default(),
        )
        .expect("start CameraServer");

        let mut client = connect_unix_client(&sock_path);
        // Warming the flashlight enumerates cameras without opening a lens. Camera must
        // reuse this helper and its capture listener must receive only stream events.
        let flashlight = server.helper.acquire().unwrap();
        assert!(!flashlight.list(8, Duration::from_secs(2)).is_empty());
        assert!(!flashlight.is_running());
        flashlight.set_torch(0, 750).unwrap();
        flashlight.set_torch(0, 0).unwrap();
        // Send MODE_BACK followed immediately by OP_SELECT_ROLE(ULTRAWIDE) + initial controls + torch.
        let mut init = vec![MODE_BACK];
        push_ext(&mut init, OP_ZOOM, &1500u32.to_le_bytes());
        push_ext(&mut init, OP_SELECT_ROLE, &[OC_ROLE_ULTRAWIDE as u8]);
        push_ext(&mut init, OP_ZOOM, &2000u32.to_le_bytes());
        push_ext(&mut init, OP_ZOOM, &2000u32.to_le_bytes());
        push_ext(&mut init, OP_AF_MODE, &[1]);
        push_ext(&mut init, OP_TORCH_LEVEL, &500u32.to_le_bytes());
        client.write_all(&init).unwrap();

        let mut hdr = [0u8; 16];
        client.read_exact(&mut hdr).unwrap();
        let w = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let h = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let sw = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let sh = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
        assert_eq!((w, h, sw, sh), (1920, 1080, 4000, 3000));
        let mut fh = [0u8; HEADER_LEN];
        client.read_exact(&mut fh).unwrap();
        assert_eq!(fh[0], 0);
        let mut prev_payload = vec![0u8; (w as usize) * (h as usize) * 3 / 2];
        client.read_exact(&mut prev_payload).unwrap();

        // Live multi-lens switch to Tele3 + manual ISO + flash + reset + legacy still shutter.
        let mut live_cmds = Vec::new();
        push_ext(&mut live_cmds, OP_ZOOM, &2000u32.to_le_bytes());
        push_ext(&mut live_cmds, OP_SELECT_ROLE, &[OC_ROLE_TELE3 as u8]);
        push_ext(&mut live_cmds, OP_ZOOM, &2000u32.to_le_bytes());
        push_ext(&mut live_cmds, OP_AF_TRIGGER, &[1]);
        push_ext(&mut live_cmds, OP_AF_TRIGGER, &[1]);
        push_ext(&mut live_cmds, OP_ISO, &400i32.to_le_bytes());
        push_ext(&mut live_cmds, OP_FLASH_MODE, &[2]);
        push_ext(&mut live_cmds, OP_RESET_CONTROLS, &[]);
        live_cmds.push(1u8);
        client.write_all(&live_cmds).unwrap();

        let mut saw_still = false;
        for _ in 0..16 {
            client.read_exact(&mut fh).unwrap();
            let (fw, fht) = if fh[0] == 1 { (sw, sh) } else { (w, h) };
            let mut payload = vec![0u8; (fw as usize) * (fht as usize) * 3 / 2];
            client.read_exact(&mut payload).unwrap();
            if fh[0] == 1 {
                assert_eq!(payload.len(), 4000 * 3000 * 3 / 2);
                saw_still = true;
                break;
            }
        }
        assert!(saw_still, "still shutter must work alongside extended controls and lens switch");
        assert_eq!(spawns.load(Ordering::Acquire), 1, "controls and lens switch must reuse single helper");

        drop(client);
        server.stop();
        for h in joins.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        assert_eq!(live.load(Ordering::Acquire), 0);

        let controls = controls_log.lock().unwrap();
        let zooms: Vec<_> =
            controls.iter().copied().filter(|(_, ctrl)| matches!(ctrl, CameraControl::ZoomRatio(_))).collect();
        assert_eq!(
            zooms,
            [(OC_ROLE_ULTRAWIDE, CameraControl::ZoomRatio(2.0)), (OC_ROLE_TELE3, CameraControl::ZoomRatio(2.0))]
        );
        let got_controls: Vec<_> = controls.iter().map(|&(_, ctrl)| ctrl).collect();
        assert_eq!(got_controls.iter().filter(|&&c| c == CameraControl::AfTrigger(1)).count(), 2);
        assert!(got_controls.contains(&CameraControl::AfMode(1)));
        assert!(got_controls.contains(&CameraControl::Iso(400)));
        assert!(got_controls.contains(&CameraControl::FlashMode(2)));
        assert!(got_controls.contains(&CameraControl::Reset));
        let got_torch = torch_log.lock().unwrap();
        assert_eq!(&*got_torch, &[(0, 750), (0, 0), (OC_ROLE_ULTRAWIDE, 500)]);
    }

    #[test]
    fn camera_server_explicit_preview_fallback_when_still_stream_refused() {
        use std::io::{Read, Write};

        let sock_path = format!("/tmp/oneios-cam-link-test-{}-still-fallback.sock", std::process::id());
        let spawns = Arc::new(AtomicU64::new(0));
        let live = Arc::new(AtomicU64::new(0));
        let joins = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (spawns_f, live_f, joins_f) = (spawns.clone(), live.clone(), joins.clone());

        let mut server = CameraServer::start_with_factory(
            sock_path.clone(),
            Box::new(move || {
                // Simulate a HAL that refused the second still stream (negotiated_still == None).
                spawn_inproc_helper_opts(
                    false,
                    |_| false,
                    spawns_f.clone(),
                    live_f.clone(),
                    joins_f.clone(),
                    None,
                    None,
                )
            }),
            ServerTimeouts::default(),
        )
        .expect("start CameraServer");

        let mut client = connect_unix_client(&sock_path);
        client.write_all(&[MODE_BACK]).unwrap();
        let mut hdr = [0u8; 16];
        client.read_exact(&mut hdr).unwrap();
        let pw = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let ph = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let sw = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let sh = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
        assert_eq!((pw, ph, sw, sh), (1920, 1080, 1920, 1080));

        let mut pkt = vec![0u8; HEADER_LEN + 1920 * 1080 * 3 / 2];
        client.read_exact(&mut pkt).unwrap();
        assert_eq!(pkt[0], 0);

        client.write_all(&[CMD_STILL]).unwrap();
        let mut saw_fallback_still = false;
        for _ in 0..8 {
            client.read_exact(&mut pkt).unwrap();
            if pkt[0] == 1 {
                saw_fallback_still = true;
                break;
            }
        }
        assert!(saw_fallback_still, "preview fallback must still deliver tag-1 frame when HAL refuses still stream");

        drop(client);
        server.stop();
        for h in joins.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        assert_eq!(live.load(Ordering::Acquire), 0);
    }

    #[test]
    fn camera_server_survives_video_encoder_backpressure_and_keeps_controls_responsive() {
        use std::io::{Read, Write};

        let sock_path = format!("/tmp/oneios-cam-link-test-{}-backpressure.sock", std::process::id());
        let spawns = Arc::new(AtomicU64::new(0));
        let live = Arc::new(AtomicU64::new(0));
        let joins = Arc::new(std::sync::Mutex::new(Vec::new()));
        let controls_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (spawns_f, live_f, joins_f, ctrl_f) = (spawns.clone(), live.clone(), joins.clone(), controls_log.clone());

        let mut server = CameraServer::start_with_factory(
            sock_path.clone(),
            Box::new(move || {
                spawn_inproc_helper_with_log(
                    false,
                    spawns_f.clone(),
                    live_f.clone(),
                    joins_f.clone(),
                    Some(ctrl_f.clone()),
                    None,
                )
            }),
            ServerTimeouts { start_ack_ms: 5_000, stop_ack_ms: 2_000, write_stall_ms: 3_000 },
        )
        .expect("start CameraServer");

        let mut client = connect_unix_client(&sock_path);
        // Clamp client receive buffer so 1.38 MiB frames hit socket backpressure immediately when reads pause.
        let small_rcv: libc::c_int = 64 * 1024;
        // SAFETY: best-effort SO_RCVBUF on our open test socket.
        unsafe {
            libc::setsockopt(
                client.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const small_rcv).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        client.write_all(&[MODE_BACK]).unwrap();
        let mut hdr = [0u8; 16];
        client.read_exact(&mut hdr).unwrap();
        let pw = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let ph = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        assert_eq!((pw, ph), (1920, 1080));
        let frame_bytes = HEADER_LEN + (pw as usize) * (ph as usize) * 3 / 2;
        let mut pkt = vec![0u8; frame_bytes];
        client.read_exact(&mut pkt).unwrap();
        let first_ts = u64::from_le_bytes(pkt[1..HEADER_LEN].try_into().unwrap());
        assert_eq!(pkt[0], 0);

        // Pause guest reads while 30 fps frames fill the socket send buffer, simulating software H.264 encoder stalls.
        // Wait until the next frame has begun queueing on the socket, then verify controls still process immediately.
        let events = poll_one(client.as_fd(), libc::POLLIN, 2_000, false).unwrap();
        assert_ne!(events & libc::POLLIN, 0);
        let mut ctrl = Vec::new();
        push_ext(&mut ctrl, OP_ZOOM, &2500u32.to_le_bytes());
        client.write_all(&ctrl).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !controls_log.lock().unwrap().contains(&(OC_ROLE_WIDE, CameraControl::ZoomRatio(2.5))) {
            assert!(Instant::now() < deadline, "controls must stay responsive while frame writes are backpressured");
            std::thread::yield_now();
        }

        // Resume reading: stream must stay alive, wire framing intact, and timestamps strictly monotonic.
        let mut prev_ts = first_ts;
        for _ in 0..4 {
            client.read_exact(&mut pkt).unwrap();
            assert_eq!(pkt[0], 0);
            let ts = u64::from_le_bytes(pkt[1..HEADER_LEN].try_into().unwrap());
            assert!(ts > prev_ts, "timestamps must stay strictly monotonic across backpressure ({ts} <= {prev_ts})");
            prev_ts = ts;
        }

        drop(client);
        server.stop();
        for h in joins.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        assert_eq!(live.load(Ordering::Acquire), 0);
    }

    #[test]
    fn camera_server_closes_permanently_wedged_peer_after_write_stall_timeout() {
        use std::io::{Read, Write};

        let sock_path = format!("/tmp/oneios-cam-link-test-{}-stall-timeout.sock", std::process::id());
        let spawns = Arc::new(AtomicU64::new(0));
        let live = Arc::new(AtomicU64::new(0));
        let joins = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (spawns_f, live_f, joins_f) = (spawns.clone(), live.clone(), joins.clone());

        let mut server = CameraServer::start_with_factory(
            sock_path.clone(),
            Box::new(move || spawn_inproc_helper(false, spawns_f.clone(), live_f.clone(), joins_f.clone())),
            ServerTimeouts { start_ack_ms: 5_000, stop_ack_ms: 2_000, write_stall_ms: 150 },
        )
        .expect("start CameraServer");

        let mut wedged = connect_unix_client(&sock_path);
        let small_rcv: libc::c_int = 64 * 1024;
        // SAFETY: small receive buffer ensures server hits WouldBlock and starts write_stall_ms timer.
        unsafe {
            libc::setsockopt(
                wedged.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const small_rcv).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        wedged.write_all(&[MODE_BACK]).unwrap();
        let mut hdr = [0u8; 16];
        wedged.read_exact(&mut hdr).unwrap();

        // Wait on POLLHUP without reading or preempting: the server must close `wedged` on write_stall_ms alone.
        let events = poll_one(wedged.as_fd(), libc::POLLHUP, 3_000, false).unwrap();
        assert_ne!(events & libc::POLLHUP, 0, "server must close permanently wedged peer on write stall");

        // Next client connects cleanly and reuses the healthy persistent helper.
        let mut second = connect_unix_client(&sock_path);
        second.write_all(&[MODE_BACK]).unwrap();
        second.read_exact(&mut hdr).unwrap();
        assert_eq!(spawns.load(Ordering::Acquire), 1, "stalled peer teardown must reuse healthy helper");

        drop(wedged);
        drop(second);
        server.stop();
        for h in joins.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        assert_eq!(live.load(Ordering::Acquire), 0);
    }

    #[test]
    fn orient_control_flips_front_camera_180_and_preserves_rear() {
        let tap = MeteringRegion { x0: 1000, y0: 2000, x1: 3000, y1: 4000, weight: 1000 };
        assert_eq!(orient_control(CameraControl::AfRegion(tap), 0), CameraControl::AfRegion(tap));
        assert_eq!(
            orient_control(CameraControl::AfRegion(tap), 180),
            CameraControl::AfRegion(MeteringRegion { x0: 7000, y0: 6000, x1: 9000, y1: 8000, weight: 1000 })
        );
        assert_eq!(
            orient_control(CameraControl::AeRegion(tap), 90),
            CameraControl::AeRegion(MeteringRegion { x0: 2000, y0: 7000, x1: 4000, y1: 9000, weight: 1000 })
        );
        assert_eq!(
            orient_control(CameraControl::AeRegion(tap), 270),
            CameraControl::AeRegion(MeteringRegion { x0: 6000, y0: 1000, x1: 8000, y1: 3000, weight: 1000 })
        );
    }

    #[test]
    fn pack_nv12_rotated_resized_scales_parallel_without_dropping() {
        let (sw, sh) = (64u32, 64u32);
        let (dw, dh) = (96u32, 72u32);
        let mut src = vec![0u8; (sw as usize) * (sh as usize) * 3 / 2];
        src[..(sw as usize) * (sh as usize)].fill(0x42);
        src[(sw as usize) * (sh as usize)..].as_chunks_mut::<2>().0.fill([0x55, 0xaa]);
        let mut out = Vec::new();
        assert!(pack_nv12_rotated_resized(1, 777, sw, sh, sw, 180, dw, dh, &src, &mut out));
        assert_eq!(out.len(), HEADER_LEN + (dw as usize) * (dh as usize) * 3 / 2);
        assert_eq!(out[0], 1);
        assert_eq!(u64::from_le_bytes(out[1..HEADER_LEN].try_into().unwrap()), 777);
        let y_end = HEADER_LEN + (dw as usize) * (dh as usize);
        assert!(out[HEADER_LEN..y_end].iter().all(|&v| v == 0x42));
        assert!(out[y_end..].as_chunks::<2>().0.iter().all(|&p| p == [0x55, 0xaa]));
    }

    #[test]
    fn camera_server_supports_set_size_and_replays_controls_across_lens_switches() {
        use std::io::{Read, Write};

        let sock_path = format!("/tmp/oneios-cam-link-test-{}-setsize-replay.sock", std::process::id());
        let spawns = Arc::new(AtomicU64::new(0));
        let live = Arc::new(AtomicU64::new(0));
        let joins = Arc::new(std::sync::Mutex::new(Vec::new()));
        let controls_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (spawns_f, live_f, joins_f, ctrl_f) = (spawns.clone(), live.clone(), joins.clone(), controls_log.clone());

        let mut server = CameraServer::start_with_factory(
            sock_path.clone(),
            Box::new(move || {
                // Only the intermediate lens lacks a dedicated still output.
                spawn_inproc_helper_opts(
                    false,
                    |role| role != OC_ROLE_ULTRAWIDE,
                    spawns_f.clone(),
                    live_f.clone(),
                    joins_f.clone(),
                    Some(ctrl_f.clone()),
                    None,
                )
            }),
            ServerTimeouts::default(),
        )
        .expect("start CameraServer");

        let mut client = connect_unix_client(&sock_path);
        let mut init = vec![MODE_BACK];
        let mut size_payload = [0u8; 8];
        size_payload[0..4].copy_from_slice(&1280u32.to_le_bytes());
        size_payload[4..8].copy_from_slice(&720u32.to_le_bytes());
        push_ext(&mut init, OP_SET_SIZE, &size_payload);
        push_ext(&mut init, OP_AE_BIAS, &1500i32.to_le_bytes());
        push_ext(&mut init, OP_AE_LOCK, &[1]);
        push_ext(&mut init, OP_FOCUS_POSITION, &0.6f32.to_le_bytes());
        client.write_all(&init).unwrap();

        let mut hdr = [0u8; 16];
        client.read_exact(&mut hdr).unwrap();
        let pw = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let ph = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let sw = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let sh = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
        assert_eq!((pw, ph, sw, sh), (1280, 720, 4000, 3000));

        let mut pkt = vec![0u8; HEADER_LEN + 1280 * 720 * 3 / 2];
        client.read_exact(&mut pkt).unwrap();
        assert_eq!(pkt[0], 0);

        // Switch 1x -> 0.6x Ultrawide -> 5x Telephoto and confirm EV bias & AE lock replay onto the new lens.
        controls_log.lock().unwrap().clear();
        let mut sw_cmds = Vec::new();
        push_ext(&mut sw_cmds, OP_SELECT_ROLE, &[OC_ROLE_ULTRAWIDE as u8]);
        push_ext(&mut sw_cmds, OP_SELECT_ROLE, &[OC_ROLE_TELE5 as u8]);
        sw_cmds.push(CMD_STILL);
        client.write_all(&sw_cmds).unwrap();

        // The final lens must answer the shutter with its dedicated 12 MP
        // stream. A stale ultrawide Start ack would upscale a preview instead.
        let mut header = [0u8; HEADER_LEN];
        let mut photo = vec![0u8; sw as usize * sh as usize * 3 / 2];
        let mut saw_photo = false;
        for _ in 0..16 {
            client.read_exact(&mut header).unwrap();
            if header[0] == 1 {
                client.read_exact(&mut photo).unwrap();
                // The test camera stamps an eight-pixel marker at native resolution.
                assert_eq!(photo[..sw as usize].iter().filter(|&&y| y == 255).count(), 8);
                saw_photo = true;
                break;
            }
            client.read_exact(&mut pkt[HEADER_LEN..]).unwrap();
        }
        assert!(saw_photo, "missing shutter after overlapping Start requests");

        drop(client);
        server.stop();
        for h in joins.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        assert_eq!(live.load(Ordering::Acquire), 0);

        let replayed = controls_log.lock().unwrap();
        for role in [OC_ROLE_ULTRAWIDE, OC_ROLE_TELE5] {
            for ctrl in
                [CameraControl::AeBiasMilliEv(1500), CameraControl::AeLock(true), CameraControl::FocusPosition(0.6)]
            {
                assert!(replayed.contains(&(role, ctrl)), "{ctrl:?} missing on lens {role}: {replayed:?}");
            }
        }
    }
}
