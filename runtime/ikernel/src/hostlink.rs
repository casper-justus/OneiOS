// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/hostlink.h, kernel/hostlink.cpp (G5). The host's end of the device's panel, speaker, battery gauge, torch
//! and volume.
//!
//! The host's end of the device's panel. The phone has a display and a touch sensor wired
//! to the SoC; here both end at a TCP socket on the loopback interface, where host programs
//! (the Android app showing the screen, a tool beside it) take the frames the framebuffer
//! presents and send the touches the digitizer reports.
//!
//! Server to client, 16-byte headers:
//!   a frame: u32 'IDFB', u32 width, u32 height, u32 sequence, then width * height * 4
//!     bytes of RGBA (sent when the picture is not the one sent last);
//!   the panel's power: u32 'IDPW', u32 on, u32 refresh rate, u32 0 (off: the screen is dark
//!     whatever the last frame was; the rate, in Hz, is how often iOS draws at most, which
//!     is what the client's screen should refresh at: 0 from a server that does not say);
//!   a motion sensor's rate: u32 'IDSR', u32 sensor (1 accelerometer, 2 gyro, 3 magnetometer,
//!     4 device motion, 5 orientation), u32 microseconds between the samples iOS wants of it,
//!     0: none (sensor off), u32 0. Sent when it changes and, for the sensors that are on, to
//!     a client that connects.
//! Client to server, 20 bytes each but 'IDDM':
//!   a touch change: u32 'IDTC', u32 finger, u32 phase (0 down, 1 move, 2 up, 3 cancel), f32 x,
//!     f32 y (0..1 across the panel, origin top left);
//!   when the touch changes and sensor samples that follow happened: u32 'IDTM', u64
//!     nanoseconds of the host's monotonic clock (CLOCK_MONOTONIC, which Android's input
//!     events are stamped with), u64 0. A screen gives a frame's samples all at once:
//!     without their times iOS sees them bunched, and a finger's speed is taken from the
//!     times. 0, and a client that never says: each happened when it arrived;
//!   a button change: u32 'IDKY', u32 HID usage page, u32 usage, u32 down, u32 0;
//!   a wheel's turn: u32 'IDCR', f32 how far (a watch's Digital Crown: positive scrolls
//!     down, in the units of a scroll event, about a point each), then zeros;
//!   a motion sensor's sample: u32 'IDSN', u32 sensor (as 'IDSR'), f32 x, f32 y, f32 z, in
//!     iOS's terms: the device's axes (x to the right, y to the top of the screen, z out of
//!     it), and g (the phone lying face up reads z -1), radians a second (counterclockwise
//!     about the axis seen from its end), microtesla. Orientation: x is which way up the phone
//!     is held, as UIDeviceOrientation numbers it (1 portrait, 2 upside down, 3 landscape with
//!     the top to the left, 4 to the right, 5 face up, 6 face down), sent when it changes;
//!   a device motion sample, 48 bytes: u32 'IDDM', f32 attitude (a quaternion x, y, z, w, from
//!     a reference frame with z vertical to the device's axes), f32 rotation rate x, y, z
//!     (radians a second, without the gyro's bias), f32 user acceleration x, y, z (g, without
//!     gravity, as the accelerometer's), u32 0;
//!   which pictures it takes: u32 'IDNP', u32 1, then zeros: none that the GPU's host shows
//!     itself (the display link, kernel/display_link.h), which the app that shows those has
//!     no use for. With u32 0, every picture again.
//! All little-endian. The process whose framebuffer or digitizer client comes first
//! (backboardd) serves the socket.
//!
//! The speaker ends at a second socket, on the port after the panel's. The audio driver in
//! the guest (guest/audio) writes what the audio server mixes for the built-in speaker to
//! /dev/idroid-audio: 16 bytes that say what the samples are (u32 'IDAU', u32 sample rate,
//! u32 channels, u32 bits per sample), then interleaved PCM, one write per IO cycle while
//! there is sound. The process that opens the device (audiomxd) serves the socket: a client
//! gets the 16 bytes, then the samples as they are played. One that does not keep up loses
//! whole cycles, never part of one.
//!
//! The battery's fuel gauge uses a Unix socket in the Android app's private directory.
//! The host's battery (Android's BatteryManager) is the phone's. The client writes one 40-byte
//! record whenever it changes: u32 'IDBT', then i32 each: percent, BatteryManager status,
//! plugged (BatteryManager.BATTERY_PLUGGED_* bits), present, temperature (0.1 degrees
//! Celsius), millivolts, milliamps (into the battery: negative while it discharges), the
//! charge left in mAh and the charge cycles (-1 each: not known). The first process (launchd)
//! serves it from the start: a process reads whether there is a battery once (MobileGestalt's
//! gas-gauge-battery, from BatteryInstalled), so the first reading must come before them.
//!
//! The camera LED torch uses a second Unix socket in the Android app's private directory
//! (--torch-socket, served from the first process). Client (Android's TorchLink) to server,
//! 16-byte status records: u32 'IDTS', u32 flags (bit 0 available, bit 1 on, bit 2 has flash,
//! bit 3 capability reported, bit 4 bridge enabled),
//! u32 max strength (API 33+ FLASH_INFO_STRENGTH_MAXIMUM_LEVEL, 1 if on/off only, 0 if no
//! flash), f32 level (0..1). Server to client, 12-byte request records: u32 'IDTR', u32 op
//! (0: explicit off, 1: on, 2: release if still owned by iDroid), f32 level (0..1). All
//! little-endian; peer UID checked with SO_PEERCRED. Guest processes open /dev/idroid-torch
//! (kernel/torch.h) to read status and write requests (op 0 or 1).

use core::ffi::{c_char, c_int, c_long, c_short, c_void, CStr};
use core::mem::{size_of, size_of_val, MaybeUninit};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, Ordering};

use crate::global::Global;
use crate::lock::{Hold, Lock};
use crate::signals::create_host_thread;
use crate::sys::{errno, set_errno};
use crate::{battery, shm, torch};

pub const kDefaultPort: c_int = 27042;
/// --panel-port; 0: no socket.
pub static g_port: AtomicI32 = AtomicI32::new(kDefaultPort);
/// --refresh: the panel's refresh rate.
pub static g_refresh_hz: AtomicI32 = AtomicI32::new(60);

/// The motion sensors, by their number in 'IDSR' and 'IDSN' (enum Sensor : int).
pub type Sensor = c_int;
pub const kAccelerometer: Sensor = 1;
pub const kGyro: Sensor = 2;
pub const kMagnetometer: Sensor = 3;
pub const kDeviceMotion: Sensor = 4;
pub const kOrientation: Sensor = 5;
pub const kSensors: c_int = 5;

/// Input::Kind (an unscoped enum of struct Input's): `input::kTouch` is C++'s `Input::kTouch`.
pub mod input {
    pub type Kind = u32;
    pub const kTouch: Kind = 0;
    pub const kKey: Kind = 1;
    pub const kDisconnected: Kind = 2;
    pub const kWheel: Kind = 3;
    pub const kSensor: Kind = 4;
    pub const kDeviceMotion: Kind = 5;
    pub const kPen: Kind = 6;
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Input {
    pub kind: input::Kind,
    pub source: c_int, // panel connection that owns the contact until lift or disconnect
    pub a: u32,        // touch: finger; key: usage page << 16 | usage; sensor: Sensor
    pub b: u32,        // touch: phase; key: down
    pub x: f32,        // touch: x, y; wheel: y, how far; sensor: x, y, z
    pub y: f32,
    pub z: f32,
    pub motion: [f32; 10], // device motion: attitude x, y, z, w, rotation rate, user acceleration
    pub time_ns: u64,      // touch, sensor, device motion: when, on the host's monotonic clock (0: now)
}
pub type InputSink = fn(&Input);

/// The picture: what the framebuffer shows now, BGRA8 or RGBA16F rows. The link
/// reads it between lock and unlock (lock: false if there is none), when it is told the
/// picture changed and has a client to send it to: at most kMaxFps times a second, and
/// not at all if what it reads is what it sent last.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Picture {
    pub pixels: *const u8,
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: u64,
    pub rgba16f: bool,
}
pub const kMaxFps: c_int = 30;

/// Opens the speaker (kAudioDevice in devfs): the descriptor the guest writes to, with
/// O_CLOEXEC if asked. Writes never wait. -1 with errno on failure.
pub const kAudioDevice: &CStr = c"/dev/idroid-audio";

/// The speaker's volume, from the driver in the guest to the app that plays its sound:
/// /dev/idroid-volume, 8-byte records, u32 'IDVL' and f32 (0..1), one when iOS's volume
/// changes. The app reads them from a socket beside the root (g_volume_socket).
pub const kVolumeDevice: &CStr = c"/dev/idroid-volume";
pub const kVolumeMagic: u32 = 0x4C564449; // 'IDVL'
/// Beside the root: the app connects there (null until main sets it).
pub static g_volume_socket: AtomicPtr<c_char> = AtomicPtr::new(ptr::null_mut());

const NR_PIDFD_OPEN: c_long = 434;

const kFrameMagic: u32 = 0x42464449; // 'IDFB'
const kPowerMagic: u32 = 0x57504449; // 'IDPW'
const kTouchMagic: u32 = 0x43544449; // 'IDTC'
const kKeyMagic: u32 = 0x594b4449; // 'IDKY'
const kWheelMagic: u32 = 0x52434449; // 'IDCR'
const kTimeMagic: u32 = 0x4d544449; // 'IDTM'
const kNoPicturesMagic: u32 = 0x504e4449; // 'IDNP'
const kSensorRateMagic: u32 = 0x52534449; // 'IDSR'
const kSensorMagic: u32 = 0x4e534449; // 'IDSN'
const kDeviceMotionMagic: u32 = 0x4d444449; // 'IDDM'
const kPenMagic: u32 = 0x4e504449; // 'IDPN' (40 bytes: magic, flags, x, y, pressure, distance, tilt_x, tilt_y, 0, 0)
const kBatteryMagic: u32 = 0x54424449; // 'IDBT'
const kAudioMagic: u32 = 0x55414449; // 'IDAU'

static g_audio_owner: AtomicI32 = AtomicI32::new(0); // the process that opened the speaker (audiomxd)

