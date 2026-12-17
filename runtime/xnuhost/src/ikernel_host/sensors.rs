// SPDX-License-Identifier: MIT
//! The motion sensors to ikernel's panel link ('IDSN' and 'IDDM'), from OneiOS's sensor hub bridge
//! (onebridges::sensors: the S24 Ultra's SSC over QRTR, no Android framework). iOS asks for each sensor with 'IDSR'
//! (microseconds between samples, 0 off): a sensor iOS has not asked for, or turned off, sends nothing. Raw
//! accelerometer/gyroscope/magnetometer and fused 6-DOF device motion ('IDDM') are rate-limited to their asked
//! interval, while physical device orientation ('IDSN' sensor 5, UIDeviceOrientation 1..=6) is computed from gravity
//! with 60-degree hysteresis (matching iDroid's MotionSensors) and sent immediately on change whenever iOS subscribes
//! to Orientation, even while DeviceMotion and Accelerometer are off. Display-off pause stays in the SSC hub.
//!
//! Units, iOS's (CoreMotion): the accelerometer is the gravity vector in g (face up on a table z = -1; Android reads
//! the reaction to gravity, so the sign turns round), the gyroscope rad/s, the magnetometer microtesla. DeviceMotion
//! carries body-to-world attitude quaternion (x, y, z, w; identity when face up), rotation rate in rad/s, and user
//! acceleration in g (accel_ios - gravity_ios). The phone's frame is the panel's: both are portrait, y up the panel.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use onebridges::brightness::Bright;
use onebridges::sensors::{self, Motion};
use xh_core::{loge, logi};

use super::panel::Panel;
use super::thermal_link::{Environment, EnvironmentalSample};
use super::wire::{self, DeviceMotion, Sensor};

const STANDARD_GRAVITY: f32 = 9.80665;
/// Gravity angles in the screen plane (`atan2(x, -y)` in degrees) for `UIDeviceOrientation` 1..=4:
/// 1 portrait (0°), 2 upside down (180°), 3 landscape left (-90°, top to left), 4 landscape right (+90°, top to right).
const ORIENTATION_ANGLES: [f64; 5] = [0.0, 0.0, 180.0, -90.0, 90.0];
const MAX_FRAME_BYTES: usize = 20 + 20 * 4 + 48; // IDTM + Accel + Gyro + Mag + Orientation + DeviceMotion

/// Converts Android accelerometer m/s^2 (reaction to gravity) to iOS gravity vector in g.
fn accel_to_ios_g(accel: [f32; 3]) -> [f32; 3] {
    accel.map(|v| -v / STANDARD_GRAVITY)
}

/// The raw samples iOS gets from one hub reading.
fn motion_samples(m: &Motion) -> [Option<(Sensor, [f32; 3])>; 3] {
    [
        Some((Sensor::Accelerometer, accel_to_ios_g(m.accel))),
        m.have_gyro.then_some((Sensor::Gyro, m.gyro)),
        m.have_mag.then_some((Sensor::Magnetometer, m.mag)),
    ]
}

fn orientation_name(o: u8) -> &'static str {
    match o {
        1 => "portrait",
        2 => "upside-down",
        3 => "landscape-left",
        4 => "landscape-right",
        5 => "face-up",
        6 => "face-down",
        _ => "unknown",
    }
}

fn angular_distance_deg(a: f64, b: f64) -> f64 {
    let d = (a - b).abs() % 360.0;
    if d > 180.0 {
        360.0 - d
    } else {
        d
    }
}

/// Tracks physical `UIDeviceOrientation` (1..=6) from iOS-frame acceleration in g using iDroid's gravity
/// classification and 60-degree hysteresis so screen auto-rotation reacts immediately without chatter.
#[derive(Default)]
struct OrientationTracker {
    held: u8,
    flat_candidate: u8,
}

