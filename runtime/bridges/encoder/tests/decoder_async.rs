// SPDX-License-Identifier: MIT
//! decoder-open-async (2026-12-13): the decoder's STREAMON is answered at once and the decoder opens on the device's
//! opener thread. Over xh-core's real transport with the stand-in decoder behind an open that takes 150 ms (MediaCodec's
//! AV1 open was 20-33 ms on the phone): the STREAMON comes back long before the open; the frames the guest queues
//! meanwhile are fed at the open, in their order, a drain among them; the pictures come out; the counters say the
//! open was off the vCPU and the frames waited. A refused open: the waiting frames come back with the error flag and
//! the session's next frame is refused (EIO). A session closed while its decoder opens leaves nothing behind.
//! Its own test binary: the switch is process-wide.
use oneencoder::backend_stub::StubBackend;
use oneencoder::decoder::{DecodeBackend, DecodeSink, Decoder, StubDecodeBackend};
use oneencoder::encctl::{querybuf, Guest};
use oneencoder::pod::Pod;
use oneencoder::proto::*;
use std::sync::Arc;
use std::time::{Duration, Instant};
use xh_core::bytes::le;

const W: u32 = 640;
const H: u32 = 360;
const OPEN: Duration = Duration::from_millis(150);

/// The stand-in behind a slow open, or one that refuses after it.
struct Slow {
    inner: StubDecodeBackend,
    refuse: bool,
}

impl DecodeBackend for Slow {
    fn name(&self) -> &'static str {
        "slow stand-in"
    }

    fn open_decoder(&self, codec: u32, width: u32, height: u32, sink: DecodeSink) -> Option<Box<dyn Decoder>> {
        std::thread::sleep(OPEN);
        if self.refuse {
            return None;
        }
        self.inner.open_decoder(codec, width, height, sink)
    }
}

type Ev = (u32, u32, u32, u32, i64, u32);

fn events(g: &mut Guest, mut want: impl FnMut(&[Ev]) -> bool) -> Vec<Ev> {
    let mut got = Vec::new();
    while !want(&got) {
        let (kind, _, ev) = g.wait_event(Duration::from_secs(3)).unwrap_or_else(|| panic!("an event after {got:?}"));
        if kind == MEDIA_EVT_DQBUF {
            let b = MediaV4l2Buffer::read_from(&ev[8..]);
            got.push((kind, b.type_, b.index, b.plane.bytesused, b.sec, b.flags));
        } else {
            got.push((kind, le::u32(&ev, 8), 0, 0, 0, 0));
        }
    }
    got
}

fn up(refuse: bool, base: u64) -> Guest {
    Guest::up_decoding(
        Arc::new(StubBackend),
        move |pool, _| Arc::new(Slow { inner: StubDecodeBackend::new(pool), refuse }),
        base,
    )
    .expect("the device and its guest")
}

/// A session with its OUTPUT set up (S_FMT VP9, 4 buffers mapped): the session and the buffers' guest addresses.
fn session(g: &mut Guest) -> (u32, Vec<u64>) {
    let session = g.open().expect("OPEN");
    let mut out = MediaV4l2Format {
        type_: MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE,
        width: W,
        height: H,
        pixelformat: MEDIA_PIXFMT_VP9,
        num_planes: 1,
        ..Default::default()
    };
    out.planes[0].sizeimage = 2 << 20;
    assert_eq!(g.ioctl(session, MEDIA_VIDIOC_S_FMT, out.as_bytes_mut()), 0);
    let mut req = [4, MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE, MEDIA_MEMORY_MMAP, 0, 0];
    assert!(g.ioctl(session, MEDIA_VIDIOC_REQBUFS, req.as_bytes_mut()) == 0 && req[0] == 4);
    let outs = (0..4)
        .map(|i| {
            let b = querybuf(g, session, MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE, i);
            g.mmap(session, b.plane.m).expect("MMAP of an OUTPUT buffer").0
        })
        .collect();
    (session, outs)
}

fn feed(g: &mut Guest, session: u32, outs: &[u64], i: usize, frame: &[u8], id: i64) -> u32 {
    g.write(outs[i], frame);
    let mut b =
        MediaV4l2Buffer { type_: MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE, index: i as u32, sec: id, ..Default::default() };
    b.plane.bytesused = frame.len() as u32;
    g.ioctl(session, MEDIA_VIDIOC_QBUF, b.as_bytes_mut())
}

fn decoder_cmd(g: &mut Guest, session: u32, cmd: u32) -> u32 {
    let mut c = [0u32; 18];
    c[0] = cmd;
    g.ioctl(session, MEDIA_VIDIOC_DECODER_CMD, c.as_bytes_mut())
}

