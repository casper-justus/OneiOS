// SPDX-License-Identifier: MIT
//! xnuhost <-> the camera helper: one `struct cam_msg` per SOCK_SEQPACKET packet (camera.h's `CAM_MSG_*`), the
//! camera list after the CAMERAS one, the ring's descriptor with the HELLO one (SCM_RIGHTS).
use crate::pod::Pod;
use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};

/// What a message is (`CAM_MSG_*`).
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// helper -> xnuhost, with the ring's descriptor (SCM_RIGHTS); a = protocol version
    Hello = 1,
    /// helper -> xnuhost: a = count, b = rear torch steps (0 for legacy helpers), then `OcCamera[count]`
    Cameras = 2,
    /// xnuhost -> helper: a = role, b = width, c = height, d = fps; status = optional still `(w << 16) | h` (0 = none)
    Start = 3,
    /// xnuhost -> helper
    Stop = 4,
    /// helper -> xnuhost: status = errno (0 = running), a = running, b = width, c = height, d = fps;
    /// seq = negotiated still `(w << 16) | h` (0 = none)
    State = 5,
    /// helper -> xnuhost: a frame is in the ring; seq = its sequence
    Frame = 6,
    /// xnuhost -> helper: a = role (0 = default rear wide), b = level (0..=1000, 0 = off).
    /// A nonzero seq requests a Torch reply with the same seq and status = errno (0 on success).
    Torch = 7,
    /// xnuhost -> helper: live capture control override; status = ControlOp, a/b/c/d/seq = typed arguments
    Control = 8,
    /// xnuhost -> helper: request a still capture on the active stream; a = role, b = bias_milli as u32, c = tag
    Still = 9,
    /// helper -> xnuhost: a still frame is in the ring's still lane; seq = its sequence, a = tag
    StillFrame = 10,
}

impl Kind {
    pub fn from_wire(kind: u32) -> Option<Kind> {
        [
            Kind::Hello,
            Kind::Cameras,
            Kind::Start,
            Kind::Stop,
            Kind::State,
            Kind::Frame,
            Kind::Torch,
            Kind::Control,
            Kind::Still,
            Kind::StillFrame,
        ]
        .into_iter()
        .find(|k| *k as u32 == kind)
    }
}

/// Packs optional `(width, height)` into a single `u32` (`(w << 16) | h`, `0` when either is 0 or > 65535).
pub fn pack_dims(width: u32, height: u32) -> u32 {
    if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
        return 0;
    }
    (width << 16) | height
}

/// Unpacks `(width, height)` from a packed `u32` (`None` when either dimension is 0).
pub fn unpack_dims(packed: u32) -> Option<(u32, u32)> {
    let w = packed >> 16;
    let h = packed & 0xffff;
    (w > 0 && h > 0).then_some((w, h))
}

/// Live camera capture control sub-operation carried in `Msg::status` when `Msg::kind == Kind::Control`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlOp {
    AfMode = 1,
    AfTrigger = 2,
    AfRegion = 3,
    FocusDistance = 4,
    AeMode = 5,
    AeLock = 6,
    AeBiasMilliEv = 7,
    AeRegion = 8,
    Iso = 9,
    ExposureDurationNs = 10,
    ZoomRatio = 11,
    FlashMode = 12,
    Reset = 13,
    FocusPosition = 14,
}

impl ControlOp {
    pub fn from_wire(op: u32) -> Option<Self> {
        match op {
            1 => Some(Self::AfMode),
            2 => Some(Self::AfTrigger),
            3 => Some(Self::AfRegion),
            4 => Some(Self::FocusDistance),
            5 => Some(Self::AeMode),
            6 => Some(Self::AeLock),
            7 => Some(Self::AeBiasMilliEv),
            8 => Some(Self::AeRegion),
            9 => Some(Self::Iso),
            10 => Some(Self::ExposureDurationNs),
            11 => Some(Self::ZoomRatio),
            12 => Some(Self::FlashMode),
            13 => Some(Self::Reset),
            14 => Some(Self::FocusPosition),
            _ => None,
        }
    }
}

/// Normalized 0..=10000 preview metering rectangle + weight (0..=1000).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MeteringRegion {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
    pub weight: i32,
}

impl MeteringRegion {
    pub fn is_empty(self) -> bool {
        self.weight <= 0 || self.x1 <= self.x0 || self.y1 <= self.y0
    }

    /// Maps normalized 0..=10000 coordinates to sensor active-array pixel coordinates `[x0, y0, x1, y1, weight]`.
    pub fn to_sensor_array(self, array_w: i32, array_h: i32) -> Option<[i32; 5]> {
        self.to_active_array(0, 0, array_w, array_h)
    }