impl OrientationTracker {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Returns `Some(next)` when orientation changed to a valid `UIDeviceOrientation` (1..=6).
    /// Call [`Self::commit`] only after sending succeeds so a disconnected link never drops the first event.
    fn pending(&mut self, accel_ios: [f32; 3]) -> Option<u8> {
        let next = self.classify(accel_ios);
        // Brief dips through the flat threshold during a lift can alternate portrait and face-up
        // on adjacent SSC frames. Confirm only entry into flat, never first delivery, lift or rotation.
        let confirm_flat = matches!(self.held, 1..=4) && matches!(next, 5 | 6);
        let waiting = confirm_flat && self.flat_candidate != next;
        self.flat_candidate = if confirm_flat { next } else { 0 };
        (!waiting && next != 0 && next != self.held).then_some(next)
    }

    fn commit(&mut self, orientation: u8) {
        self.held = orientation;
        self.flat_candidate = 0;
    }

    fn classify(&self, accel_ios: [f32; 3]) -> u8 {
        let [x, y, z] = accel_ios;
        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            return self.held;
        }
        let g = (x * x + y * y + z * z).sqrt();
        if !g.is_finite() || !(0.8..=1.2).contains(&g) {
            return self.held;
        }
        let mut now = self.held;
        if f64::from(x).hypot(f64::from(y)) > 0.5 * f64::from(g) {
            // Gravity's angle in the screen's plane: 0 portrait, 180 upside down,
            // -90 landscape left (top to the left), +90 landscape right (top to the right).
            let angle = f64::from(x).atan2(-f64::from(y)).to_degrees();
            if !(1..=4).contains(&self.held)
                || angular_distance_deg(angle, ORIENTATION_ANGLES[self.held as usize]) > 60.0
            {
                now = 1;
                for o in 2u8..=4 {
                    if angular_distance_deg(angle, ORIENTATION_ANGLES[o as usize])
                        < angular_distance_deg(angle, ORIENTATION_ANGLES[now as usize])
                    {
                        now = o;
                    }
                }
            }
        } else if z.abs() > 0.9 * g {
            now = if z < 0.0 { 5 } else { 6 };
        }
        now
    }
}

/// 6-DOF Mahony complementary IMU filter producing CoreMotion `DeviceMotion` ('IDDM') directly from SSC
/// accelerometer + gyroscope samples (since Android's `SensorManager` is absent in a OneiOS session).
struct DeviceMotionFusion {
    /// Body-to-world unit quaternion `(x, y, z, w)`; identity `(0, 0, 0, 1)` when face up.
    q: [f32; 4],
    integral_err: [f32; 3],
    last_ns: u64,
    initialized: bool,
}

impl Default for DeviceMotionFusion {
    fn default() -> Self {
        Self { q: [0.0, 0.0, 0.0, 1.0], integral_err: [0.0; 3], last_ns: 0, initialized: false }
    }
}

impl DeviceMotionFusion {
    const KP: f32 = 2.0;
    const KI: f32 = 0.05;
    const MAX_INTEGRAL: f32 = 0.1;
    const MAX_DT_SECS: f32 = 0.5;

    fn reset(&mut self) {
        self.integral_err = [0.0; 3];
        self.last_ns = 0;
        self.initialized = false;
    }

    /// World gravity `(0, 0, -1)` rotated into the iOS body frame by `q*`: `q* (0, 0, -1) q`.
    fn gravity_body(q: [f32; 4]) -> [f32; 3] {
        let [qx, qy, qz, qw] = q;
        [-2.0 * (qx * qz - qw * qy), -2.0 * (qy * qz + qw * qx), 2.0 * (qx * qx + qy * qy) - 1.0]
    }

