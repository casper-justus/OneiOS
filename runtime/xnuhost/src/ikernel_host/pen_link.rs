// SPDX-License-Identifier: MIT
//! Host S Pen (`sec_e-pen` / generic evdev stylus) link for `ikernel`.
//!
//! Reuses [`crate::pen`] for device discovery, rotation/mirror coordinate mapping, 120 Hz coalescing, `SYN_DROPPED`
//! recovery, and AOP screen-off key filtering. Never calls `EVIOCGRAB`, and never opens side-key devices
//! (`KEY_POWER`, `KEY_VOLUMEUP`, `KEY_VOLUMEDOWN` — `event0`/`event2`/`event4` on Galaxy S24 Ultra) or multitouch
//! devices so the way back to One UI always works.
//!
//! S Pen IC power (`/sys/class/sec/sec_epen/enabled`) is managed by [`onebridges::brightness::Bright`] when opened
//! with `Options { pen_ic: true, .. }`, which wakes the Wacom IC on start, display-on, and power-key presses, sleeps
//! it on display-off, and restores it cleanly on `Bright::shutdown()`.
//!
//! Two wire modes into `ikernel`'s panel link ([`super::panel::Panel`]):
//! - [`PenMode::TouchCompat`] (compatibility override): forwards tip contact onto dedicated touch slot [`PEN_TOUCH_SLOT`] (`4`) via
//!   standard `IDTM` + `IDTC` records so S Pen drawing/tapping works immediately with unmodified `ikernel`.
//! - [`PenMode::StylusWire`] (default): emits `IDTM` (20 B) + `IDPN` (40 B) carrying hover, tip contact, pressure (`0..1`),
//!   hover height (`0..1`), tilt X/Y (degrees), barrel button, and eraser flags for `ikernel`'s `Digitizer/Stylus`
//!   (`0x0d/0x20`) HID service.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use xh_core::evdev::{self, codes::*, InputEvent};
use xh_core::{loge, logi};

use crate::input::{Event, EventSink};
use crate::pen::{self, Device, Sample, Source, DISTANCE_MAX, PRESSURE_MAX, XY_MAX};

use super::panel::Panel;
use super::touch::{self, StylusHoverStream};
use super::wire::{self, Phase};

/// Dedicated `IDTC` slot used in [`PenMode::TouchCompat`] (`ikernel` accepts fingers `0..5`; leaves `0..3` for touch).
pub const PEN_TOUCH_SLOT: u32 = 4;

/// 40-byte stylus wire record tag (`IDPN` = `0x4e504449`).
pub const IDPN: u32 = wire::tag(b"IDPN");

pub const PEN_FLAG_IN_RANGE: u32 = 1 << 0;
pub const PEN_FLAG_TOUCH: u32 = 1 << 1;
pub const PEN_FLAG_BARREL: u32 = 1 << 2;
pub const PEN_FLAG_ERASER: u32 = 1 << 3;

/// How pen frames are encoded onto `ikernel`'s panel link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PenMode {
    /// Emit standard `IDTM` + `IDTC` records on slot [`PEN_TOUCH_SLOT`] (rollback without `ikernel` `IDPN` support).
    TouchCompat,
    /// Emit `IDTM` + 40-byte `IDPN` stylus records (full hover, pressure, tilt, barrel, eraser).
    #[default]
    StylusWire,
}

/// Decoded 40-byte `IDPN` stylus record.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PenWireRecord {
    pub flags: u32,
    /// Normalized X across the panel (`0.0..=1.0`, top-left origin).
    pub x: f32,
    /// Normalized Y across the panel (`0.0..=1.0`, top-left origin).
    pub y: f32,
    /// Normalized tip pressure (`0.0..=1.0`, `0.0` while hovering).
    pub pressure: f32,
    /// Normalized hover height (`0.0..=1.0`, `> 0.0` while hovering, `0.0` while touching).
    pub distance: f32,
    /// Tilt X in degrees (`-89.0..=89.0`).
    pub tilt_x: f32,
    /// Tilt Y in degrees (`-89.0..=89.0`).
    pub tilt_y: f32,
}