    /// Maps normalized 0..=10000 coordinates into an explicit `ANDROID_SENSOR_INFO_ACTIVE_ARRAY_SIZE`
    /// `[left, top, width, height]` rectangle `[x0, y0, x1, y1, weight]`.
    pub fn to_active_array(self, array_x: i32, array_y: i32, array_w: i32, array_h: i32) -> Option<[i32; 5]> {
        if self.is_empty() || array_w <= 0 || array_h <= 0 {
            return None;
        }
        let scale = |v: i32, max: i32| -> i32 {
            let clamped = v.clamp(0, 10_000) as i64;
            ((clamped * max as i64 + 5_000) / 10_000) as i32
        };
        let rx0 = scale(self.x0, array_w).clamp(0, array_w - 1);
        let ry0 = scale(self.y0, array_h).clamp(0, array_h - 1);
        let rx1 = scale(self.x1, array_w).clamp(rx0 + 1, array_w);
        let ry1 = scale(self.y1, array_h).clamp(ry0 + 1, array_h);
        let weight = self.weight.clamp(1, 1000);
        Some([array_x + rx0, array_y + ry0, array_x + rx1, array_y + ry1, weight])
    }

    /// Maps a normalized 0..=10000 metering rectangle from guest frame space back to sensor space, undoing a
    /// clockwise `rotation_cw_deg` (`0`, `90`, `180`, `270`) applied when delivering preview frames to the guest.
    pub fn rotate_from_guest(self, rotation_cw_deg: u32) -> Self {
        if self.is_empty() {
            return self;
        }
        let x0 = self.x0.clamp(0, 10_000);
        let y0 = self.y0.clamp(0, 10_000);
        let x1 = self.x1.clamp(0, 10_000);
        let y1 = self.y1.clamp(0, 10_000);
        let rot = (rotation_cw_deg / 90 * 90) % 360;
        let (sx0, sy0, sx1, sy1) = match rot {
            // 180 deg: dst(dx, dy) = src(W-1-dx, H-1-dy) -> src = (10000 - gx, 10000 - gy)
            180 => (10_000 - x1, 10_000 - y1, 10_000 - x0, 10_000 - y0),
            // 90 deg CW: dst(dx, dy) = src(dy, H-1-dx) -> src = (gy, 10000 - gx)
            90 => (y0, 10_000 - x1, y1, 10_000 - x0),
            // 270 deg CW: dst(dx, dy) = src(W-1-dy, dx) -> src = (10000 - gy, gx)
            270 => (10_000 - y1, x0, 10_000 - y0, x1),
            _ => (x0, y0, x1, y1),
        };
        MeteringRegion { x0: sx0, y0: sy0, x1: sx1, y1: sy1, weight: self.weight }
    }
}

/// Typed camera capture control command encoded into a single 32-byte `Msg` (`Kind::Control`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CameraControl {
    /// Android `ANDROID_CONTROL_AF_MODE` (0=OFF, 1=AUTO, 2=MACRO, 3=CONTINUOUS_VIDEO, 4=CONTINUOUS_PICTURE).
    AfMode(u8),
    /// One-shot `ANDROID_CONTROL_AF_TRIGGER` (0=IDLE, 1=START, 2=CANCEL).
    AfTrigger(u8),
    /// Normalized 0..=10000 AF metering region + weight (0..=1000); empty/zero weight clears override.
    AfRegion(MeteringRegion),
    /// Manual lens focus distance in diopters (`0.0` = infinity, higher = closer).
    FocusDistance(f32),
    /// iOS manual lens position (`0.0` = nearest, `1.0` = farthest).
    FocusPosition(f32),
    /// Android `ANDROID_CONTROL_AE_MODE` (0=OFF, 1=ON, 2=ON_AUTO_FLASH, 3=ON_ALWAYS_FLASH).
    AeMode(u8),
    /// Android `ANDROID_CONTROL_AE_LOCK`.
    AeLock(bool),
    /// Exposure compensation in milli-EV (e.g. `+1000` = `+1.0 EV`, `-2000` = `-2.0 EV`).
    AeBiasMilliEv(i32),
    /// Normalized 0..=10000 AE metering region + weight (0..=1000); empty/zero weight clears override.
    AeRegion(MeteringRegion),
    /// Sensor sensitivity ISO (`0` = return to auto AE).
    Iso(i32),
    /// Sensor exposure duration in nanoseconds (`0` = return to auto AE).
    ExposureDurationNs(i64),
    /// Zoom ratio (`1.0` = 1x; `0.5..=100.0`).
    ZoomRatio(f32),
    /// Flash mode: `0`=OFF, `1`=SINGLE, `2`=TORCH, `3`=AUTO.
    FlashMode(u8),
    /// Clear all live control overrides back to preview template defaults.
    Reset,
}