    /// Shortest-arc body-to-world quaternion aligning body gravity `accel_ios` with world `(0, 0, -1)`.
    fn quat_from_gravity(accel_ios: [f32; 3]) -> Option<[f32; 4]> {
        let [x, y, z] = accel_ios;
        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            return None;
        }
        let mag = (x * x + y * y + z * z).sqrt();
        if !mag.is_finite() || mag < 0.1 {
            return None;
        }
        let (ax, ay, az) = (x / mag, y / mag, z / mag);
        let dot = -az; // a_hat . (0, 0, -1)
        if dot > 1.0 - 1e-6 {
            return Some([0.0, 0.0, 0.0, 1.0]);
        }
        if dot < -1.0 + 1e-6 {
            return Some([1.0, 0.0, 0.0, 0.0]);
        }
        // a_hat x (0, 0, -1) = (-ay, ax, 0), w = 1 + dot
        let raw = [-ay, ax, 0.0, 1.0 + dot];
        Some(normalize_quat(raw))
    }

    fn update(&mut self, accel_ios: [f32; 3], gyro: [f32; 3], have_gyro: bool, now_ns: u64) -> DeviceMotion {
        let accel_ok = accel_ios.iter().all(|v| v.is_finite());
        let accel_mag =
            if accel_ok { (accel_ios[0].powi(2) + accel_ios[1].powi(2) + accel_ios[2].powi(2)).sqrt() } else { 0.0 };
        let gyro_clean = if have_gyro && gyro.iter().all(|v| v.is_finite()) { gyro } else { [0.0; 3] };

        let dt = if self.initialized && now_ns > self.last_ns { (now_ns - self.last_ns) as f64 * 1e-9 } else { 0.0 };
        let reset_needed = !self.initialized || dt <= 0.0 || dt > f64::from(Self::MAX_DT_SECS);
        if reset_needed {
            if let Some(q) = Self::quat_from_gravity(accel_ios) {
                self.q = q;
            }
            self.integral_err = [0.0; 3];
            self.initialized = true;
            self.last_ns = now_ns;
        } else if !have_gyro {
            if (0.7..=1.3).contains(&accel_mag) {
                if let Some(q) = Self::quat_from_gravity(accel_ios) {
                    self.q = q;
                }
            }
            self.last_ns = now_ns;
        } else {
            let dt = dt as f32;
            let mut w = gyro_clean;
            if (0.7..=1.3).contains(&accel_mag) {
                let a_hat = [accel_ios[0] / accel_mag, accel_ios[1] / accel_mag, accel_ios[2] / accel_mag];
                let g_hat = Self::gravity_body(self.q);
                // err = a_hat x g_hat drives q* (0,0,-1) q toward a_hat in body coordinates.
                let err = [
                    a_hat[1] * g_hat[2] - a_hat[2] * g_hat[1],
                    a_hat[2] * g_hat[0] - a_hat[0] * g_hat[2],
                    a_hat[0] * g_hat[1] - a_hat[1] * g_hat[0],
                ];
                for i in 0..3 {
                    self.integral_err[i] =
                        (self.integral_err[i] + Self::KI * err[i] * dt).clamp(-Self::MAX_INTEGRAL, Self::MAX_INTEGRAL);
                    w[i] += Self::KP * err[i] + self.integral_err[i];
                }
            }
            let [qx, qy, qz, qw] = self.q;
            let half_dt = 0.5 * dt;
            let next = [
                qx + half_dt * (qw * w[0] + qy * w[2] - qz * w[1]),
                qy + half_dt * (qw * w[1] - qx * w[2] + qz * w[0]),
                qz + half_dt * (qw * w[2] + qx * w[1] - qy * w[0]),
                qw + half_dt * (-qx * w[0] - qy * w[1] - qz * w[2]),
            ];
            self.q = normalize_quat(next);
            self.last_ns = now_ns;
        }

        let g_body = Self::gravity_body(self.q);
        let user_acceleration = if accel_ok {
            [accel_ios[0] - g_body[0], accel_ios[1] - g_body[1], accel_ios[2] - g_body[2]]
        } else {
            [0.0; 3]
        };
        DeviceMotion { attitude: self.q, rotation_rate: gyro_clean, user_acceleration }
    }
}

fn normalize_quat(q: [f32; 4]) -> [f32; 4] {
    let norm = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if !norm.is_finite() || norm < 1e-12 {
        [0.0, 0.0, 0.0, 1.0]
    } else {
        q.map(|c| c / norm)
    }
}

/// Stateful per-hub motion processor that builds and sends panel-link records for raw sensors,
/// change-driven Orientation, and 6-DOF DeviceMotion.
#[derive(Default)]
struct MotionProcessor {
    orientation: OrientationTracker,
    orientation_gen: u64,
    fusion: DeviceMotionFusion,
}

