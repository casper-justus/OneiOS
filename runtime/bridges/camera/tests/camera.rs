// SPDX-License-Identifier: MIT
//! Host tests of the camera bridge's processes and device (test_camera.c's test_helper and test_device): the real
//! helper process (built for the host: the test back end) through xnuhost's end of it ([`onecamera::link`]), and the
//! `oneios,camera` virtio device on xh-core's transport against a guest of plain memory. No phone, no Android, no
//! Apple files. (The ring, conversion, PNG, metadata and core tests are the library's own unit tests.)
use onecamera::core::is_test_picture;
use onecamera::link::{Camera, Event};
use onecamera::pod::Pod;
use onecamera::proto::*;
use onecamera::ring::ReadError;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use xh_core::mmio::MmioDevice;
use xh_core::virtio::testing::{self, Driver, GuestRam, RING_BYTES};

const HELPER: &str = env!("CARGO_BIN_EXE_oneios-camera");

#[test]
fn inventory_stdout_contains_only_assigned_lenses_and_requires_explicit_mock() {
    let camctl = env!("CARGO_BIN_EXE_camctl");
    let run = |backend| std::process::Command::new(camctl).args(["--backend", backend, "inventory"]).output().unwrap();
    let out = run("test");
    assert!(out.status.success());
    let body = std::str::from_utf8(&out.stdout).unwrap();
    let roles: Vec<_> = body
        .lines()
        .map(|line| {
            assert_eq!(line.split_ascii_whitespace().count(), 14);
            let fields = line.strip_prefix("oneios-camera-v1 role=").unwrap();
            assert!(fields.contains(" still_w=4000 still_h=3000 "));
            fields.split_once(' ').unwrap().0
        })
        .collect();
    assert_eq!(roles, ["wide", "front", "ultrawide", "tele3", "tele5"]);
    let unknown = run("unsupported");
    assert!(!unknown.status.success() && unknown.stdout.is_empty());
    #[cfg(not(target_os = "android"))]
    {
        let auto = run("auto");
        assert!(!auto.status.success() && auto.stdout.is_empty());
    }
}

fn nap(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// The bridge's events, counted: frames, states, the last state's status, and still tags seen.
#[derive(Default)]
struct Events {
    seen: Mutex<(u32, u32, i32, Vec<u32>)>,
    changed: Condvar,
}

impl Events {
    fn listen(camera: &Camera) -> Arc<Events> {
        let events = Arc::new(Events::default());
        let e = Arc::clone(&events);
        camera.listen(Some(Arc::new(move |event| {
            let mut seen = e.seen.lock().unwrap();
            match event {
                Event::Frame => seen.0 += 1,
                Event::StillFrame(tag) => seen.3.push(tag),
                Event::State(status) => {
                    seen.1 += 1;
                    seen.2 = status;
                }
            }
            e.changed.notify_all();
        })));
        events
    }

    /// Waits (5 s at most) until `count` state events came; the last one's status.
    fn state(&self, count: u32) -> Option<i32> {
        let seen = self.seen.lock().unwrap();
        let (seen, _) = self.changed.wait_timeout_while(seen, Duration::from_secs(5), |s| s.1 < count).unwrap();
        (seen.1 >= count).then_some(seen.2)
    }

    fn wait_still_tag(&self, tag: u32) -> bool {
        let seen = self.seen.lock().unwrap();
        let (seen, _) = self.changed.wait_timeout_while(seen, Duration::from_secs(5), |s| !s.3.contains(&tag)).unwrap();
        seen.3.contains(&tag)
    }

    fn frames(&self) -> u32 {
        self.seen.lock().unwrap().0
    }

    fn states(&self) -> u32 {
        self.seen.lock().unwrap().1
    }
}

/// Reads frames until `f` is the newest (5 s at most).
fn next_frame(camera: &Camera, f: &mut OcFrame, picture: &mut [u8]) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if camera.frame(f, picture).is_ok() {
            return true;
        }
        nap(1);
    }
    false
}

/// Reads frames until a frame for `role` arrives (discarding any stale in-flight frame from a prior role).
fn next_frame_for_role(camera: &Camera, role: u32, f: &mut OcFrame, picture: &mut [u8]) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if camera.frame_for_role(role, f, picture).is_ok() {
            return true;
        }
        nap(1);
    }
    false
}

