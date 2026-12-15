// SPDX-License-Identifier: MIT
//! The brightness bridge's session (brightness.c's second half): the panel's worker, the touch IC, the light sensor.

use super::{level_of, map, AlsFrame, FULL, TREBLE_NAMES};
use crate::hw::{self, Backend, Bridge};
use crate::{br_error, br_info};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};

/// Default slider-scale dim ceiling (`0..=FULL`) applied while an OLED panel is in Always-On Display (AOD) mode.
/// Matches `runtime/xnuhost/src/ikernel_host/bridge.rs` (`AOD_DIM_LEVEL = 4096`, ~0.4% squared luminance; dimmer
/// CoreBrightness `brightness-nits` requests pass through untouched).
pub const AOD_DIM_LEVEL_DEFAULT: u32 = 4096;

/// Three-state display power model matching `ikernel` `MSG_POWER` / `hostlink::power_mode`:
/// `Off` (0: panel at floor, touch IC asleep with DT2W LPM), `On` (1: active brightness, touch IC awake),
/// `Aod` (2: OLED Always-On dimmed ceiling, touch IC kept awake for instant tap-to-wake; falls back to `Off` on
/// non-OLED LCD panels).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum DisplayPower {
    Off = 0,
    #[default]
    On = 1,
    Aod = 2,
}

impl DisplayPower {
    /// Decodes a wire power-mode byte (`0` = Off, `2` = Aod, anything else = On).
    pub fn from_wire(raw: u8) -> Self {
        match raw {
            0 => Self::Off,
            2 => Self::Aod,
            _ => Self::On,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Aod => "aod",
        }
    }
}

/// Whether iOS's display is currently lit (`On` or `Aod`; updated by [`Bright::display`] / [`Bright::display_power`]).
pub static DISPLAY_ON: AtomicBool = AtomicBool::new(true);
/// Current three-state display power mode (`DisplayPower as u8`).
pub static DISPLAY_POWER: AtomicU8 = AtomicU8::new(DisplayPower::On as u8);

/// Returns whether iOS's display is currently lit (`On` or `Aod`).
pub fn display_on() -> bool {
    DISPLAY_ON.load(Ordering::Relaxed)
}

/// Returns the current three-state display power mode (`Off`, `On`, or `Aod`).
pub fn display_power() -> DisplayPower {
    DisplayPower::from_wire(DISPLAY_POWER.load(Ordering::Relaxed))
}

/// Returns whether the display is currently in Always-On Display (`DisplayPower::Aod`) mode.
pub fn is_aod() -> bool {
    display_power() == DisplayPower::Aod
}
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use xh_core::thread::lock;
use xh_core::{evdev, parse};

const STEP: Duration = Duration::from_millis(16);
const TOUCH_MAX: usize = 4;
/// No report for this long: the sensor was turned off under us.
const ALS_STALE_MS: u64 = 3000;

/// For the tests: called for every write, in order: ("panel", value) and ("touch", "2,0" ...). None on the phone.
pub type TraceFn = Arc<dyn Fn(&str, &str) + Send + Sync>;
/// The light sensor's listener; runs on the sensor's thread.
pub type AlsFn = Arc<dyn Fn(&AlsSample) + Send + Sync>;

/// How the bridge opens. `Options::default()` is the phone's paths and no environment; [`Options::from_env`] is what
/// xnuhost opens with (C: `br_bright_open(NULL)`).
#[derive(Clone, Default)]
pub struct Options {
    /// None: /sys/class/backlight
    pub backlight_dir: Option<PathBuf>,
    /// None: /dev/input
    pub input_dir: Option<PathBuf>,
    /// None: /sys/class/input
    pub input_sysfs: Option<PathBuf>,
    /// None: als_rear
    pub als_name: Option<String>,
    /// None: /sys/class/sec (the touch IC's power state, README.md)
    pub touch_dir: Option<PathBuf>,
    /// 0: 50. The slider's start when One UI left the panel at 0 (ONEIOS_BRIGHT_START)
    pub start_percent: u32,
    /// The IC is not put to sleep at iOS's display off (ONEIOS_TSP_OFF=0)
    pub no_touch_off: bool,
    /// Enable Samsung `sec_touchscreen` hardware double-tap wake (`aot_enable,1` on `<tsp>/cmd`) so screen-off
    /// `1,0`/`1,1` puts the touch IC into LPM listening for `KEY_WAKEUP` instead of deep power-off
    /// (ONEIOS_TOUCH_WAKE_GESTURE=1, default on via `from_env()`).
    pub aot_enable: bool,
    /// A non-zero level iOS sets while its display is off is held for the display on, not written to the panel
    /// (ONEIOS_BRIGHTNESS_HOLD_OFF=1; off by default: the S24 Ultra writes it as before until an A/B phone boot).
    /// Clysmic590/OneIOS-s25plus (ddb13693): on its S25+ iOS sent the lock screen's level after its display off, which
    /// lit the panel of a locked phone, and a trailing 0 then took the level the wake came back to.
    pub hold_off: bool,
    /// Also the S Pen's IC, <touch_dir>/sec_epen/enabled, as the touch IC (ONEIOS_PEN_IC=1: xnuhost sets it when it
    /// gives the guest the host's pen, pen=auto; docs/hardware.md 7f)
    pub pen_ic: bool,
    /// 0: ceiling(max_brightness) (ONEIOS_BRIGHT_MAX)
    pub ceiling: u32,
    /// 0: 1 (ONEIOS_BRIGHT_MIN)
    pub floor: u32,
    /// 0: 500, what iOS is told the top is (ONEIOS_BRIGHT_NITS)
    pub max_nits: u32,
    /// 0: 1000, uncalibrated (ONEIOS_ALS_SCALE)
    pub als_millilux_per_count: u32,
    pub no_als: bool,
    /// The light comes from elsewhere ([`Bright::als_feed`]: the sensor hub's front sensor, runtime/bridges/sensors), not
    /// from the evdev sensor: its description for the log. The evdev sensor is then not opened.
    pub als_external: Option<String>,
    /// Explicit OLED Always-On Display override (`ONEIOS_AOD=0|1|auto`). `None` auto-detects OLED / LTPO panels
    /// (Galaxy S23/S24/S25/S26, Fold5/6/7, Flip5/6/7, and panels advertising OLED/LTPO sysfs nodes) and keeps AOD
    /// disabled on non-OLED LCD panels so an LCD backlight is never left lit while locked.
    pub oled_aod: Option<bool>,
    /// Slider-scale ceiling (`0..=FULL`) applied in OLED AOD mode (`ONEIOS_AOD_DIM_LEVEL`, 0 => [`AOD_DIM_LEVEL_DEFAULT`]).
    pub aod_dim_level: u32,
    /// None: /sys/class/lcd/panel (Samsung/Android panel capability sysfs probed read-only for OLED/LTPO detection).
    pub lcd_dir: Option<PathBuf>,
    /// Optional model/codename override for OLED detection in host tests (None reads host properties on Android).
    pub device_model: Option<String>,
    /// Samsung, Treble; Unset: the process's hw-backend
    pub backend: Backend,
    pub trace: Option<TraceFn>,
}

/// C's strtoul(text, NULL, 10) of a variable that is set and not empty; else `fallback`.
fn env_u32(name: &str, fallback: u32) -> u32 {
    match std::env::var(name) {
        Ok(text) if !text.is_empty() => parse::strtoul(&text, 10).map_or(0, |(v, _)| v as u32),
        _ => fallback,
    }
}

fn env_opt_bool(name: &str) -> Option<bool> {
    let raw = std::env::var(name).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        None
    } else if matches!(trimmed.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes") {
        Some(true)
    } else if matches!(trimmed.to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no") {
        Some(false)
    } else {
        None
    }
}