impl MotionProcessor {
    fn handle(&mut self, m: &Motion, rates: &Rates, now_ns: u64, panel: &Panel) -> bool {
        if !rates.any() {
            self.orientation.reset();
            self.fusion.reset();
            return true;
        }
        let gen = rates.orientation_gen();
        let want_orient = rates.enabled(Sensor::Orientation);
        if gen != self.orientation_gen || !want_orient {
            self.orientation_gen = gen;
            self.orientation.reset();
        }
        let want_dm = rates.enabled(Sensor::DeviceMotion);
        if !want_dm {
            self.fusion.reset();
        }

        let accel_ios = accel_to_ios_g(m.accel);
        let mut frame = [0u8; MAX_FRAME_BYTES];
        let mut len = 20;

        for (sensor, xyz) in motion_samples(m).into_iter().flatten() {
            if rates.due(sensor, now_ns) {
                frame[len..len + 20].copy_from_slice(&wire::sensor(sensor, xyz));
                len += 20;
            }
        }

        let pending_orient = if want_orient { self.orientation.pending(accel_ios) } else { None };
        if let Some(o) = pending_orient {
            frame[len..len + 20].copy_from_slice(&wire::sensor(Sensor::Orientation, [f32::from(o), 0.0, 0.0]));
            len += 20;
        }

        if want_dm {
            let dm = self.fusion.update(accel_ios, m.gyro, m.have_gyro, now_ns);
            if rates.due(Sensor::DeviceMotion, now_ns) {
                frame[len..len + 48].copy_from_slice(&wire::device_motion(&dm));
                len += 48;
            }
        }

        if len > 20 {
            frame[..20].copy_from_slice(&wire::time(now_ns));
            let ok = panel.send(&frame[..len]);
            if ok {
                if let Some(o) = pending_orient {
                    self.orientation.commit(o);
                    logi!("ikernel: sensors: orientation -> {} ({})", o, orientation_name(o));
                }
            }
            return ok;
        }
        true
    }
}

/// Each sensor's asked interval and when it was last sent.
#[derive(Default)]
pub struct Rates {
    interval_us: [AtomicU32; 5],
    last_ns: [AtomicU64; 5],
    orientation_gen: AtomicU64,
}

impl Rates {
    pub fn set(&self, s: Sensor, interval_us: u32) {
        self.interval_us[s.index()].store(interval_us, Ordering::Relaxed);
        self.last_ns[s.index()].store(0, Ordering::Relaxed);
        if s == Sensor::Orientation {
            self.orientation_gen.fetch_add(1, Ordering::Release);
        }
    }

    pub fn enabled(&self, s: Sensor) -> bool {
        self.interval_us[s.index()].load(Ordering::Acquire) != 0
    }

    fn orientation_gen(&self) -> u64 {
        self.orientation_gen.load(Ordering::Acquire)
    }

    /// Whether a sample of `s` at `now_ns` goes out (and it is then counted as sent).
    pub fn due(&self, s: Sensor, now_ns: u64) -> bool {
        let iv = u64::from(self.interval_us[s.index()].load(Ordering::Relaxed)) * 1000;
        if iv == 0 {
            return false;
        }
        let last = self.last_ns[s.index()].load(Ordering::Relaxed);
        if last != 0 && now_ns < last.saturating_add(iv) {
            return false;
        }
        self.last_ns[s.index()].store(now_ns, Ordering::Relaxed);
        true
    }

    pub fn any(&self) -> bool {
        self.interval_us.iter().any(|i| i.load(Ordering::Relaxed) != 0)
    }
}

/// The adapter: the hub (when it opened) and the rates.
pub struct Sensors {
    hub: Arc<sensors::Hub>,
}

impl Sensors {
    /// Discover the hub before opening Bright, so the front SSC light sensor can replace rear evdev.
    pub fn open(options: &sensors::Options) -> Option<Arc<sensors::Hub>> {
        match sensors::Hub::open(options) {
            Ok(h) => Some(Arc::new(h)),
            Err(e) => {
                loge!("ikernel: sensors: the SSC hub did not open: {}", e);
                None
            }
        }
    }