#[test]
fn helper_process() {
    let mut picture = vec![0u8; OC_FRAME_BYTES_MAX as usize];
    let mut f = OcFrame::default();
    assert!(Camera::helper("/nonexistent/oneios-camera", Some("test")).is_none());
    let camera = Camera::helper(HELPER, Some("test")).expect("the helper starts");
    let events = Events::listen(&camera);
    let list = camera.list(OC_MAX_CAMERAS as usize, Duration::from_secs(5));
    assert_eq!(list.len(), 5);
    assert_eq!(camera.torch_steps(), 5);
    let wait = Duration::from_secs(2);
    assert_eq!(camera.set_rear_torch(996, wait), Ok(true));
    assert_eq!(camera.set_rear_torch(1000, wait), Ok(false));
    assert_eq!(camera.set_rear_torch(0, wait), Ok(true));
    assert_eq!(camera.set_rear_torch(500, wait), Ok(true));
    camera.set_torch(OC_ROLE_WIDE, 0).unwrap();
    assert_eq!(camera.set_rear_torch(500, wait), Ok(true));
    assert_eq!(camera.set_rear_torch(0, wait), Ok(true));
    assert_eq!(events.states(), 0);
    assert!(list[0].role == OC_ROLE_WIDE && list[1].role == OC_ROLE_FRONT && list[1].facing == OC_FACING_FRONT as u32);
    assert!(list[2].role == OC_ROLE_ULTRAWIDE && list[3].role == OC_ROLE_TELE3 && list[4].role == OC_ROLE_TELE5);
    assert!(list[0].max_width == 1920 && list[0].max_height == 1080 && list[0].max_fps == 60);
    assert_eq!(camera.frame(&mut f, &mut picture), Err(ReadError::Again));
    // Start: the state event, then frames with their notes.
    assert_eq!(camera.start(OC_ROLE_ULTRAWIDE, 640, 480, 60), Ok(()));
    assert_eq!(events.state(1), Some(0));
    let (mut got, mut good, mut sequence) = (0, 0, 0);
    for _ in 0..4000 {
        if got == 20 {
            break;
        }
        if camera.frame(&mut f, &mut picture).is_err() {
            nap(1);
            continue;
        }
        got += 1;
        if f.sequence > sequence
            && f.width == 640
            && f.height == 480
            && f.role == OC_ROLE_ULTRAWIDE
            && f.fps == 60
            && is_test_picture(&f, &picture)
        {
            good += 1;
        }
        sequence = f.sequence;
    }
    assert_eq!((got, good), (20, 20));
    assert!(events.frames() >= 20);
    // Too small a buffer, or nothing new: never a short copy.
    assert!(camera.frame(&mut f, &mut picture[..10]).is_err());
    // Stop: its state event, and no more frames.
    assert_eq!(camera.stop(), Ok(()));
    assert_eq!(events.state(2), Some(0));
    while camera.frame(&mut f, &mut picture).is_ok() {
        sequence = f.sequence;
    }
    nap(80);
    assert_eq!(camera.frame(&mut f, &mut picture), Err(ReadError::Again));
    // A camera that is not there: the error comes as a state event.
    assert_eq!(camera.start(OC_ROLE_OTHER, 640, 480, 30), Ok(()));
    assert_eq!(events.state(3), Some(libc::ENODEV));
    // A start after a stop does not hand out the old run's last frame.
    assert_eq!(camera.start(OC_ROLE_WIDE, 320, 240, 30), Ok(()));
    assert_eq!(events.state(4), Some(0));
    assert!(camera.is_running());
    assert!(next_frame(&camera, &mut f, &mut picture));
    assert!(f.sequence > sequence && f.width == 320 && f.role == OC_ROLE_WIDE);
    let helper_pid = camera.pid();
    drop(camera); // with the camera running: the helper stops it, exits, and is reaped
                  // SAFETY: kill(pid, 0) checks the helper process was cleanly reaped (no leaked/zombie process).
    assert_eq!(unsafe { libc::kill(helper_pid, 0) }, -1);
    assert_eq!(xh_core::sys::errno(), libc::ESRCH);

    // A helper that dies: the bridge says so and stays usable (no frames).
    let camera = Camera::helper(HELPER, Some("test")).expect("the helper starts");
    let events = Events::listen(&camera);
    assert_eq!(camera.list(OC_MAX_CAMERAS as usize, Duration::from_secs(5)).len(), 5);
    let states = events.states();
    let killed_pid = camera.pid();
    // SAFETY: kill(2) of our own child.
    assert_eq!(unsafe { libc::kill(killed_pid, libc::SIGKILL) }, 0);
    assert_eq!(events.state(states + 1), Some(libc::EPIPE));
    assert!(camera.is_gone());
    assert!(!camera.is_running());
    assert_eq!(camera.start(OC_ROLE_WIDE, 320, 240, 30), Err(libc::EPIPE));
    assert_eq!(camera.frame(&mut f, &mut picture), Err(ReadError::Again));
    camera.close();
    // SAFETY: kill(pid, 0) checks the killed child was reaped cleanly.
    assert_eq!(unsafe { libc::kill(killed_pid, 0) }, -1);
    assert_eq!(xh_core::sys::errno(), libc::ESRCH);
}

