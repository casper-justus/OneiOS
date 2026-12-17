// SPDX-License-Identifier: MIT
//! Fixed-space, latest-only handoff from the SSC worker to a future transport. It does not run a transport.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};

use xh_core::thread::lock;

use super::{RawMotionAxes, RawMotionFn, RawMotionSample};

/// Per-channel fields, in a stable order without exposing a numerical channel index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MotionChannels<T> {
    pub accelerometer: T,
    pub gyroscope: T,
    pub magnetometer: T,
}

fn channels<T>([accelerometer, gyroscope, magnetometer]: [T; 3]) -> MotionChannels<T> {
    MotionChannels { accelerometer, gyroscope, magnetometer }
}

#[derive(Default)]
struct State {
    latest: [Option<RawMotionSample>; 3],
    generation: u64,
    disconnected: bool,
}

/// One newest accepted sample per raw channel. Initially paused. The producer never waits or allocates; during
/// contention it drops the reading instead of blocking the SSC worker. No sensor clock is used for ordering.
#[derive(Default)]
pub struct MotionHandoff {
    state: Mutex<State>,
    /// 0 when paused or disconnected, otherwise a generation that cannot be reused after pause/resume.
    active: AtomicU64,
    missed: [AtomicU64; 3],
}

impl MotionHandoff {
    /// Enables the handoff; false once disconnected. Repeated resume while active is harmless.
    pub fn resume(&self) -> bool {
        let mut state = lock(&self.state);
        if state.disconnected {
            return false;
        }
        if self.active.load(Ordering::Relaxed) == 0 {
            let Some(next) = state.generation.checked_add(1) else {
                state.disconnected = true;
                return false;
            };
            state.generation = next;
            self.active.store(next, Ordering::Release);
        }
        true
    }

    /// Clears queued readings and stops accepting samples until resumed.
    pub fn pause(&self) {
        let mut state = lock(&self.state);
        self.active.store(0, Ordering::Release);
        state.latest = [None; 3];
    }

    /// Terminal shutdown; clears queued samples and prevents resume. Reconnect with a new handoff.
    pub fn disconnect(&self) {
        let mut state = lock(&self.state);
        self.active.store(0, Ordering::Release);
        state.latest = [None; 3];
        state.disconnected = true;
    }

    /// Make a callback for the raw SSC feed. Create it once, outside the producer hot path.
    pub fn callback(self: &Arc<Self>) -> RawMotionFn {
        let handoff = Arc::clone(self);
        Arc::new(move |sample| handoff.offer(sample))
    }

    /// Accept the newest arrival for that channel, overwriting an unread sample; never wait.
    pub fn offer(&self, sample: RawMotionSample) {
        let generation = self.active.load(Ordering::Acquire);
        if generation != 0 {
            self.offer_active(sample, generation);
        }
    }

    fn offer_active(&self, sample: RawMotionSample, generation: u64) {
        let index = match sample.axes {
            RawMotionAxes::AccelerometerG(_) => 0,
            RawMotionAxes::GyroscopeRadiansPerSecond(_) => 1,
            RawMotionAxes::MagnetometerMicroteslas(_) => 2,
        };
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock | TryLockError::Poisoned(_)) => {
                self.missed[index].fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        // A pause/resume between observing active and obtaining the lock must not revive a stale reading.
        if self.active.load(Ordering::Relaxed) == generation && state.latest[index].replace(sample).is_some() {
            self.missed[index].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Drain the three latest slots. Release the lock before performing any transport I/O.
    pub fn take_latest(&self) -> MotionChannels<Option<RawMotionSample>> {
        channels(std::mem::take(&mut lock(&self.state).latest))
    }

    /// Cumulative per-channel losses to overwrite or lock contention. Clearing a queue on pause/disconnect, or
    /// readings observed while inactive, is intentional and not included.
    pub fn missed(&self) -> MotionChannels<u64> {
        channels(std::array::from_fn(|i| self.missed[i].load(Ordering::Relaxed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sensors::MotionSampleTime;
    use std::sync::mpsc;
    use std::time::Duration;

    fn sample(axes: RawMotionAxes) -> RawMotionSample {
        RawMotionSample { axes, time: MotionSampleTime::Unknown }
    }

    #[test]
    fn latest_channels_do_not_accumulate_and_count_overwrites() {
        let q = Arc::new(MotionHandoff::default());
        let offer = q.callback();
        let accel = sample(RawMotionAxes::AccelerometerG([0.0, 0.0, -1.0]));
        let gyro = sample(RawMotionAxes::GyroscopeRadiansPerSecond([1.0, 0.0, 0.0]));
        let mag = sample(RawMotionAxes::MagnetometerMicroteslas([40.0, 0.0, 0.0]));
        offer(accel);
        assert_eq!(q.take_latest(), MotionChannels::default());
        assert!(q.resume());
        let latest = sample(RawMotionAxes::AccelerometerG([0.0, -1.0, 0.0]));
        offer(accel);
        offer(gyro);
        offer(mag);
        offer(latest);
        assert_eq!(
            q.take_latest(),
            MotionChannels { accelerometer: Some(latest), gyroscope: Some(gyro), magnetometer: Some(mag) }
        );
        assert_eq!(q.take_latest(), MotionChannels::default());
        assert_eq!(q.missed(), MotionChannels { accelerometer: 1, gyroscope: 0, magnetometer: 0 });
    }

    #[test]
    fn contended_producer_returns_without_waiting() {
        let q = Arc::new(MotionHandoff::default());
        assert!(q.resume());
        let guard = lock(&q.state);
        let offer = q.callback();
        let (returned, done) = mpsc::channel();
        let producer = std::thread::spawn(move || {
            offer(sample(RawMotionAxes::GyroscopeRadiansPerSecond([0.0; 3])));
            returned.send(()).unwrap();
        });
        let result = done.recv_timeout(Duration::from_secs(2));
        drop(guard);
        producer.join().unwrap();
        assert!(result.is_ok(), "producer waited for the consumer's guard");
        assert_eq!(q.missed().gyroscope, 1);
        assert_eq!(q.take_latest(), MotionChannels::default());
    }

    #[test]
    fn pause_discards_pending_and_old_in_flight_samples_then_disconnect_stays_closed() {
        let q = Arc::new(MotionHandoff::default());
        let a = sample(RawMotionAxes::AccelerometerG([0.0, 0.0, -1.0]));
        assert!(q.resume());
        let (observed, seen) = mpsc::channel();
        let (continue_offer, can_offer) = mpsc::channel();
        let q2 = Arc::clone(&q);
        let producer = std::thread::spawn(move || {
            let generation = q2.active.load(Ordering::Acquire);
            observed.send(()).unwrap();
            can_offer.recv().unwrap();
            q2.offer_active(a, generation);
        });
        seen.recv().unwrap();
        q.offer(a);
        q.pause();
        q.offer(a);
        assert_eq!(q.take_latest(), MotionChannels::default());
        assert!(q.resume());
        continue_offer.send(()).unwrap();
        producer.join().unwrap();
        assert_eq!(q.take_latest(), MotionChannels::default());
        q.offer(a);
        q.disconnect();
        assert!(!q.resume());
        q.offer(a);
        assert_eq!(q.take_latest(), MotionChannels::default());
        assert_eq!(q.missed(), MotionChannels::default());
    }
}