impl Options {
    /// The phone's paths, with ONEIOS_BRIGHT_MAX, _MIN, _NITS, _START, ONEIOS_ALS_SCALE, ONEIOS_TSP_OFF, ONEIOS_PEN_IC,
    /// ONEIOS_BRIGHTNESS_HOLD_OFF, ONEIOS_AOD, ONEIOS_AOD_DIM_LEVEL.
    pub fn from_env() -> Options {
        Options {
            ceiling: env_u32("ONEIOS_BRIGHT_MAX", 0),
            floor: env_u32("ONEIOS_BRIGHT_MIN", 0),
            max_nits: env_u32("ONEIOS_BRIGHT_NITS", 0),
            als_millilux_per_count: env_u32("ONEIOS_ALS_SCALE", 0),
            start_percent: env_u32("ONEIOS_BRIGHT_START", 0),
            no_touch_off: env_u32("ONEIOS_TSP_OFF", 1) == 0,
            aot_enable: env_u32("ONEIOS_TOUCH_WAKE_GESTURE", 1) != 0,
            pen_ic: env_u32("ONEIOS_PEN_IC", 0) == 1,
            hold_off: env_u32("ONEIOS_BRIGHTNESS_HOLD_OFF", 0) == 1,
            oled_aod: env_opt_bool("ONEIOS_AOD"),
            aod_dim_level: env_u32("ONEIOS_AOD_DIM_LEVEL", 0),
            ..Options::default()
        }
    }
}

/// One light sensor reading as sent to the listener.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlsSample {
    pub millilux: u32,
    pub clear: u32,
    pub ir: u32,
    pub uv: u32,
}

/// What the bridge found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pub panel: bool,
    pub als: bool,
    /// The brightness file.
    pub node: String,
    /// The event device.
    pub als_node: String,
    pub max_brightness: u32,
    pub floor: u32,
    pub ceiling: u32,
    /// One UI's value, read at open and written back at close.
    pub saved: u32,
    pub max_nits: u32,
    /// The node's value iOS starts from: saved, or the start level when saved is 0.
    pub start: u32,
    /// Touch ICs found (sec_touchscreen).
    pub touch_nodes: usize,
    /// Of those, the S Pen's IC (sec_epen; only with pen_ic).
    pub pen_nodes: usize,
    /// Whether the panel was detected (or explicitly configured) as OLED / LTPO.
    pub oled_panel: bool,
    /// Whether Always-On Display (`DisplayPower::Aod`) is active on this panel (false falls back to `Off` on LCD).
    pub aod_supported: bool,
    /// Samsung or Treble: the form in use.
    pub backend: Backend,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TouchRequest {
    #[default]
    None,
    Sleep,
    Wake,
}

/// The panel worker's state, under the lock.
struct State {
    stop: bool,
    pending: bool,
    batch_until: Option<Instant>,
    linear: bool,
    /// The fade, on the level scale.
    from: u32,
    target: u32,
    fade_ms: u32,
    /// Where the fade is now.
    level: u32,
    started: Instant,
    /// Temporary external slider-scale cap ([`Bright::set_output_cap`]).
    output_cap: Option<u32>,
    /// Always-On Display dim ceiling active while `power == DisplayPower::Aod`.
    aod_cap: Option<u32>,
    /// What the worker does to the IC next.
    touch_request: TouchRequest,
    /// iOS's display power, as its framebuffer asked.
    display_on: bool,
    /// Three-state display power (`Off`, `On`, `Aod`).
    power: DisplayPower,
    /// The level before the display went off or into AOD: where it comes back on.
    lit_level: u32,
    lit_linear: bool,
}

/// The touch IC (Samsung's sec input class): its power state follows the display's.
#[derive(Default)]
struct Touch {
    /// Each IC's `enabled` file.
    nodes: Vec<PathBuf>,
    on: bool,
    failures: u32,
}

/// What the panel worker shares with the session.
struct Panel {
    file: Option<File>,
    floor: u32,
    ceiling: u32,
    /// The node's value written last.
    written: AtomicU32,
    /// The brightness file's path, for the log.
    node: String,
    /// Writes to it that failed since the last one that did not (logged at the first and every 64th).
    failures: AtomicU32,
    /// Options.hold_off (ONEIOS_BRIGHTNESS_HOLD_OFF=1).
    hold_off: bool,
    /// Slider-scale dim ceiling used during OLED Always-On Display (`DisplayPower::Aod`).
    aod_dim_level: u32,
    state: Mutex<State>,
    wake: Condvar,
    touch: Mutex<Touch>,
    /// iOS's display off puts the IC to sleep.
    touch_sleep: bool,
    trace: Option<TraceFn>,
}

impl Panel {
    fn trace(&self, what: &str, value: &str) {
        if let Some(trace) = &self.trace {
            trace(what, value);
        }
    }

    fn write(&self, value: u32) {
        if value == self.written.load(Ordering::Relaxed) {
            return;
        }
        self.trace("panel", &value.to_string());
        let text = format!("{value}\n");
        if let Some(file) = &self.file {
            match file.write_at(text.as_bytes(), 0) {
                Ok(n) if n == text.len() => {
                    self.written.store(value, Ordering::Relaxed);
                    self.failures.store(0, Ordering::Relaxed);
                }
                // Always on, and cheap: the first failure and every 64th after it (a fade writes every 16 ms). A
                // failed panel write was silent, so a dark or stuck panel had no line saying why (the S25+ fork,
                // Clysmic590/OneIOS-s25plus ddb13693). `written` stays, so the next write of the value tries again.
                result => {
                    if self.failures.fetch_add(1, Ordering::Relaxed).is_multiple_of(64) {
                        let why = match result {
                            Err(e) => xh_core::sys::error_text(&e),
                            Ok(n) => format!("{n} of {} bytes written", text.len()),
                        };
                        br_error!("brightness: panel write {} <- {value}: {why}", self.node);
                    }
                }
            }
        }
    }

    /// What One UI's input HAL writes at a panel power change: "<display state>,<event>", state 2 on / 1 off, event 0
    /// early then 1 late. On: only after the backlight is not 0. A write that fails is logged (the first three) and
    /// nothing else changes.
    fn touch_power(&self, on: bool) {
        let mut touch = lock(&self.touch);
        let state = if on { 2 } else { 1 };
        for i in 0..touch.nodes.len() {
            for event in 0..2 {
                self.trace("touch", &format!("{state},{event}"));
                if let Err(e) = write_text(&touch.nodes[i], &format!("{state},{event}\n")) {
                    touch.failures += 1;
                    if touch.failures <= 3 {
                        br_error!(
                            "brightness: touch: {} <- {state},{event}: {}",
                            touch.nodes[i].display(),
                            xh_core::sys::error_text(&e)
                        );
                    }
                }
            }
        }
        touch.on = on;
    }

    fn worker(&self) {
        let mut s = lock(&self.state);
        while !s.stop {
            if !s.pending && s.touch_request == TouchRequest::None {
                s = self.wake.wait(s).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            if let Some(deadline) = s.batch_until {
                if let Some(left) = deadline.checked_duration_since(Instant::now()) {
                    if s.touch_request == TouchRequest::None && s.power == DisplayPower::On {
                        s = self.wake.wait_timeout(s, left).unwrap_or_else(PoisonError::into_inner).0;
                        continue;
                    }
                }
                s.batch_until = None;
            }
            let touch = std::mem::take(&mut s.touch_request);
            let step = s.pending;
            let (mut value, mut more) = (0, false);
            if step {
                let elapsed = u32::try_from(s.started.elapsed().as_millis()).unwrap_or(u32::MAX);
                s.level = super::fade_at(s.from, s.target, elapsed, s.fade_ms);
                if s.level == s.target {
                    s.pending = false;
                }
                value = map(s.level, s.linear, self.floor, self.ceiling);
                let effective_cap = match (s.output_cap, s.aod_cap) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                };
                if let Some(cap) = effective_cap {
                    value = value.min(map(cap, false, self.floor, self.ceiling));
                }
                more = s.pending;
            }
            drop(s);
            // The touch IC follows iOS's display power (display()), never the backlight's level: asleep only when iOS
            // turns its display off, woken at every display on and at every power-key press (key()). Off: the IC
            // first, then the backlight. On: the backlight first.
            if touch == TouchRequest::Sleep && self.touch_sleep && lock(&self.touch).on {
                self.touch_power(false);
            }
            if step {
                self.write(value); // outside the lock: set() never waits for the panel
            }
            if touch == TouchRequest::Wake {
                self.touch_power(true);
            }
            if more {
                thread::sleep(STEP);
            }
            s = lock(&self.state);
        }
    }
}