// ---- the virtio device against a guest of plain memory ----------------------------------------------------------
const QN: u16 = 16;

struct Guest {
    driver: Driver,
    _rings: GuestRam,
    io: GuestRam, // request at 0, reply at 0x100
}

impl Guest {
    fn command(&mut self, request: &OcRequest) -> (Option<u32>, OcReply) {
        self.io.write(0, request.as_bytes());
        self.io.fill(0x100, 0xee, std::mem::size_of::<OcReply>());
        let parts = [(self.io.pa(0), 32, false), (self.io.pa(0x100), std::mem::size_of::<OcReply>() as u32, true)];
        self.driver.post(OC_QUEUE_CONTROL, &parts);
        let len = self.driver.reap(OC_QUEUE_CONTROL).map(|(_, len)| len);
        (len, OcReply::read_from(&self.io.read(0x100, std::mem::size_of::<OcReply>())))
    }

    fn post_frame(&mut self, pa: u64, len: u32) {
        self.driver.post(OC_QUEUE_FRAME, &[(pa, len, true)]);
    }

    /// The next frame buffer the device returned (5 s at most): its guest address and length.
    fn wait_frame(&mut self) -> Option<(u64, u32)> {
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if let Some((id, len)) = self.driver.reap(OC_QUEUE_FRAME) {
                return Some((self.driver.desc_addr(OC_QUEUE_FRAME, id % u32::from(QN)), len));
            }
            nap(1);
        }
        None
    }
}

fn frame_at(pa: u64) -> OcFrame {
    let mut f = OcFrame::default();
    // SAFETY: a guest buffer of this test's (identity RAM), at least 64 bytes.
    unsafe { std::ptr::copy_nonoverlapping(pa as *const u8, f.as_bytes_mut().as_mut_ptr(), 64) };
    f
}

fn bytes_at(pa: u64, len: usize) -> &'static [u8] {
    // SAFETY: a guest buffer of this test's (identity RAM) that lives to the end of the test.
    unsafe { std::slice::from_raw_parts(pa as *const u8, len) }
}