impl CameraControl {
    pub fn to_msg(self) -> Msg {
        let mut msg = Msg::new(Kind::Control);
        match self {
            Self::AfMode(m) => {
                msg.status = ControlOp::AfMode as u32;
                msg.a = u32::from(m);
            }
            Self::AfTrigger(t) => {
                msg.status = ControlOp::AfTrigger as u32;
                msg.a = u32::from(t);
            }
            Self::AfRegion(r) => {
                msg.status = ControlOp::AfRegion as u32;
                msg.a = r.x0 as u32;
                msg.b = r.y0 as u32;
                msg.c = r.x1 as u32;
                msg.d = r.y1 as u32;
                msg.seq = r.weight as i64 as u64;
            }
            Self::FocusDistance(d) => {
                msg.status = ControlOp::FocusDistance as u32;
                msg.a = d.to_bits();
            }
            Self::FocusPosition(p) => {
                msg.status = ControlOp::FocusPosition as u32;
                msg.a = p.to_bits();
            }
            Self::AeMode(m) => {
                msg.status = ControlOp::AeMode as u32;
                msg.a = u32::from(m);
            }
            Self::AeLock(locked) => {
                msg.status = ControlOp::AeLock as u32;
                msg.a = u32::from(locked);
            }
            Self::AeBiasMilliEv(ev) => {
                msg.status = ControlOp::AeBiasMilliEv as u32;
                msg.a = ev as u32;
            }
            Self::AeRegion(r) => {
                msg.status = ControlOp::AeRegion as u32;
                msg.a = r.x0 as u32;
                msg.b = r.y0 as u32;
                msg.c = r.x1 as u32;
                msg.d = r.y1 as u32;
                msg.seq = r.weight as i64 as u64;
            }
            Self::Iso(iso) => {
                msg.status = ControlOp::Iso as u32;
                msg.a = iso as u32;
            }
            Self::ExposureDurationNs(ns) => {
                msg.status = ControlOp::ExposureDurationNs as u32;
                msg.seq = ns as u64;
            }
            Self::ZoomRatio(z) => {
                msg.status = ControlOp::ZoomRatio as u32;
                msg.a = z.to_bits();
            }
            Self::FlashMode(m) => {
                msg.status = ControlOp::FlashMode as u32;
                msg.a = u32::from(m);
            }
            Self::Reset => {
                msg.status = ControlOp::Reset as u32;
            }
        }
        msg
    }

    pub fn from_msg(msg: &Msg) -> Option<Self> {
        if msg.kind != Kind::Control as u32 {
            return None;
        }
        Some(match ControlOp::from_wire(msg.status)? {
            ControlOp::AfMode => Self::AfMode(msg.a.min(u8::MAX as u32) as u8),
            ControlOp::AfTrigger => Self::AfTrigger(msg.a.min(u8::MAX as u32) as u8),
            ControlOp::AfRegion => Self::AfRegion(MeteringRegion {
                x0: msg.a as i32,
                y0: msg.b as i32,
                x1: msg.c as i32,
                y1: msg.d as i32,
                weight: msg.seq as i64 as i32,
            }),
            ControlOp::FocusDistance => Self::FocusDistance(f32::from_bits(msg.a)),
            ControlOp::FocusPosition => Self::FocusPosition(f32::from_bits(msg.a)),
            ControlOp::AeMode => Self::AeMode(msg.a.min(u8::MAX as u32) as u8),
            ControlOp::AeLock => Self::AeLock(msg.a != 0),
            ControlOp::AeBiasMilliEv => Self::AeBiasMilliEv(msg.a as i32),
            ControlOp::AeRegion => Self::AeRegion(MeteringRegion {
                x0: msg.a as i32,
                y0: msg.b as i32,
                x1: msg.c as i32,
                y1: msg.d as i32,
                weight: msg.seq as i64 as i32,
            }),
            ControlOp::Iso => Self::Iso(msg.a as i32),
            ControlOp::ExposureDurationNs => Self::ExposureDurationNs(msg.seq as i64),
            ControlOp::ZoomRatio => Self::ZoomRatio(f32::from_bits(msg.a)),
            ControlOp::FlashMode => Self::FlashMode(msg.a.min(u8::MAX as u32) as u8),
            ControlOp::Reset => Self::Reset,
        })
    }
}

/// Last valid manual control. Preserve the request's units when moving to a different lens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ManualFocus {
    Distance(f32),
    Position(f32),
}