/// The external light source ([`Bright::als_feed`]).
struct ExtAls {
    listener: Mutex<Option<AlsFn>>,
    sent: Mutex<Option<(u32, Instant)>>,
}

/// The light sensor, shared with its worker.
struct Als {
    file: File,
    /// Its `enable` file, when writable.
    enable: Option<PathBuf>,
    enabled_here: AtomicBool,
    scale: u32,
    stop: AtomicBool,
    listener: Mutex<Option<AlsFn>>,
}

impl Als {
    fn enable(&self) {
        if let Some(path) = &self.enable {
            if write_text(path, "1\n").is_ok() {
                self.enabled_here.store(true, Ordering::Relaxed);
            }
        }
    }

    fn worker(&self) {
        let mut frame = AlsFrame::default();
        let start = Instant::now();
        let now_ms = || start.elapsed().as_millis() as u64;
        let (mut last_sent, mut sent_at, mut sent) = (0u32, 0u64, false);
        let (mut heard_at, mut enabled_at) = (0u64, 0u64);
        let mut events = [evdev::InputEvent::default(); 32];
        while !self.stop.load(Ordering::Relaxed) {
            let listener = lock(&self.listener).clone();
            let ready = poll_in(&self.file, 200);
            let now = now_ms();
            match ready {
                Ready::In => {
                    let n = evdev::read(self.file.as_raw_fd(), &mut events).unwrap_or(0);
                    for ev in &events[..n] {
                        if !frame.feed(ev.kind, ev.code, ev.value) {
                            continue;
                        }
                        heard_at = now;
                        let millilux = frame.millilux(self.scale);
                        if let Some(f) = &listener {
                            if !sent || super::als_changed(last_sent, millilux, (now - sent_at) as u32) {
                                f(&AlsSample { millilux, clear: frame.clear, ir: frame.ir, uv: frame.uv });
                                (last_sent, sent_at, sent) = (millilux, now, true);
                            }
                        }
                    }
                }
                Ready::Gone => {
                    br_error!("brightness: the light sensor's device went away");
                    break;
                }
                Ready::Timeout => {}
            }
            // The camera HAL turns the same sensor on and off (its flicker detection): turn it on again.
            if now - heard_at > ALS_STALE_MS && now - enabled_at > ALS_STALE_MS {
                self.enable();
                enabled_at = now;
            }
        }
    }
}

/// An open bridge. Dropping it (or [`Bright::close`]) writes One UI's value back (the start value when that was 0),
/// wakes the touch IC, and turns the sensor off if this session turned it on. Within 300 ms.
pub struct Bright {
    info: Info,
    panel: Arc<Panel>,
    panel_thread: Mutex<Option<JoinHandle<()>>>,
    als: Option<Arc<Als>>,
    als_thread: Mutex<Option<JoinHandle<()>>>,
    /// The external light source's listener and what was sent last (millilux, when)
    ext: Option<ExtAls>,
    /// [`Bright::shutdown`] ran (it runs once)
    shut: AtomicBool,
}