struct PanelState {
    changes: u32,                            // changed() calls (under g_lock)
    host_changes: u32,                       // those of pictures the GPU's host shows itself (under g_lock)
    power: u8,                               // 0=off, 1=on, 2=aod (under g_lock)
    sensor_us: [u32; kSensors as usize + 1], // by Sensor: how often iOS wants its samples, 0 none (under g_lock)
}

static g_lock: Global<libc::pthread_mutex_t> = Global::new(libc::PTHREAD_MUTEX_INITIALIZER);
static g_cond: Global<libc::pthread_cond_t> = Global::new(libc::PTHREAD_COND_INITIALIZER);
static g_panel: Global<PanelState> =
    Global::new(PanelState { changes: 0, host_changes: 0, power: 1, sensor_us: [0; kSensors as usize + 1] });
static g_scanout_lock: AtomicPtr<()> = AtomicPtr::new(ptr::null_mut());
static g_scanout_unlock: AtomicPtr<()> = AtomicPtr::new(ptr::null_mut());
static g_sink: AtomicPtr<()> = AtomicPtr::new(ptr::null_mut());
static g_started: AtomicBool = AtomicBool::new(false);

/// A client of the panel link: the app that shows the panel, a tool beside it (tools/panel.py).
struct PanelClient {
    fd: c_int,
    gone: bool,       // its connection ended (under g_lock)
    host_shown: bool, // it takes the pictures the GPU's host shows itself too (under g_lock)
}

unsafe fn start_detached(main: extern "C" fn(*mut c_void) -> *mut c_void, arg: *mut c_void) -> c_int {
    let mut attr = MaybeUninit::<libc::pthread_attr_t>::uninit();
    let err = libc::pthread_attr_init(attr.as_mut_ptr());
    if err != 0 {
        return err;
    }
    let err = libc::pthread_attr_setdetachstate(attr.as_mut_ptr(), libc::PTHREAD_CREATE_DETACHED);
    let result = if err == 0 {
        let mut thread = MaybeUninit::<libc::pthread_t>::uninit();
        create_host_thread(thread.as_mut_ptr(), attr.as_ptr(), main, arg)
    } else {
        err
    };
    libc::pthread_attr_destroy(attr.as_mut_ptr());
    result
}

unsafe fn write_all(fd: c_int, p: *const u8, mut n: usize) -> bool {
    let mut b = p;
    while n > 0 {
        let w = libc::send(fd, b.cast(), n, libc::MSG_NOSIGNAL);
        if w < 0 && errno() == libc::EINTR {
            continue;
        }
        if w <= 0 {
            return false;
        }
        b = b.add(w as usize);
        n -= w as usize;
    }
    true
}

unsafe fn read_all(fd: c_int, p: *mut u8, mut n: usize) -> bool {
    let mut b = p;
    while n > 0 {
        let r = libc::recv(fd, b.cast(), n, 0);
        if r < 0 && errno() == libc::EINTR {
            continue;
        }
        if r <= 0 {
            return false;
        }
        b = b.add(r as usize);
        n -= r as usize;
    }
    true
}

#[inline]
fn load_sink() -> Option<InputSink> {
    let p = g_sink.load(Ordering::SeqCst);
    if p.is_null() {
        None
    } else {
        // SAFETY: only non-null InputSink function pointers are stored in g_sink.
        Some(unsafe { core::mem::transmute::<*mut (), InputSink>(p) })
    }
}

/// Reads the client's input until it closes the connection.
extern "C" fn touch_main(arg: *mut c_void) -> *mut c_void {
    let client = arg.cast::<PanelClient>();
    unsafe {
        let fd = (*client).fd;
        let mut pkt = [0u8; 20];
        let mut have = 0usize;
        let mut at = 0u64; // when the client's touches happened, as it last said
        loop {
            let r = libc::recv(fd, pkt.as_mut_ptr().add(have).cast(), pkt.len() - have, 0);
            if r < 0 && errno() == libc::EINTR {
                continue;
            }
            if r <= 0 {
                break;
            }
            have += r as usize;
            if have < pkt.len() {
                continue;
            }
            have = 0;
            let magic = u32::from_ne_bytes(pkt[0..4].try_into().unwrap());
            let w = [
                u32::from_ne_bytes(pkt[4..8].try_into().unwrap()),
                u32::from_ne_bytes(pkt[8..12].try_into().unwrap()),
                u32::from_ne_bytes(pkt[12..16].try_into().unwrap()),
                u32::from_ne_bytes(pkt[16..20].try_into().unwrap()),
            ];
            let mut input = Input { source: fd, ..Input::default() };
            if magic == kTouchMagic {
                input.kind = input::kTouch;
                input.a = w[0];
                input.b = w[1];
                input.x = f32::from_bits(w[2]);
                input.y = f32::from_bits(w[3]);
                input.time_ns = at;
            } else if magic == kTimeMagic {
                at = u64::from_ne_bytes(pkt[4..12].try_into().unwrap());
                continue;
            } else if magic == kSensorMagic {
                input.kind = input::kSensor;
                input.a = w[0];
                input.x = f32::from_bits(w[1]);
                input.y = f32::from_bits(w[2]);
                input.z = f32::from_bits(w[3]);
                input.time_ns = at;
            } else if magic == kDeviceMotionMagic {
                let mut rest = [0u8; 28];
                if !read_all(fd, rest.as_mut_ptr(), rest.len()) {
                    break;
                }
                input.kind = input::kDeviceMotion;
                for i in 0..4 {
                    input.motion[i] = f32::from_bits(w[i]);
                }
                for i in 0..6 {
                    input.motion[4 + i] = f32::from_ne_bytes(rest[i * 4..i * 4 + 4].try_into().unwrap());
                }
                input.time_ns = at;
            } else if magic == kPenMagic {
                let mut rest = [0u8; 20];
                if !read_all(fd, rest.as_mut_ptr(), rest.len()) {
                    break;
                }
                input.kind = input::kPen;
                input.a = w[0]; // flags: bit 0 in_range, bit 1 touch, bit 2 barrel, bit 3 eraser
                input.x = f32::from_bits(w[1]);
                input.y = f32::from_bits(w[2]);
                input.motion[0] = f32::from_bits(w[3]); // pressure (0..1)
                input.z = f32::from_ne_bytes(rest[0..4].try_into().unwrap()); // hover distance (0..1)
                input.motion[1] = f32::from_ne_bytes(rest[4..8].try_into().unwrap()); // tilt_x (deg)
                input.motion[2] = f32::from_ne_bytes(rest[8..12].try_into().unwrap()); // tilt_y (deg)
                input.time_ns = at;
            } else if magic == kKeyMagic {
                input.kind = input::kKey;
                input.a = (w[0] << 16) | (w[1] & 0xffff);
                input.b = w[2];
            } else if magic == kWheelMagic {
                input.kind = input::kWheel;
                input.y = f32::from_bits(w[0]);
            } else if magic == kNoPicturesMagic {
                libc::pthread_mutex_lock(g_lock.get());
                (*client).host_shown = w[0] == 0;
                libc::pthread_mutex_unlock(g_lock.get());
                continue;
            } else {
                break;
            }
            if let Some(sink) = load_sink() {
                sink(&input);
            }
        }
        let ended = Input { kind: input::kDisconnected, source: fd, ..Input::default() };
        if let Some(sink) = load_sink() {
            sink(&ended);
        }
        libc::pthread_mutex_lock(g_lock.get());
        (*client).gone = true;
        libc::pthread_cond_broadcast(g_cond.get());
        libc::pthread_mutex_unlock(g_lock.get());
    }
    ptr::null_mut()
}

fn now_ms() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: plain clock_gettime call into a local timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64).wrapping_mul(1000).wrapping_add((ts.tv_nsec as u64) / 1_000_000)
}

/// IEEE 754 binary16 (__fp16) to binary32 (f32).
#[inline]
fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits as u32) & 0x8000) << 16;
    let exp = ((bits as u32) >> 10) & 0x1f;
    let mut frac = (bits as u32) & 0x03ff;
    let f32_bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let mut e = 113u32;
            while (frac & 0x0400) == 0 {
                frac <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((frac & 0x03ff) << 13)
        }
    } else if exp == 31 {
        sign | 0x7f80_0000 | (frac << 13)
    } else {
        sign | ((exp + 112) << 23) | (frac << 13)
    };
    f32::from_bits(f32_bits)
}

