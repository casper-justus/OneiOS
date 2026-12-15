// SPDX-License-Identifier: MIT

//! Raw SSC motion on a private device stream, separate from engine lifecycle.
//! The client can only drain the latest subscribed samples.

use onebridges::sensors::{MotionChannels, MotionSampleTime, MotionSource, Options, RawMotionAxes, RawMotionSample};
use std::io::{self, Read, Write};

const REQUEST: [u8; 8] = *b"ONMO\x01\x00\x01\x00";
const RESPONSE: [u8; 8] = *b"ONMO\x01\x00\x02\x00";
const RECORD_BYTES: usize = 24;
type Channels = MotionChannels<Option<RawMotionSample>>;

/// Owns the host motion source without a hosted machine or a guest IRQ.
/// The session supervisor owns peer authentication, deadlines and disconnect.
pub struct MotionBridge(MotionSource);

impl MotionBridge {
    pub fn open(options: &Options) -> Result<Self, String> {
        MotionSource::open(options).map(Self)
    }

    /// Apply the host session's display activity policy to the SSC worker.
    pub fn set_active(&mut self, on: bool) {
        self.0.set_active(on);
    }

    /// Process one complete request. Close the peer on protocol or I/O error.
    pub fn snapshot(&self, stream: &mut (impl Read + Write)) -> io::Result<()> {
        snapshot(stream, || self.0.take_latest())
    }
}

fn snapshot(stream: &mut (impl Read + Write), samples: impl FnOnce() -> Channels) -> io::Result<()> {
    let mut request = [0; REQUEST.len()];
    stream.read_exact(&mut request)?;
    if request != REQUEST {
        return Err(super::protocol_error("invalid motion snapshot request"));
    }
    let channels = samples();
    let mut response = [0; RESPONSE.len() + 3 * RECORD_BYTES];
    response[..RESPONSE.len()].copy_from_slice(&RESPONSE);
    for (index, sample) in [channels.accelerometer, channels.gyroscope, channels.magnetometer].into_iter().enumerate() {
        let Some(RawMotionSample { axes, time }) = sample else { continue };
        let xyz = match (index, axes) {
            (0, RawMotionAxes::AccelerometerG(xyz))
            | (1, RawMotionAxes::GyroscopeRadiansPerSecond(xyz))
            | (2, RawMotionAxes::MagnetometerMicroteslas(xyz))
                if xyz.into_iter().all(f32::is_finite) =>
            {
                xyz
            }
            _ => return Err(super::protocol_error("invalid motion channel sample")),
        };
        let (kind, timestamp) = match time {
            MotionSampleTime::Unknown => (0, 0),
            MotionSampleTime::SscTicks(ticks) => (1, ticks.get()),
            MotionSampleTime::HostMonotonicNs(ns) => (2, ns.get()),
        };
        let start = RESPONSE.len() + index * RECORD_BYTES;
        let record = &mut response[start..start + RECORD_BYTES];
        record[..8].copy_from_slice(&timestamp.to_le_bytes());
        for (axis, field) in xyz.into_iter().zip(record[8..20].as_chunks_mut::<4>().0) {
            field.copy_from_slice(&axis.to_le_bytes());
        }
        record[20] = kind;
        response[7] |= 1 << index;
    }
    stream.write_all(&response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::num::NonZeroU64;

    #[test]
    fn reply_keeps_all_units_and_clock_domains() {
        let mut stream = Cursor::new(REQUEST.to_vec());
        snapshot(&mut stream, || MotionChannels {
            accelerometer: Some(RawMotionSample {
                axes: RawMotionAxes::AccelerometerG([0.0, 0.0, -1.0]),
                time: MotionSampleTime::SscTicks(NonZeroU64::new(3).unwrap()),
            }),
            gyroscope: None,
            magnetometer: Some(RawMotionSample {
                axes: RawMotionAxes::MagnetometerMicroteslas([32.0, 1.0, 0.5]),
                time: MotionSampleTime::HostMonotonicNs(NonZeroU64::new(99).unwrap()),
            }),
        })
        .unwrap();
        let reply = &stream.get_ref()[REQUEST.len()..];
        assert_eq!(reply.len(), 80);
        assert_eq!(&reply[..8], b"ONMO\x01\x00\x02\x05");
        assert_eq!(&reply[8..16], &3u64.to_le_bytes());
        assert_eq!(&reply[24..28], &(-1.0f32).to_le_bytes());
        assert_eq!(&reply[28..32], &[1, 0, 0, 0]);
        assert_eq!(&reply[32..56], &[0; 24]);
        assert_eq!(&reply[56..64], &99u64.to_le_bytes());
        assert_eq!(&reply[64..68], &32f32.to_le_bytes());
        assert_eq!(&reply[76..80], &[2, 0, 0, 0]);
    }

    #[test]
    fn malformed_request_never_drains_the_samples() {
        let mut invalid = REQUEST;
        invalid[7] = 1;
        for request in [&invalid[..], &REQUEST[..7]] {
            let mut stream = Cursor::new(request.to_vec());
            assert!(snapshot(&mut stream, || panic!("unexpected sample drain")).is_err());
            assert_eq!(stream.get_ref(), request);
        }
    }

    #[test]
    fn invalid_source_values_do_not_produce_a_partial_reply() {
        let mut stream = Cursor::new(REQUEST.to_vec());
        let result = snapshot(&mut stream, || MotionChannels {
            accelerometer: Some(RawMotionSample {
                axes: RawMotionAxes::AccelerometerG([f32::NAN, 0.0, 0.0]),
                time: MotionSampleTime::Unknown,
            }),
            ..MotionChannels::default()
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(stream.into_inner(), REQUEST);
    }
}