impl Bright {
    /// Opens the panel's node and the light sensor. None (with a log line) when neither is there. The light sensor is
    /// turned on through its `enable` file if it was off, and turned off again at close.
    pub fn open(o: &Options) -> Option<Bright> {
        let mut info = Info { max_nits: if o.max_nits != 0 { o.max_nits } else { 500 }, ..Info::default() };
        let als_scale = if o.als_millilux_per_count != 0 { o.als_millilux_per_count } else { 1000 };
        let dir = o.backlight_dir.clone().unwrap_or_else(|| "/sys/class/backlight".into());
        info.backend = hw::select(Bridge::Backlight, o.backend);
        let mut treble = info.backend == Backend::Treble;
        let mut found = if treble { panel_find_named(&dir) } else { panel_find(&dir) };
        if found.is_err() && treble {
            let what = format!(
                "no backlight class device panel0-backlight, panel1-backlight, backlight, lcd-backlight or panel with \
                 a max_brightness under {}",
                cut(&dir.display().to_string(), 200)
            );
            if !hw::missing(Bridge::Backlight, &what) {
                return None;
            }
            treble = false; // hw-backend-fallback=1: the samsung form, all of it
            info.backend = Backend::Samsung;
            found = panel_find(&dir);
        }
        let mut file = None;
        let mut panel_error = io::Error::from_raw_os_error(libc::ENOENT);
        let mut bl_power_node: Option<PathBuf> = None;
        let mut panel_dir: Option<PathBuf> = None;
        match found {
            Ok((node, max)) => {
                info.node = node.display().to_string();
                info.max_brightness = max;
                panel_dir = node.parent().map(Path::to_path_buf);
                if treble {
                    bl_power_node = Some(node.with_file_name("bl_power"));
                }
                match read_u32(&node).and_then(|saved| Ok((saved, OpenOptions::new().write(true).open(&node)?))) {
                    Ok((saved, f)) => {
                        info.saved = saved;
                        file = Some(f);
                    }
                    Err(e) => panel_error = e,
                }
            }
            Err(e) => panel_error = e,
        }
        let (oled_panel, aod_supported, aod_why) = detect_oled_aod(o, panel_dir.as_deref());
        info.oled_panel = oled_panel;
        info.aod_supported = aod_supported;
        let aod_dim_level = if o.aod_dim_level != 0 { o.aod_dim_level.min(FULL) } else { AOD_DIM_LEVEL_DEFAULT };
        if file.is_some() {
            // Samsung's doubled ranges end at the manual maximum; the treble backend takes the class device's range
            // whole.
            let top = if treble { info.max_brightness } else { super::ceiling(info.max_brightness) };
            info.ceiling = if o.ceiling != 0 && o.ceiling <= info.max_brightness { o.ceiling } else { top };
            info.floor = (if o.floor != 0 { o.floor } else { 1 }).min(info.ceiling);
            info.start = info.saved;
        }
        let panel = Arc::new(Panel {
            file,
            floor: info.floor,
            ceiling: info.ceiling,
            written: AtomicU32::new(info.saved),
            node: info.node.clone(),
            failures: AtomicU32::new(0),
            hold_off: o.hold_off,
            aod_dim_level,
            state: Mutex::new(State {
                stop: false,
                pending: false,
                batch_until: None,
                linear: false,
                from: 0,
                target: 0,
                fade_ms: 0,
                level: 0,
                started: Instant::now(),
                output_cap: None,
                aod_cap: None,
                touch_request: TouchRequest::None,
                display_on: true, // iOS draws from its start; its framebuffer says when it turns off
                power: DisplayPower::On,
                lit_level: 0,
                lit_linear: false,
            }),
            wake: Condvar::new(),
            touch: Mutex::default(),
            touch_sleep: !o.no_touch_off,
            trace: o.trace.clone(),
        });
        DISPLAY_ON.store(true, Ordering::Relaxed);
        DISPLAY_POWER.store(DisplayPower::On as u8, Ordering::Relaxed);
        let mut bright = Bright {
            info,
            panel,
            panel_thread: Mutex::new(None),
            als: None,
            als_thread: Mutex::new(None),
            ext: None,
            shut: AtomicBool::new(false),
        };
        let b = &mut bright;
        let mut bl_unblanked: Option<(PathBuf, u32, Result<(), String>)> = None;
        let mut bl_reapplied = false;
        if b.panel.file.is_some() {
            if treble {
                if let Some(power_path) = bl_power_node.take() {
                    if let Ok(p) = read_u32(&power_path) {
                        if p != 0 {
                            let res = write_text(&power_path, "0\n").map_err(|e| xh_core::sys::error_text(&e));
                            bl_unblanked = Some((power_path, p, res));
                        }
                    }
                }
            }
            if b.info.saved == 0 {
                // One UI left the panel off (the switch blanks it). iOS takes the level it finds as its own, so 0
                // would be a session at the dimmest setting: start from the middle of the slider, and light the panel
                // now.
                let percent = if o.start_percent != 0 && o.start_percent <= 100 { o.start_percent } else { 50 };
                b.info.start = map(FULL * percent / 100, false, b.info.floor, b.info.ceiling);
                b.panel.write(b.info.start);
            } else if treble {
                // On Treble DRM/KMS takeover (e.g. Qualcomm msm-4.14 SDE + DCS OLED panel), stopping HWC and running
                // SETCRTC resets the panel hardware's DBV register (DCS 0x51 = 0) while sysfs `brightness` still reads
                // Android's previous non-zero value. Force a real sysfs transition (nudge by 1 then back to `target`)
                // so drivers that cache `bl_last_level` still push DBV to the freshly enabled panel.
                b.panel.written.store(u32::MAX, Ordering::Relaxed);
                let target = b.info.start.clamp(b.info.floor, b.info.ceiling);
                if b.info.ceiling > b.info.floor {
                    let nudge = if target > b.info.floor { target - 1 } else { target + 1 };
                    b.panel.write(nudge);
                }
                b.panel.write(target);
                bl_reapplied = true;
            }
            let level = level_of(b.info.start, b.info.floor, b.info.ceiling);
            {
                let mut s = lock(&b.panel.state);
                s.level = level;
                s.target = level;
            }
            let panel = Arc::clone(&b.panel);
            match thread::Builder::new().name("brightness".into()).spawn(move || panel.worker()) {
                Ok(handle) => {
                    *lock(&b.panel_thread) = Some(handle);
                    b.info.panel = true;
                }
                Err(e) => panel_error = e,
            }
        }
        // The touch IC, before any request can reach the worker: One UI may have left it off, and nothing in a
        // session wakes it.
        let touch_dir = o.touch_dir.clone().unwrap_or_else(|| "/sys/class/sec".into());
        {
            let mut touch = lock(&b.panel.touch);
            if !treble {
                touch.nodes = touch_find(&touch_dir);
            }
            b.info.touch_nodes = touch.nodes.len();
            // The S Pen's IC beside them (pen_find): woken, slept and woken again with the touch IC, in the same
            // writes.
            if !treble && o.pen_ic && touch.nodes.len() < TOUCH_MAX {
                if let Some(pen) = pen_find(&touch_dir) {
                    touch.nodes.push(pen);
                    b.info.pen_nodes = 1;
                }
            }
        }
        let touch_dir_text = touch_dir.display().to_string();
        if treble {
            br_info!(
                "brightness: touch: treble: no vendor-neutral power node for the touch IC: left alone (the panel \
                 driver's own)"
            );
        } else if b.info.touch_nodes != 0 || b.info.pen_nodes != 0 {
            b.panel.touch_power(true);
            if b.info.touch_nodes != 0 {
                if o.aot_enable {
                    let nodes: Vec<PathBuf> = lock(&b.panel.touch).nodes[..b.info.touch_nodes].to_vec();
                    for node in nodes {
                        if let Some(cmd) = tsp_cmd_for(&node) {
                            b.panel.trace("tsp_cmd", "aot_enable,1");
                            match write_text(&cmd, "aot_enable,1\n") {
                                Ok(()) => br_info!(
                                    "brightness: touch: hardware double-tap wake enabled (aot_enable,1 -> {})",
                                    cmd.display()
                                ),
                                Err(e) => br_error!(
                                    "brightness: touch: {} <- aot_enable,1: {}",
                                    cmd.display(),
                                    xh_core::sys::error_text(&e)
                                ),
                            }
                        }
                    }
                }
                br_info!(
                    "brightness: touch: {} IC{} under {touch_dir_text} ({}) woken; {}",
                    b.info.touch_nodes,
                    if b.info.touch_nodes > 1 { "s" } else { "" },
                    lock(&b.panel.touch).nodes[0].display(),
                    if b.panel.touch_sleep {
                        "asleep while iOS's display is off (its framebuffer's power request), woken at display on and \
                         at a power-key press; a brightness of 0 does not sleep it"
                    } else {
                        "kept awake when iOS's display is off (ONEIOS_TSP_OFF=0)"
                    }
                );
            } else {
                br_info!(
                    "brightness: touch: no sec_touchscreen IC under {touch_dir_text}: its power state is left alone"
                );
            }
        } else {
            br_info!("brightness: touch: no sec_touchscreen IC under {touch_dir_text}: its power state is left alone");
        }
        if b.info.pen_nodes != 0 {
            br_info!(
                "brightness: pen: the S Pen's IC ({}) woken (2,0 then 2,1); it sleeps and wakes with the touch IC",
                lock(&b.panel.touch).nodes[b.info.touch_nodes].display()
            );
        } else if o.pen_ic && !treble {
            br_info!(
                "brightness: pen: no writable {touch_dir_text}/sec_epen/enabled of sec_e-pen: the pen IC's power state \
                 is left alone (it may send nothing)"
            );
        }
        if b.info.panel {
            br_info!(
                "brightness: panel on: {}, {}..{} of {} (One UI left {}{}), the slider squared{}; AOD {} ({aod_why}, dim cap {aod_dim_level})",
                b.info.node,
                b.info.floor,
                b.info.ceiling,
                b.info.max_brightness,
                b.info.saved,
                if b.info.saved != 0 { "" } else { ": iOS starts from the start level" },
                if bl_reapplied { ", re-applied after modeset" } else { "" },
                if b.info.aod_supported { "enabled" } else { "disabled" }
            );
            if let Some((path, prev, res)) = bl_unblanked {
                match res {
                    Ok(()) => br_info!("brightness: panel unblanked: {} ({prev} -> 0)", path.display()),
                    Err(why) => br_error!("brightness: panel unblank {} ({prev} -> 0): {why}", path.display()),
                }
            }
            if o.hold_off {
                br_info!(
                    "brightness: ONEIOS_BRIGHTNESS_HOLD_OFF=1: a level iOS sets while its display is off is held for \
                     the display on, not written"
                );
            }
        } else {
            br_error!(
                "brightness: panel off: no writable backlight device under {}: {}",
                dir.display(),
                xh_core::sys::error_text(&panel_error)
            );
        }

        const TREBLE_ALS: &str =
            "brightness: light sensor: treble: missing: the sensors HAL's light sensor (not read by this bridge yet);";
        if let (false, Some(what)) = (o.no_als, &o.als_external) {
            b.info.als = true;
            b.info.als_node = what.clone();
            b.ext = Some(ExtAls { listener: Mutex::new(None), sent: Mutex::new(None) });
            br_info!("brightness: light sensor on: {what} (the evdev sensor is not opened)");
        } else if !o.no_als && !treble {
            b.als_open(o, als_scale);
        } else if !o.no_als && hw::fallback_allowed() {
            br_info!("{TREBLE_ALS} the samsung lookup instead (hw-backend-fallback=1)");
            b.als_open(o, als_scale);
        } else if !o.no_als {
            br_info!("{TREBLE_ALS} off (hw-backend-fallback=0): auto-brightness has no input");
        }
        if !bright.info.panel && !bright.info.als {
            return None; // the drop restores what open changed
        }
        Some(bright)
    }