/// Reads the picture into `out` as RGBA. Returns a hash of it, or 0 if there is none.
fn scan(out: &mut Vec<u8>, width: &mut u32, height: &mut u32) -> u64 {
    let lock_ptr = g_scanout_lock.load(Ordering::SeqCst);
    let unlock_ptr = g_scanout_unlock.load(Ordering::SeqCst);
    if lock_ptr.is_null() || unlock_ptr.is_null() {
        return 0;
    }
    // SAFETY: only non-null function pointers from set_scanout are stored here.
    let lock: fn(&mut Picture) -> bool = unsafe { core::mem::transmute(lock_ptr) };
    let unlock: fn() = unsafe { core::mem::transmute(unlock_ptr) };
    let mut p = Picture { pixels: ptr::null(), width: 0, height: 0, bytes_per_row: 0, rgba16f: false };
    if !lock(&mut p) {
        return 0;
    }
    out.resize((p.width as usize) * (p.height as usize) * 4, 0);
    let mut d = out.as_mut_ptr();
    const kPrime: u64 = 0x100000001b3;
    let mut h0: u64 = 0xcbf29ce484222325 ^ (((p.width as u64) << 32) | (p.height as u64));
    let mut h1: u64 = 0x9e3779b97f4a7c15 ^ h0;
    let mut h2: u64 = 0xbf58476d1ce4e5b9 ^ h1;
    let mut h3: u64 = 0x94d049bb133111eb ^ h2;
    // SAFETY: p.pixels is valid between lock() and unlock() for p.height rows of p.bytes_per_row;
    // out has length p.width * p.height * 4.
    unsafe {
        #[cfg(target_arch = "aarch64")]
        let (kSwiz, kAlpha) = {
            use core::arch::aarch64::vld1q_u8;
            const SWIZ: [u8; 16] = [2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15];
            const ALPHA: [u8; 16] = [0, 0, 0, 0xff, 0, 0, 0, 0xff, 0, 0, 0, 0xff, 0, 0, 0, 0xff];
            (vld1q_u8(SWIZ.as_ptr()), vld1q_u8(ALPHA.as_ptr()))
        };
        for y in 0..p.height {
            let mut s = p.pixels.add((y as usize) * (p.bytes_per_row as usize));
            if p.rgba16f {
                for _x in 0..p.width {
                    for c in 0..3 {
                        let bits = u16::from_ne_bytes([*s.add(c * 2), *s.add(c * 2 + 1)]);
                        let v = f16_to_f32(bits);
                        *d.add(c) = if v > 0.0 {
                            if v >= 1.0 {
                                255
                            } else {
                                (v * 255.0 + 0.5) as u8
                            }
                        } else {
                            0
                        };
                    }
                    *d.add(3) = 0xff;
                    let px = d.cast::<u32>().read_unaligned();
                    h0 = (h0 ^ (px as u64)).wrapping_mul(kPrime);
                    s = s.add(8);
                    d = d.add(4);
                }
                continue;
            }
            let mut x = 0u32;
            #[cfg(target_arch = "aarch64")]
            {
                use core::arch::aarch64::{
                    veorq_u64, vgetq_lane_u64, vld1q_u8, vorrq_u8, vqtbl1q_u8, vreinterpretq_u64_u8, vst1q_u8,
                };
                while x + 16 <= p.width {
                    let v0 = vld1q_u8(s);
                    let v1 = vld1q_u8(s.add(16));
                    let v2 = vld1q_u8(s.add(32));
                    let v3 = vld1q_u8(s.add(48));
                    vst1q_u8(d, vorrq_u8(vqtbl1q_u8(v0, kSwiz), kAlpha));
                    vst1q_u8(d.add(16), vorrq_u8(vqtbl1q_u8(v1, kSwiz), kAlpha));
                    vst1q_u8(d.add(32), vorrq_u8(vqtbl1q_u8(v2, kSwiz), kAlpha));
                    vst1q_u8(d.add(48), vorrq_u8(vqtbl1q_u8(v3, kSwiz), kAlpha));
                    let q0 = veorq_u64(vreinterpretq_u64_u8(v0), vreinterpretq_u64_u8(v2));
                    let q1 = veorq_u64(vreinterpretq_u64_u8(v1), vreinterpretq_u64_u8(v3));
                    h0 = (h0 ^ vgetq_lane_u64::<0>(q0)).wrapping_mul(kPrime);
                    h1 = (h1 ^ vgetq_lane_u64::<1>(q0)).wrapping_mul(kPrime);
                    h2 = (h2 ^ vgetq_lane_u64::<0>(q1)).wrapping_mul(kPrime);
                    h3 = (h3 ^ vgetq_lane_u64::<1>(q1)).wrapping_mul(kPrime);
                    x += 16;
                    s = s.add(64);
                    d = d.add(64);
                }
            }
            while x < p.width {
                let px = s.cast::<u32>().read_unaligned();
                h0 = (h0 ^ (px as u64)).wrapping_mul(kPrime);
                *d = *s.add(2);
                *d.add(1) = *s.add(1);
                *d.add(2) = *s;
                *d.add(3) = 0xff;
                x += 1;
                s = s.add(4);
                d = d.add(4);
            }
        }
    }
    unlock();
    *width = p.width;
    *height = p.height;
    let hash = h0
        ^ h1.wrapping_mul(0x9e3779b97f4a7c15)
        ^ h2.wrapping_mul(0xbf58476d1ce4e5b9)
        ^ h3.wrapping_mul(0x94d049bb133111eb);
    if hash != 0 {
        hash
    } else {
        1
    }
}

fn find_sensor_changed(sent: &[u32; kSensors as usize + 1], cur: &[u32; kSensors as usize + 1]) -> usize {
    for s in 1..=(kSensors as usize) {
        if sent[s] != cur[s] {
            return s;
        }
    }
    0
}

/// One client, on a thread of its own: it gets the picture as it is now, then every change of
/// it. Each client's input goes to the one sink.
extern "C" fn serve_client(arg: *mut c_void) -> *mut c_void {
    unsafe {
        let mut client = PanelClient { fd: arg as isize as c_int, gone: false, host_shown: true };
        let fd = client.fd;
        let one: c_int = 1;
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            ptr::from_ref(&one).cast(),
            size_of::<c_int>() as libc::socklen_t,
        );
        libc::pthread_mutex_lock(g_lock.get());
        let mut seen = (*g_panel.get()).changes.wrapping_sub(1); // the picture as it is counts as a change
        let mut seen_host = (*g_panel.get()).host_changes;
        libc::pthread_mutex_unlock(g_lock.get());
        let mut reader = MaybeUninit::<libc::pthread_t>::uninit();
        let reader_ok =
            create_host_thread(reader.as_mut_ptr(), ptr::null(), touch_main, ptr::from_mut(&mut client).cast()) == 0;
        let mut out: Vec<u8> = Vec::new();
        let mut sent_hash = 0u64;
        let mut scanned_at = 0u64;
        let mut sent_power: c_int = -1;
        let mut sent_sensor_us = [0u32; kSensors as usize + 1]; // a new client samples nothing
        loop {
            let mut hdr = [0u32; 4];
            libc::pthread_mutex_lock(g_lock.get());
            while !client.gone
                && (*g_panel.get()).changes == seen
                && sent_power == c_int::from((*g_panel.get()).power)
                && find_sensor_changed(&sent_sensor_us, &(*g_panel.get()).sensor_us) == 0
            {
                libc::pthread_cond_wait(g_cond.get(), g_lock.get());
            }
            let gone = client.gone;
            let cur_power = (*g_panel.get()).power;
            let power_changed = !gone && sent_power != c_int::from(cur_power);
            let sensor = if gone || power_changed {
                0
            } else {
                find_sensor_changed(&sent_sensor_us, &(*g_panel.get()).sensor_us)
            };
            if power_changed {
                sent_power = c_int::from(cur_power);
                hdr[0] = kPowerMagic;
                hdr[1] = u32::from(cur_power != 0);
                hdr[2] = if cur_power == 2 { 1 } else { g_refresh_hz.load(Ordering::Relaxed) as u32 };
            } else if sensor != 0 {
                let us = (*g_panel.get()).sensor_us[sensor];
                sent_sensor_us[sensor] = us;
                hdr[0] = kSensorRateMagic;
                hdr[1] = sensor as u32;
                hdr[2] = us;
            }
            libc::pthread_mutex_unlock(g_lock.get());
            if gone {
                break;
            }
            if power_changed || sensor != 0 {
                if !write_all(fd, hdr.as_ptr().cast(), size_of_val(&hdr)) {
                    break;
                }
                continue;
            }
            // The picture changed. Not more often than the client can use.
            let now = now_ms();
            let gap = (1000 / kMaxFps) as u64;
            if now.wrapping_sub(scanned_at) < gap {
                libc::usleep(((gap - now.wrapping_sub(scanned_at)) * 1000) as libc::useconds_t);
            }
            libc::pthread_mutex_lock(g_lock.get());
            // Nothing to read for a client that takes none of the host's pictures, where every change
            // since was one of those.
            let cur_changes = (*g_panel.get()).changes;
            let cur_host_changes = (*g_panel.get()).host_changes;
            let skip = !client.host_shown && cur_changes.wrapping_sub(seen) == cur_host_changes.wrapping_sub(seen_host);
            seen = cur_changes; // changes from here on are another picture
            seen_host = cur_host_changes;
            libc::pthread_mutex_unlock(g_lock.get());
            if skip {
                continue;
            }
            scanned_at = now_ms();
            let mut w = 0u32;
            let mut h = 0u32;
            let hash = scan(&mut out, &mut w, &mut h);
            if hash == 0 || hash == sent_hash {
                continue; // nothing to show, or the same picture again
            }
            sent_hash = hash;
            hdr[0] = kFrameMagic;
            hdr[1] = w;
            hdr[2] = h;
            hdr[3] = seen;
            if !write_all(fd, hdr.as_ptr().cast(), size_of_val(&hdr)) || !write_all(fd, out.as_ptr(), out.len()) {
                break;
            }
        }
        libc::shutdown(fd, libc::SHUT_RDWR);
        if reader_ok {
            libc::pthread_join(reader.assume_init(), ptr::null_mut());
        }
        libc::close(fd);
    }
    ptr::null_mut()
}

fn panel_bind_addr(label: Option<&mut *const c_char>) -> libc::in_addr_t {
    // SAFETY: getenv returns null or a valid NUL-terminated string.
    let env = unsafe { libc::getenv(c"IDROID_PANEL_BIND".as_ptr()) };
    if !env.is_null() && unsafe { *env != 0 } {
        if let Ok(ip) =
            unsafe { CStr::from_ptr(env) }.to_str().ok().and_then(|s| s.parse::<std::net::Ipv4Addr>().ok()).ok_or(())
        {
            if let Some(l) = label {
                *l = env;
            }
            return u32::from_ne_bytes(ip.octets());
        }
    }
    if let Some(l) = label {
        *l = c"127.0.0.1".as_ptr();
    }
    libc::INADDR_LOOPBACK.to_be()
}