#[test]
fn the_decoder_opens_off_the_vcpu() {
    oneencoder::switches::set_decoder_open_async(true);

    // the open: STREAMON answered before the decoder opens; three frames and a drain queued meanwhile
    let mut g = up(false, 0x0b10_0000);
    let (s, outs) = session(&mut g);
    let t = Instant::now();
    assert_eq!(g.stream_on(s, MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE), 0);
    let answered = t.elapsed();
    assert!(answered < OPEN / 2, "STREAMON took {answered:?}: it waited for the open");
    let frames: Vec<Vec<u8>> = (0..3u8).map(|i| vec![i + 1; 500]).collect();
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(feed(&mut g, s, &outs, i, f, 100 + i as i64), 0);
    }
    assert_eq!(g.stats().dec_sessions, 0, "not open yet");
    // at the open: the layout, every OUTPUT buffer back (fed, in order)
    let got = events(&mut g, |e| {
        e.iter().any(|e| e.0 == MEDIA_EVT_EVENT && e.1 == MEDIA_EVENT_SOURCE_CHANGE)
            && e.iter().filter(|e| e.1 == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE).count() == 3
    });
    let fed: Vec<i64> = got.iter().filter(|e| e.1 == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE).map(|e| e.4).collect();
    assert_eq!(fed, [100, 101, 102]);
    assert!(got.iter().all(|e| e.5 & MEDIA_BUF_FLAG_ERROR == 0), "{got:?}");
    // the CAPTURE queue, then a drain brings every picture out
    let mut f = MediaV4l2Format { type_: MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE, ..Default::default() };
    assert_eq!(g.ioctl(s, MEDIA_VIDIOC_G_FMT, f.as_bytes_mut()), 0);
    let mut req = [4, MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE, MEDIA_MEMORY_MMAP, 0, 0];
    assert!(g.ioctl(s, MEDIA_VIDIOC_REQBUFS, req.as_bytes_mut()) == 0 && req[0] == 4);
    for i in 0..4 {
        let mut b = querybuf(&mut g, s, MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE, i);
        g.mmap(s, b.plane.m).expect("MMAP of a CAPTURE buffer");
        assert_eq!(g.ioctl(s, MEDIA_VIDIOC_QBUF, b.as_bytes_mut()), 0);
    }
    assert_eq!(g.stream_on(s, MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE), 0);
    assert_eq!(decoder_cmd(&mut g, s, MEDIA_DEC_CMD_STOP), 0);
    let got = events(&mut g, |e| e.iter().any(|e| e.0 == MEDIA_EVT_EVENT && e.1 == MEDIA_EVENT_EOS));
    let pictures: Vec<i64> = got.iter().filter(|e| e.1 == MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE).map(|e| e.4).collect();
    assert_eq!(pictures, [100, 101, 102]);
    let st = g.stats();
    assert_eq!(
        (st.dec_sessions, st.dec_opens, st.dec_opens_off, st.dec_feeds_queued, st.dec_fed, st.dec_refused),
        (1, 1, 1, 3, 3, 0),
        "{st:?}"
    );
    assert!(st.dec_open_us >= OPEN.as_micros() as u64, "{st:?}");
    assert_eq!(g.close(s), Some(0));
    assert_eq!(g.dev.lock().pool_in_use(), 0);

    // a refused open: the frames queued meanwhile come back with the error flag, the next is refused
    let mut g = up(true, 0x0b10_1000);
    let (s, outs) = session(&mut g);
    assert_eq!(g.stream_on(s, MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE), 0);
    assert_eq!(feed(&mut g, s, &outs, 0, &[7; 100], 300), 0);
    assert_eq!(decoder_cmd(&mut g, s, MEDIA_DEC_CMD_STOP), 0);
    let got = events(&mut g, |e| e.iter().any(|e| e.0 == MEDIA_EVT_EVENT && e.1 == MEDIA_EVENT_EOS));
    let back: Vec<(i64, u32)> =
        got.iter().filter(|e| e.1 == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE).map(|e| (e.4, e.5)).collect();
    assert_eq!(back, [(300, MEDIA_BUF_FLAG_ERROR)]);
    assert_eq!(feed(&mut g, s, &outs, 1, &[7; 100], 301), libc::EIO as u32);
    let st = g.stats();
    assert_eq!((st.dec_sessions, st.dec_refused, st.dec_dropped, st.dec_opens_off), (0, 1, 1, 1), "{st:?}");
    assert_eq!(g.close(s), Some(0));
    assert_eq!(g.dev.lock().pool_in_use(), 0);

    // a session closed while its decoder opens: nothing left, the slot's next session opens its own
    let mut g = up(false, 0x0b10_2000);
    let (s, outs) = session(&mut g);
    assert_eq!(g.stream_on(s, MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE), 0);
    assert_eq!(feed(&mut g, s, &outs, 0, &[1; 100], 1), 0);
    assert_eq!(g.close(s), Some(0));
    assert_eq!(g.dev.lock().pool_in_use(), 0);
    let (s2, outs2) = session(&mut g);
    assert_eq!(g.stream_on(s2, MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE), 0);
    assert_eq!(feed(&mut g, s2, &outs2, 0, &[2; 100], 2), 0);
    let got = events(&mut g, |e| e.iter().any(|e| e.1 == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE));
    assert_eq!(got.iter().filter(|e| e.1 == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE).map(|e| e.4).collect::<Vec<_>>(), [2]);
    let st = g.stats();
    assert_eq!((st.dec_sessions, st.dec_dropped), (1, 1), "the closed session's frame dropped: {st:?}");
    assert_eq!(g.close(s2), Some(0));

    oneencoder::switches::set_decoder_open_async(false);
}
