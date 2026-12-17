//! A codec whose units come out only after the feeds stopped (zm153, 2026-12-12: the 1080p movie's MediaCodec took 9
//! frames and gave no unit before VideoToolbox, holding each frame until its unit was back, stopped feeding; the
//! helper looked for units only after a feed, so it never sent them: frames in 9, coded 0 for good, the capture graph
//! out of buffers). The stand-in codes each frame 150 ms after its feed (ONEIOS_ENCODER_STUB_LATE_MS, set in this
//! process's environment, which its helper inherits: a test binary of its own). Every unit must come back with no
//! further feed.

use oneencoder::backend::{Backend, Polled};
use oneencoder::backend_helper::HelperBackend;
use oneencoder::proto::{MEDIA_PIXFMT_HEVC, MEDIA_PIXFMT_NV12};
use std::time::{Duration, Instant};

#[test]
fn units_after_the_feeds_stopped() {
    std::env::set_var("ONEIOS_ENCODER_STUB_LATE_MS", "150");
    let b = HelperBackend::new(env!("CARGO_BIN_EXE_oneios-encoder"));
    let mut s = b.open(MEDIA_PIXFMT_HEVC, MEDIA_PIXFMT_NV12, 64, 64).expect("a session");
    let frame = vec![128u8; 64 * 64 * 3 / 2];
    for id in 0..3i64 {
        s.feed(&frame, id * 33_333, id == 0).expect("fed");
    }
    // no more feeds: the units must come anyway
    let mut buf = vec![0u8; 1 << 20];
    let mut got = Vec::new();
    let began = Instant::now();
    while got.len() < 3 && began.elapsed() < Duration::from_secs(3) {
        let p: Polled = s.poll(&mut buf).expect("poll");
        if p.bytes > 0 {
            got.push(p.pts_us);
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(got, vec![0, 33_333, 66_666], "every unit, in order, with no feed after the last");
    assert!(began.elapsed() < Duration::from_millis(1500), "soon after they were coded ({:?})", began.elapsed());
    drop(s);
    b.stop();
}