extern "C" fn listen_main(_: *mut c_void) -> *mut c_void {
    let ls = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    let one: c_int = 1;
    unsafe {
        libc::setsockopt(
            ls,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            ptr::from_ref(&one).cast(),
            size_of::<c_int>() as libc::socklen_t,
        );
    }
    let mut bind_label = c"127.0.0.1".as_ptr();
    let port = g_port.load(Ordering::Relaxed);
    let mut sa: libc::sockaddr_in = unsafe { core::mem::zeroed() };
    sa.sin_family = libc::AF_INET as libc::sa_family_t;
    sa.sin_port = (port as u16).to_be();
    sa.sin_addr.s_addr = panel_bind_addr(Some(&mut bind_label));
    let failed = unsafe {
        ls < 0
            || libc::bind(ls, ptr::from_ref(&sa).cast(), size_of::<libc::sockaddr_in>() as libc::socklen_t) != 0
            || libc::listen(ls, 4) != 0
    };
    if failed {
        // Another process has the panel (a second framebuffer client), or no network.
        logf!("ikernel: panel link: cannot listen on %s:%d: errno %d", bind_label, port, errno());
        if ls >= 0 {
            unsafe { libc::close(ls) };
        }
        return ptr::null_mut();
    }
    logf!("ikernel: panel link on %s:%d", bind_label, port);
    unsafe {
        loop {
            let fd = libc::accept4(ls, ptr::null_mut(), ptr::null_mut(), libc::SOCK_CLOEXEC);
            if fd < 0 {
                if errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            let mut thread = MaybeUninit::<libc::pthread_t>::uninit();
            if create_host_thread(thread.as_mut_ptr(), ptr::null(), serve_client, fd as isize as *mut c_void) != 0 {
                libc::close(fd);
                continue;
            }
            libc::pthread_detach(thread.assume_init());
        }
        libc::close(ls);
    }
    ptr::null_mut()
}

// ---- the battery ----

struct BatteryFds {
    listener: c_int,
    client: c_int,
}

static g_battery_fds_lock: Lock = Lock::new();
static g_battery_fds: Global<BatteryFds> = Global::new(BatteryFds { listener: -1, client: -1 });

fn valid_battery_report(r: &battery::Report) -> bool {
    r.percent >= 0
        && r.percent <= 100
        && r.status >= 1
        && r.status <= battery::kStatusFull
        && r.plugged >= 0
        && (r.present == 0 || r.present == 1)
        && r.temperature >= -2731
        && r.temperature <= 2000
        && r.voltage >= 0
        && r.voltage <= 100000
        && r.current >= -100000
        && r.current <= 100000
        && r.charge >= -1
        && r.cycles >= -1
}

/// The fuel gauge's readings, from one client at a time, for as long as the system runs.
extern "C" fn battery_main(_: *mut c_void) -> *mut c_void {
    unsafe {
        let ls = (*g_battery_fds.get()).listener;
        let uid = libc::getuid();
        loop {
            let mut ready = libc::pollfd { fd: ls, events: libc::POLLIN, revents: 0 };
            if libc::poll(&mut ready, 1, -1) < 0 {
                if errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            let fd;
            {
                // The listener is nonblocking so fork only waits for the descriptor
                // to be recorded, never for a client to connect.
                let _hold = Hold::new(&g_battery_fds_lock);
                fd = libc::accept4(ls, ptr::null_mut(), ptr::null_mut(), libc::SOCK_CLOEXEC);
                if fd < 0 {
                    let e = errno();
                    if e == libc::EINTR || e == libc::EAGAIN {
                        continue;
                    }
                    break;
                }
                (*g_battery_fds.get()).client = fd;
            }
            let mut peer: libc::ucred = core::mem::zeroed();
            let mut len = size_of::<libc::ucred>() as libc::socklen_t;
            if libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, ptr::from_mut(&mut peer).cast(), &mut len) == 0
                && peer.uid == uid
            {
                let mut record = [0u8; 4 + size_of::<battery::Report>()];
                let mut have = 0usize;
                loop {
                    let r = libc::recv(fd, record.as_mut_ptr().add(have).cast(), record.len() - have, 0);
                    if r < 0 && errno() == libc::EINTR {
                        continue;
                    }
                    if r <= 0 {
                        break;
                    }
                    have += r as usize;
                    if have < record.len() {
                        continue;
                    }
                    have = 0;
                    let magic = u32::from_ne_bytes(record[0..4].try_into().unwrap());
                    if magic != kBatteryMagic {
                        break;
                    }
                    let reading = record.as_ptr().add(4).cast::<battery::Report>().read_unaligned();
                    if valid_battery_report(&reading) {
                        battery::report(&reading);
                    }
                }
            }
            let _hold = Hold::new(&g_battery_fds_lock);
            libc::close(fd);
            (*g_battery_fds.get()).client = -1;
        }
        let _hold = Hold::new(&g_battery_fds_lock);
        libc::close(ls);
        (*g_battery_fds.get()).listener = -1;
    }
    ptr::null_mut()
}

// ---- the torch ----

struct TorchFds {
    listener: c_int,
    client: c_int,
    wake: c_int,
    owner_pidfd: c_int,
}

static g_torch_fds_lock: Lock = Lock::new();
static g_torch_fds: Global<TorchFds> = Global::new(TorchFds { listener: -1, client: -1, wake: -1, owner_pidfd: -1 });
static g_torch_watch_start_gen: AtomicU32 = AtomicU32::new(0);
static g_torch_stop: AtomicBool = AtomicBool::new(false);

/// Wakes torch_main whenever any guest process writes a new request to /dev/idroid-torch.
extern "C" fn torch_cmd_watch(arg: *mut c_void) -> *mut c_void {
    unsafe {
        let wake = arg as isize as c_int;
        let gen = torch::cmd_generation();
        let mut seen = g_torch_watch_start_gen.load(Ordering::Relaxed);
        if torch::desired(None, None, None, None) {
            let one = 1u64;
            if libc::write(wake, ptr::from_ref(&one).cast(), size_of::<u64>()) < 0 && errno() == libc::EBADF {
                return ptr::null_mut();
            }
        }
        while !g_torch_stop.load(Ordering::Acquire) {
            let now = (*gen).load(Ordering::Acquire);
            if now != seen {
                seen = now;
                let one = 1u64;
                let w = libc::write(wake, ptr::from_ref(&one).cast(), size_of::<u64>());
                if w < 0 && errno() == libc::EBADF {
                    break;
                }
                continue;
            }
            shm::wait(&*gen, seen, -1, None);
        }
    }
    ptr::null_mut()
}

extern "C" fn torch_main(_: *mut c_void) -> *mut c_void {
    unsafe {
        let mut s = TorchSession {
            ls: (*g_torch_fds.get()).listener,
            wake: (*g_torch_fds.get()).wake,
            uid: libc::getuid(),
            self_host_pid: libc::getpid(),
            ..TorchSession::default()
        };
        s.send_desired();

        loop {
            let polled_client = s.client;
            let polled_owner_pidfd = s.owner_pidfd;
            let polled_owner_pid = s.watched_pid;
            let mut fds = [
                libc::pollfd { fd: s.ls, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: s.wake, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: polled_client, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: polled_owner_pidfd, events: libc::POLLIN, revents: 0 },
            ];
            if libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) < 0 {
                if errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            if !s.handle_poll(
                fds[0].revents,
                fds[1].revents,
                fds[2].revents,
                fds[3].revents,
                polled_client,
                polled_owner_pidfd,
                polled_owner_pid,
            ) {
                break;
            }
        }
        s.shutdown();
        g_torch_stop.store(true, Ordering::Release);
        torch::wake_cmd_watchers();
        let _hold = Hold::new(&g_torch_fds_lock);
        libc::close(s.ls);
        libc::close(s.wake);
        (*g_torch_fds.get()).listener = -1;
        (*g_torch_fds.get()).wake = -1;
    }
    ptr::null_mut()
}

/// Binds and listens on a Unix stream socket in the app's private directory, cleaning up
/// any stale socket left by a dead ikernel under an advisory lock.
fn listen_unix(path: &CStr, name: &CStr) -> c_int {
    let mut addr: libc::sockaddr_un = unsafe { core::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path_bytes = path.to_bytes();
    if path_bytes.len() >= addr.sun_path.len() {
        logf!("ikernel: %s link: socket path is too long", name.as_ptr());
        return -1;
    }
    unsafe {
        ptr::copy_nonoverlapping(path_bytes.as_ptr(), addr.sun_path.as_mut_ptr().cast::<u8>(), path_bytes.len());
    }
    let bound = |fd: c_int| -> bool {
        unsafe { libc::bind(fd, ptr::from_ref(&addr).cast(), size_of::<libc::sockaddr_un>() as libc::socklen_t) == 0 }
    };
    // A socket left by an ikernel that is gone is in the way; anything else at the path (a
    // file, a socket that answers) stays. The app kills the last system just before it boots
    // this one, so a socket that answers gets a second to stop.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    let stale = |st: &mut libc::stat| -> bool {
        unsafe {
            if libc::lstat(path.as_ptr(), st) != 0 || (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
                return false;
            }
            // Nonblocking: a listener whose backlog is full answers EAGAIN, and is not stale.
            for _tries in 0..20 {
                let probe =
                    libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
                if probe < 0 {
                    return false;
                }
                let r = libc::connect(
                    probe,
                    ptr::from_ref(&addr).cast(),
                    size_of::<libc::sockaddr_un>() as libc::socklen_t,
                );
                let err = errno();
                libc::close(probe);
                if r != 0 && err != libc::EAGAIN && err != libc::EINPROGRESS {
                    return err == libc::ECONNREFUSED;
                }
                libc::usleep(50_000);
            }
        }
        false
    };
    // The socket it found stale is the one it removes: same device and inode.
    let still_there = |st: &libc::stat| -> bool {
        unsafe {
            let mut now: libc::stat = core::mem::zeroed();
            libc::lstat(path.as_ptr(), &mut now) == 0 && now.st_dev == st.st_dev && now.st_ino == st.st_ino
        }
    };
    // Two ikernels starting on the same path take turns from the stale check to listen(), so
    // neither removes the socket the other has just made. The lock file stays beside it.
    let mut lock_path = [0u8; size_of::<libc::sockaddr_un>() + 8];
    let lock = unsafe {
        libc::snprintf(lock_path.as_mut_ptr().cast(), lock_path.len(), c"%s.lock".as_ptr(), path.as_ptr());
        libc::open(lock_path.as_ptr().cast(), libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC, 0o600)
    };
    if lock < 0 || unsafe { libc::flock(lock, libc::LOCK_EX) } != 0 {
        logf!("ikernel: %s link: cannot lock %s: errno %d", name.as_ptr(), lock_path.as_ptr(), errno());
        if lock >= 0 {
            unsafe { libc::close(lock) };
        }
        return -1;
    }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    let mut ok = fd >= 0 && bound(fd);
    if fd >= 0
        && !ok
        && errno() == libc::EADDRINUSE
        && stale(&mut st)
        && still_there(&st)
        && unsafe { libc::unlink(path.as_ptr()) } == 0
    {
        ok = bound(fd);
    }
    ok = ok && unsafe { libc::listen(fd, 1) } == 0;
    let listen_errno = errno();
    unsafe { libc::close(lock) }; // closing it unlocks
    if !ok {
        logf!("ikernel: %s link: cannot listen on %s: errno %d", name.as_ptr(), path.as_ptr(), listen_errno);
        if fd >= 0 {
            unsafe { libc::close(fd) };
        }
        return -1;
    }
    fd
}

// ---- the speaker ----

/// What the guest's driver writes to `in` (one record per write), out to the socket's
/// client. Ends when the guest has closed the device.
extern "C" fn audio_main(arg: *mut c_void) -> *mut c_void {
    let in_fd = arg as isize as c_int;
    let mut ls: c_int = -1;
    let port = g_port.load(Ordering::Relaxed);
    if port > 0 {
        ls = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
        let one: c_int = 1;
        unsafe {
            libc::setsockopt(
                ls,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                ptr::from_ref(&one).cast(),
                size_of::<c_int>() as libc::socklen_t,
            );
        }
        let mut bind_label = c"127.0.0.1".as_ptr();
        let mut sa: libc::sockaddr_in = unsafe { core::mem::zeroed() };
        sa.sin_family = libc::AF_INET as libc::sa_family_t;
        sa.sin_port = ((port + 1) as u16).to_be();
        sa.sin_addr.s_addr = panel_bind_addr(Some(&mut bind_label));
        let failed = unsafe {
            ls < 0
                || libc::bind(ls, ptr::from_ref(&sa).cast(), size_of::<libc::sockaddr_in>() as libc::socklen_t) != 0
                || libc::listen(ls, 1) != 0
        };
        if failed {
            logf!("ikernel: audio link: cannot listen on %s:%d: errno %d", bind_label, port + 1, errno());
            if ls >= 0 {
                unsafe { libc::close(ls) };
            }
            ls = -1;
        } else {
            logf!("ikernel: audio link on %s:%d", bind_label, port + 1);
        }
    }
    forward_speaker(in_fd, ls);
    if ls >= 0 {
        unsafe { libc::close(ls) };
    }
    unsafe { libc::close(in_fd) };
    ptr::null_mut()
}

fn forward_speaker(in_fd: c_int, ls: c_int) {
    // IDAU is the first record on the blocking reader. Get it before accepting
    // clients so a simultaneous accept and WriteMix can queue both in order.
    let mut header = [[0u8; 4]; 4];
    let n = loop {
        let n = unsafe { libc::recv(in_fd, header.as_mut_ptr().cast(), size_of_val(&header), libc::MSG_TRUNC) };
        if n >= 0 || errno() != libc::EINTR {
            break n;
        }
    };
    let [magic, rate, channels, bits] = header.map(u32::from_le_bytes);
    if n != 16 || magic != kAudioMagic || rate == 0 || !(1..=8).contains(&channels) || !matches!(bits, 8 | 16 | 24 | 32)
    {
        logf!("ikernel: audio link: the device's first write is not a format");
        return;
    }
    logf!("ikernel: speaker: %u Hz, %u channels, %u bits", rate, channels, bits);
    let frame_bytes = (channels * (bits / 8)) as usize;
    let may_lag = (rate as usize).saturating_mul(frame_bytes) / 5; // 200 ms
    let mut client: c_int = -1;
    let mut out: Vec<u8> = Vec::new(); // what the client's socket has not taken yet
    let mut record = vec![0u8; 1 << 16];
    let drop_client = |client: &mut c_int, out: &mut Vec<u8>| {
        if *client >= 0 {
            unsafe { libc::close(*client) };
        }
        *client = -1;
        out.clear();
    };
    loop {
        while client >= 0 && !out.is_empty() {
            let w =
                unsafe { libc::send(client, out.as_ptr().cast(), out.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
            if w > 0 {
                out.drain(..w as usize);
            } else if w < 0 && errno() == libc::EINTR {
                continue;
            } else {
                let e = errno();
                if !(w < 0 && (e == libc::EAGAIN || e == libc::EWOULDBLOCK)) {
                    drop_client(&mut client, &mut out);
                }
                break;
            }
        }
        let client_events: c_short = libc::POLLIN | if out.is_empty() { 0 } else { libc::POLLOUT };
        let mut fds = [
            libc::pollfd { fd: in_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: ls, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: client, events: client_events, revents: 0 },
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            break;
        }
        if fds[2].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            // A client sends nothing: this is its end of the connection closing.
            let mut byte = 0u8;
            let r = unsafe { libc::recv(client, ptr::from_mut(&mut byte).cast(), 1, libc::MSG_DONTWAIT) };
            let e = errno();
            if r == 0 || (r < 0 && e != libc::EAGAIN && e != libc::EWOULDBLOCK && e != libc::EINTR) {
                drop_client(&mut client, &mut out);
            }
        }
        if fds[1].revents & libc::POLLIN != 0 {
            let fd = unsafe { libc::accept4(ls, ptr::null_mut(), ptr::null_mut(), libc::SOCK_CLOEXEC) };
            if fd >= 0 {
                // the newcomer is the client
                drop_client(&mut client, &mut out);
                let one: c_int = 1;
                unsafe {
                    libc::setsockopt(
                        fd,
                        libc::IPPROTO_TCP,
                        libc::TCP_NODELAY,
                        ptr::from_ref(&one).cast(),
                        size_of::<c_int>() as libc::socklen_t,
                    );
                }
                client = fd;
                out.extend_from_slice(header.as_flattened());
            }
        }
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            // Linux MSG_TRUNC reports the original packet length. Never send a
            // truncated cycle or shift the next cycle by part of a stereo frame.
            let r = unsafe {
                libc::recv(in_fd, record.as_mut_ptr().cast(), record.len(), libc::MSG_DONTWAIT | libc::MSG_TRUNC)
            };
            if r == 0 {
                break; // closed by the guest
            }
            if r < 0 {
                let e = errno();
                if e == libc::EAGAIN || e == libc::EWOULDBLOCK || e == libc::EINTR {
                    continue;
                }
                break;
            }
            let len = r as usize;
            if client >= 0 && out.len() <= may_lag && len <= record.len() && len.is_multiple_of(frame_bytes) {
                out.extend_from_slice(&record[..len]);
            }
        }
    }
    drop_client(&mut client, &mut out);
}

pub fn audio_open(cloexec: bool) -> c_int {
    unsafe {
        g_audio_owner.store(libc::getpid(), Ordering::Relaxed); // the speaker's server: it, and no other, reports the volume
                                                                // Records, so that a write is taken whole or not at all.
        let mut pair = [0 as c_int; 2];
        if libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) != 0 {
            return -1;
        }
        libc::fcntl(pair[1], libc::F_SETFL, libc::fcntl(pair[1], libc::F_GETFL) | libc::O_NONBLOCK);
        if !cloexec {
            libc::fcntl(pair[1], libc::F_SETFD, 0);
        }
        let e = start_detached(audio_main, pair[0] as isize as *mut c_void);
        if e != 0 {
            libc::close(pair[0]);
            libc::close(pair[1]);
            set_errno(e);
            return -1;
        }
        pair[1]
    }
}