/// A repeating preview request or the dedicated photo request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureIntent {
    Preview,
    Still,
}

/// Accumulated live camera control overrides shared by HAL, NDK, and test backends.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ControlState {
    pub af_mode: Option<u8>,
    /// One-shot trigger (`0`=IDLE, `1`=START, `2`=CANCEL); reverted to `0` after one request.
    pub af_trigger: u8,
    pub af_region: Option<MeteringRegion>,
    pub manual_focus: Option<ManualFocus>,
    pub ae_mode: Option<u8>,
    pub ae_lock: Option<bool>,
    pub ae_bias_milli_ev: Option<i32>,
    pub ae_region: Option<MeteringRegion>,
    pub iso: Option<i32>,
    pub exposure_duration_ns: Option<i64>,
    pub zoom_ratio: Option<f32>,
    /// `0`=OFF, `1`=SINGLE, `2`=TORCH, `3`=AUTO.
    pub flash_mode: Option<u8>,
}

impl ControlState {
    /// Applies `control` to this state. Returns `true` when a one-shot AF trigger was armed (`START` or `CANCEL`).
    pub fn apply(&mut self, control: CameraControl) -> bool {
        match control {
            CameraControl::AfMode(m) => {
                let mode = m.min(5);
                // A pending START carried from a tap into continuous AF would lock the lens.
                if self.af_mode != Some(mode) {
                    self.af_trigger = 0;
                }
                self.af_mode = Some(mode);
                if mode != 0 {
                    self.manual_focus = None;
                }
                false
            }
            CameraControl::AfTrigger(t) => {
                self.af_trigger = t.min(2);
                self.af_trigger != 0
            }
            CameraControl::AfRegion(r) => {
                self.af_region = (!r.is_empty()).then_some(r);
                false
            }
            CameraControl::FocusDistance(d) => {
                if d.is_finite() && d >= 0.0 {
                    self.af_trigger = 0;
                    self.af_mode = Some(0);
                    self.manual_focus = Some(ManualFocus::Distance(d.min(100.0)));
                }
                false
            }
            CameraControl::FocusPosition(p) => {
                if (0.0..=1.0).contains(&p) {
                    self.af_trigger = 0;
                    self.af_mode = Some(0);
                    self.manual_focus = Some(ManualFocus::Position(p));
                }
                false
            }
            CameraControl::AeMode(m) => {
                let mode = m.min(4);
                self.ae_mode = Some(mode);
                if mode != 0 {
                    self.iso = None;
                    self.exposure_duration_ns = None;
                }
                false
            }
            CameraControl::AeLock(locked) => {
                self.ae_lock = Some(locked);
                false
            }
            CameraControl::AeBiasMilliEv(ev) => {
                self.ae_bias_milli_ev = Some(ev.clamp(-12_000, 12_000));
                false
            }
            CameraControl::AeRegion(r) => {
                self.ae_region = (!r.is_empty()).then_some(r);
                false
            }
            CameraControl::Iso(iso) => {
                if iso > 0 {
                    self.iso = Some(iso.clamp(25, 102_400));
                    self.ae_mode = Some(0);
                } else {
                    self.iso = None;
                    if self.exposure_duration_ns.is_none() && self.ae_mode == Some(0) {
                        self.ae_mode = Some(1);
                    }
                }
                false
            }
            CameraControl::ExposureDurationNs(ns) => {
                if ns > 0 {
                    self.exposure_duration_ns = Some(ns.clamp(10_000, 30_000_000_000));
                    self.ae_mode = Some(0);
                } else {
                    self.exposure_duration_ns = None;
                    if self.iso.is_none() && self.ae_mode == Some(0) {
                        self.ae_mode = Some(1);
                    }
                }
                false
            }
            CameraControl::ZoomRatio(z) => {
                if z.is_finite() && z > 0.0 {
                    self.zoom_ratio = Some(z.clamp(0.5, 100.0));
                }
                false
            }
            CameraControl::FlashMode(m) => {
                self.flash_mode = Some(m.min(3));
                false
            }
            CameraControl::Reset => {
                *self = Self::default();
                false
            }
        }
    }