impl PenWireRecord {
    pub fn from_sample(s: &Sample) -> Self {
        let mut flags = 0u32;
        if s.in_range {
            flags |= PEN_FLAG_IN_RANGE;
        }
        if s.touch {
            flags |= PEN_FLAG_TOUCH;
        }
        if s.barrel {
            flags |= PEN_FLAG_BARREL;
        }
        if s.eraser {
            flags |= PEN_FLAG_ERASER;
        }
        Self {
            flags,
            x: (s.x as f32 / XY_MAX as f32).clamp(0.0, 1.0),
            y: (s.y as f32 / XY_MAX as f32).clamp(0.0, 1.0),
            pressure: if s.touch { (s.pressure as f32 / PRESSURE_MAX as f32).clamp(0.0, 1.0) } else { 0.0 },
            distance: if s.in_range && !s.touch {
                (s.distance as f32 / DISTANCE_MAX as f32).clamp(0.0, 1.0)
            } else {
                0.0
            },
            tilt_x: s.tilt_x as f32,
            tilt_y: s.tilt_y as f32,
        }
    }

    pub fn encode(&self) -> [u8; 40] {
        let mut o = [0u8; 40];
        let words = [
            IDPN,
            self.flags,
            self.x.to_bits(),
            self.y.to_bits(),
            self.pressure.to_bits(),
            self.distance.to_bits(),
            self.tilt_x.to_bits(),
            self.tilt_y.to_bits(),
            0,
            0,
        ];
        for (i, w) in words.into_iter().enumerate() {
            o[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
        o
    }

    pub fn decode(b: &[u8; 40]) -> Option<Self> {
        let word = |i: usize| u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
        if word(0) != IDPN {
            return None;
        }
        Some(Self {
            flags: word(1),
            x: f32::from_bits(word(2)),
            y: f32::from_bits(word(3)),
            pressure: f32::from_bits(word(4)),
            distance: f32::from_bits(word(5)),
            tilt_x: f32::from_bits(word(6)),
            tilt_y: f32::from_bits(word(7)),
        })
    }
}

/// Thread-safe interior-mutable [`EventSink`] wrapper for [`crate::pen::Source`].
/// Receives [`crate::pen::Source`]'s normalized guest-space evdev events (`0..32767` X/Y, `0..4095` pressure,
/// `0..255` distance, degrees tilt) and builds panel-link wire bytes on `SYN_REPORT`.
pub struct PenBridgeSink {
    state: Mutex<PenBridgeInner>,
}

struct PenBridgeInner {
    mode: PenMode,
    pen_tool: bool,
    rubber_tool: bool,
    cur: Sample,
    touch_down: bool,
    last_xy: (f32, f32),
    stylus: StylusHoverStream,
    time_ns: u64,
    out: Vec<u8>,
    saw_touch: bool,
}

impl PenBridgeSink {
    pub fn new(mode: PenMode) -> Self {
        Self {
            state: Mutex::new(PenBridgeInner {
                mode,
                pen_tool: false,
                rubber_tool: false,
                cur: Sample::default(),
                touch_down: false,
                last_xy: (0.0, 0.0),
                stylus: StylusHoverStream::new(),
                time_ns: 0,
                out: Vec::new(),
                saw_touch: false,
            }),
        }
    }

    pub fn set_time_ns(&self, ns: u64) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).time_ns = ns;
    }

    pub fn drain(&self) -> (Vec<u8>, bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = std::mem::take(&mut st.out);
        let saw_touch = std::mem::replace(&mut st.saw_touch, false);
        (bytes, saw_touch)
    }

    /// Produces a clean `Cancel` (in `TouchCompat`) or out-of-range `IDPN` (in `StylusWire`) if the pen was active.
    pub fn release_on_stop(&self, now_ns: u64) -> Vec<u8> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut bytes = Vec::new();
        match st.mode {
            PenMode::TouchCompat => {
                if st.touch_down {
                    st.touch_down = false;
                    bytes.extend_from_slice(&wire::time(now_ns));
                    bytes.extend_from_slice(&wire::touch(PEN_TOUCH_SLOT, Phase::Cancel, st.last_xy.0, st.last_xy.1));
                }
            }
            PenMode::StylusWire => {
                st.cur = Sample::default();
                st.pen_tool = false;
                st.rubber_tool = false;
                if let Some(frame) = st.stylus.release_on_stop(now_ns) {
                    bytes.extend_from_slice(&frame);
                }
            }
        }
        bytes
    }
}