// ---- the speaker's volume ----

struct VolumeFds {
    listener: c_int, // the link's listener, closed in forked children
    opening: bool,   // the check and the bind are apart
}

static g_volume_fds_lock: Lock = Lock::new();
static g_volume_fds: Global<VolumeFds> = Global::new(VolumeFds { listener: -1, opening: false });

pub fn volume_before_fork() {
    g_volume_fds_lock.lock();
}

pub fn volume_after_fork(child: bool) {
    unsafe {
        if child && (*g_volume_fds.get()).listener >= 0 {
            libc::close((*g_volume_fds.get()).listener);
            (*g_volume_fds.get()).listener = -1;
        }
    }
    g_volume_fds_lock.unlock();
}

/// The guest's records, to the app that plays the sound: nothing comes back.
extern "C" fn volume_main(arg: *mut c_void) -> *mut c_void {
    let in_fd = arg as isize as c_int;
    let mut ls: c_int = -1;
    let vol_sock = g_volume_socket.load(Ordering::Relaxed);
    if !vol_sock.is_null() {
        ls = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if ls >= 0 {
            let _hold = Hold::new(&g_volume_fds_lock);
            unsafe { (*g_volume_fds.get()).listener = ls };
        }
        let mut sa: libc::sockaddr_un = unsafe { core::mem::zeroed() };
        sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
        unsafe {
            libc::snprintf(sa.sun_path.as_mut_ptr().cast(), sa.sun_path.len(), c"%s".as_ptr(), vol_sock);
        }
        // A socket an earlier boot left is replaced only if nothing answers at it.
        let bind_here = |ls: c_int| -> bool {
            unsafe {
                if libc::bind(ls, ptr::from_ref(&sa).cast(), size_of::<libc::sockaddr_un>() as libc::socklen_t) == 0 {
                    return libc::listen(ls, 1) == 0;
                }
                if errno() != libc::EADDRINUSE {
                    return false;
                }
                // One process at a time: the check and the unlink would race otherwise.
                let mut lock_path = CStr::from_ptr(vol_sock).to_bytes().to_vec();
                lock_path.extend_from_slice(b".lock\0");
                let lf = libc::open(lock_path.as_ptr().cast(), libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC, 0o600);
                if lf >= 0 {
                    libc::flock(lf, libc::LOCK_EX);
                }
                let mut taken =
                    libc::bind(ls, ptr::from_ref(&sa).cast(), size_of::<libc::sockaddr_un>() as libc::socklen_t) == 0;
                if !taken && errno() == libc::EADDRINUSE {
                    let mut st: libc::stat = core::mem::zeroed();
                    if libc::lstat(vol_sock, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFSOCK {
                        let probe = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
                        let alive = probe >= 0
                            && libc::connect(
                                probe,
                                ptr::from_ref(&sa).cast(),
                                size_of::<libc::sockaddr_un>() as libc::socklen_t,
                            ) == 0;
                        if probe >= 0 {
                            libc::close(probe);
                        }
                        if !alive {
                            // a leftover, not a listener that serves the app
                            libc::unlink(vol_sock);
                            taken = libc::bind(
                                ls,
                                ptr::from_ref(&sa).cast(),
                                size_of::<libc::sockaddr_un>() as libc::socklen_t,
                            ) == 0;
                        }
                    }
                }
                if taken {
                    taken = libc::listen(ls, 1) == 0; // under the lock: another process waits for it
                }
                let err = errno();
                if lf >= 0 {
                    libc::flock(lf, libc::LOCK_UN);
                    libc::close(lf);
                }
                set_errno(err);
                taken
            }
        };
        if ls < 0 || !bind_here(ls) {
            logf!("ikernel: volume link: cannot listen on %s: errno %d", vol_sock, errno());
            let _hold = Hold::new(&g_volume_fds_lock);
            unsafe {
                if (*g_volume_fds.get()).listener == ls {
                    (*g_volume_fds.get()).listener = -1;
                }
                if ls >= 0 {
                    libc::close(ls);
                }
            }
            ls = -1;
        } else {
            let _hold = Hold::new(&g_volume_fds_lock);
            unsafe { (*g_volume_fds.get()).opening = false };
            logf!("ikernel: volume link on %s", vol_sock);
        }
    }
    if ls < 0 {
        let _hold = Hold::new(&g_volume_fds_lock);
        unsafe { (*g_volume_fds.get()).opening = false }; // no socket at all: the name is free again
    }
    unsafe {
        let mut client: c_int = -1;
        let mut record = [0u8; 8];
        let mut last = [0u8; 8]; // the guest's latest, for a client that comes
        let mut have_last = false;
        let mut pending = [0u8; 8]; // what the app's socket could not take yet
        let mut have_pending = false;
        let mut inrec = [0u8; 8]; // from the app, kept while it is partial
        let mut have_in = 0usize;
        loop {
            let polled_client = client;
            let client_events: c_short =
                libc::POLLIN | libc::POLLHUP | libc::POLLERR | if have_pending { libc::POLLOUT } else { 0 };
            let mut fds = [
                libc::pollfd { fd: in_fd, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: ls, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: client, events: client_events, revents: 0 },
            ];
            if libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) < 0 {
                if errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            if ls >= 0 && (fds[1].revents & libc::POLLIN) != 0 {
                let fd = libc::accept4(ls, ptr::null_mut(), ptr::null_mut(), libc::SOCK_CLOEXEC);
                if fd >= 0 {
                    let mut peer: libc::ucred = core::mem::zeroed();
                    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
                    // The app's user and no other: the socket is in the app's own directory.
                    if libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_PEERCRED,
                        ptr::from_mut(&mut peer).cast(),
                        &mut len,
                    ) != 0
                        || peer.uid != libc::getuid()
                    {
                        libc::close(fd);
                    } else {
                        if client >= 0 {
                            libc::close(client);
                        }
                        client = fd;
                        have_pending = false; // what the last client could not take is not this one's
                        have_in = 0;
                        libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
                        // What iOS has now: a link that comes back must not wait for a change.
                        if have_last {
                            libc::send(
                                client,
                                last.as_ptr().cast(),
                                last.len(),
                                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                            );
                        }
                    }
                }
            }
            if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let n = libc::read(in_fd, record.as_mut_ptr().cast(), record.len());
                if n == 0 {
                    break; // the driver closed the device: nothing left to relay
                }
                if n < 0 && errno() != libc::EAGAIN && errno() != libc::EINTR {
                    continue;
                }
                if n == record.len() as isize {
                    let magic = u32::from_ne_bytes(record[0..4].try_into().unwrap());
                    if magic == kVolumeMagic {
                        last = record;
                        have_last = true;
                        // Never wait on the app: a record it cannot take now is the app's to miss, not the
                        // driver's to stall on.
                        if client >= 0 {
                            if libc::send(
                                client,
                                record.as_ptr().cast(),
                                record.len(),
                                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                            ) < 0
                            {
                                let e = errno();
                                if e == libc::EAGAIN || e == libc::EWOULDBLOCK {
                                    pending = record; // sent when the socket takes it
                                    have_pending = true;
                                } else {
                                    libc::close(client);
                                    client = -1;
                                }
                            } else {
                                have_pending = false; // this one is newer than what waited
                            }
                        }
                    }
                }
            }
            if client >= 0 && client == polled_client && (fds[2].revents & libc::POLLIN) != 0 {
                let n = libc::recv(
                    client,
                    inrec.as_mut_ptr().add(have_in).cast(),
                    inrec.len() - have_in,
                    libc::MSG_DONTWAIT,
                );
                if n > 0 {
                    have_in += n as usize;
                    if have_in == inrec.len() {
                        let magic = u32::from_ne_bytes(inrec[0..4].try_into().unwrap());
                        // A volume the phone set goes to the guest, which applies it to iOS's own.
                        if magic == kVolumeMagic {
                            libc::send(
                                in_fd,
                                inrec.as_ptr().cast(),
                                inrec.len(),
                                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                            );
                        }
                        have_in = 0;
                    }
                } else {
                    let e = errno();
                    if n == 0 || (e != libc::EAGAIN && e != libc::EWOULDBLOCK && e != libc::EINTR) {
                        libc::close(client);
                        client = -1;
                        have_in = 0;
                    }
                }
            }
            if client >= 0
                && client == polled_client
                && have_pending
                && (fds[2].revents & libc::POLLOUT) != 0
                && libc::send(client, pending.as_ptr().cast(), pending.len(), libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
                    >= 0
            {
                have_pending = false;
            }
            if client >= 0 && client == polled_client && (fds[2].revents & (libc::POLLHUP | libc::POLLERR)) != 0 {
                libc::close(client); // the client the poll looked at, not one taken since
                client = -1;
            }
        }
        if client >= 0 {
            libc::close(client);
        }
        {
            let _hold = Hold::new(&g_volume_fds_lock);
            if (*g_volume_fds.get()).listener == ls {
                (*g_volume_fds.get()).listener = -1;
            }
            if ls >= 0 {
                libc::close(ls);
            }
        }
        libc::close(in_fd);
    }
    ptr::null_mut()
}