    fn als_open(&mut self, o: &Options, scale: u32) {
        let dir = o.input_dir.clone().unwrap_or_else(|| "/dev/input".into());
        let name = o.als_name.as_deref().unwrap_or("als_rear");
        let Some((file, node, event)) = als_find(&dir, name) else {
            br_info!(
                "brightness: no light sensor: no input device named {name} under {} (auto-brightness has no input)",
                dir.display()
            );
            return;
        };
        self.info.als_node = node.display().to_string();
        let path =
            o.input_sysfs.clone().unwrap_or_else(|| "/sys/class/input".into()).join(&event).join("device/enable");
        let enable = writable(&path).then_some(path);
        let als = Arc::new(Als {
            file,
            enable,
            enabled_here: AtomicBool::new(false),
            scale,
            stop: AtomicBool::new(false),
            listener: Mutex::new(None),
        });
        if let Some(path) = &als.enable {
            if read_u32(path).map_or(true, |on| on == 0) {
                als.enable();
            }
        }
        let worker = Arc::clone(&als);
        let Ok(handle) = thread::Builder::new().name("brightness-als".into()).spawn(move || worker.worker()) else {
            return;
        };
        *lock(&self.als_thread) = Some(handle);
        self.info.als = true;
        br_info!(
            "brightness: light sensor on: {} ({name}, not grabbed), {scale} millilux per clear count{}",
            self.info.als_node,
            if als.enabled_here.load(Ordering::Relaxed) {
                ", turned on here"
            } else if als.enable.is_some() {
                ", was on"
            } else {
                ", no enable file"
            }
        );
        self.als = Some(als);
    }

    pub fn info(&self) -> Info {
        self.info.clone()
    }

    /// Never blocks: a worker writes the node, in steps of 16 ms when fade_ms is not 0. With ONEIOS_BRIGHTNESS_HOLD_OFF=1
    /// and iOS's display off, nothing is written: a non-zero level becomes the one the display comes back on at, a 0 is
    /// dropped (the panel is already at its floor and the wake keeps the held level).
    pub fn set(&self, level: u32, linear: bool, fade_ms: u32) {
        self.queue_level(level, linear, fade_ms, false);
    }

    /// Coalesce paired native lock brightness targets within one 120 Hz frame.
    pub fn set_native(&self, level: u32, linear: bool, fade_ms: u32) {
        self.queue_level(level, linear, fade_ms, linear && fade_ms == 0 && level != 0 && self.info.aod_supported);
    }

    fn queue_level(&self, level: u32, linear: bool, fade_ms: u32, batch: bool) {
        if !self.info.panel {
            return;
        }
        let mut s = lock(&self.panel.state);
        if self.panel.hold_off && !s.display_on {
            if level != 0 {
                s.lit_level = level.min(FULL);
                s.lit_linear = linear;
            }
            return;
        }
        s.from = s.level;
        s.target = level.min(FULL);
        s.linear = linear;
        s.fade_ms = fade_ms.min(10000);
        s.started = Instant::now();
        if batch && s.power == DisplayPower::On && !s.pending {
            s.batch_until = Some(s.started + Duration::from_millis(8));
        } else if !batch {
            s.batch_until = None;
        }
        s.pending = true;
        self.panel.wake.notify_one();
    }

    /// Set a temporary slider-scale ceiling without changing the guest brightness target.
    pub fn set_output_cap(&self, cap: Option<u32>) {
        let mut s = lock(&self.panel.state);
        let cap = cap.map(|level| level.min(FULL));
        if self.info.panel && s.output_cap != cap {
            s.batch_until = None;
            s.output_cap = cap;
            s.pending = true;
            self.panel.wake.notify_one();
        }
    }

    /// Three-state display power transition (`Off`, `On`, `Aod`).
    ///
    /// - `Off`: sleeps the touch/pen ICs (unless `ONEIOS_TSP_OFF=0`; hardware DT2W `aot_enable,1` remains active), then
    ///   drops the panel to its floor while retaining the pre-off brightness level for wake.
    /// - `Aod`: on OLED / LTPO panels (`info.aod_supported`), caps the panel to `aod_dim_level` (while still honoring
    ///   even dimmer CoreBrightness `brightness-nits`), preserves the pre-AOD brightness level for wake, and keeps the
    ///   touch IC awake for instant tap-to-wake and power-button wake. On non-OLED LCD panels, safely falls back to
    ///   `Off` so an LCD backlight is never left lit while locked.
    /// - `On`: removes any AOD cap, restores the pre-off / pre-AOD brightness when needed, and wakes the touch/pen ICs.
    pub fn display_power(&self, mode: DisplayPower, why: Option<&str>) {
        let requested_aod_blocked = mode == DisplayPower::Aod && !self.info.aod_supported;
        let effective = if requested_aod_blocked { DisplayPower::Off } else { mode };
        {
            let mut s = lock(&self.panel.state);
            let prev = s.power;
            // IDPW and brightness.sock can deliver the same AOD edge in either order. Serialize
            // publication with the worker state and leave the first edge's pending work intact.
            // Repeated On requests still need to wake the touch IC.
            if effective == DisplayPower::Aod && prev == DisplayPower::Aod {
                return;
            }
            DISPLAY_POWER.store(effective as u8, Ordering::Relaxed);
            DISPLAY_ON.store(effective != DisplayPower::Off, Ordering::Relaxed);
            s.batch_until = None;
            s.power = effective;
            s.display_on = effective != DisplayPower::Off;
            match effective {
                DisplayPower::Off => {
                    s.aod_cap = None;
                    if prev != DisplayPower::Off {
                        // Save the active level for wake (preserve pre-AOD lit_level if transitioning Aod -> Off).
                        if prev == DisplayPower::On || s.lit_level == 0 {
                            s.lit_level = s.target;
                            s.lit_linear = s.linear;
                        }
                        s.touch_request = TouchRequest::Sleep;
                        if self.info.panel {
                            s.from = s.level;
                            s.target = 0;
                            s.fade_ms = 0;
                            s.started = Instant::now();
                            s.pending = true;
                        }
                    }
                }
                DisplayPower::Aod => {
                    if prev == DisplayPower::On {
                        s.lit_level = s.target;
                        s.lit_linear = s.linear;
                    }
                    if prev == DisplayPower::Off && self.info.panel && s.target == 0 && s.lit_level != 0 {
                        s.from = s.level;
                        s.target = s.lit_level;
                        s.linear = s.lit_linear;
                    }
                    s.aod_cap = Some(self.panel.aod_dim_level);
                    if self.info.panel {
                        s.from = s.level;
                        s.fade_ms = 0;
                        s.started = Instant::now();
                        s.pending = true;
                    }
                    // Keep touch IC awake during AOD: wake it if coming from full-off; leave it awake from On.
                    if prev == DisplayPower::Off {
                        s.touch_request = TouchRequest::Wake;
                    }
                }
                DisplayPower::On => {
                    let had_aod_cap = s.aod_cap.take().is_some();
                    if prev == DisplayPower::Off && self.info.panel && s.target == 0 && s.lit_level != 0 {
                        s.from = s.level;
                        s.target = s.lit_level;
                        s.linear = s.lit_linear;
                        s.fade_ms = 0;
                        s.started = Instant::now();
                        s.pending = true;
                    } else if prev == DisplayPower::Aod && self.info.panel {
                        // Restore pre-AOD active brightness if iOS dimmed down to AOD level and hasn't sent a
                        // fresh active brightness yet; always clear the AOD cap immediately.
                        // The cap uses the squared slider curve. A linear target can be well
                        // above that ceiling even when its raw number is smaller than the cap.
                        let target = map(s.target, s.linear, self.panel.floor, self.panel.ceiling);
                        let cap = map(self.panel.aod_dim_level, false, self.panel.floor, self.panel.ceiling);
                        if s.lit_level != 0 && target <= cap {
                            s.target = s.lit_level;
                            s.linear = s.lit_linear;
                        }
                        if had_aod_cap || s.target != s.level {
                            s.from = s.level;
                            s.fade_ms = 0;
                            s.started = Instant::now();
                            s.pending = true;
                        }
                    }
                    s.touch_request = TouchRequest::Wake;
                }
            }
            self.panel.wake.notify_one();
        }
        let reason = why.unwrap_or("?");
        match effective {
            DisplayPower::On => br_info!("brightness: iOS's display on ({reason}): the touch IC woken"),
            DisplayPower::Aod => br_info!(
                "brightness: iOS's display aod ({reason}): OLED dim cap {}, touch IC awake",
                self.panel.aod_dim_level
            ),
            DisplayPower::Off => {
                if requested_aod_blocked {
                    br_info!(
                        "brightness: iOS's display aod -> off ({reason}): non-OLED/AOD-disabled panel, {}",
                        if self.panel.touch_sleep {
                            "the touch IC asleep, the panel at its floor"
                        } else {
                            "the panel at its floor (touch-sleep=0)"
                        }
                    );
                } else {
                    br_info!(
                        "brightness: iOS's display off ({reason}){}",
                        if self.panel.touch_sleep {
                            ": the touch IC asleep, the panel at its floor"
                        } else {
                            ": the panel at its floor (touch-sleep=0)"
                        }
                    );
                }
            }
        }
    }

