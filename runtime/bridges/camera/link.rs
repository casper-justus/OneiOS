// SPDX-License-Identifier: MIT
//! xnuhost's end of the camera helper (bin/oneios-camera, [`crate::helper`]): starts it, takes the frame ring's
//! descriptor and the camera list from it, and reads frames out of the ring (C: link.c, `br_camera_*` of
//! include/bridges/camera.h). Static and libc only, like the rest of the bridges.
use crate::msg::{self, Kind, Msg};
use crate::pod::Pod;
use crate::proto::{OcCamera, OcFrame, OC_MAX_CAMERAS};
use crate::ring::{ReadError, RingReader, CAM_RING_VERSION};
use crate::spawn::{reap_graceful, spawn_with_fd3};
use crate::util::strerror;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use xh_core::{loge, logi};

/// What the bridge says, on its own thread (`BR_CAMERA_FRAME`, `BR_CAMERA_STATE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A frame is ready.
    Frame,
    /// A still frame is ready in the ring's still lane, carrying its request `tag`.
    StillFrame(u32),
    /// The stream's state changed: 0 = running or stopped as asked, else the errno it ended with (EPIPE: the helper
    /// is gone).
    State(i32),
}

pub type Listener = Arc<dyn Fn(Event) + Send + Sync>;

struct State {
    /// once the helper's hello came
    ring: Option<RingReader>,
    listed: bool,
    running: bool,
    gone: bool,
    width: u32,
    height: u32,
    fps: u32,
    still_width: u32,
    still_height: u32,
    cameras: Vec<OcCamera>,
    torch_steps: u32,
    torch_seq: u64,
    torch_reply: Option<i32>,
    torch_pending: bool,
    // Invalidate even an in-flight level when capture takes over the LED.
    torch_strength: Option<u32>,
    /// the newest frame read
    last: u64,
    /// the newest still frame read
    last_still: u64,
    listener: Option<Listener>,
}

struct Shared {
    socket: OwnedFd,
    state: Mutex<State>,
    /// listed or gone became true ([`Camera::list`] waits on it)
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn event(&self, event: Event) {
        let listener = self.lock().listener.clone();
        if let Some(f) = listener {
            f(event);
        }
    }