    pub fn start(
        hub: Arc<sensors::Hub>,
        panel: Arc<Panel>,
        rates: Arc<Rates>,
        bright: Option<Arc<Bright>>,
        environment: Arc<Environment>,
    ) -> Option<Self> {
        let r = rates.clone();
        let processor = Mutex::new(MotionProcessor::default());
        let mut listeners = sensors::Listeners {
            motion: Some(Arc::new(move |m: &Motion| {
                let now = xh_core::time::monotonic_ns();
                let mut proc = processor.lock().unwrap_or_else(|e| e.into_inner());
                proc.handle(m, &r, now, &panel)
            })),
            ..sensors::Listeners::default()
        };
        if hub.has(sensors::Kind::Light) {
            let out = environment.clone();
            listeners.light = Some(Arc::new(move |millilux| {
                if let Some(bright) = &bright {
                    bright.als_feed(millilux);
                } else {
                    out.publish(EnvironmentalSample::Light { millilux, clear: 0, ir: 0 });
                }
            }));
        }
        if hub.has(sensors::Kind::Pressure) {
            let out = environment.clone();
            listeners.pressure = Some(Arc::new(move |pascals| out.publish(EnvironmentalSample::Pressure(pascals))));
        }
        if hub.has(sensors::Kind::Proximity) {
            listeners.proximity = Some(Arc::new(move |near, raw| {
                environment.publish(EnvironmentalSample::Proximity { near, raw });
            }));
        }
        if !hub.start_with(listeners) {
            loge!("ikernel: sensors: the SSC hub did not start");
            return None;
        }
        let kinds = hub.found().sensors.iter().map(|(kind, ..)| kind.name()).collect::<Vec<_>>();
        logi!(
            "ikernel: sensors: SSC streaming {} at {} Hz for motion (IDSR limits delivery; Orientation on change, DeviceMotion 6-DOF)",
            kinds.join(", "),
            hub.hz()
        );
        Some(Self { hub })
    }

    /// A rate from the panel link.
    pub fn on_rate(rates: &Rates, s: Sensor, interval_us: u32) {
        rates.set(s, interval_us);
        logi!(
            "ikernel: sensors: iOS asks {:?} every {} us{}",
            s,
            interval_us,
            if interval_us == 0 { " (off)" } else { "" }
        );
    }
}