    /// Enters Always-On Display (`DisplayPower::Aod`) on OLED panels (or falls back to `Off` on non-OLED LCD panels).
    pub fn display_aod(&self, why: Option<&str>) {
        self.display_power(DisplayPower::Aod, why);
    }

    /// iOS's display power (its framebuffer's power request, OB_BRIGHT_POWER). Off: the touch IC sleeps (unless
    /// ONEIOS_TSP_OFF=0), then the panel goes to its floor, the level kept. On (every time): the level from before the
    /// off when nothing has set another, then the IC woken. A level of 0 alone does neither: it is a dim panel, not an
    /// off one.
    pub fn display(&self, on: bool, why: Option<&str>) {
        self.display_power(if on { DisplayPower::On } else { DisplayPower::Off }, why);
    }

    /// A press of the power key (xnuhost's evdev reader): the touch IC woken; iOS's display off that may follow sleeps
    /// it.
    pub fn key(&self) {
        if self.info.touch_nodes == 0 && self.info.pen_nodes == 0 {
            return;
        }
        // iOS turns the display on or off next; an off sleeps it again
        lock(&self.panel.state).touch_request = TouchRequest::Wake;
        self.panel.wake.notify_one();
    }

    /// The node's value written last (the saved one before the first set).
    pub fn current(&self) -> u32 {
        self.panel.written.load(Ordering::Relaxed)
    }

    /// Where the panel is now on the slider's scale (the squared curve undone), 0..FULL.
    pub fn level(&self) -> u32 {
        level_of(self.current(), self.info.floor, self.info.ceiling)
    }

    /// The listener runs on the sensor's thread. One listener; None removes it.
    pub fn listen(&self, listener: Option<AlsFn>) {
        if let Some(ext) = &self.ext {
            *lock(&ext.listener) = listener.clone();
        }
        if let Some(als) = &self.als {
            *lock(&als.listener) = listener;
        }
    }

    /// A reading of the external light source (Options::als_external), on the caller's thread: to the listener when it
    /// is the first, changed by a tenth (or 1 lux), or 2 s after the last one sent. No time gate as the evdev sensor's:
    /// the hub reports on change, and a reading held back would stay the guest's last one.
    pub fn als_feed(&self, millilux: u32) {
        let Some(ext) = &self.ext else { return };
        let Some(f) = lock(&ext.listener).clone() else { return };
        let mut sent = lock(&ext.sent);
        let now = Instant::now();
        let send = match *sent {
            None => true,
            Some((last, at)) => {
                now.duration_since(at) >= Duration::from_secs(2) || last.abs_diff(millilux) >= (last / 10).max(1000)
            }
        };
        if send {
            *sent = Some((millilux, now));
            drop(sent);
            f(&AlsSample { millilux, clear: 0, ir: 0, uv: 0 });
        }
    }

    /// Writes One UI's value back (the start value when that was 0), wakes the touch IC, turns the sensor off if this
    /// session turned it on. Within 300 ms. (The same as dropping it.)
    pub fn close(self) {}

    /// What close does, through a shared reference and once (later calls and the drop do nothing more): for xnuhost's
    /// stop, which ends the process without dropping the bridge device that holds this (C: br_bright_close at the
    /// stop). The bridge takes no more requests after it.
    pub fn shutdown(&self) {
        if self.shut.swap(true, Ordering::AcqRel) {
            return;
        }
        lock(&self.panel.state).stop = true;
        self.panel.wake.notify_one();
        if let Some(als) = &self.als {
            als.stop.store(true, Ordering::Relaxed);
        }
        if let Some(handle) = lock(&self.panel_thread).take() {
            let _ = handle.join();
            // One UI's own value; system_server sets it again when it starts. If that was 0, the start value: the
            // return's screen needs a lit panel. Always written: the node may have been set outside the bridge during
            // the session (`oneios-tool phone backlight set N`, or by hand), so the bridge's own last write is not the
            // node's value.
            self.panel.written.store(u32::MAX, Ordering::Relaxed);
            self.panel.write(self.info.start);
        }
        if self.info.touch_nodes != 0 || self.info.pen_nodes != 0 {
            self.panel.touch_power(true); // after the backlight; the return finds the ICs awake
        }
        DISPLAY_POWER.store(DisplayPower::On as u8, Ordering::Relaxed);
        DISPLAY_ON.store(true, Ordering::Relaxed);
        if let Some(handle) = lock(&self.als_thread).take() {
            let _ = handle.join();
        }
        if let Some(als) = &self.als {
            if als.enabled_here.load(Ordering::Relaxed) {
                if let Some(path) = &als.enable {
                    let _ = write_text(path, "0\n");
                }
            }
        }
    }
}