impl EventSink for PenBridgeSink {
    fn event(&self, kind: u16, code: u16, value: i32) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match (kind, code) {
            (EV_ABS, ABS_X) => st.cur.x = value,
            (EV_ABS, ABS_Y) => st.cur.y = value,
            (EV_ABS, ABS_PRESSURE) => st.cur.pressure = value,
            (EV_ABS, ABS_DISTANCE) => st.cur.distance = value,
            (EV_ABS, ABS_TILT_X) => st.cur.tilt_x = value,
            (EV_ABS, ABS_TILT_Y) => st.cur.tilt_y = value,
            (EV_KEY, BTN_TOUCH) => st.cur.touch = value != 0,
            (EV_KEY, BTN_STYLUS) => st.cur.barrel = value != 0,
            (EV_KEY, BTN_TOOL_PEN) => {
                st.pen_tool = value != 0;
                st.cur.in_range = st.pen_tool || st.rubber_tool || st.cur.touch;
                st.cur.eraser = st.rubber_tool && !st.pen_tool;
            }
            (EV_KEY, BTN_TOOL_RUBBER) => {
                st.rubber_tool = value != 0;
                st.cur.in_range = st.pen_tool || st.rubber_tool || st.cur.touch;
                st.cur.eraser = st.rubber_tool && !st.pen_tool;
            }
            (EV_SYN, SYN_REPORT) => {
                st.cur.in_range = st.pen_tool || st.rubber_tool || st.cur.touch;
                let rec = PenWireRecord::from_sample(&st.cur);
                let ts = st.time_ns;
                match st.mode {
                    PenMode::TouchCompat => {
                        let phase = if st.cur.touch && !st.touch_down {
                            st.touch_down = true;
                            st.last_xy = (rec.x, rec.y);
                            st.saw_touch = true;
                            Some(Phase::Down)
                        } else if st.cur.touch && st.touch_down {
                            st.last_xy = (rec.x, rec.y);
                            st.saw_touch = true;
                            Some(Phase::Move)
                        } else if !st.cur.touch && st.touch_down {
                            st.touch_down = false;
                            Some(Phase::Up)
                        } else {
                            None
                        };
                        if let Some(phase) = phase {
                            let (x, y) = if phase == Phase::Up { st.last_xy } else { (rec.x, rec.y) };
                            st.out.extend_from_slice(&wire::time(ts));
                            st.out.extend_from_slice(&wire::touch(PEN_TOUCH_SLOT, phase, x, y));
                        }
                    }
                    PenMode::StylusWire => {
                        let cur = st.cur;
                        if cur.in_range {
                            st.saw_touch = true; // wake 120 Hz KGSL floor for hover preview and strokes
                        }
                        if let Some(frame) = st.stylus.encode_sample(ts, &cur) {
                            st.out.extend_from_slice(&frame);
                        }
                        if !cur.in_range {
                            // Clear latched axes after range-out so upright re-entry never inherits stale tilt/pos.
                            st.cur = Sample::default();
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Configuration for [`PenReader`].
#[derive(Clone, Copy, Debug)]
pub struct PenConfig {
    /// Explicit rotation override (`None` = auto from digitizer vs panel aspect ratio; `0` on S24 Ultra).
    pub rotate: Option<u32>,
    /// Mirror X horizontally.
    pub mirror: bool,
    /// Guest panel width in pixels (used for auto rotation and 1-pixel hover deadzone).
    pub panel_width: u32,
    /// Guest panel height in pixels.
    pub panel_height: u32,
    /// Wire encoding mode into `ikernel`'s panel link.
    pub mode: PenMode,
}

impl Default for PenConfig {
    fn default() -> Self {
        Self { rotate: None, mirror: false, panel_width: 1440, panel_height: 3120, mode: PenMode::StylusWire }
    }
}

/// Active S Pen evdev reader for `ikernel` mode.
pub struct PenReader {
    device_name: String,
    device_path: String,
    mode: PenMode,
    stop: OwnedFd,
    thread: Option<JoinHandle<()>>,
}

impl PenReader {
    /// Probes `/dev/input/event*` via [`crate::pen::lookup`] (never grabbing and never touching side keys) and
    /// returns `true` if a stylus/S Pen device is present (used by `bridge.rs` to set `bright::Options::pen_ic`).
    pub fn probe_present() -> bool {
        pen::lookup().is_ok()
    }

    /// Discovers the S Pen / stylus via [`crate::pen::lookup`] and starts forwarding events to `panel`.
    /// Returns `None` if no stylus input device is present on this phone.
    pub fn start(panel: Arc<Panel>, cfg: PenConfig, on_touch: Box<dyn Fn() + Send + Sync>) -> Option<Self> {
        let (device, skipped) = match pen::lookup() {
            Ok(found) => found,
            Err(why) => {
                logi!("ikernel: pen: off ({})", why);
                return None;
            }
        };
        if !skipped.is_empty() {
            logi!("ikernel: pen: {}", skipped);
        }
        Self::start_device(device, panel, cfg, on_touch)
    }

    /// Starts forwarding events from an already-opened [`Device`].
    pub fn start_device(
        device: Device,
        panel: Arc<Panel>,
        cfg: PenConfig,
        on_touch: Box<dyn Fn() + Send + Sync>,
    ) -> Option<Self> {
        if device.fd.is_none() {
            loge!("ikernel: pen: device {} has no open descriptor", device.path);
            return None;
        }
        // SAFETY: creates a fresh non-blocking eventfd for clean shutdown without polling.
        let efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if efd < 0 {
            loge!("ikernel: pen: eventfd: {}", std::io::Error::last_os_error());
            return None;
        }
        // SAFETY: fresh descriptor owned here.
        let stop = unsafe { OwnedFd::from_raw_fd(efd) };
        let Ok(stop_rx) = stop.try_clone() else {
            return None;
        };

        let (rot, why_rot) = pen::rotation(cfg.rotate, &device, cfg.panel_width, cfg.panel_height);
        let desc = pen::describe(&device);
        let device_name = device.name.clone();
        let device_path = device.path.clone();
        logi!(
            "ikernel: pen: {} \"{}\": read only, not grabbed; {}; turned {} degrees ({}); mode {}",
            device_path,
            device_name,
            desc,
            rot,
            why_rot,
            touch::pen_mode_label(cfg.mode)
        );

        let thread = std::thread::Builder::new()
            .name("xh-ik-pen".into())
            .spawn(move || read_main(device, rot, cfg, stop_rx, panel, on_touch))
            .map_err(|e| loge!("ikernel: pen thread: {}", e))
            .ok()?;

        Some(Self { device_name, device_path, mode: cfg.mode, stop, thread: Some(thread) })
    }

    pub fn mode(&self) -> PenMode {
        self.mode
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn device_path(&self) -> &str {
        &self.device_path
    }

    /// Wakes the reader thread cleanly via eventfd, releases any active contact, and joins it.
    pub fn stop(&mut self) {
        let one: u64 = 1;
        // SAFETY: writes 8 bytes to our eventfd.
        unsafe { libc::write(self.stop.as_raw_fd(), (&raw const one).cast(), 8) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for PenReader {
    fn drop(&mut self) {
        self.stop();
    }
}

fn poll_timeout_ms(due_ns: i64, now_ns: i64) -> libc::c_int {
    if due_ns <= 0 {
        return -1;
    }
    let rem_ns = due_ns.saturating_sub(now_ns);
    if rem_ns <= 0 {
        return 0;
    }
    let ms = (rem_ns + 999_999) / 1_000_000;
    ms.clamp(1, 50) as libc::c_int
}

fn read_main(
    device: Device,
    rotate: u32,
    cfg: PenConfig,
    stop: OwnedFd,
    panel: Arc<Panel>,
    on_touch: Box<dyn Fn() + Send + Sync>,
) {
    touch::boost_input_thread();
    let raw_fd: RawFd = match device.fd.as_ref() {
        Some(f) => f.as_raw_fd(),
        None => return,
    };
    let sink = Arc::new(PenBridgeSink::new(cfg.mode));
    let mut source = Source::new(sink.clone(), device, rotate, cfg.mirror);
    source.set_panel(cfg.panel_width, cfg.panel_height);
    source.read_state = Some(pen::read_state);

    let mut raw_events = [InputEvent::default(); 64];
    let mut converted = Vec::with_capacity(64);

    loop {
        let now_ns = xh_core::time::monotonic_ns() as i64;
        let timeout = poll_timeout_ms(source.due(), now_ns);
        let mut fds = [
            libc::pollfd { fd: raw_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: valid pollfds; blocks until pen events arrive, coalesced frame is due, or stop fires.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if r < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            loge!("ikernel: pen: poll: {}", std::io::Error::last_os_error());
            break;
        }
        if fds[1].revents != 0 {
            break;
        }
        let now = xh_core::time::monotonic_ns();
        sink.set_time_ns(now);

        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            logi!("ikernel: pen: device {} is gone", source.device.path);
            break;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            while let Some(n) = evdev::read(raw_fd, &mut raw_events) {
                converted.clear();
                for e in &raw_events[..n] {
                    let ts = e.sec.saturating_mul(1_000_000_000).saturating_add(e.usec.saturating_mul(1_000));
                    converted.push(Event::new(ts, e.kind, e.code, e.value));
                }
                source.feed(&converted, now as i64);
            }
        }
        source.tick(now as i64);

        let (bytes, saw_touch) = sink.drain();
        if !bytes.is_empty() {
            panel.send(&bytes);
            if saw_touch {
                on_touch();
            }
        }
    }

    let cancel = sink.release_on_stop(xh_core::time::monotonic_ns());
    if !cancel.is_empty() {
        panel.send(&cancel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pen::{Axis, DISTANCE, PRESSURE, TILT_X, TILT_Y, X, Y};

    fn s24u_pen_device() -> Device {
        let mut d = Device {
            path: "/dev/input/event11".into(),
            name: "sec_e-pen".into(),
            rubber: true,
            stylus: true,
            garage: true,
            pen_out: true,
            ..Device::default()
        };
        d.axis[X] = Axis::new(0, 7229, 0);
        d.axis[Y] = Axis::new(0, 15662, 0);
        d.axis[PRESSURE] = Axis::new(0, 4095, 0);
        d.axis[DISTANCE] = Axis::new(0, 255, 0);
        d.axis[TILT_X] = Axis::new(-63, 63, 0);
        d.axis[TILT_Y] = Axis::new(-63, 63, 0);
        d
    }

    fn decode_client_msgs(b: &[u8]) -> Vec<wire::ClientMsg> {
        let mut out = Vec::new();
        let mut i = 0;
        while let Some((m, n)) = wire::ClientMsg::decode(&b[i..]).unwrap() {
            out.push(m);
            i += n;
        }
        out
    }

    #[test]
    fn coordinate_mapping_and_rotation_mirror() {
        let d = s24u_pen_device();
        let (rot, _) = pen::rotation(None, &d, 1440, 3120);
        assert_eq!(rot, 0, "S24 Ultra sec_e-pen portrait matches panel aspect");

        let mut st = pen::State { tool: true, touch: true, ..pen::State::default() };
        st.value[X] = 7229 / 2;
        st.value[Y] = 15662 / 4;
        st.value[PRESSURE] = 2048;
        st.value[TILT_X] = 30;
        st.value[TILT_Y] = -15;

        let s0 = pen::sample_of(&d, 0, false, &st);
        let r0 = PenWireRecord::from_sample(&s0);
        assert!((r0.x - 0.5).abs() < 0.01);
        assert!((r0.y - 0.25).abs() < 0.01);
        assert!((r0.pressure - 0.5).abs() < 0.01);
        assert_eq!(r0.distance, 0.0);
        assert_eq!((r0.tilt_x, r0.tilt_y), (30.0, -15.0));

        // 90° clockwise rotation maps (x, y) -> (1 - y, x).
        let s90 = pen::sample_of(&d, 90, false, &st);
        let r90 = PenWireRecord::from_sample(&s90);
        assert!((r90.x - 0.75).abs() < 0.01);
        assert!((r90.y - 0.5).abs() < 0.01);

        // Horizontal mirror maps x -> 1 - x and flips tilt_x.
        let sm = pen::sample_of(&d, 0, true, &st);
        let rm = PenWireRecord::from_sample(&sm);
        assert!((rm.x - 0.5).abs() < 0.01);
        assert_eq!(rm.tilt_x, -30.0);
    }

    #[test]
    fn hover_touch_move_lift_and_stop_cancel_in_touch_compat_mode() {
        let sink = Arc::new(PenBridgeSink::new(PenMode::TouchCompat));
        let mut src = Source::new(sink.clone(), s24u_pen_device(), 0, false);
        src.period_ns = 0; // send every frame deterministically in unit test

        // 1. Hovering in range: no IDTC touch emitted.
        sink.set_time_ns(1_000);
        src.feed(
            &[
                Event::new(1_000, EV_ABS, ABS_X, 3614),
                Event::new(1_000, EV_ABS, ABS_Y, 7831),
                Event::new(1_000, EV_ABS, ABS_DISTANCE, 120),
                Event::new(1_000, EV_KEY, BTN_TOOL_PEN, 1),
                Event::new(1_000, EV_SYN, SYN_REPORT, 0),
            ],
            1_000,
        );
        let (bytes, saw) = sink.drain();
        assert!(bytes.is_empty() && !saw, "hover must not emit fake finger down");

        // 2. Tip touches down -> IDTM + IDTC(slot 4, Down).
        sink.set_time_ns(2_000);
        src.feed(
            &[
                Event::new(2_000, EV_ABS, ABS_PRESSURE, 1024),
                Event::new(2_000, EV_KEY, BTN_TOUCH, 1),
                Event::new(2_000, EV_SYN, SYN_REPORT, 0),
            ],
            2_000,
        );
        let (bytes, saw) = sink.drain();
        assert!(saw);
        let msgs = decode_client_msgs(&bytes);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0], wire::ClientMsg::Time(2_000));
        match msgs[1] {
            wire::ClientMsg::Touch { finger, phase, x, y } => {
                assert_eq!(finger, PEN_TOUCH_SLOT);
                assert_eq!(phase, Phase::Down as u32);
                assert!((x - 0.5).abs() < 0.01 && (y - 0.5).abs() < 0.01);
            }
            other => panic!("unexpected msg: {other:?}"),
        }

        // 3. Move while touching -> IDTC(slot 4, Move).
        sink.set_time_ns(3_000);
        src.feed(&[Event::new(3_000, EV_ABS, ABS_X, 7229), Event::new(3_000, EV_SYN, SYN_REPORT, 0)], 3_000);
        let (bytes, saw) = sink.drain();
        assert!(saw);
        let msgs = decode_client_msgs(&bytes);
        assert!(matches!(
            msgs[1],
            wire::ClientMsg::Touch { finger: PEN_TOUCH_SLOT, phase, x, .. }
                if phase == Phase::Move as u32 && (x - 1.0).abs() < 0.01
        ));

        // 4. Lift tip while still hovering -> IDTC(slot 4, Up).
        sink.set_time_ns(4_000);
        src.feed(
            &[
                Event::new(4_000, EV_ABS, ABS_PRESSURE, 0),
                Event::new(4_000, EV_KEY, BTN_TOUCH, 0),
                Event::new(4_000, EV_SYN, SYN_REPORT, 0),
            ],
            4_000,
        );
        let (bytes, saw) = sink.drain();
        assert!(!saw);
        let msgs = decode_client_msgs(&bytes);
        assert!(matches!(
            msgs[1],
            wire::ClientMsg::Touch { finger: PEN_TOUCH_SLOT, phase, .. } if phase == Phase::Up as u32
        ));

        // 5. Leave range -> no duplicate Up.
        sink.set_time_ns(5_000);
        src.feed(&[Event::new(5_000, EV_KEY, BTN_TOOL_PEN, 0), Event::new(5_000, EV_SYN, SYN_REPORT, 0)], 5_000);
        let (bytes, _) = sink.drain();
        assert!(bytes.is_empty());

        // 6. Tip down followed by stop -> release_on_stop emits Cancel.
        sink.set_time_ns(6_000);
        src.feed(
            &[
                Event::new(6_000, EV_KEY, BTN_TOOL_PEN, 1),
                Event::new(6_000, EV_KEY, BTN_TOUCH, 1),
                Event::new(6_000, EV_ABS, ABS_PRESSURE, 2000),
                Event::new(6_000, EV_SYN, SYN_REPORT, 0),
            ],
            6_000,
        );
        let _ = sink.drain();
        let cancel = sink.release_on_stop(7_000);
        let msgs = decode_client_msgs(&cancel);
        assert!(matches!(
            msgs[1],
            wire::ClientMsg::Touch { finger: PEN_TOUCH_SLOT, phase, .. } if phase == Phase::Cancel as u32
        ));
    }

    #[test]
    fn stylus_wire_record_round_trips_hover_pressure_tilt_and_barrel() {
        let sink = Arc::new(PenBridgeSink::new(PenMode::StylusWire));
        let mut src = Source::new(sink.clone(), s24u_pen_device(), 0, false);
        src.period_ns = 0;

        // Hover frame with barrel button pressed.
        sink.set_time_ns(10_000);
        src.feed(
            &[
                Event::new(10_000, EV_ABS, ABS_X, 1807),
                Event::new(10_000, EV_ABS, ABS_Y, 3915),
                Event::new(10_000, EV_ABS, ABS_DISTANCE, 128),
                Event::new(10_000, EV_ABS, ABS_TILT_X, 20),
                Event::new(10_000, EV_ABS, ABS_TILT_Y, -10),
                Event::new(10_000, EV_KEY, BTN_STYLUS, 1),
                Event::new(10_000, EV_KEY, BTN_TOOL_PEN, 1),
                Event::new(10_000, EV_SYN, SYN_REPORT, 0),
            ],
            10_000,
        );
        let (bytes, saw) = sink.drain();
        assert!(saw);
        assert_eq!(bytes.len(), 20 + 40);
        assert_eq!(wire::ClientMsg::decode(&bytes[..20]), Ok(Some((wire::ClientMsg::Time(10_000), 20))));
        let rec = PenWireRecord::decode(bytes[20..60].try_into().unwrap()).unwrap();
        assert_eq!(rec.flags, PEN_FLAG_IN_RANGE | PEN_FLAG_BARREL);
        assert!((rec.x - 0.25).abs() < 0.01 && (rec.y - 0.25).abs() < 0.01);
        assert_eq!(rec.pressure, 0.0);
        assert!(rec.distance > 0.45 && rec.distance < 0.55);
        assert_eq!((rec.tilt_x, rec.tilt_y), (20.0, -10.0));

        // Contact frame with pressure.
        sink.set_time_ns(20_000);
        src.feed(
            &[
                Event::new(20_000, EV_ABS, ABS_PRESSURE, 4095),
                Event::new(20_000, EV_KEY, BTN_TOUCH, 1),
                Event::new(20_000, EV_SYN, SYN_REPORT, 0),
            ],
            20_000,
        );
        let (bytes, saw) = sink.drain();
        assert!(saw);
        let rec = PenWireRecord::decode(bytes[20..60].try_into().unwrap()).unwrap();
        assert_eq!(rec.flags, PEN_FLAG_IN_RANGE | PEN_FLAG_TOUCH | PEN_FLAG_BARREL);
        assert!((rec.pressure - 1.0).abs() < 0.001);
        assert_eq!(rec.distance, 0.0);
    }

    #[test]
    fn side_keys_and_multitouch_are_never_taken_as_pen() {
        let set_bit = |bits: &mut [u8], code: u16| bits[(code / 8) as usize] |= 1 << (code % 8);
        let mut keys = [0u8; 96];
        let mut abs = [0u8; 16];
        set_bit(&mut keys, BTN_TOOL_PEN);
        set_bit(&mut abs, ABS_X);
        set_bit(&mut abs, ABS_Y);
        set_bit(&mut abs, ABS_PRESSURE);
        assert!(pen::rank("sec_e-pen", &keys, &abs).is_ok());

        for side_key in [KEY_POWER, KEY_VOLUMEUP, KEY_VOLUMEDOWN] {
            let mut k = keys;
            set_bit(&mut k, side_key);
            assert!(pen::rank("sec_e-pen", &k, &abs).is_err(), "side key {side_key} must never be taken");
        }
        let mut mt_abs = abs;
        set_bit(&mut mt_abs, ABS_MT_POSITION_X);
        assert!(pen::rank("sec_touchscreen", &keys, &mt_abs).is_err(), "multitouch must never be taken");
    }
}
