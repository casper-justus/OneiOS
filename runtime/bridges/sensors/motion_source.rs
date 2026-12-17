// SPDX-License-Identifier: MIT
//! Ownership of the native raw-motion feed. Transport and guest policy stay in the caller.

use std::sync::Arc;

use super::{Hub, MotionChannels, MotionHandoff, Options, RawMotionSample};

pub struct MotionSource {
    hub: Arc<Hub>,
    handoff: Arc<MotionHandoff>,
}

impl MotionSource {
    /// Starts only accelerometer, gyroscope, and magnetometer streams on the existing SSC worker.
    /// Only one hosted or native worker in this process may own the hub.
    pub fn open(options: &Options) -> Result<Self, String> {
        if !options.motion {
            return Err("sensors: raw motion is disabled".into());
        }
        let options = Options { light: false, pressure: false, proximity: false, ..options.clone() };
        Self::start(Hub::open(&options)?)
    }

    fn start(hub: Hub) -> Result<Self, String> {
        let hub = Arc::new(hub);
        let handoff = Arc::new(MotionHandoff::default());
        if !handoff.resume() || !hub.start_with_raw_motion(handoff.callback()) {
            return Err("sensors: could not start the raw-motion worker".into());
        }
        Ok(Self { hub, handoff })
    }

    /// Drains the most recent unread reading for each physical sensor.
    pub fn take_latest(&self) -> MotionChannels<Option<RawMotionSample>> {
        self.handoff.take_latest()
    }

    /// Pausing discards pending readings. The caller drives activation from its own lifecycle.
    pub fn set_active(&mut self, on: bool) {
        if on {
            self.hub.set_active(self.handoff.resume());
        } else {
            self.handoff.pause();
            self.hub.set_active(false);
        }
    }
}

impl Drop for MotionSource {
    fn drop(&mut self) {
        self.handoff.disconnect();
        self.hub.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sensors::{display, eventfd, Counts, Found, Kind, MotionSampleTime, RawMotionAxes};
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    use std::sync::Mutex;

    fn fixture() -> Hub {
        Hub {
            found: Found { sensors: vec![(Kind::Accel, Default::default(), String::new())], ..Found::default() },
            sensors: Mutex::default(),
            hz: 20,
            coalesce_motion: false,
            batch_us: None,
            timeout: crate::sensors::Options::default().timeout,
            wake: eventfd().unwrap(),
            active: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            counts: Counts::default(),
            thread: Mutex::default(),
        }
    }

    #[test]
    fn native_feed_owns_worker_and_only_accepts_samples_while_active() {
        let mut source = MotionSource::start(fixture()).unwrap();
        let sample =
            RawMotionSample { axes: RawMotionAxes::AccelerometerG([0.0, 0.0, -1.0]), time: MotionSampleTime::Unknown };
        let callback = source.handoff.callback();
        let hub = Arc::clone(&source.hub);
        let competing = Arc::new(fixture());
        assert!(!competing.start_with(Default::default()));
        competing.close();
        assert!(MotionSource::start(fixture()).is_err());
        assert!(hub.thread.lock().unwrap().is_some());

        display(false);
        assert!(hub.active.load(Relaxed));
        callback(sample);
        assert_eq!(source.take_latest().accelerometer, Some(sample));
        callback(sample);
        source.set_active(false);
        callback(sample);
        assert_eq!(source.take_latest(), MotionChannels::default());
        source.set_active(true);
        callback(sample);
        assert_eq!(source.take_latest().accelerometer, Some(sample));

        let feed = Arc::clone(&source.handoff);
        drop(source);
        assert!(hub.thread.lock().unwrap().is_none());
        assert!(hub.stop.load(Relaxed));
        callback(sample);
        assert_eq!(feed.take_latest(), MotionChannels::default());

        let hosted = Arc::new(fixture());
        assert!(hosted.start_with(Default::default()));
        display(false);
        assert!(!hosted.active.load(Relaxed));
        display(true);
        assert!(hosted.active.load(Relaxed));
        hosted.close();
        assert!(MotionSource::start(fixture()).is_ok());
    }

    #[test]
    fn disabled_source_refuses_before_discovering_hardware() {
        let result = MotionSource::open(&Options { motion: false, ..Options::default() });
        assert_eq!(result.err().as_deref(), Some("sensors: raw motion is disabled"));
    }
}