impl Drop for Bright {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---- OLED / LTPO AOD detection (read-only) ------------------------------------------------------

/// Known OLED Android model prefixes and codenames that support Always-On Display safely (Samsung Galaxy S/Fold/Flip/A
/// AMOLED flagships and confirmed DCS OLED ports).
const OLED_MODEL_PREFIXES: &[&str] = &[
    // Galaxy S22 / S23 / S24 / S25 / S26 (base, Plus, Ultra)
    "SM-S901", "SM-S906", "SM-S908", "SM-S911", "SM-S916", "SM-S918", "SM-S921", "SM-S926", "SM-S928", "SM-S931",
    "SM-S936", "SM-S938", "SM-S941", "SM-S946", "SM-S948", // Galaxy Z Fold5 / Fold6 / Fold7
    "SM-F946", "SM-F956", "SM-F966", // Galaxy Z Flip5 / Flip6 / Flip7
    "SM-F731", "SM-F741", "SM-F751", // Galaxy A35 / A55 / A56 AMOLED
    "SM-A356", "SM-A556", "SM-A566", // Pixel OLED flagships & Xiaomi Mi A3 DCS OLED
    "Pixel 6", "Pixel 7", "Pixel 8", "Pixel 9", "Pixel 10", "Mi A3",
];

const OLED_CODENAMES: &[&str] = &[
    "dm1q",
    "dm2q",
    "dm3q", // S23 family
    "e1q",
    "e2q",
    "e3q",
    "e1s",
    "e2s",
    "e3s", // S24 family
    "pa1q",
    "pa2q",
    "pa3q", // S25 family
    "q5q",
    "q6q",
    "q7q", // Fold5/6/7
    "b5q",
    "b6q",
    "b7q",           // Flip5/6/7
    "laurel_sprout", // Mi A3
];

fn model_is_known_oled(model: &str, device: &str) -> bool {
    let m = model.trim();
    if !m.is_empty() && OLED_MODEL_PREFIXES.iter().any(|p| m.len() >= p.len() && m[..p.len()].eq_ignore_ascii_case(p)) {
        return true;
    }
    let d = device.trim();
    !d.is_empty() && OLED_CODENAMES.iter().any(|c| d.eq_ignore_ascii_case(c))
}

fn panel_name_indicates_oled(text: &str) -> Option<bool> {
    let upper = text.to_ascii_uppercase();
    if upper.contains("OLED")
        || upper.contains("AMOLED")
        || upper.contains("LTPO")
        || upper.contains("S6E")
        || upper.contains("AMB")
        || upper.contains("AMS")
        || upper.contains("EA8")
        || upper.contains("NT37")
        || upper.contains("ANA67")
        || upper.contains("RM69")
        || upper.contains("SOFEF")
        || upper.contains("VTDR")
    {
        return Some(true);
    }
    if upper.contains("TFT") || upper.contains("IPS") || upper.contains("PLS") || upper.contains("LCD") {
        return Some(false);
    }
    None
}

/// Probes a panel sysfs directory (e.g. `/sys/class/lcd/panel` or `/sys/class/backlight/panel`) read-only for OLED /
/// LTPO AOD capability markers.
fn probe_sysfs_oled(dir: &Path) -> Option<(bool, &'static str)> {
    // Samsung / Qualcomm LTPO and OLED-only sysfs nodes.
    for (node, reason) in [
        ("vrr_lfd", "sysfs vrr_lfd (LTPO)"),
        ("alpm", "sysfs alpm (OLED AOD)"),
        ("hlpm", "sysfs hlpm (OLED AOD)"),
        ("aod_mode", "sysfs aod_mode"),
        ("oled_pmic", "sysfs oled_pmic"),
        ("copr", "sysfs copr (OLED)"),
    ] {
        if dir.join(node).exists() {
            return Some((true, reason));
        }
    }
    for name_file in ["lcd_type", "panel_name", "name"] {
        if let Ok(text) = read_head(&dir.join(name_file), 127) {
            if let Some(is_oled) = panel_name_indicates_oled(first_line(&text)) {
                return Some((is_oled, if is_oled { "sysfs panel type OLED" } else { "sysfs panel type LCD" }));
            }
        }
    }
    None
}

/// Resolves `(oled_panel, aod_supported, reason)` for [`Bright::open`].
///
/// Explicit `Options::oled_aod` (`ONEIOS_AOD=0|1`) always wins. In auto mode, known OLED models and panels advertising
/// OLED / LTPO sysfs markers enable AOD; non-OLED LCD or unknown panels keep AOD disabled so an LCD backlight is never
/// left lit while locked.
fn detect_oled_aod(o: &Options, panel_dir: Option<&Path>) -> (bool, bool, &'static str) {
    if let Some(force) = o.oled_aod {
        return (force, force, if force { "forced via ONEIOS_AOD=1" } else { "disabled via ONEIOS_AOD=0" });
    }
    if let Some(model) = o.device_model.as_deref() {
        if model_is_known_oled(model, model) {
            return (true, true, "known OLED model");
        }
    } else if let Ok(facts) = hw::host_read("", "") {
        if model_is_known_oled(&facts.model, &facts.device) {
            return (true, true, "known OLED host device");
        }
    }
    let lcd_dir = o.lcd_dir.clone().unwrap_or_else(|| PathBuf::from("/sys/class/lcd/panel"));
    if let Some((is_oled, reason)) = probe_sysfs_oled(&lcd_dir) {
        return (is_oled, is_oled, reason);
    }
    if let Some(pdir) = panel_dir {
        if let Some((is_oled, reason)) = probe_sysfs_oled(pdir) {
            return (is_oled, is_oled, reason);
        }
    }
    (false, false, "no OLED/LTPO indicator")
}

// ---- the files ----------------------------------------------------------------------------------

/// The first 31 bytes of a file as a number (C's read_u32: strtoul, what follows the digits ignored).
fn read_u32(path: &Path) -> io::Result<u32> {
    let text = read_head(path, 31)?;
    parse::strtoul(&text, 10).map(|(v, _)| v as u32).ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))
}

/// Up to `max` bytes of a file, one read; empty is an error.
fn read_head(path: &Path, max: usize) -> io::Result<String> {
    let buf = xh_core::fs::read_bytes(path, max)?;
    if buf.is_empty() {
        return Err(io::Error::from_raw_os_error(libc::ENODATA));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// One write of `text` to an existing file.
fn write_text(path: &Path, text: &str) -> io::Result<()> {
    OpenOptions::new().write(true).open(path)?.write(text.as_bytes()).map(|_| ())
}

/// access(path, W_OK).
fn writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: c is a NUL-terminated path that lives across the call.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

/// `text` cut to `max` bytes, as C's "%.Ns".
fn cut(text: &str, max: usize) -> &str {
    crate::log::truncate(text, max)
}

fn first_line(text: &str) -> &str {
    text.split(['\r', '\n']).next().unwrap_or("")
}

/// DIR/NAME/brightness when DIR/NAME/max_brightness reads a number other than 0.
fn panel_at(dir: &Path, name: &str) -> Option<(PathBuf, u32)> {
    let max = read_u32(&dir.join(name).join("max_brightness")).ok()?;
    (max != 0).then(|| (dir.join(name).join("brightness"), max))
}

/// Samsung's panel first ("panel"), then Qualcomm's name, then whatever is there.
fn panel_find(dir: &Path) -> io::Result<(PathBuf, u32)> {
    if let Some(found) = ["panel", "panel0-backlight"].iter().find_map(|name| panel_at(dir, name)) {
        return Ok(found);
    }
    fs::read_dir(dir)?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .find_map(|name| panel_at(dir, &name))
        .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
}

/// The treble backend's lookup: the standard class device names first, then extra standard Treble/SoC names, then
/// (when `dir` is a `.../backlight` class folder) the standard AOSP Lights HAL LED path `../leds/lcd-backlight`.
/// Named files only; no folder is ever listed.
fn panel_find_named(dir: &Path) -> io::Result<(PathBuf, u32)> {
    if let Some(found) =
        TREBLE_NAMES.iter().chain(crate::hw::treble::TREBLE_BACKLIGHT_EXTRA.iter()).find_map(|name| panel_at(dir, name))
    {
        return Ok(found);
    }
    if dir.file_name() == Some(std::ffi::OsStr::new("backlight")) {
        if let Some(class_dir) = dir.parent() {
            if let Some(found) = panel_at(class_dir, crate::hw::treble::TREBLE_LED_BACKLIGHT_REL) {
                return Ok(found);
            }
        }
    }
    Err(io::Error::from_raw_os_error(libc::ENOENT))
}

/// The touch ICs: every <dir>/tsp*/enabled whose input/name is sec_touchscreen. Not the pen (sec_e-pen), not the
/// touchpad, whatever their folders are called.
fn touch_find(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| e.file_name().as_encoded_bytes().starts_with(b"tsp"))
        .filter(|e| read_head(&e.path().join("input/name"), 39).is_ok_and(|n| first_line(&n) == "sec_touchscreen"))
        .map(|e| e.path().join("enabled"))
        .filter(|p| writable(p))
        .take(TOUCH_MAX)
        .collect()
}

/// Sibling Samsung `sec_input` command node (`<dir>/tsp*/cmd`) for a `sec_touchscreen` `enabled` path.
fn tsp_cmd_for(enabled_path: &Path) -> Option<PathBuf> {
    let cmd = enabled_path.parent()?.join("cmd");
    (fs::metadata(&cmd).is_ok_and(|m| m.is_file()) && writable(&cmd)).then_some(cmd)
}

/// The S Pen's IC (spen, 2026-11-22): <dir>/sec_epen/enabled, the sec input class's power node of Samsung's Wacom
/// driver (drivers/input/sec_input/wacom: "sec,enable_sysinput_enabled" in the S24 Ultra's device tree, so `enabled`
/// takes the same "<display state>,<event>" as the touch IC's: 2,1 runs wacom_enable, 1,0 wacom_disable, which leaves
/// the IC in its garage/AOP survey mode, where it sends no coordinates). One UI's input HAL writes it at every panel
/// power change, as it does the touch IC's, so after the switch's blank it is asleep like the touch IC was (README.md,
/// "The touch IC follows the display"). Taken only with pen_ic (xnuhost gives the guest the host's pen). The folder is
/// the driver's class device name; when it has an input/ link, that must be the pen's ("sec_e-pen"). Appended after
/// the touch ICs.
fn pen_find(dir: &Path) -> Option<PathBuf> {
    let pen = dir.join("sec_epen");
    if File::open(pen.join("input/name")).is_ok() {
        let name = read_head(&pen.join("input/name"), 39).ok()?;
        if first_line(&name) != "sec_e-pen" {
            return None;
        }
    }
    let path = pen.join("enabled");
    (fs::metadata(&path).is_ok_and(|m| m.is_file()) && writable(&path)).then_some(path)
}

// ---- evdev --------------------------------------------------------------------------------------

/// The device's name (EVIOCGNAME), at most 79 bytes.
fn evdev_name(file: &File) -> Option<String> {
    evdev::name(file.as_raw_fd(), 80)
}

/// The first <dir>/event* whose name is `name`: opened read only, non-blocking, and never grabbed.
fn als_find(dir: &Path, name: &str) -> Option<(File, PathBuf, String)> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let event = e.file_name().into_string().ok()?;
        if !event.starts_with("event") {
            return None;
        }
        let path = e.path();
        let file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path).ok()?;
        (evdev_name(&file)? == name).then_some((file, path, event))
    })
}