#[test]
fn virtio_device() {
    testing::install();
    let camera = Arc::new(Camera::helper(HELPER, Some("test")).expect("the helper starts"));
    assert!(onecamera::virtio_camera::create(0x0a00_0000, 40, None).is_none());
    assert_eq!(camera.list(OC_MAX_CAMERAS as usize, Duration::from_secs(5)).len(), 5);
    let dev = onecamera::virtio_camera::create(0x0a00_0000, 40, Some(Arc::clone(&camera))).expect("the device");
    assert_eq!(dev.mmio_read(0x08, 4), u64::from(OC_VIRTIO_DEVICE_ID));
    assert_eq!(dev.mmio_read(0x100, 4), u64::from(OC_PROTO_VERSION));
    let rings = GuestRam::new(2 * RING_BYTES as usize);
    let driver = Driver::up(dev.clone() as Arc<dyn MmioDevice>, 0, 2, QN, rings.pa(0)).expect("the guest's driver");
    let mut g = Guest { driver, _rings: rings, io: GuestRam::new(0x1000) };
    let buffers = GuestRam::new(3 * OC_BUFFER_BYTES as usize + 0x1000);
    let buffer = |i: usize| buffers.pa(i * OC_BUFFER_BYTES as usize);
    let small = buffers.pa(3 * OC_BUFFER_BYTES as usize);

    let (len, reply) = g.command(&OcRequest { code: OC_CMD_INFO, ..Default::default() });
    assert!(len == Some(8 + 5 * 32) && reply.status == 0 && reply.count == 5);
    assert!(reply.cameras[1].role == OC_ROLE_FRONT && reply.cameras[4].role == OC_ROLE_TELE5);
    assert_eq!(reply.cameras[0].max_width, 1920);
    let (len, reply) = g.command(&OcRequest { code: 99, ..Default::default() });
    assert!(len == Some(8) && reply.status == libc::ENOTSUP as u32);
    let start =
        |role, width, height, fps| OcRequest { code: OC_CMD_START, role, width, height, fps, ..Default::default() };
    let (len, reply) = g.command(&start(OC_ROLE_WIDE, 4000, 3000, 0));
    assert!(len == Some(8) && reply.status == libc::EINVAL as u32);

    // Start with three buffers posted: frames arrive in them, in order, each the test picture.
    for i in 0..3 {
        g.post_frame(buffer(i), OC_BUFFER_BYTES);
    }
    let (len, reply) = g.command(&start(OC_ROLE_TELE3, 1280, 720, 30));
    assert!(len == Some(8) && reply.status == 0);
    let (mut good, mut sequence) = (0, 0);
    for _ in 0..10 {
        let Some((pa, n)) = g.wait_frame() else { break };
        if n < OC_FRAME_DATA {
            break;
        }
        let f = frame_at(pa);
        let picture = bytes_at(pa + u64::from(OC_FRAME_DATA), f.bytes.min(OC_FRAME_BYTES_MAX) as usize);
        if f.magic == OC_FRAME_MAGIC
            && f.status == 0
            && f.sequence > sequence
            && f.width == 1280
            && f.height == 720
            && f.stride == 1280
            && f.format == OC_FMT_NV12
            && f.bytes == 1280 * 720 * 3 / 2
            && n == OC_FRAME_DATA + f.bytes
            && f.role == OC_ROLE_TELE3
            && f.fps == 30
            && f.timestamp_ns != 0
            && is_test_picture(&f, picture)
        {
            good += 1;
        }
        sequence = f.sequence;
        g.post_frame(pa, OC_BUFFER_BYTES); // the guest gives the buffer back
    }
    assert_eq!(good, 10);
    // A buffer too small for a picture comes back with the error, not a cut picture.
    for _ in 0..3 {
        g.wait_frame();
    }
    buffers.fill(3 * OC_BUFFER_BYTES as usize, 0, 100);
    g.post_frame(small, 100);
    assert_eq!(g.wait_frame().map(|w| w.1), Some(OC_FRAME_DATA));
    let f = frame_at(small);
    assert!(f.magic == OC_FRAME_MAGIC && f.status == libc::EMSGSIZE as u32 && f.bytes == 0);
    assert_eq!(bytes_at(small + 64, 1)[0], 0);
    // Stop: buffers posted afterwards stay with the device.
    let (len, reply) = g.command(&OcRequest { code: OC_CMD_STOP, ..Default::default() });
    assert!(len == Some(8) && reply.status == 0);
    nap(150);
    while g.driver.reap(OC_QUEUE_FRAME).is_some() {}
    g.post_frame(buffer(0), OC_BUFFER_BYTES);
    nap(150);
    assert!(g.driver.reap(OC_QUEUE_FRAME).is_none());
    // A camera that is not there: the posted buffer comes back with the errno.
    let (len, reply) = g.command(&start(OC_ROLE_OTHER, 640, 480, 0));
    assert!(len == Some(8) && reply.status == 0);
    assert_eq!(g.wait_frame().map(|w| w.1), Some(OC_FRAME_DATA));
    let f = frame_at(buffer(0));
    assert!(f.status == libc::ENODEV as u32 && f.bytes == 0);
    // Switching cameras directly without an intermediate stop yields only the new camera's frames.
    g.post_frame(buffer(1), OC_BUFFER_BYTES);
    let (len, reply) = g.command(&start(OC_ROLE_FRONT, 640, 480, 60));
    assert!(len == Some(8) && reply.status == 0);
    let (pa, n) = g.wait_frame().expect("front frame arrives");
    assert!(n > OC_FRAME_DATA);
    assert_eq!(frame_at(pa).role, OC_ROLE_FRONT);
    g.post_frame(buffer(1), OC_BUFFER_BYTES);
    let (len, reply) = g.command(&start(OC_ROLE_WIDE, 640, 480, 60));
    assert!(len == Some(8) && reply.status == 0);
    let (pa, n) = g.wait_frame().expect("wide frame arrives after camera switch");
    assert!(n > OC_FRAME_DATA);
    assert_eq!(frame_at(pa).role, OC_ROLE_WIDE);
    // Torch control over Queue 0 (on, off, and reset cleanup).
    let (len, reply) =
        g.command(&OcRequest { code: OC_CMD_TORCH, role: OC_ROLE_WIDE, width: 750, ..Default::default() });
    assert!(len == Some(8) && reply.status == 0);
    let (len, reply) = g.command(&OcRequest { code: OC_CMD_TORCH, role: 0, width: 0, ..Default::default() });
    assert!(len == Some(8) && reply.status == 0);
    // A guest that resets the device with the camera on: the camera is stopped.
    g.driver.write(0x70, 0);
    nap(150);
    let mut none = OcFrame::default();
    let mut picture = vec![0u8; OC_FRAME_BYTES_MAX as usize];
    while camera.frame(&mut none, &mut picture).is_ok() {}
    nap(100);
    assert_eq!(camera.frame(&mut none, &mut picture), Err(ReadError::Again));
    camera.close(); // the device keeps its Arc; the helper goes with its socket
}