pub fn volume_open(cloexec: bool) -> c_int {
    unsafe {
        // The volume is the speaker's, and only the process that serves the speaker reports it: an
        // identity by what a process holds, not by a path a guest could put a file at.
        let owner = g_audio_owner.load(Ordering::Relaxed);
        if owner == 0 || libc::getpid() != owner {
            set_errno(libc::EPERM);
            return -1;
        }
        {
            let _hold = Hold::new(&g_volume_fds_lock);
            if (*g_volume_fds.get()).listener >= 0 || (*g_volume_fds.get()).opening {
                // a second open would take the socket
                set_errno(libc::EBUSY);
                return -1;
            }
            (*g_volume_fds.get()).opening = true;
        }
        let mut pair = [0 as c_int; 2];
        if libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) != 0 {
            let e = errno();
            let _hold = Hold::new(&g_volume_fds_lock);
            (*g_volume_fds.get()).opening = false;
            set_errno(e);
            return -1;
        }
        libc::fcntl(pair[1], libc::F_SETFL, libc::fcntl(pair[1], libc::F_GETFL) | libc::O_NONBLOCK);
        if !cloexec {
            libc::fcntl(pair[1], libc::F_SETFD, 0);
        }
        let e = start_detached(volume_main, pair[0] as isize as *mut c_void);
        if e != 0 {
            libc::close(pair[0]);
            libc::close(pair[1]);
            {
                let _hold = Hold::new(&g_volume_fds_lock);
                (*g_volume_fds.get()).opening = false;
            }
            set_errno(e);
            return -1;
        }
        pair[1]
    }
}

/// Starts serving (once per process). Input goes to the sink, on the link's thread.
pub fn start() {
    if g_port.load(Ordering::Relaxed) <= 0 || g_started.swap(true, Ordering::SeqCst) {
        return;
    }
    // SAFETY: spawns a detached host listener thread with no argument.
    unsafe {
        start_detached(listen_main, ptr::null_mut());
    }
}

/// Serves the battery link from the first process, which lives as long as the system: the
/// gauge has its first reading before the processes that read it start. Readings go to
/// kernel/battery.h.
pub fn serve_battery(path: &CStr) -> bool {
    let fd = listen_unix(path, c"battery");
    if fd < 0 {
        return false;
    }
    unsafe { (*g_battery_fds.get()).listener = fd };
    let err = unsafe { start_detached(battery_main, ptr::null_mut()) };
    if err != 0 {
        logf!("ikernel: battery link: cannot start listener: errno %d", err);
        unsafe {
            libc::close(fd);
            (*g_battery_fds.get()).listener = -1;
            libc::unlink(path.as_ptr());
        }
        return false;
    }
    true
}

pub fn battery_before_fork() {
    g_battery_fds_lock.lock();
}

pub fn battery_after_fork(child: bool) {
    unsafe {
        if child {
            let fds = &mut *g_battery_fds.get();
            if fds.client >= 0 {
                libc::close(fds.client);
            }
            if fds.listener >= 0 {
                libc::close(fds.listener);
            }
            fds.client = -1;
            fds.listener = -1;
        }
    }
    g_battery_fds_lock.unlock();
}