enum Ready {
    In,
    Gone,
    Timeout,
}

fn poll_in(file: &File, timeout_ms: i32) -> Ready {
    let mut p = libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd that lives across the call.
    let ready = unsafe { libc::poll(&mut p, 1, timeout_ms) };
    if ready > 0 && p.revents & libc::POLLIN != 0 {
        Ready::In
    } else if ready > 0 && p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        Ready::Gone
    } else {
        Ready::Timeout
    }
}

#[cfg(test)]
mod panel_write_tests {
    use super::*;

    fn panel(file: File, node: &str) -> Panel {
        Panel {
            file: Some(file),
            floor: 1,
            ceiling: 255,
            written: AtomicU32::new(0),
            node: node.into(),
            failures: AtomicU32::new(0),
            hold_off: false,
            aod_dim_level: AOD_DIM_LEVEL_DEFAULT,
            state: Mutex::new(State {
                stop: false,
                pending: false,
                batch_until: None,
                linear: false,
                from: 0,
                target: 0,
                fade_ms: 0,
                level: 0,
                started: Instant::now(),
                output_cap: None,
                aod_cap: None,
                touch_request: TouchRequest::None,
                display_on: true,
                power: DisplayPower::On,
                lit_level: 0,
                lit_linear: false,
            }),
            wake: Condvar::new(),
            touch: Mutex::default(),
            touch_sleep: true,
            trace: None,
        }
    }

    /// A panel write that fails is logged at its first failure and at every 64th after it (always on, whatever the
    /// phone), never per write; a write that works ends the run and the next failure is logged again.
    #[test]
    fn failed_panel_writes_are_logged_rate_limited() {
        let dir = std::env::temp_dir().join(format!("oneios-bright-write-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let node = dir.join("brightness");
        fs::write(&node, "100\n").unwrap();
        // Read only: every write_at fails (EBADF), as a panel driver that refuses the value.
        let p = panel(File::open(&node).unwrap(), &node.display().to_string());
        let log = crate::log::Capture::start();
        for _ in 0..130 {
            p.write(42);
        }
        let lines: Vec<String> = log.texts().into_iter().filter(|l| l.contains("brightness: panel write")).collect();
        assert_eq!(lines.len(), 3, "{lines:?}"); // failures 1, 65 and 129
        assert!(lines[0].contains(&format!("{} <- 42: ", node.display())), "{}", lines[0]);
        assert_eq!(p.written.load(Ordering::Relaxed), 0); // not taken as written: the next write tries again
        assert_eq!(p.failures.load(Ordering::Relaxed), 130);
        // A writable file: the write is taken and the run of failures ends.
        let p = Panel { file: Some(OpenOptions::new().write(true).open(&node).unwrap()), ..p };
        p.failures.store(7, Ordering::Relaxed);
        p.write(43);
        assert!(p.written.load(Ordering::Relaxed) == 43 && p.failures.load(Ordering::Relaxed) == 0);
        assert!(fs::read_to_string(&node).unwrap().starts_with("43\n")); // at offset 0, as sysfs takes it
        drop(log);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn aot_enable_writes_to_tsp_cmd_only_for_touchscreen_not_pen() {
        let dir = std::env::temp_dir().join(format!("oneios-bright-aot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let panel_dir = dir.join("panel");
        let sec_dir = dir.join("sec");
        let tsp = sec_dir.join("tsp");
        let pen = sec_dir.join("sec_epen");
        fs::create_dir_all(&panel_dir).unwrap();
        fs::create_dir_all(tsp.join("input")).unwrap();
        fs::create_dir_all(pen.join("input")).unwrap();
        fs::write(panel_dir.join("max_brightness"), "255\n").unwrap();
        fs::write(panel_dir.join("brightness"), "100\n").unwrap();
        fs::write(tsp.join("input/name"), "sec_touchscreen\n").unwrap();
        fs::write(tsp.join("enabled"), "0,0\n").unwrap();
        fs::write(tsp.join("cmd"), "").unwrap();
        fs::write(pen.join("input/name"), "sec_e-pen\n").unwrap();
        fs::write(pen.join("enabled"), "0,0\n").unwrap();
        fs::write(pen.join("cmd"), "").unwrap();

        let _hw = crate::hw::settings_lock();
        let o = Options {
            backlight_dir: Some(dir.clone()),
            touch_dir: Some(sec_dir.clone()),
            no_als: true,
            pen_ic: true,
            aot_enable: true,
            ..Options::default()
        };
        let b = Bright::open(&o).unwrap();
        assert_eq!(fs::read_to_string(tsp.join("cmd")).unwrap(), "aot_enable,1\n");
        assert_eq!(fs::read_to_string(pen.join("cmd")).unwrap(), "");
        b.close();

        // When aot_enable is false, tsp/cmd is untouched.
        fs::write(tsp.join("cmd"), "untouched").unwrap();
        let o_off = Options { aot_enable: false, ..o };
        let b2 = Bright::open(&o_off).unwrap();
        assert_eq!(fs::read_to_string(tsp.join("cmd")).unwrap(), "untouched");
        b2.close();

        let _ = fs::remove_dir_all(&dir);
    }
}