#[test]
fn helper_camera_controls_and_multi_lens() {
    use onecamera::msg::{CameraControl, MeteringRegion};

    let mut picture = vec![0u8; OC_FRAME_BYTES_MAX as usize];
    let mut f = OcFrame::default();
    let camera = Camera::helper(HELPER, Some("test")).expect("the helper starts");
    let events = Events::listen(&camera);
    assert_eq!(camera.list(OC_MAX_CAMERAS as usize, Duration::from_secs(5)).len(), 5);

    // Pre-start controls and live controls must succeed cleanly without stalling frame delivery.
    assert_eq!(camera.set_control(CameraControl::AfMode(1)), Ok(()));
    assert_eq!(camera.set_control(CameraControl::ZoomRatio(2.0)), Ok(()));
    let mut state_n = 0u32;
    for role in [OC_ROLE_ULTRAWIDE, OC_ROLE_TELE3, OC_ROLE_TELE5, OC_ROLE_FRONT, OC_ROLE_WIDE] {
        assert_eq!(camera.start(role, 640, 480, 30), Ok(()));
        state_n += 1;
        assert_eq!(events.state(state_n), Some(0));
        assert!(next_frame_for_role(&camera, role, &mut f, &mut picture));
        assert_eq!(f.role, role);
        assert!(is_test_picture(&f, &picture));
    }

    // Apply full control suite while streaming and verify frames continue arriving cleanly.
    let controls = [
        CameraControl::AfMode(4),
        CameraControl::AfTrigger(1),
        CameraControl::AfRegion(MeteringRegion { x0: 4000, y0: 4000, x1: 6000, y1: 6000, weight: 1000 }),
        CameraControl::FocusDistance(1.5),
        CameraControl::FocusPosition(0.6),
        CameraControl::AeMode(1),
        CameraControl::AeLock(true),
        CameraControl::AeBiasMilliEv(-500),
        CameraControl::AeRegion(MeteringRegion { x0: 2000, y0: 4000, x1: 4000, y1: 6000, weight: 800 }),
        CameraControl::Iso(400),
        CameraControl::ExposureDurationNs(8_333_333),
        CameraControl::ZoomRatio(3.5),
        CameraControl::FlashMode(2),
        CameraControl::Reset,
    ];
    for ctrl in controls {
        assert_eq!(camera.set_control(ctrl), Ok(()));
    }
    let prev_seq = f.sequence;
    assert!(next_frame(&camera, &mut f, &mut picture));
    assert!(f.sequence > prev_seq && f.role == OC_ROLE_WIDE);

    let pid = camera.pid();
    drop(camera);
    // SAFETY: verify helper exited and was reaped cleanly on drop.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(xh_core::sys::errno(), libc::ESRCH);
}