    fn send(&self, message: &Msg) -> Result<(), i32> {
        // Never block a vCPU on a helper that is behind.
        // SAFETY: send(2) of a live buffer on our socket.
        let sent = unsafe {
            libc::send(
                self.socket.as_raw_fd(),
                message.as_bytes().as_ptr().cast(),
                message.as_bytes().len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if sent < 0 {
            Err(xh_core::sys::errno())
        } else {
            Ok(())
        }
    }

    /// Serialize invalidation with the actual socket write. The flashlight worker can
    /// otherwise cache a new step between clearing the previous step and sending Start.
    fn send_capture_change(&self, message: &Msg) -> Result<(), i32> {
        let mut state = self.lock();
        self.send(message)?;
        state.torch_strength = None;
        Ok(())
    }

    /// The receive loop: the ring, the list, the states and frame notes, until the helper ends or the socket is shut.
    fn receive(&self) {
        let mut packet = [0u8; std::mem::size_of::<Msg>() + OC_MAX_CAMERAS as usize * std::mem::size_of::<OcCamera>()];
        loop {
            let (got, passed) = match msg::recv(self.socket.as_fd(), &mut packet) {
                Ok((0, _)) | Err(_) => break, // the helper ended, or close() shut the socket
                Ok(r) => r,
            };
            if got < std::mem::size_of::<Msg>() {
                continue; // `passed` is closed with it
            }
            let message = Msg::read_from(&packet[..got]);
            match Kind::from_wire(message.kind) {
                Some(Kind::Hello) => {
                    let ring = match passed {
                        Some(fd) if message.a == CAM_RING_VERSION => {
                            RingReader::attach(fd).map_err(|e| crate::core::errno_of(&e))
                        }
                        _ => Err(libc::EPROTO),
                    };
                    match ring {
                        Ok(ring) => self.lock().ring = Some(ring),
                        Err(e) => loge!("camera: the helper's frame ring is not usable: {}", strerror(e)),
                    }
                }
                Some(Kind::Cameras) => {
                    let have = (got - std::mem::size_of::<Msg>()) / std::mem::size_of::<OcCamera>();
                    let count = (message.a as usize).min(have);
                    let list = &packet[std::mem::size_of::<Msg>()..];
                    let mut state = self.lock();
                    state.cameras = (0..count).map(|i| OcCamera::read_from(&list[i * 32..i * 32 + 32])).collect();
                    state.listed = true;
                    state.torch_steps = message.b;
                    self.changed.notify_all();
                    drop(state);
                    logi!("camera: the helper has {count} cameras");
                }
                Some(Kind::State) => {
                    let is_running = message.status == 0 && message.a != 0;
                    let still = is_running.then(|| msg::unpack_dims(message.seq as u32)).flatten();
                    {
                        let mut st = self.lock();
                        st.running = is_running;
                        if is_running {
                            (st.width, st.height, st.fps) = (message.b, message.c, message.d);
                            (st.still_width, st.still_height) = still.unwrap_or((0, 0));
                        } else {
                            (st.width, st.height, st.fps, st.still_width, st.still_height) = (0, 0, 0, 0, 0);
                        }
                    }
                    if message.status != 0 {
                        loge!("camera: the helper's stream ended: {}", strerror(message.status as i32));
                    } else if message.a != 0 {
                        if let Some((sw, sh)) = still {
                            logi!("camera: on: {}x{} at {} fps (still {}x{})", message.b, message.c, message.d, sw, sh);
                        } else {
                            logi!("camera: on: {}x{} at {} fps", message.b, message.c, message.d);
                        }
                    }
                    self.event(Event::State(message.status as i32));
                }
                Some(Kind::Torch) => {
                    let mut state = self.lock();
                    if state.torch_pending && message.seq == state.torch_seq {
                        state.torch_reply = Some(message.status as i32);
                        self.changed.notify_all();
                    }
                }
                Some(Kind::Frame) => self.event(Event::Frame),
                Some(Kind::StillFrame) => self.event(Event::StillFrame(message.a)),
                _ => {}
            }
        }
        let mut state = self.lock();
        state.running = false;
        state.gone = true;
        state.listed = true;
        self.changed.notify_all();
        drop(state);
        self.event(Event::State(libc::EPIPE));
    }
}

/// The camera bridge as xnuhost uses it (`br_camera`): the helper process and its frame ring.
pub struct Camera {
    shared: Arc<Shared>,
    pid: libc::pid_t,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Camera {
    /// Starts the helper at `path` with `backend` (None = auto; `br_camera_helper`). Returns at once: the helper's
    /// camera list arrives later. None (with a log line) when it cannot be started.
    pub fn helper(path: &str, backend: Option<&str>) -> Option<Camera> {
        let (ours, theirs) = match xh_core::fd::socket_pair(libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC) {
            Ok(pair) => pair,
            Err(e) => {
                loge!("camera: off: socketpair: {}", xh_core::sys::error_text(&e));
                return None;
            }
        };
        // The helper's end is its descriptor 3.
        let args: Vec<&str> = std::iter::once("3").chain(backend).collect();
        let spawned = spawn_with_fd3(path, &args, theirs.as_fd());
        drop(theirs);
        let pid = match spawned {
            Ok(pid) => pid,
            Err(e) => {
                loge!("camera: off: {path}: {}", strerror(e));
                return None;
            }
        };
        let Some(camera) = Camera::from_socket(ours, pid) else {
            reap_graceful(pid, Duration::from_millis(200), Duration::from_millis(200));
            return None;
        };
        logi!("camera: helper {path} (pid {pid})");
        Some(camera)
    }

    /// Attaches a camera link to an already-connected `SOCK_SEQPACKET` descriptor (`pid == 0` when in-process /
    /// caller-owned). Used by [`Camera::helper`] and host tests.
    pub fn from_socket(ours: OwnedFd, pid: libc::pid_t) -> Option<Camera> {
        let state = State {
            ring: None,
            listed: false,
            running: false,
            gone: false,
            width: 0,
            height: 0,
            fps: 0,
            still_width: 0,
            still_height: 0,
            cameras: Vec::new(),
            torch_steps: 0,
            torch_seq: 0,
            torch_reply: None,
            torch_pending: false,
            torch_strength: None,
            last: 0,
            last_still: 0,
            listener: None,
        };
        let shared = Arc::new(Shared { socket: ours, state: Mutex::new(state), changed: Condvar::new() });
        let receiver = Arc::clone(&shared);
        let thread = std::thread::Builder::new().name("camera-link".into()).spawn(move || receiver.receive());
        let Ok(thread) = thread else {
            loge!("camera: off: no thread for the helper");
            return None;
        };
        Some(Camera { shared, pid, thread: Mutex::new(Some(thread)) })
    }

    /// The helper's process id.
    pub fn pid(&self) -> libc::pid_t {
        self.pid
    }

    /// True while the helper last reported an active capture stream (`Kind::State` with `status == 0` and `a != 0`).
    pub fn is_running(&self) -> bool {
        self.shared.lock().running
    }

    /// Negotiated `(width, height, fps)` of the active capture stream, or `(0, 0, 0)` when idle.
    pub fn active_mode(&self) -> (u32, u32, u32) {
        let st = self.shared.lock();
        (st.width, st.height, st.fps)
    }

    /// Negotiated `(width, height)` of the active stream's dedicated still output, or `None` when preview-only.
    pub fn still_mode(&self) -> Option<(u32, u32)> {
        let st = self.shared.lock();
        (st.running && st.still_width > 0 && st.still_height > 0).then_some((st.still_width, st.still_height))
    }

    /// Capacity in bytes of each still-lane slot in the attached ring (or `OC_FRAME_BYTES_MAX` before attach).
    pub fn still_slot_bytes(&self) -> u32 {
        self.shared.lock().ring.as_ref().map_or(crate::proto::OC_FRAME_BYTES_MAX, RingReader::still_slot_bytes)
    }

    /// True once the helper's control socket has ended (`EPIPE` / closed).
    pub fn is_gone(&self) -> bool {
        self.shared.lock().gone
    }

    /// Who hears of frames and state changes (`br_camera_listen`); None: nobody.
    pub fn listen(&self, listener: Option<Listener>) {
        self.shared.lock().listener = listener;
    }

    /// The cameras the helper found, one per role (`br_camera_list`), at most `max`: waits up to `wait` for the
    /// helper's list, asleep on the receive thread's signal (xnuhost waits here once, before it builds the device
    /// tree, and wakes the moment the list comes). Empty when none came.
    pub fn list(&self, max: usize, wait: Duration) -> Vec<OcCamera> {
        let deadline = Instant::now() + wait;
        let mut state = self.shared.lock();
        while !state.listed {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = self.shared.changed.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0;
        }
        if !state.listed {
            return Vec::new();
        }
        state.cameras.iter().take(max).copied().collect()
    }

    /// Asks the helper to open a camera (`br_camera_start`). It does not wait: the result is an [`Event::State`].
    pub fn start(&self, role: u32, width: u32, height: u32, fps: u32) -> Result<(), i32> {
        self.start_with_still(role, width, height, fps, None)
    }

    /// Asks the helper to open a camera with an optional dedicated still capture output stream (`still`: target `(w, h)`).
    pub fn start_with_still(
        &self,
        role: u32,
        width: u32,
        height: u32,
        fps: u32,
        still: Option<(u32, u32)>,
    ) -> Result<(), i32> {
        let gone = {
            let mut state = self.shared.lock();
            // What is in the ring now is from before this start.
            if let Some((newest, newest_still)) = state.ring.as_ref().map(|r| (r.newest(), r.newest_still())) {
                state.last = newest;
                state.last_still = newest_still;
            }
            state.gone
        };
        if gone {
            return Err(libc::EPIPE);
        }
        let still_packed = still.map_or(0, |(w, h)| msg::pack_dims(w, h));
        self.shared.send_capture_change(&Msg {
            status: still_packed,
            a: role,
            b: width,
            c: height,
            d: fps,
            ..Msg::new(Kind::Start)
        })
    }

    /// Requests a still capture on the active stream's dedicated still output (`tag` identifies completion).
    pub fn request_still(&self, role: u32, bias_milli: i32, tag: u32) -> Result<(), i32> {
        self.shared.send(&Msg { a: role, b: bias_milli as u32, c: tag, ..Msg::new(Kind::Still) })
    }

    /// Asks the helper to close the camera (`br_camera_stop`); the result is an [`Event::State`].
    pub fn stop(&self) -> Result<(), i32> {
        self.shared.send_capture_change(&Msg::new(Kind::Stop))
    }

    /// Asks the helper to set the rear camera torch / flashlight level (`0` = off, `1..=1000` = on).
    pub fn set_torch(&self, role: u32, level_milli: u32) -> Result<(), i32> {
        self.shared.send_capture_change(&Msg { a: role, b: level_milli.min(1000), ..Msg::new(Kind::Torch) })
    }

    /// Reported by the helper with the camera list. Zero means no rear role or an old helper.
    pub fn torch_steps(&self) -> u32 {
        self.shared.lock().torch_steps
    }

    /// For the dedicated flashlight worker only. Capture and virtio callers keep using the
    /// nonblocking set_torch. Return false when iOS animated within the same hardware step.
    pub fn set_rear_torch(&self, milli: u32, wait: Duration) -> Result<bool, i32> {
        let mut st = self.shared.lock();
        if st.gone {
            return Err(libc::EPIPE);
        }
        if st.torch_pending {
            return Err(libc::EBUSY);
        }
        let strength = crate::meta::torch_strength_level(milli, st.torch_steps as i32) as u32;
        if st.torch_steps != 0 && strength != 0 && st.torch_strength == Some(strength) {
            return Ok(false);
        }
        st.torch_seq = st.torch_seq.wrapping_add(1).max(1);
        let seq = if st.torch_steps == 0 { 0 } else { st.torch_seq };
        self.shared.send(&Msg { seq, b: milli.min(1000), ..Msg::new(Kind::Torch) })?;
        if seq == 0 {
            // Older helpers have no acknowledgement. Preserve their original transport.
            return Ok(true);
        }
        st.torch_pending = true;
        st.torch_reply = None;
        st.torch_strength = Some(strength);
        let (mut st, _) = self
            .shared
            .changed
            .wait_timeout_while(st, wait, |s| !s.gone && s.torch_reply.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        st.torch_pending = false;
        let error = if st.gone { libc::EPIPE } else { st.torch_reply.take().unwrap_or(libc::ETIMEDOUT) };
        if error != 0 {
            st.torch_strength = None;
            return Err(error);
        }
        Ok(true)
    }

    /// Sends a live capture control override (AF, AE, exposure bias, ISO, duration, zoom, flash) to the helper.
    pub fn set_control(&self, control: crate::msg::CameraControl) -> Result<(), i32> {
        self.shared.send(&control.to_msg())
    }

    /// True when the ring holds an unread frame matching `role` (discarding stale frames from a prior camera).
    pub fn has_new_for_role(&self, role: u32) -> bool {
        let mut state = self.shared.lock();
        let state = &mut *state;
        match &state.ring {
            Some(ring) => ring.has_new_for_role(&mut state.last, role),
            None => false,
        }
    }

    /// Copies the newest frame not read yet: its header to `frame`, the picture to `dst` (`br_camera_frame`).
    /// [`ReadError::Again`] when there is none (or no ring yet).
    pub fn frame(&self, frame: &mut OcFrame, dst: &mut [u8]) -> Result<(), ReadError> {
        let mut state = self.shared.lock();
        let state = &mut *state;
        match &state.ring {
            Some(ring) => ring.read(&mut state.last, frame, dst),
            None => Err(ReadError::Again),
        }
    }

    /// Copies the newest unread frame whose role matches `role`, discarding stale frames from another camera.
    pub fn frame_for_role(&self, role: u32, frame: &mut OcFrame, dst: &mut [u8]) -> Result<(), ReadError> {
        let mut state = self.shared.lock();
        let state = &mut *state;
        match &state.ring {
            Some(ring) => ring.read_for_role(&mut state.last, Some(role), frame, dst),
            None => Err(ReadError::Again),
        }
    }

    /// Copies the newest unread still frame from the ring's still lane whose role matches `role`.
    pub fn still_frame_for_role(&self, role: u32, frame: &mut OcFrame, dst: &mut [u8]) -> Result<(), ReadError> {
        let mut state = self.shared.lock();
        let state = &mut *state;
        match &state.ring {
            Some(ring) => ring.read_still_for_role(&mut state.last_still, Some(role), frame, dst),
            None => Err(ReadError::Again),
        }
    }
}

impl Camera {
    /// Closes the camera and ends the helper (`br_camera_close`; again: nothing). Does not wait for the helper longer
    /// than it takes to close its socket. After it the bridge has no frames, and a start is EPIPE.
    pub fn close(&self) {
        let Some(thread) = self.thread.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
        self.listen(None);
        // SAFETY: shutdown(2) of our own socket: the helper sees the end, closes the camera and exits.
        unsafe { libc::shutdown(self.shared.socket.as_raw_fd(), libc::SHUT_RDWR) };
        let _ = thread.join();
        self.shared.lock().ring = None;
        // Wait up to 3 s for a clean HAL flush + close + torch-off exit (PR #291 cam9: killing mid-close wedges
        // Samsung's vendor camera provider on the next open), then escalate SIGTERM -> SIGKILL and reap.
        if self.pid > 0 {
            reap_graceful(self.pid, Duration::from_secs(3), Duration::from_millis(500));
        }
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        self.close();
    }
}