    /// Resolves `(ANDROID_CONTROL_AE_MODE, ANDROID_FLASH_MODE)`. Photo flash belongs to the still request,
    /// and a continuous torch can light both photo and preview.
    pub fn effective_ae_and_flash(&self, torch_level: u32, intent: CaptureIntent) -> (Option<u8>, Option<u8>) {
        let flash_mode = match self.flash_mode {
            Some(1 | 3) if intent == CaptureIntent::Preview => Some(0),
            mode => mode,
        };
        let ae_mode = match self.ae_mode {
            Some(2..=4) if intent == CaptureIntent::Preview => Some(1),
            mode => mode,
        };
        let manual = self.iso.is_some() || self.exposure_duration_ns.is_some();
        if manual {
            let flash = if torch_level > 0 || flash_mode == Some(2) {
                Some(2)
            } else if flash_mode == Some(1) {
                Some(1)
            } else if flash_mode.is_some() {
                Some(0)
            } else {
                None
            };
            return (Some(0), flash);
        }
        if torch_level > 0 || flash_mode == Some(2) {
            // AE_MODE_ON (1) prevents 3A auto-flash from overriding FLASH_MODE_TORCH (2).
            return (Some(1), Some(2));
        }
        match flash_mode {
            Some(3) => (Some(2), Some(0)), // AUTO -> AE_MODE_ON_AUTO_FLASH + FLASH_MODE_OFF
            Some(1) => (Some(ae_mode.unwrap_or(1)), Some(1)), // SINGLE
            Some(0) => (ae_mode.or(Some(1)), Some(0)), // OFF
            _ => (ae_mode, None),
        }
    }

    /// Converts milli-EV bias into Android `ANDROID_CONTROL_AE_EXPOSURE_COMPENSATION` steps using the camera's
    /// actual `AE_COMPENSATION_STEP` (`step_num / step_den` EV per step) and `AE_COMPENSATION_RANGE` (`[min, max]`).
    pub fn ae_compensation_steps_for(&self, step_num: i32, step_den: i32, min_step: i32, max_step: i32) -> Option<i32> {
        let (num, den) = if step_num > 0 && step_den > 0 { (step_num, step_den) } else { (1, 3) };
        let (lo, hi) = if min_step <= max_step { (min_step, max_step) } else { (-12, 12) };
        self.ae_bias_milli_ev.map(|ev| {
            let steps = ((ev as f64) * (den as f64) / (1000.0 * (num as f64))).round() as i32;
            steps.clamp(lo, hi)
        })
    }

    /// Converts milli-EV bias into Android `ANDROID_CONTROL_AE_EXPOSURE_COMPENSATION` steps (default 1/3 EV step).
    pub fn ae_compensation_steps(&self) -> Option<i32> {
        self.ae_compensation_steps_for(1, 3, -12, 12)
    }
}

/// `struct cam_msg { uint32_t kind, status, a, b, c, d; uint64_t seq; }`
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Msg {
    pub kind: u32,
    pub status: u32,
    pub a: u32,
    pub b: u32,
    pub c: u32,
    pub d: u32,
    pub seq: u64,
}

// SAFETY: repr(C), six u32 and a u64 at offset 24: no padding.
unsafe impl Pod for Msg {}

impl Msg {
    pub fn new(kind: Kind) -> Msg {
        Msg { kind: kind as u32, ..Default::default() }
    }
}

const _: () = assert!(std::mem::size_of::<Msg>() == 32);

// ---- the socket ---------------------------------------------------------------------------------------------------
/// Sends one message, `payload` after it, and `pass` as SCM_RIGHTS, without blocking and without SIGPIPE (the
/// helper's `send_message`): an errno when the socket is full or gone.
pub fn send(socket: BorrowedFd<'_>, message: &Msg, payload: &[u8], pass: Option<BorrowedFd<'_>>) -> Result<(), i32> {
    let both = [io::IoSlice::new(message.as_bytes()), io::IoSlice::new(payload)];
    let iov = if payload.is_empty() { &both[..1] } else { &both[..] };
    let pass: &[BorrowedFd<'_>] = match &pass {
        Some(fd) => std::slice::from_ref(fd),
        None => &[],
    };
    match xh_core::fd::send_with_fds(socket, iov, pass, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) {
        Ok(_) => Ok(()),
        Err(e) => Err(e.raw_os_error().unwrap_or(libc::EIO)),
    }
}

/// The descriptors a packet's control buffer has room for (64 bytes, as the C's): more than the one HELLO brings.
const ROOM_FDS: usize = 12;

/// Receives one packet into `buffer` (blocking; EINTR is retried): its length (0: the other end is gone) and the
/// descriptor it carried, if any (close-on-exec; of several, the last is kept and the others closed).
pub fn recv(socket: BorrowedFd<'_>, buffer: &mut [u8]) -> io::Result<(usize, Option<OwnedFd>)> {
    loop {
        match xh_core::fd::recv_with_fds(socket, buffer, ROOM_FDS, 0) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
            Ok(mut got) => return Ok((got.length, got.fds.pop())),
        }
    }
}