#[test]
fn helper_dedicated_still_lane_delivers_distinct_still_resolution_and_tag() {
    let mut preview_buf = vec![0u8; OC_FRAME_BYTES_MAX as usize];
    let mut still_buf = vec![0u8; OC_FRAME_BYTES_MAX as usize];
    let mut pf = OcFrame::default();
    let mut sf = OcFrame::default();

    let camera = Camera::helper(HELPER, Some("test")).expect("the helper starts");
    let events = Events::listen(&camera);
    assert_eq!(camera.list(OC_MAX_CAMERAS as usize, Duration::from_secs(5)).len(), 5);

    // Request 1280x720 preview with a distinct 1920x1080 dedicated still output stream.
    assert_eq!(camera.start_with_still(OC_ROLE_WIDE, 1280, 720, 30, Some((1920, 1080))), Ok(()));
    assert_eq!(events.state(1), Some(0));
    assert_eq!(camera.active_mode(), (1280, 720, 30));
    assert_eq!(camera.still_mode(), Some((1920, 1080)));
    assert!(next_frame(&camera, &mut pf, &mut preview_buf));
    assert_eq!((pf.width, pf.height, pf.role, pf.still_tag()), (1280, 720, OC_ROLE_WIDE, 0));

    // Trigger a still capture with tag 42 and -1000 mEV bias; verify still lane carries 1920x1080 frame with tag & bias.
    assert_eq!(camera.request_still(OC_ROLE_WIDE, -1000, 42), Ok(()));
    assert!(events.wait_still_tag(42), "expected Event::StillFrame(42)");
    assert_eq!(camera.still_frame_for_role(OC_ROLE_WIDE, &mut sf, &mut still_buf), Ok(()));
    assert_eq!(
        (sf.width, sf.height, sf.role, sf.still_tag(), sf.exposure_bias_milli()),
        (1920, 1080, OC_ROLE_WIDE, 42, -1000)
    );
    assert_eq!(sf.bytes, 1920 * 1080 * 3 / 2);
    assert!(is_test_picture(&sf, &still_buf));

    // Preview frames continue arriving unaffected at 1280x720.
    assert!(next_frame(&camera, &mut pf, &mut preview_buf));
    assert_eq!((pf.width, pf.height, pf.still_tag()), (1280, 720, 0));

    let pid = camera.pid();
    drop(camera);
    // SAFETY: verify helper exited and was reaped cleanly on drop.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(xh_core::sys::errno(), libc::ESRCH);
}

#[test]
fn helper_high_res_12mp_still_lane_beside_1080p_preview() {
    use onecamera::meta::CAM_STILL_FRAME_BYTES_MAX;

    let mut preview_buf = vec![0u8; OC_FRAME_BYTES_MAX as usize];
    let mut still_buf = vec![0u8; CAM_STILL_FRAME_BYTES_MAX as usize];
    let mut pf = OcFrame::default();
    let mut sf = OcFrame::default();

    let camera = Camera::helper(HELPER, Some("test")).expect("the helper starts");
    let events = Events::listen(&camera);
    assert_eq!(camera.list(OC_MAX_CAMERAS as usize, Duration::from_secs(5)).len(), 5);
    assert_eq!(camera.still_slot_bytes(), CAM_STILL_FRAME_BYTES_MAX);

    // 1920x1080 preview beside full 4000x3000 (12 MP) dedicated still output.
    assert_eq!(camera.start_with_still(OC_ROLE_WIDE, 1920, 1080, 30, Some((4000, 3000))), Ok(()));
    assert_eq!(events.state(1), Some(0));
    assert_eq!(camera.active_mode(), (1920, 1080, 30));
    assert_eq!(camera.still_mode(), Some((4000, 3000)));
    assert!(next_frame(&camera, &mut pf, &mut preview_buf));
    assert_eq!((pf.width, pf.height, pf.role, pf.still_tag()), (1920, 1080, OC_ROLE_WIDE, 0));

    assert_eq!(camera.request_still(OC_ROLE_WIDE, 1500, 77), Ok(()));
    assert!(events.wait_still_tag(77), "expected Event::StillFrame(77)");
    assert_eq!(camera.still_frame_for_role(OC_ROLE_WIDE, &mut sf, &mut still_buf), Ok(()));
    assert_eq!(
        (sf.width, sf.height, sf.role, sf.still_tag(), sf.exposure_bias_milli()),
        (4000, 3000, OC_ROLE_WIDE, 77, 1500)
    );
    assert_eq!(sf.bytes, 4000 * 3000 * 3 / 2);
    assert!(is_test_picture(&sf, &still_buf));

    let pid = camera.pid();
    drop(camera);
    // SAFETY: verify helper exited and was reaped cleanly on drop.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(xh_core::sys::errno(), libc::ESRCH);
}