impl Drop for Sensors {
    fn drop(&mut self) {
        self.hub.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    fn motion_with_accel(accel: [f32; 3]) -> Motion {
        Motion { accel, gyro: [0.0; 3], mag: [0.0; 3], have_gyro: true, have_mag: false }
    }

    fn approx3(a: [f32; 3], b: [f32; 3], tol: f32) -> bool {
        (0..3).all(|i| (a[i] - b[i]).abs() <= tol)
    }

    #[test]
    fn ios_units_and_signs() {
        let m = Motion {
            accel: [0.0, 0.0, STANDARD_GRAVITY],
            gyro: [0.1, 0.2, 0.3],
            mag: [1.0, 2.0, 3.0],
            have_gyro: true,
            have_mag: false,
        };
        let s: Vec<_> = motion_samples(&m).into_iter().flatten().collect();
        assert_eq!(s[0], (Sensor::Accelerometer, [-0.0, -0.0, -1.0]), "face up: z = -1 g");
        assert_eq!(s[1], (Sensor::Gyro, [0.1, 0.2, 0.3]));
        assert_eq!(s.len(), 2, "no magnetometer: none sent");
    }

    #[test]
    fn only_asked_sensors_at_their_interval() {
        let r = Rates::default();
        assert!(!r.any());
        assert!(!r.due(Sensor::Gyro, 1_000));
        r.set(Sensor::Gyro, 10_000); // 100 Hz
        assert!(r.due(Sensor::Gyro, 1_000_000));
        assert!(!r.due(Sensor::Gyro, 5_000_000), "5 ms later: dropped");
        assert!(r.due(Sensor::Gyro, 11_000_000));
        assert!(!r.due(Sensor::Accelerometer, 11_000_000), "not asked");
        r.set(Sensor::Gyro, 0);
        assert!(!r.due(Sensor::Gyro, 100_000_000), "turned off");
    }

    #[test]
    fn orientation_classifies_all_six_uideviceorientations_from_android_accel() {
        let cases: [([f32; 3], u8, &str); 6] = [
            ([0.0, STANDARD_GRAVITY, 0.0], 1, "portrait upright"),
            ([0.0, -STANDARD_GRAVITY, 0.0], 2, "upside down"),
            ([STANDARD_GRAVITY, 0.0, 0.0], 3, "landscape left (top to left)"),
            ([-STANDARD_GRAVITY, 0.0, 0.0], 4, "landscape right (top to right)"),
            ([0.0, 0.0, STANDARD_GRAVITY], 5, "face up"),
            ([0.0, 0.0, -STANDARD_GRAVITY], 6, "face down"),
        ];
        for (android_accel, expected, label) in cases {
            let mut tracker = OrientationTracker::default();
            let ios_g = accel_to_ios_g(android_accel);
            assert_eq!(tracker.pending(ios_g), Some(expected), "{label}");
        }
    }

    #[test]
    fn orientation_applies_idroid_60_degree_hysteresis_and_instant_lift_from_flat() {
        let mut tracker = OrientationTracker::default();
        // Initial portrait.
        let portrait = accel_to_ios_g([0.0, STANDARD_GRAVITY, 0.0]);
        assert_eq!(tracker.pending(portrait), Some(1));
        tracker.commit(1);
        assert_eq!(tracker.pending(portrait), None, "unchanged emits nothing");

        // Tilt 55 deg toward landscape left (angle = -55 deg): within 60 deg hysteresis -> hold portrait.
        let deg55 = 55.0f32.to_radians();
        let tilted_55 = accel_to_ios_g([STANDARD_GRAVITY * deg55.sin(), STANDARD_GRAVITY * deg55.cos(), 0.0]);
        assert_eq!(tracker.pending(tilted_55), None, "55 deg holds portrait");

        // Tilt 65 deg toward landscape left (angle = -65 deg): past 60 deg -> snap instantly to landscape left (3).
        let deg65 = 65.0f32.to_radians();
        let tilted_65 = accel_to_ios_g([STANDARD_GRAVITY * deg65.sin(), STANDARD_GRAVITY * deg65.cos(), 0.0]);
        assert_eq!(tracker.pending(tilted_65), Some(3), "65 deg switches to landscape left");
        tracker.commit(3);

        // Lay flat face up -> 5, then lift straight into landscape right (4) with zero hysteresis delay.
        let face_up = accel_to_ios_g([0.0, 0.0, STANDARD_GRAVITY]);
        assert_eq!(tracker.pending(face_up), None);
        assert_eq!(tracker.pending(tilted_65), None, "one flat frame must not cause a rotation round trip");
        assert_eq!(tracker.pending(face_up), None);
        assert_eq!(tracker.pending([0.0, 0.0, 1.0]), None, "opposite faces do not confirm each other");
        assert_eq!(tracker.pending(face_up), None);
        assert_eq!(tracker.pending(face_up), Some(5));
        assert_eq!(tracker.pending(face_up), Some(5), "retry after a failed send");
        tracker.commit(5);
        let lift_right = accel_to_ios_g([-STANDARD_GRAVITY * 0.6, 0.0, STANDARD_GRAVITY * 0.8]);
        assert_eq!(tracker.pending(lift_right), Some(4), "lifting from face-up snaps immediately");
    }

    #[test]
    fn orientation_ignores_freefall_shakes_and_nonfinite_readings() {
        let mut tracker = OrientationTracker::default();
        tracker.commit(1);
        assert_eq!(tracker.pending([0.0, 0.0, 0.0]), None, "freefall < 0.8 g");
        assert_eq!(tracker.pending([-1.5, 0.0, 0.0]), None, "hard shake > 1.2 g");
        assert_eq!(tracker.pending([f32::NAN, -1.0, 0.0]), None, "NaN ignored");
        assert_eq!(tracker.pending([f32::INFINITY, 0.0, 0.0]), None, "Inf ignored");
    }

    #[test]
    fn device_motion_snaps_all_six_orientations_and_subtracts_gravity() {
        let poses: [[f32; 3]; 6] = [
            [0.0, 0.0, -1.0], // face up
            [0.0, -1.0, 0.0], // portrait
            [0.0, 1.0, 0.0],  // upside down
            [-1.0, 0.0, 0.0], // landscape left
            [1.0, 0.0, 0.0],  // landscape right
            [0.0, 0.0, 1.0],  // face down
        ];
        for g_ios in poses {
            let mut fusion = DeviceMotionFusion::default();
            let dm = fusion.update(g_ios, [0.0; 3], true, 1_000_000);
            let predicted = DeviceMotionFusion::gravity_body(dm.attitude);
            assert!(approx3(predicted, g_ios, 1e-5), "pose {g_ios:?} -> predicted {predicted:?}");
            assert!(approx3(dm.user_acceleration, [0.0; 3], 1e-5), "at rest user_accel must be 0");
        }
    }

    #[test]
    fn device_motion_gyro_integration_and_mahony_correction_agree_in_sign() {
        // Start face up (gravity = [0, 0, -1]) and pitch top edge UP (+wx = pi/2 rad/s for 1 s -> Portrait).
        let mut fusion = DeviceMotionFusion::default();
        let _ = fusion.update([0.0, 0.0, -1.0], [0.0; 3], true, 1_000_000_000);
        let steps = 50u64;
        let dt_ns = 20_000_000u64; // 50 Hz -> 1.0 s total
        let wx = std::f32::consts::FRAC_PI_2;
        let mut t = 1_000_000_000u64;
        for _ in 0..steps {
            t += dt_ns;
            // Pure gyro integration (pass zero accel magnitude so gravity feedback does not interfere).
            let _ = fusion.update([0.0, 0.0, 0.0], [wx, 0.0, 0.0], true, t);
        }
        let g_after_pitch = DeviceMotionFusion::gravity_body(fusion.q);
        assert!(approx3(g_after_pitch, [0.0, -1.0, 0.0], 0.03), "pitch +wx moves gravity to -y: got {g_after_pitch:?}");

        // Now test Mahony gravity correction from Face-Up toward LandscapeRight ([+1, 0, 0]) with zero gyro.
        let mut fusion = DeviceMotionFusion::default();
        let _ = fusion.update([0.0, 0.0, -1.0], [0.0; 3], true, 1_000_000_000);
        t = 1_000_000_000;
        for _ in 0..100 {
            t += 20_000_000;
            let _ = fusion.update([1.0, 0.0, 0.0], [0.0; 3], true, t);
        }
        let g_converged = DeviceMotionFusion::gravity_body(fusion.q);
        assert!(
            approx3(g_converged, [1.0, 0.0, 0.0], 0.05),
            "Mahony correction must converge to actual gravity: got {g_converged:?}"
        );

        // Linear acceleration upward (+1 g along +Z in Android => accel_ios = [0, 0, -2] while face up).
        let mut fusion = DeviceMotionFusion::default();
        let _ = fusion.update([0.0, 0.0, -1.0], [0.0; 3], true, 1_000_000_000);
        let dm = fusion.update([0.0, 0.0, -2.0], [0.0; 3], true, 1_020_000_000);
        assert!(
            approx3(dm.user_acceleration, [0.0, 0.0, -1.0], 1e-4),
            "upward +1g acceleration -> iOS user_accel [0, 0, -1]: got {:?}",
            dm.user_acceleration
        );

        // After display-off pause (> 0.5 s gap), attitude snaps immediately to new gravity.
        let dm_after_wake = fusion.update([-1.0, 0.0, 0.0], [0.0; 3], true, 2_000_000_000);
        let g_wake = DeviceMotionFusion::gravity_body(dm_after_wake.attitude);
        assert!(approx3(g_wake, [-1.0, 0.0, 0.0], 1e-5), "wake gap must snap to new orientation");
    }

    #[test]
    fn orientation_and_device_motion_deliver_over_panel_link_even_when_devicemotion_is_off() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let panel = Panel::new(1, Box::new(|_, _| {}), Box::new(|_, _| {}));
        let rates = Rates::default();
        let mut proc = MotionProcessor::default();

        // Boot #21 state: ONLY Orientation is enabled (1 us); DeviceMotion and Accelerometer are OFF (0 us).
        rates.set(Sensor::Orientation, 1);

        // Before panel connects: send fails and MUST NOT commit held orientation.
        let portrait = motion_with_accel([0.0, STANDARD_GRAVITY, 0.0]);
        assert!(!proc.handle(&portrait, &rates, 1_000_000, &panel), "disconnected link returns false");

        panel.connect(addr);
        let (mut server, _) = l.accept().unwrap();

        // First sample after connect immediately delivers IDTM + IDSN(Orientation=1).
        assert!(proc.handle(&portrait, &rates, 2_000_000, &panel));
        let mut buf = [0u8; 40];
        server.read_exact(&mut buf).unwrap();
        assert_eq!(wire::ClientMsg::decode(&buf[..20]), Ok(Some((wire::ClientMsg::Time(2_000_000), 20))));
        assert_eq!(
            wire::ClientMsg::decode(&buf[20..40]),
            Ok(Some((wire::ClientMsg::Sensor { sensor: Sensor::Orientation as u32, xyz: [1.0, 0.0, 0.0] }, 20)))
        );

        // Second identical portrait sample sends nothing (no redundant wire traffic).
        assert!(proc.handle(&portrait, &rates, 52_000_000, &panel));

        // Rotating to LandscapeLeft delivers IDTM + IDSN(Orientation=3) immediately while DeviceMotion is still OFF.
        let landscape_left = motion_with_accel([STANDARD_GRAVITY, 0.0, 0.0]);
        assert!(proc.handle(&landscape_left, &rates, 102_000_000, &panel));
        server.read_exact(&mut buf).unwrap();
        assert_eq!(wire::ClientMsg::decode(&buf[..20]), Ok(Some((wire::ClientMsg::Time(102_000_000), 20))));
        assert_eq!(
            wire::ClientMsg::decode(&buf[20..40]),
            Ok(Some((wire::ClientMsg::Sensor { sensor: Sensor::Orientation as u32, xyz: [3.0, 0.0, 0.0] }, 20)))
        );

        // Resubscribing / reconnect IDSR replay resets held state so current orientation re-emits immediately.
        rates.set(Sensor::Orientation, 1);
        assert!(proc.handle(&landscape_left, &rates, 152_000_000, &panel));
        server.read_exact(&mut buf).unwrap();
        assert_eq!(
            wire::ClientMsg::decode(&buf[20..40]),
            Ok(Some((wire::ClientMsg::Sensor { sensor: Sensor::Orientation as u32, xyz: [3.0, 0.0, 0.0] }, 20)))
        );

        // Now iOS enables DeviceMotion (16667 us): IDTM + IDDM (48 bytes) goes out immediately.
        rates.set(Sensor::DeviceMotion, 16_667);
        assert!(proc.handle(&landscape_left, &rates, 202_000_000, &panel));
        let mut dm_buf = [0u8; 68];
        server.read_exact(&mut dm_buf).unwrap();
        assert_eq!(wire::ClientMsg::decode(&dm_buf[..20]), Ok(Some((wire::ClientMsg::Time(202_000_000), 20))));
        match wire::ClientMsg::decode(&dm_buf[20..68]).unwrap().unwrap() {
            (wire::ClientMsg::DeviceMotion(dm), 48) => {
                let g = DeviceMotionFusion::gravity_body(dm.attitude);
                assert!(approx3(g, [-1.0, 0.0, 0.0], 1e-5), "IDDM attitude must match landscape-left gravity");
                assert!(approx3(dm.user_acceleration, [0.0; 3], 1e-5));
            }
            other => panic!("expected IDDM, got {other:?}"),
        }

        panel.close();
        drop(server);
    }
}