/// Serves the torch link from the first process. Status goes to and requests come from
/// kernel/torch.h.
pub fn serve_torch(path: &CStr) -> bool {
    let fd = listen_unix(path, c"torch");
    if fd < 0 {
        return false;
    }
    let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if wake < 0 {
        logf!("ikernel: torch link: cannot create eventfd: errno %d", errno());
        unsafe {
            libc::close(fd);
            libc::unlink(path.as_ptr());
        }
        return false;
    }
    g_torch_stop.store(false, Ordering::Release);
    g_torch_watch_start_gen.store(unsafe { (*torch::cmd_generation()).load(Ordering::Acquire) }, Ordering::Relaxed);
    unsafe {
        (*g_torch_fds.get()).listener = fd;
        (*g_torch_fds.get()).wake = wake;
    }
    let mut wt = MaybeUninit::<libc::pthread_t>::uninit();
    let err = create_host_thread(wt.as_mut_ptr(), ptr::null(), torch_cmd_watch, wake as isize as *mut c_void);
    if err != 0 {
        logf!("ikernel: torch link: cannot start watcher: errno %d", err);
        unsafe {
            libc::close(wake);
            libc::close(fd);
            (*g_torch_fds.get()).listener = -1;
            (*g_torch_fds.get()).wake = -1;
            libc::unlink(path.as_ptr());
        }
        return false;
    }
    let wt = unsafe { wt.assume_init() };
    let err = unsafe { start_detached(torch_main, ptr::null_mut()) };
    if err != 0 {
        logf!("ikernel: torch link: cannot start listener: errno %d", err);
        g_torch_stop.store(true, Ordering::Release);
        torch::wake_cmd_watchers();
        unsafe {
            libc::pthread_join(wt, ptr::null_mut());
            libc::close(wake);
            libc::close(fd);
            (*g_torch_fds.get()).listener = -1;
            (*g_torch_fds.get()).wake = -1;
            libc::unlink(path.as_ptr());
        }
        return false;
    }
    torch::set_bridge_enabled();
    unsafe { libc::pthread_detach(wt) };
    true
}

/// Internal poll-loop state for the torch link (exposed for host unit testing).
#[derive(Clone, Copy, Debug)]
pub struct TorchSession {
    pub ls: c_int,
    pub wake: c_int,
    pub uid: u32,
    pub self_host_pid: i32,
    pub client: c_int,
    pub owner_pidfd: c_int,
    pub watched_pid: i32,
    pub rec: [u8; 16],
    pub have: usize,
    pub sent_cmd_gen: u32,
}

impl Default for TorchSession {
    fn default() -> Self {
        Self {
            ls: -1,
            wake: -1,
            uid: 0,
            self_host_pid: 0,
            client: -1,
            owner_pidfd: -1,
            watched_pid: 0,
            rec: [0; 16],
            have: 0,
            sent_cmd_gen: 0,
        }
    }
}

impl TorchSession {
    pub fn clear_owner_watch(&mut self) {
        if self.owner_pidfd >= 0 {
            let _hold = Hold::new(&g_torch_fds_lock);
            unsafe {
                libc::close(self.owner_pidfd);
                if (*g_torch_fds.get()).owner_pidfd == self.owner_pidfd {
                    (*g_torch_fds.get()).owner_pidfd = -1;
                }
            }
            self.owner_pidfd = -1;
        }
        self.watched_pid = 0;
    }

    /// Tracks the owning guest process via pidfd so SIGKILL turns the LED off even before the
    /// parent reaps the child. Returns false if the owner has already died and been released.
    pub fn sync_owner_watch(&mut self, op: u32, owner_pid: i32) -> bool {
        if op != torch::kRequestOn || owner_pid <= 0 || owner_pid == self.self_host_pid {
            self.clear_owner_watch();
            return true;
        }
        if owner_pid == self.watched_pid && self.owner_pidfd >= 0 {
            return true;
        }
        self.clear_owner_watch();
        let pfd: c_int;
        let mut pfd_err: c_int = 0;
        {
            let _hold = Hold::new(&g_torch_fds_lock);
            unsafe {
                pfd = libc::syscall(NR_PIDFD_OPEN, owner_pid as libc::pid_t, 0u32) as c_int;
                if pfd >= 0 {
                    self.owner_pidfd = pfd;
                    if self.ls >= 0 && self.ls == (*g_torch_fds.get()).listener {
                        (*g_torch_fds.get()).owner_pidfd = pfd;
                    }
                    self.watched_pid = owner_pid;
                } else {
                    pfd_err = errno();
                }
            }
        }
        if pfd < 0 && pfd_err == libc::ESRCH {
            torch::release_process(owner_pid);
            return false;
        }
        true
    }

    pub fn drop_client(&mut self) {
        if self.client < 0 {
            return;
        }
        {
            let _hold = Hold::new(&g_torch_fds_lock);
            unsafe {
                libc::close(self.client);
                if (*g_torch_fds.get()).client == self.client {
                    (*g_torch_fds.get()).client = -1;
                }
            }
            self.client = -1;
        }
        self.have = 0;
        torch::report_disconnect();
    }

