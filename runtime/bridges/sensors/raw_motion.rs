// SPDX-License-Identifier: MIT
//! Transport-neutral physical motion from the host. This does not implement a guest protocol or sensor fusion.

use std::num::NonZeroU64;
use std::sync::Arc;

use super::{Kind, STANDARD_GRAVITY};

/// Capture-clock provenance. A hub tick is not a host monotonic time and must not be encoded as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotionSampleTime {
    Unknown,
    SscTicks(NonZeroU64),
    HostMonotonicNs(NonZeroU64),
}

/// A physical sensor reading, not a fused attitude, user acceleration or orientation. Axes are portrait: x right,
/// y toward the top, z out of the screen. Acceleration is gravity-signed (face-up at rest has z near -1 g).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RawMotionAxes {
    AccelerometerG([f32; 3]),
    GyroscopeRadiansPerSecond([f32; 3]),
    MagnetometerMicroteslas([f32; 3]),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RawMotionSample {
    pub axes: RawMotionAxes,
    pub time: MotionSampleTime,
}

/// Called on the sensor worker for each valid physical event. The listener must not block on a transport or a guest.
pub type RawMotionFn = Arc<dyn Fn(RawMotionSample) + Send + Sync>;

impl RawMotionSample {
    pub(super) fn from_ssc(kind: Kind, axes: &[f32], timestamp: u64) -> Option<Self> {
        let &[x, y, z] = axes.get(..3)? else { return None };
        if ![x, y, z].into_iter().all(f32::is_finite) {
            return None;
        }
        let axes = match kind {
            Kind::Accel => {
                RawMotionAxes::AccelerometerG([-x / STANDARD_GRAVITY, -y / STANDARD_GRAVITY, -z / STANDARD_GRAVITY])
            }
            Kind::Gyro => RawMotionAxes::GyroscopeRadiansPerSecond([x, y, z]),
            Kind::Mag => RawMotionAxes::MagnetometerMicroteslas([x, y, z]),
            _ => return None,
        };
        let time = NonZeroU64::new(timestamp).map_or(MotionSampleTime::Unknown, MotionSampleTime::SscTicks);
        Some(Self { axes, time })
    }
}