    /// Forwards only undelivered guest command generations (gen != sent_cmd_gen) so a
    /// reconnect never replays an already-applied OFF or ON over later Android torch changes.
    pub fn send_desired(&mut self) {
        for _tries in 0..4 {
            let mut op = torch::kRequestOff;
            let mut level = 0.0f32;
            let mut gen = 0u32;
            let mut owner_pid = 0i32;
            if !torch::desired(Some(&mut op), Some(&mut level), Some(&mut gen), Some(&mut owner_pid)) {
                self.clear_owner_watch();
                return;
            }
            if !self.sync_owner_watch(op, owner_pid) {
                continue;
            }
            if self.client < 0 || gen == self.sent_cmd_gen {
                return;
            }
            let req = torch::Request {
                magic: torch::kRequestMagic,
                on: op,
                level: if op == torch::kRequestOn { level } else { 0.0 },
            };
            if !unsafe { write_all(self.client, ptr::from_ref(&req).cast(), size_of::<torch::Request>()) } {
                self.drop_client();
                return;
            }
            self.sent_cmd_gen = gen;
            return;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_poll(
        &mut self,
        ls_revents: c_short,
        wake_revents: c_short,
        client_revents: c_short,
        owner_revents: c_short,
        polled_client: c_int,
        polled_owner_pidfd: c_int,
        polled_owner_pid: i32,
    ) -> bool {
        const _: () = assert!(size_of::<[u8; 16]>() == size_of::<torch::Status>());
        // Handle owner death first using the PID captured for this poll() call, before any
        // command wake or accept event can call send_desired() and replace watched_pid.
        if polled_owner_pidfd >= 0 && (owner_revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            self.clear_owner_watch();
            torch::release_process(polled_owner_pid);
            self.send_desired();
        }
        if self.ls >= 0 && (ls_revents & libc::POLLIN) != 0 {
            let mut fd: c_int;
            {
                let _hold = Hold::new(&g_torch_fds_lock);
                unsafe {
                    fd = libc::accept4(self.ls, ptr::null_mut(), ptr::null_mut(), libc::SOCK_CLOEXEC);
                    if fd < 0 {
                        let e = errno();
                        if e != libc::EINTR && e != libc::EAGAIN {
                            return false;
                        }
                    } else {
                        let mut peer: libc::ucred = core::mem::zeroed();
                        let mut len = size_of::<libc::ucred>() as libc::socklen_t;
                        if libc::getsockopt(
                            fd,
                            libc::SOL_SOCKET,
                            libc::SO_PEERCRED,
                            ptr::from_mut(&mut peer).cast(),
                            &mut len,
                        ) == 0
                            && peer.uid == self.uid
                        {
                            let tv = libc::timeval { tv_sec: 2, tv_usec: 0 };
                            libc::setsockopt(
                                fd,
                                libc::SOL_SOCKET,
                                libc::SO_SNDTIMEO,
                                ptr::from_ref(&tv).cast(),
                                size_of::<libc::timeval>() as libc::socklen_t,
                            );
                            if self.client >= 0 {
                                libc::close(self.client);
                            }
                            self.client = fd;
                            if self.ls == (*g_torch_fds.get()).listener {
                                (*g_torch_fds.get()).client = fd;
                            }
                            self.have = 0;
                        } else {
                            libc::close(fd);
                            fd = -1;
                        }
                    }
                }
            }
            if fd >= 0 {
                self.send_desired();
            }
        }
        if self.wake >= 0 && (wake_revents & libc::POLLIN) != 0 {
            let mut val = 0u64;
            unsafe { while libc::read(self.wake, ptr::from_mut(&mut val).cast(), size_of::<u64>()) > 0 {} }
            self.send_desired();
        }
        if polled_client >= 0
            && self.client == polled_client
            && (client_revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
        {
            while self.client >= 0 {
                let r = unsafe {
                    libc::recv(
                        self.client,
                        self.rec.as_mut_ptr().add(self.have).cast(),
                        self.rec.len() - self.have,
                        libc::MSG_DONTWAIT,
                    )
                };
                if r == 0 {
                    self.drop_client();
                    break;
                }
                if r < 0 {
                    let e = errno();
                    if e == libc::EINTR {
                        continue;
                    }
                    if e == libc::EAGAIN || e == libc::EWOULDBLOCK {
                        break;
                    }
                    self.drop_client();
                    break;
                }
                self.have += r as usize;
                if self.have < self.rec.len() {
                    continue;
                }
                self.have = 0;
                let st = unsafe { self.rec.as_ptr().cast::<torch::Status>().read_unaligned() };
                if !torch::valid_status(&st) {
                    self.drop_client();
                    break;
                }
                torch::report_status(&st);
            }
        }
        true
    }

    pub fn shutdown(&mut self) {
        self.clear_owner_watch();
        self.drop_client();
    }
}

pub fn torch_before_fork() {
    g_torch_fds_lock.lock();
}

pub fn torch_after_fork(child: bool) {
    unsafe {
        if child {
            let fds = &mut *g_torch_fds.get();
            if fds.client >= 0 {
                libc::close(fds.client);
            }
            if fds.listener >= 0 {
                libc::close(fds.listener);
            }
            if fds.wake >= 0 {
                libc::close(fds.wake);
            }
            if fds.owner_pidfd >= 0 {
                libc::close(fds.owner_pidfd);
            }
            fds.client = -1;
            fds.listener = -1;
            fds.wake = -1;
            fds.owner_pidfd = -1;
        }
    }
    g_torch_fds_lock.unlock();
}

pub fn set_input_sink(sink: InputSink) {
    g_sink.store(sink as *mut (), Ordering::SeqCst);
}

/// The panel power mode: 0 = off, 1 = on (normal refresh), 2 = AOD (on, dimmed, 1 Hz).
pub fn power_mode(mode: u8) {
    unsafe {
        libc::pthread_mutex_lock(g_lock.get());
        (*g_panel.get()).power = mode.min(2);
        libc::pthread_cond_broadcast(g_cond.get());
        libc::pthread_mutex_unlock(g_lock.get());
    }
}

/// The panel is switched on or off (it starts on).
#[allow(dead_code)]
pub fn power(on: bool) {
    power_mode(u8::from(on));
}

/// How often iOS wants a motion sensor's samples (microseconds between them, 0: none).
pub fn sensor_interval(sensor: Sensor, us: u32) {
    unsafe {
        libc::pthread_mutex_lock(g_lock.get());
        if (0..=kSensors).contains(&sensor) {
            (*g_panel.get()).sensor_us[sensor as usize] = us;
        }
        libc::pthread_cond_broadcast(g_cond.get());
        libc::pthread_mutex_unlock(g_lock.get());
    }
}

pub fn set_scanout(lock: fn(&mut Picture) -> bool, unlock: fn()) {
    g_scanout_lock.store(lock as *mut (), Ordering::SeqCst);
    g_scanout_unlock.store(unlock as *mut (), Ordering::SeqCst);
}

/// The picture changed. `shown_by_host`: the GPU's host shows this one itself, so only a client
/// that takes those too reads it. (C++ default false.)
pub fn changed(shown_by_host: bool) {
    if g_port.load(Ordering::Relaxed) <= 0 {
        return;
    }
    start();
    unsafe {
        libc::pthread_mutex_lock(g_lock.get());
        (*g_panel.get()).changes = (*g_panel.get()).changes.wrapping_add(1);
        if shown_by_host {
            (*g_panel.get()).host_changes = (*g_panel.get()).host_changes.wrapping_add(1);
        }
        libc::pthread_cond_broadcast(g_cond.get());
        libc::pthread_mutex_unlock(g_lock.get());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_forwards_first_and_subsequent_stereo_cycles_bit_exactly() {
        use std::io::Read;
        use std::net::{TcpListener, TcpStream};
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        // Queue two connects before starting the relay. Each of its first two
        // polls sees both a connection and a PCM record ready. This also covers
        // replacing an existing client after the format has been read.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut first = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut receiver = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut pair = [-1; 2];
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, pair.as_mut_ptr()) }, 0);
        let [reader, writer] = pair.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        let send = |bytes: &[u8]| {
            assert_eq!(
                unsafe { libc::send(writer.as_raw_fd(), bytes.as_ptr().cast(), bytes.len(), libc::MSG_DONTWAIT) },
                bytes.len() as isize
            );
        };
        let header = [kAudioMagic, 48000, 2, 16].map(u32::to_le_bytes).concat();
        let pcm: Vec<u8> = (0..512i16).flat_map(|i| [i16::MIN + i, i16::MAX - i]).flat_map(i16::to_le_bytes).collect();
        send(&header);
        send(&pcm[..4]);
        send(&pcm);
        send(&[1, 2, 3]); // partial frame
        send(&vec![0xaa; (1 << 16) + 4]); // truncated record
        send(&[0; 4]);
        send(&pcm[4..]);
        drop(writer);
        forward_speaker(reader.as_raw_fd(), listener.as_raw_fd());
        drop(listener);
        let mut output = Vec::new();
        first.read_to_end(&mut output).unwrap();
        assert_eq!(output, [header.as_slice(), &pcm[..4]].concat());
        output.clear();
        receiver.read_to_end(&mut output).unwrap();
        assert_eq!(output, [header.as_slice(), &pcm, &[0; 4], &pcm[4..]].concat());
    }

    #[test]
    fn f16_conversion() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x8000).to_bits(), (-0.0f32).to_bits());
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0x3800), 0.5);
        assert_eq!(f16_to_f32(0xbc00), -1.0);
        assert!((f16_to_f32(0x0001) - 2.0f32.powi(-24)).abs() < 1e-12);
        assert!((f16_to_f32(0x0200) - 2.0f32.powi(-15)).abs() < 1e-12);
        assert!(f16_to_f32(0x7c00).is_infinite() && f16_to_f32(0x7c00).is_sign_positive());
        assert!(f16_to_f32(0x7e00).is_nan());
    }

    #[test]
    fn battery_report_validation() {
        let mut r = battery::Report {
            percent: 85,
            status: battery::kStatusCharging,
            plugged: 1,
            present: 1,
            temperature: 300,
            voltage: 4100,
            current: 500,
            charge: 3200,
            cycles: 12,
        };
        assert!(valid_battery_report(&r));
        r.percent = 101;
        assert!(!valid_battery_report(&r));
        r.percent = 85;
        r.present = 2;
        assert!(!valid_battery_report(&r));
        r.present = 1;
        r.charge = -2;
        assert!(!valid_battery_report(&r));
        r.charge = -1;
        r.cycles = -1;
        assert!(valid_battery_report(&r));
    }

    #[test]
    fn scan_bgra8_and_rgba16f() {
        static BGRA_PIXELS: [u8; 8] = [0x10, 0x20, 0x30, 0x40, 0xaa, 0xbb, 0xcc, 0x00];
        fn lock_bgra(p: &mut Picture) -> bool {
            *p = Picture { pixels: BGRA_PIXELS.as_ptr(), width: 2, height: 1, bytes_per_row: 8, rgba16f: false };
            true
        }
        fn unlock_noop() {}

        set_scanout(lock_bgra, unlock_noop);
        let mut out = Vec::new();
        let (mut w, mut h) = (0, 0);
        let h_bgra = scan(&mut out, &mut w, &mut h);
        assert_ne!(h_bgra, 0);
        assert_eq!((w, h), (2, 1));
        assert_eq!(out, vec![0x30, 0x20, 0x10, 0xff, 0xcc, 0xbb, 0xaa, 0xff]);

        // RGBA16F: (1.0, 0.5, -0.5, 0.0) -> (255, 128, 0, 255)
        static F16_PIXELS: [u8; 8] = [0x00, 0x3c, 0x00, 0x38, 0x00, 0xb8, 0x00, 0x00];
        fn lock_f16(p: &mut Picture) -> bool {
            *p = Picture { pixels: F16_PIXELS.as_ptr(), width: 1, height: 1, bytes_per_row: 8, rgba16f: true };
            true
        }
        set_scanout(lock_f16, unlock_noop);
        let h_f16 = scan(&mut out, &mut w, &mut h);
        assert_ne!(h_f16, 0);
        assert_eq!((w, h), (1, 1));
        assert_eq!(out, vec![255, 128, 0, 255]);
    }

    #[test]
    fn torch_session_partial_and_invalid_status() {
        let mut pair = [0 as c_int; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) },
            0
        );
        let mut s = TorchSession { client: pair[0], ..TorchSession::default() };

        // Send a valid 16-byte status in two halves to verify partial buffering.
        let st = torch::Status {
            magic: torch::kStatusMagic,
            flags: torch::kFlagKnown | torch::kFlagHasFlash | torch::kFlagAvailable | torch::kFlagOn,
            max_strength: 5,
            level: 0.5,
        };
        let bytes = unsafe { core::slice::from_raw_parts(ptr::from_ref(&st).cast::<u8>(), size_of::<torch::Status>()) };
        assert_eq!(unsafe { libc::write(pair[1], bytes[..6].as_ptr().cast(), 6) }, 6);
        assert!(s.handle_poll(0, 0, libc::POLLIN, 0, s.client, -1, 0));
        assert_eq!(s.have, 6);
        assert!(s.client >= 0);

        assert_eq!(unsafe { libc::write(pair[1], bytes[6..].as_ptr().cast(), 10) }, 10);
        assert!(s.handle_poll(0, 0, libc::POLLIN, 0, s.client, -1, 0));
        assert_eq!(s.have, 0);
        assert!(s.client >= 0);

        // An invalid status drops the client.
        let bad = torch::Status { magic: 0, flags: 0, max_strength: 0, level: 0.0 };
        assert_eq!(
            unsafe { libc::write(pair[1], ptr::from_ref(&bad).cast(), size_of::<torch::Status>()) },
            size_of::<torch::Status>() as isize
        );
        assert!(s.handle_poll(0, 0, libc::POLLIN, 0, s.client, -1, 0));
        assert_eq!(s.client, -1);

        s.shutdown();
        unsafe { libc::close(pair[1]) };
    }

    #[test]
    fn torch_session_delivers_rapid_on_level_off_without_blocking() {
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        shm::init();
        torch::init();

        let mut pair = [0 as c_int; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) },
            0
        );
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        assert!(wake >= 0);

        let mut s = TorchSession { wake, client: pair[0], ..TorchSession::default() };
        let read_req = |fd: c_int| -> torch::Request {
            let mut buf = [0u8; size_of::<torch::Request>()];
            assert_eq!(unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) }, buf.len() as isize);
            unsafe { buf.as_ptr().cast::<torch::Request>().read_unaligned() }
        };

        // Rapid ON(0.5) -> ON(1.0) -> OFF updates delivered promptly on wake without dropping OFF.
        let one = 1u64;
        for (on, level, expect_op, expect_level) in [
            (true, 0.5f32, torch::kRequestOn, 0.5f32),
            (true, 1.0f32, torch::kRequestOn, 1.0f32),
            (false, 0.0f32, torch::kRequestOff, 0.0f32),
        ] {
            torch::request(on, level);
            assert_eq!(unsafe { libc::write(wake, ptr::from_ref(&one).cast(), size_of::<u64>()) }, 8);
            assert!(s.handle_poll(0, libc::POLLIN, 0, 0, s.client, -1, 0));
            let req = read_req(pair[1]);
            let (req_magic, req_on, req_level) = (req.magic, req.on, req.level);
            assert_eq!(req_magic, torch::kRequestMagic);
            assert_eq!(req_on, expect_op);
            assert!((req_level - expect_level).abs() < 1e-6);
        }

        // Duplicate wake with no new command generation sends nothing.
        assert_eq!(unsafe { libc::write(wake, ptr::from_ref(&one).cast(), size_of::<u64>()) }, 8);
        assert!(s.handle_poll(0, libc::POLLIN, 0, 0, s.client, -1, 0));
        let mut probe = [0u8; 1];
        assert_eq!(unsafe { libc::recv(pair[1], probe.as_mut_ptr().cast(), 1, libc::MSG_DONTWAIT) }, -1);
        let err = errno();
        assert!(err == libc::EAGAIN || err == libc::EWOULDBLOCK);

        s.shutdown();
        unsafe {
            libc::close(wake);
            libc::close(pair[1]);
        }
    }
}
