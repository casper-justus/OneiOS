// SPDX-License-Identifier: MIT
//! The camera helper's core: one back end, one running stream, its frames converted to NV12 straight into the ring.
//! Also the test back end (a moving picture without a camera).
use crate::cam_log;
use crate::convert::{yuv_to_nv12, Yuv};
use crate::meta::{assign_roles, CamInfo, CAM_MAX_LIST, CAM_STILL_FRAME_BYTES_MAX};
use crate::msg::{CameraControl, ControlState};
use crate::proto::{OcFrame, Role, OC_FACING_BACK, OC_FACING_FRONT, OC_FMT_NV12, OC_FRAME_BYTES_MAX, OC_FRAME_MAGIC};
use crate::proto::{OC_MAX_HEIGHT, OC_MAX_WIDTH};
use crate::ring::{RingWriter, CAM_RING_SLOTS, CAM_RING_STILL_SLOTS};
use crate::util::{monotonic_ns, sleep_until, strerror};
use std::io;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

/// Where a back end's pictures go: the core's stream.
pub trait FrameSink: Send + Sync {
    /// One picture of the stream and the sensor's time for it (a back end's thread).
    fn frame(&self, picture: &Yuv<'_>, timestamp_ns: u64);
    /// One full-resolution still capture picture from the dedicated still output stream, tagged with `tag`.
    fn still(&self, _picture: &Yuv<'_>, _timestamp_ns: u64, _bias_milli: i32, _tag: u32) {}
    /// The stream ended by itself, with this errno. Called on a back end's thread: it must not call stop().
    fn error(&self, errno: i32);
}

/// A way to the cameras (`cam_backend`).
pub trait Backend: Send {
    fn name(&self) -> &'static str;
    /// The cameras, at most `max` (an errno on failure).
    fn list(&mut self, max: usize) -> Result<Vec<CamInfo>, i32>;
    /// Select a backend-local camera before negotiating sizes and controls. Only a fallback
    /// backend may choose a second route after an open failed.
    fn select_for_start(&mut self, listed: &CamInfo, previous_error: Option<i32>) -> Result<CamInfo, i32> {
        match previous_error {
            None => Ok(listed.clone()),
            Some(err) => Err(err),
        }
    }
    /// Opens `camera` and streams `width` x `height` at `fps_lo`-`fps_hi` into `sink`.
    /// A failed start must leave no active capture. EOPNOTSUPP means the stream
    /// configuration was refused and one smaller, same-lens mode can be tried.
    fn start(
        &mut self,
        camera: &CamInfo,
        width: i32,
        height: i32,
        fps_lo: i32,
        fps_hi: i32,
        sink: Arc<dyn FrameSink>,
    ) -> Result<(), i32>;
    /// Closes the camera; returns when no frame callback runs any more.
    fn stop(&mut self);
    /// Requests an optional second YUV still output stream (`None` = preview-only) for the next `start`.
    fn set_still(&mut self, _size: Option<(i32, i32)>) {}
    /// Negotiated still output stream dimensions for the active stream (`None` when preview-only).
    fn still_size(&self) -> Option<(i32, i32)> {
        None
    }
    /// Triggers a still capture on the active stream's dedicated still output (`ENOSYS` when unsupported).
    fn request_still(&mut self, _bias_milli: i32, _tag: u32) -> Result<(), i32> {
        Err(libc::ENOSYS)
    }
    /// Sets the camera's torch / flashlight level (`0` = off, `1..=1000` = brightness in milli-units).
    fn set_torch(&mut self, _camera: &CamInfo, _level_milli: u32) -> Result<(), i32> {
        Err(libc::ENOSYS)
    }
    /// Applies a live capture control override (AF, AE, exposure bias, ISO, duration, zoom, flash).
    fn set_control(&mut self, _control: CameraControl) -> Result<(), i32> {
        Err(libc::ENOSYS)
    }
}

/// The back end of a name (`cam_core_init`): "auto" or none (the NDK while system_server runs, else the provider
/// HAL; on a host the test back end), "ndk", "hal", "test". None for another name.
pub fn backend_by_name(name: Option<&str>) -> Option<Box<dyn Backend>> {
    match name.unwrap_or("auto") {
        "auto" => Some(auto_backend()),
        "test" => Some(Box::new(TestBackend::default())),
        #[cfg(target_os = "android")]
        "ndk" => Some(Box::new(crate::backend_ndk::NdkBackend::default())),
        #[cfg(target_os = "android")]
        "hal" => Some(Box::new(crate::backend_hal::HalBackend::default())),
        _ => None,
    }
}

/// Tries a primary backend first and falls back transparently to a secondary backend whenever the primary cannot
/// enumerate cameras (e.g. HIDL-only Android device with no AIDL `ICameraProvider`, or `cameraserver` stopped) or
/// refuses access (`EACCES`/`EPERM`/`ENOENT`/`ENOSYS`/`ENODEV`). Preserves exact primary behavior on devices where
/// the primary succeeds (e.g. S24 Ultra takeover -> AIDL HAL `internal/0`).
pub struct FallbackBackend {
    primary: Box<dyn Backend>,
    secondary: Box<dyn Backend>,
    allow_secondary: Box<dyn Fn() -> bool + Send>,
    use_secondary: bool,
    secondary_opened: bool,
    secondary_cameras: Vec<CamInfo>,
}

impl FallbackBackend {
    pub fn new(primary: Box<dyn Backend>, secondary: Box<dyn Backend>) -> Self {
        Self::with_gate(primary, secondary, Box::new(|| true))
    }

    pub fn with_gate(
        primary: Box<dyn Backend>,
        secondary: Box<dyn Backend>,
        allow_secondary: Box<dyn Fn() -> bool + Send>,
    ) -> Self {
        Self {
            primary,
            secondary,
            allow_secondary,
            use_secondary: false,
            secondary_opened: false,
            secondary_cameras: Vec::new(),
        }
    }

    fn should_fallback_on_start(errno: i32) -> bool {
        matches!(errno, libc::EACCES | libc::EPERM | libc::ENOENT | libc::ENOSYS | libc::ENODEV)
    }

    fn match_secondary(&self, camera: &CamInfo) -> Option<CamInfo> {
        self.secondary_cameras
            .iter()
            .find(|c| {
                c.facing == camera.facing
                    && c.role == camera.role
                    && (!matches!(camera.role, Role::None | Role::Other)
                        || (c.id == camera.id && c.parent == camera.parent))
            })
            .cloned()
    }
}

impl Backend for FallbackBackend {
    fn name(&self) -> &'static str {
        if self.use_secondary {
            self.secondary.name()
        } else {
            self.primary.name()
        }
    }

    fn list(&mut self, max: usize) -> Result<Vec<CamInfo>, i32> {
        self.secondary_cameras.clear();
        self.secondary_opened = false;
        match self.primary.list(max) {
            Ok(cams) if !cams.is_empty() => {
                self.use_secondary = false;
                Ok(cams)
            }
            primary_res => {
                let reason = match &primary_res {
                    Ok(_) => "0 cameras".to_owned(),
                    Err(e) => strerror(*e),
                };
                if !(self.allow_secondary)() {
                    cam_log!(
                        "{}: unavailable ({reason}); skipping {} fallback (secondary service not running)",
                        self.primary.name(),
                        self.secondary.name()
                    );
                    self.use_secondary = false;
                    return primary_res;
                }
                cam_log!("{}: unavailable ({reason}); trying {} fallback", self.primary.name(), self.secondary.name());
                match self.secondary.list(max) {
                    Ok(cams) if !cams.is_empty() => {
                        self.use_secondary = true;
                        Ok(cams)
                    }
                    Ok(empty) => {
                        self.use_secondary = false;
                        primary_res.or(Ok(empty))
                    }
                    Err(sec_err) => {
                        cam_log!("{}: fallback failed: {}", self.secondary.name(), strerror(sec_err));
                        self.use_secondary = false;
                        primary_res
                    }
                }
            }
        }
    }

    fn select_for_start(&mut self, listed: &CamInfo, previous_error: Option<i32>) -> Result<CamInfo, i32> {
        if let Some(err) = previous_error {
            if self.use_secondary || !Self::should_fallback_on_start(err) || !(self.allow_secondary)() {
                return Err(err);
            }
            if self.secondary_cameras.is_empty() {
                self.secondary_cameras = enumerate(&mut *self.secondary).map_err(|_| err)?;
            }
            let target = self.match_secondary(listed).ok_or(err)?;
            cam_log!(
                "{}: start failed ({}); trying {} fallback for {}",
                self.primary.name(),
                strerror(err),
                self.secondary.name(),
                target.role.name()
            );
            self.use_secondary = true;
            self.secondary_opened = false;
            return Ok(target);
        }
        // If enumeration itself failed over, `listed` is already a secondary ID. After an
        // open-time failover the guest still selects roles from the original list.
        if self.use_secondary && !self.secondary_cameras.is_empty() {
            if self.secondary_opened && (self.allow_secondary)() {
                if let Some(target) = self.match_secondary(listed) {
                    return Ok(target);
                }
            }
            // The fallback failed, became unavailable, or lacks this lens. Try the primary.
            self.use_secondary = false;
        }
        Ok(listed.clone())
    }

    fn start(
        &mut self,
        camera: &CamInfo,
        width: i32,
        height: i32,
        fps_lo: i32,
        fps_hi: i32,
        sink: Arc<dyn FrameSink>,
    ) -> Result<(), i32> {
        if self.use_secondary {
            let result = self.secondary.start(camera, width, height, fps_lo, fps_hi, sink);
            self.secondary_opened = result.is_ok();
            result
        } else {
            self.primary.start(camera, width, height, fps_lo, fps_hi, sink)
        }
    }

    fn stop(&mut self) {
        if self.use_secondary {
            self.secondary.stop();
        } else {
            self.primary.stop();
        }
    }

    fn set_still(&mut self, size: Option<(i32, i32)>) {
        self.primary.set_still(size);
        self.secondary.set_still(size);
    }

    fn still_size(&self) -> Option<(i32, i32)> {
        if self.use_secondary {
            self.secondary.still_size()
        } else {
            self.primary.still_size()
        }
    }

    fn request_still(&mut self, bias_milli: i32, tag: u32) -> Result<(), i32> {
        if self.use_secondary {
            self.secondary.request_still(bias_milli, tag)
        } else {
            self.primary.request_still(bias_milli, tag)
        }
    }

    fn set_torch(&mut self, camera: &CamInfo, level_milli: u32) -> Result<(), i32> {
        if self.use_secondary {
            // A torch can use another rear flash even when it cannot supply the requested lens.
            let target = self
                .match_secondary(camera)
                .or_else(|| {
                    self.secondary_cameras.iter().find(|c| c.facing == camera.facing && c.flash_available).cloned()
                })
                .unwrap_or_else(|| camera.clone());
            self.secondary.set_torch(&target, level_milli)
        } else {
            self.primary.set_torch(camera, level_milli)
        }
    }

    fn set_control(&mut self, control: CameraControl) -> Result<(), i32> {
        if self.use_secondary {
            self.secondary.set_control(control)
        } else {
            self.primary.set_control(control)
        }
    }
}

#[cfg(target_os = "android")]
fn auto_backend() -> Box<dyn Backend> {
    auto_with_hal(Box::new(crate::backend_hal::HalBackend::default()))
}

#[cfg(target_os = "android")]
fn auto_with_hal(hal: Box<dyn Backend>) -> Box<dyn Backend> {
    // With Android's framework running, prefer Camera2 NDK (cameraserver tracks clients and works on both AIDL
    // and HIDL devices) and fall back to direct AIDL ICameraProvider HAL if cameraserver denies access.
    // In a takeover session (system_server stopped), prefer direct AIDL HAL and fall back to NDK if the device
    // exposes only a HIDL camera provider while cameraserver is still up.
    if system_server_running() {
        Box::new(FallbackBackend::new(Box::new(crate::backend_ndk::NdkBackend::default()), hal))
    } else {
        // In takeover mode, only fall back from AIDL HAL to Camera2 NDK if cameraserver is actually running
        // (e.g. a HIDL-only device where cameraserver stayed up); never stall on a stopped cameraserver.
        Box::new(FallbackBackend::with_gate(
            hal,
            Box::new(crate::backend_ndk::NdkBackend::default()),
            Box::new(cameraserver_running),
        ))
    }
}

#[cfg(not(target_os = "android"))]
fn auto_backend() -> Box<dyn Backend> {
    Box::new(TestBackend::default())
}

fn enumerate(backend: &mut dyn Backend) -> Result<Vec<CamInfo>, i32> {
    let mut cameras = backend.list(CAM_MAX_LIST)?;
    cameras.truncate(CAM_MAX_LIST);
    assign_roles(&mut cameras);
    Ok(cameras)
}

/// Enumerate without attaching a streaming core, allocating a ring, claiming provider
/// callbacks, changing Android service state or owning a torch.
pub(crate) fn inventory(name: &str) -> Result<Vec<CamInfo>, i32> {
    let mut backend: Box<dyn Backend> = match name {
        #[cfg(target_os = "android")]
        "auto" => auto_with_hal(Box::new(crate::backend_hal::HalBackend::default().for_inventory())),
        #[cfg(target_os = "android")]
        "hal" => Box::new(crate::backend_hal::HalBackend::default().for_inventory()),
        // A host's default backend is synthetic. Require explicit opt-in for test records.
        "test" | "ndk" => backend_by_name(Some(name)).ok_or(libc::ENODEV)?,
        _ => return Err(libc::ENODEV),
    };
    enumerate(&mut *backend)
}

pub(crate) fn process_cmdline_matches(cmdline: &[u8], expected: &[u8]) -> bool {
    let first = &cmdline[..cmdline.len().min(256)];
    let Some(arg0) = first.split(|&b| b == 0 || b == b'\n').next() else {
        return false;
    };
    arg0 == expected || arg0.rsplit(|&b| b == b'/').next() == Some(expected)
}

fn process_running(expected: &[u8]) -> bool {
    let Ok(proc) = std::fs::read_dir("/proc") else { return false };
    proc.flatten().any(|e| {
        let name = e.file_name();
        let name = name.as_encoded_bytes();
        if !(b'1'..=b'9').contains(&name.first().copied().unwrap_or(0)) {
            return false;
        }
        let Ok(cmdline) = std::fs::read(e.path().join("cmdline")) else { return false };
        process_cmdline_matches(&cmdline, expected)
    })
}

/// Whether One UI's framework runs: a process whose first argument is "system_server" (`cam_system_server_running`).
pub fn system_server_running() -> bool {
    process_running(b"system_server")
}

/// Whether Android's `cameraserver` daemon is running (stopped in takeover mode on S24 Ultra).
pub fn cameraserver_running() -> bool {
    process_running(b"cameraserver")
}

// ---- the stream --------------------------------------------------------------------------------------------------
/// What the core tells its owner: a frame was committed (its sequence), a still was committed (`sequence, tag`),
/// or the stream ended (an errno).
pub type FrameNote = Box<dyn Fn(u64) + Send + Sync>;
pub type StillNote = Box<dyn Fn(u64, u32) + Send + Sync>;
pub type ErrorNote = Box<dyn Fn(i32) + Send + Sync>;

struct StreamState {
    ring: RingWriter,
    running: bool,
    role: Role,
    orientation: u32,
    fps: u32,
    /// of the newest frame; goes on over a stop and start
    sequence: u64,
    /// of the newest still frame; goes on over a stop and start
    still_sequence: u64,
    /// since the start
    frames: u64,
    /// sensor time of the first and the newest frame
    first_ns: u64,
    last_ns: u64,
}

struct Stream {
    backend: &'static str,
    state: Mutex<StreamState>,
    on_frame: Option<FrameNote>,
    on_still: Mutex<Option<StillNote>>,
    on_error: Option<ErrorNote>,
}

impl Stream {
    fn lock(&self) -> MutexGuard<'_, StreamState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl FrameSink for Stream {
    fn frame(&self, picture: &Yuv<'_>, timestamp_ns: u64) {
        let (sequence, first, w, h) = {
            let mut s = self.lock();
            let (w, h) = (picture.width, picture.height);
            if !s.running || w == 0 || h == 0 || w & 1 != 0 || h & 1 != 0 {
                return;
            }
            let bytes = w * h * 3 / 2;
            if bytes > s.ring.still_slot_bytes() as usize {
                return;
            }
            let slot = s.ring.begin();
            yuv_to_nv12(picture, s.ring.picture(slot), w);
            s.sequence += 1;
            let frame = OcFrame {
                magic: OC_FRAME_MAGIC,
                sequence: s.sequence,
                timestamp_ns,
                width: w as u32,
                height: h as u32,
                stride: w as u32,
                format: OC_FMT_NV12,
                bytes: bytes as u32,
                role: s.role as u32,
                orientation: s.orientation,
                fps: s.fps,
                ..Default::default()
            };
            s.ring.commit(slot, &frame);
            s.frames += 1;
            let first = s.frames == 1;
            if first {
                s.first_ns = timestamp_ns;
            }
            s.last_ns = timestamp_ns;
            (s.sequence, first, w, h)
        };
        if first && self.backend != "test" {
            cam_log!("{}: first frame {w}x{h} (seq {sequence}, ts={timestamp_ns})", self.backend);
            let _ = io::Write::flush(&mut io::stderr());
        }
        if let Some(note) = &self.on_frame {
            note(sequence);
        }
    }

    fn still(&self, picture: &Yuv<'_>, timestamp_ns: u64, bias_milli: i32, tag: u32) {
        let (sequence, w, h) = {
            let mut s = self.lock();
            let (w, h) = (picture.width, picture.height);
            if !s.running || w == 0 || h == 0 || w & 1 != 0 || h & 1 != 0 {
                return;
            }
            let bytes = w * h * 3 / 2;
            if bytes > s.ring.still_slot_bytes() as usize {
                return;
            }
            let Some(slot) = s.ring.begin_still() else {
                return;
            };
            yuv_to_nv12(picture, s.ring.picture(slot), w);
            s.still_sequence += 1;
            let mut frame = OcFrame {
                magic: OC_FRAME_MAGIC,
                sequence: s.still_sequence,
                timestamp_ns,
                width: w as u32,
                height: h as u32,
                stride: w as u32,
                format: OC_FMT_NV12,
                bytes: bytes as u32,
                role: s.role as u32,
                orientation: s.orientation,
                fps: s.fps,
                ..Default::default()
            };
            frame.set_still_tag(tag);
            frame.set_exposure_bias_milli(bias_milli);
            s.ring.commit_still(slot, &frame);
            (s.still_sequence, w, h)
        };
        if self.backend != "test" {
            cam_log!("{}: still {w}x{h} (seq {sequence}, tag={tag}, bias={bias_milli}mEV)", self.backend);
            let _ = io::Write::flush(&mut io::stderr());
        }
        let guard = self.on_still.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(note) = guard.as_ref() {
            note(sequence, tag);
        }
    }

    fn error(&self, errno: i32) {
        cam_log!("{}: the stream ended: {}", self.backend, strerror(errno));
        if let Some(note) = &self.on_error {
            note(errno);
        }
    }
}

/// A back end writing into a ring (`cam_core`).
pub struct Core {
    backend: Box<dyn Backend>,
    stream: Arc<Stream>,
    cameras: Vec<CamInfo>,
    running: bool,
    camera: Option<CamInfo>,
    width: i32,
    height: i32,
    fps: i32,
    torch_level: u32,
    torch_camera: Option<usize>,
    controls: ControlState,
}

/// What a stream has done since its start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamStats {
    pub sequence: u64,
    pub frames: u64,
    pub first_ns: u64,
    pub last_ns: u64,
}

impl Core {
    /// The back end of `backend` (see [`backend_by_name`]; EINVAL for another name) and the frame ring
    /// (`cam_core_init`, without the list: [`Core::list`]). `on_frame` runs after each commit, `on_error` when the
    /// stream ended by itself; both on a back end's thread.
    pub fn new(backend: Option<&str>, on_frame: Option<FrameNote>, on_error: Option<ErrorNote>) -> Result<Core, i32> {
        let backend = backend_by_name(backend).ok_or(libc::EINVAL)?;
        Core::with_backend(backend, on_frame, on_error)
    }

    /// The same with a back end of one's own.
    pub fn with_backend(
        backend: Box<dyn Backend>,
        on_frame: Option<FrameNote>,
        on_error: Option<ErrorNote>,
    ) -> Result<Core, i32> {
        let ring = RingWriter::create_with_still_bytes(
            CAM_RING_SLOTS,
            CAM_RING_STILL_SLOTS,
            OC_FRAME_BYTES_MAX,
            CAM_STILL_FRAME_BYTES_MAX,
        )
        .map_err(|e| errno_of(&e))?;
        let state = StreamState {
            ring,
            running: false,
            role: Role::None,
            orientation: 0,
            fps: 0,
            sequence: 0,
            still_sequence: 0,
            frames: 0,
            first_ns: 0,
            last_ns: 0,
        };
        let stream = Arc::new(Stream {
            backend: backend.name(),
            state: Mutex::new(state),
            on_frame,
            on_still: Mutex::new(None),
            on_error,
        });
        Ok(Core {
            backend,
            stream,
            cameras: Vec::new(),
            running: false,
            camera: None,
            width: 0,
            height: 0,
            fps: 0,
            torch_level: 0,
            torch_camera: None,
            controls: ControlState::default(),
        })
    }

    /// Registers a notification callback invoked when a still capture frame is committed to the ring's still lane.
    pub fn set_on_still(&self, note: Option<StillNote>) {
        *self.stream.on_still.lock().unwrap_or_else(PoisonError::into_inner) = note;
    }

    /// Lists the cameras and gives them their roles. The count, or the back end's errno.
    pub fn list(&mut self) -> Result<usize, i32> {
        self.cameras = enumerate(&mut *self.backend)?;
        Ok(self.cameras.len())
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.name()
    }

    pub fn cameras(&self) -> &[CamInfo] {
        &self.cameras
    }

    /// A copy of the ring's descriptor (for xnuhost, or a reader of one's own).
    pub fn ring_fd(&self) -> io::Result<OwnedFd> {
        self.stream.lock().ring.fd().try_clone_to_owned()
    }

    /// A camera by a role name, "id:<id>" or an index in the list (`cam_core_find`).
    pub fn find(&self, which: &str) -> Option<usize> {
        if let Some(id) = which.strip_prefix("id:") {
            return self.cameras.iter().position(|c| c.id == id);
        }
        let role = Role::from_name(which);
        if role != Role::None {
            return self.cameras.iter().position(|c| c.role == role);
        }
        let index: usize = which.parse().ok()?;
        (index < self.cameras.len()).then_some(index)
    }

    /// The first camera of `role`.
    pub fn by_role(&self, role: u32) -> Option<usize> {
        self.cameras.iter().position(|c| c.role as u32 == role)
    }

    /// Starts camera `index` at the size and rate nearest what is asked (`cam_core_start`); fps 0 is 30.
    pub fn start(&mut self, index: usize, width: i32, height: i32, fps: i32) -> Result<(), i32> {
        self.start_with_still(index, width, height, fps, None)
    }

    /// Starts camera `index` with an optional dedicated still capture output stream (`still`: target `(w, h)`).
    /// When the backend accepts a still stream, [`Core::still_size`] reports its negotiated dimensions; if the HAL
    /// refuses the second stream, the backend falls back cleanly to preview-only (`still_size() == None`).
    pub fn start_with_still(
        &mut self,
        index: usize,
        width: i32,
        height: i32,
        fps: i32,
        still: Option<(i32, i32)>,
    ) -> Result<(), i32> {
        if self.running {
            self.stop();
        }
        let fps = if fps == 0 { 30 } else { fps };
        let camera = self.backend.select_for_start(self.cameras.get(index).ok_or(libc::ENODEV)?, None)?;
        if let Err(err) = self.open_camera(camera, width, height, fps, still) {
            let alternate = self.backend.select_for_start(&self.cameras[index], Some(err))?;
            return self.open_camera(alternate, width, height, fps, still);
        }
        Ok(())
    }

    fn open_camera(
        &mut self,
        camera: CamInfo,
        width: i32,
        height: i32,
        fps: i32,
        still: Option<(i32, i32)>,
    ) -> Result<(), i32> {
        (self.camera, self.width, self.height, self.fps) = (None, 0, 0, 0);
        let Some((w, h)) = camera.pick_size(width, height) else {
            cam_log!("camera {} has no picture size within {}x{}", camera.id, OC_MAX_WIDTH, OC_MAX_HEIGHT);
            return Err(libc::ENOENT);
        };
        let still_picked = still.and_then(|(sw, sh)| camera.pick_still_size(sw, sh));
        self.backend.set_still(still_picked);
        let (lo, hi) = camera.pick_fps(fps).unwrap_or((fps, fps));
        {
            let mut s = self.stream.lock();
            (s.role, s.orientation, s.fps) = (camera.role, camera.orientation as u32, hi as u32);
            (s.frames, s.first_ns, s.last_ns) = (0, 0, 0);
            s.running = true;
        }
        self.running = true;
        let sink: Arc<dyn FrameSink> = self.stream.clone();
        let name = self.backend.name();
        let attempt = self.backend.start(&camera, w, h, lo, hi, Arc::clone(&sink));
        let (attempt, w, h) =
            match (attempt, if attempt == Err(libc::EOPNOTSUPP) { camera.fallback_size(w, h) } else { None }) {
                (Err(libc::EOPNOTSUPP), Some((smaller_w, smaller_h))) => {
                    cam_log!(
                        "{name}: camera {} refused {w}x{h}; retrying {smaller_w}x{smaller_h} on the same lens",
                        camera.id
                    );
                    (self.backend.start(&camera, smaller_w, smaller_h, lo, hi, sink), smaller_w, smaller_h)
                }
                (result, _) => (result, w, h),
            };
        if let Err(e) = attempt {
            self.stream.lock().running = false;
            self.running = false;
            return Err(e);
        }
        (self.width, self.height, self.fps) = (w, h, hi);
        if let Some((sw, sh)) = self.backend.still_size() {
            cam_log!(
                "{name}: camera {} ({}) {w}x{h} at {lo}-{hi} fps (still {sw}x{sh})",
                camera.id,
                camera.role.name()
            );
        } else {
            cam_log!("{name}: camera {} ({}) {w}x{h} at {lo}-{hi} fps", camera.id, camera.role.name());
        }
        self.camera = Some(camera);
        let _ = io::Write::flush(&mut io::stderr());
        Ok(())
    }

    /// Negotiated still output stream dimensions for the active stream (`None` when preview-only).
    pub fn still_size(&self) -> Option<(i32, i32)> {
        self.running.then(|| self.backend.still_size()).flatten()
    }

    /// Requests a still capture on the active stream's dedicated still output (`tag` identifies completion).
    pub fn request_still(&mut self, bias_milli: i32, tag: u32) -> Result<(), i32> {
        if !self.running {
            return Err(libc::EAGAIN);
        }
        self.backend.request_still(bias_milli, tag)
    }

    /// Closes the camera (`cam_core_stop`); harmless when none runs.
    pub fn stop(&mut self) {
        if !self.running {
            return;
        }
        self.backend.stop(); // returns when no frame callback runs any more
        self.stream.lock().running = false;
        self.running = false;
        self.controls = ControlState::default();
    }

    /// End capture before clearing the torch: an OFF via capture metadata only queues a change
    /// for the next request, which cannot reach the HAL when we stop capture immediately afterwards.
    pub fn shutdown(&mut self) -> Result<(), i32> {
        self.stop();
        self.set_torch(0, 0)
    }

    /// Sets the rear camera torch / flashlight level (`0` = off, `1..=1000` = brightness in milli-units).
    /// `role == 0` selects the default rear camera with flash (wide first, else any back camera).
    pub fn set_torch(&mut self, role: u32, level_milli: u32) -> Result<(), i32> {
        let level = level_milli.min(1000);
        let idx = if level == 0 {
            self.torch_camera
                .or_else(|| (role != 0).then(|| self.by_role(role)).flatten())
                .or_else(|| self.default_torch_camera())
        } else {
            (role != 0).then(|| self.by_role(role)).flatten().or_else(|| self.default_torch_camera())
        };
        let Some(index) = idx else {
            return if level == 0 { Ok(()) } else { Err(libc::ENODEV) };
        };
        let camera = self.cameras[index].clone();
        self.backend.set_torch(&camera, level)?;
        self.torch_level = level;
        self.torch_camera = if level > 0 { Some(index) } else { None };
        Ok(())
    }

    pub(crate) fn default_torch_camera(&self) -> Option<usize> {
        self.cameras
            .iter()
            .position(|c| c.role == Role::Wide && c.flash_available)
            .or_else(|| self.cameras.iter().position(|c| c.role == Role::Wide))
            .or_else(|| self.cameras.iter().position(|c| c.facing == OC_FACING_BACK && c.flash_available))
            .or_else(|| self.cameras.iter().position(|c| c.facing == OC_FACING_BACK))
    }

    pub fn torch_level(&self) -> u32 {
        self.torch_level
    }

    /// Applies a live capture control override (AF, AE, exposure bias, ISO, duration, zoom, flash).
    pub fn set_control(&mut self, control: CameraControl) -> Result<(), i32> {
        self.controls.apply(control);
        self.backend.set_control(control)
    }

    pub fn controls(&self) -> ControlState {
        self.controls
    }

    pub fn running(&self) -> bool {
        self.running
    }

    /// The running (or last) stream's camera.
    pub fn camera(&self) -> Option<&CamInfo> {
        self.camera.as_ref()
    }

    pub fn width(&self) -> i32 {
        self.width
    }

    pub fn height(&self) -> i32 {
        self.height
    }

    pub fn fps(&self) -> i32 {
        self.fps
    }

    pub fn stats(&self) -> StreamStats {
        let s = self.stream.lock();
        StreamStats { sequence: s.sequence, frames: s.frames, first_ns: s.first_ns, last_ns: s.last_ns }
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.stop();
        if self.torch_level > 0 {
            let _ = self.set_torch(0, 0);
        }
    }
}

/// The errno of an io::Error (EIO when it has none).
pub fn errno_of(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

// ---- the test back end -------------------------------------------------------------------------------------------
/// Eight bars (white, yellow, cyan, green, magenta, red, blue, black) in Y, Cb, Cr.
const BARS: [[u8; 3]; 8] = [
    [235, 128, 128],
    [210, 16, 146],
    [170, 166, 16],
    [145, 54, 34],
    [106, 202, 222],
    [81, 90, 240],
    [41, 240, 110],
    [16, 128, 128],
];

/// The test back end's picture of frame `n` (`cam_test_picture`): colour bars with a white bar of 8 pixels that
/// moves 8 pixels a frame, planar: `y` width x height, `cb` and `cr` (width/2) x (height/2).
pub fn test_picture(y: &mut [u8], cb: &mut [u8], cr: &mut [u8], width: usize, height: usize, n: u64) {
    let marker = (n * 8 % width as u64) as usize;
    for row in 0..height {
        for x in 0..width {
            let bar = &BARS[x * 8 / width];
            let mark = x >= marker && x < marker + 8;
            y[row * width + x] = if mark { 255 } else { bar[0] };
            if row & 1 == 0 && x & 1 == 0 {
                let at = (row / 2) * (width / 2) + x / 2;
                cb[at] = if mark { 128 } else { bar[1] };
                cr[at] = if mark { 128 } else { bar[2] };
            }
        }
    }
}

/// Five made-up cameras with the S24 Ultra's lenses; the picture is [`test_picture`], so a reader can tell frames
/// apart and check their order.
#[derive(Default)]
pub struct TestBackend {
    run: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    torch_level: u32,
    controls: ControlState,
    still_wanted: Option<(i32, i32)>,
    still_active: Option<(i32, i32)>,
    pending_stills: Arc<Mutex<std::collections::VecDeque<(i32, u32)>>>,
}

impl Backend for TestBackend {
    fn name(&self) -> &'static str {
        "test"
    }

    fn list(&mut self, max: usize) -> Result<Vec<CamInfo>, i32> {
        // id, facing, focal length, sensor size, orientation
        const LENSES: [(&str, i32, f32, f32, f32, i32); 5] = [
            ("0", OC_FACING_BACK, 6.3, 9.83, 7.37, 90),
            ("1", OC_FACING_FRONT, 3.3, 4.5, 3.4, 270),
            ("2", OC_FACING_BACK, 2.2, 5.9, 4.4, 90),
            ("3", OC_FACING_BACK, 7.9, 4.1, 3.1, 90),
            ("4", OC_FACING_BACK, 18.6, 5.8, 4.35, 90),
        ];
        let sizes = vec![(4000, 3000), (1920, 1080), (1440, 1080), (1280, 720), (640, 480), (320, 240)];
        Ok(LENSES
            .iter()
            .take(max)
            .map(|&(id, facing, focal_mm, physical_w, physical_h, orientation)| {
                let mut c = CamInfo {
                    facing,
                    orientation,
                    orientation_known: true,
                    flash_available: facing == OC_FACING_BACK,
                    flash_max_level: if facing == OC_FACING_BACK { 5 } else { 0 },
                    flash_default_level: if facing == OC_FACING_BACK { 3 } else { 0 },
                    focal_mm,
                    physical_w,
                    physical_h,
                    pixel_w: 4000,
                    pixel_h: 3000,
                    active_array: [0, 0, 4000, 3000],
                    ae_comp_range: [-20, 20],
                    ae_comp_step: (1, 10),
                    ae_lock_available: true,
                    max_ae_regions: 1,
                    max_af_regions: 1,
                    af_modes: vec![0, 1, 2, 3, 4],
                    min_focus_distance: Some(10.0),
                    zoom_range: Some((0.6, 100.0)),
                    iso_range: Some((50, 3200)),
                    exposure_time_range: Some((100_000, 30_000_000_000)),
                    sizes: sizes.clone(),
                    fps: vec![(15, 30), (30, 30), (60, 60)],
                    ..CamInfo::named(id, "")
                };
                c.finish();
                c
            })
            .collect())
    }

    fn start(
        &mut self,
        _camera: &CamInfo,
        width: i32,
        height: i32,
        _fps_lo: i32,
        fps_hi: i32,
        sink: Arc<dyn FrameSink>,
    ) -> Result<(), i32> {
        let (width, height) = (width as usize, height as usize);
        let fps = if fps_hi > 0 { fps_hi as u64 } else { 30 };
        let still_dims = self.still_wanted.map(|(w, h)| (w as usize, h as usize));
        self.still_active = self.still_wanted;
        self.pending_stills.lock().unwrap_or_else(PoisonError::into_inner).clear();
        self.run.store(true, Ordering::Release);
        let run = Arc::clone(&self.run);
        let pending_stills = Arc::clone(&self.pending_stills);
        let thread = std::thread::Builder::new().name("camera-test".into()).spawn(move || {
            let luma = width * height;
            let mut planes = vec![0u8; luma * 3 / 2];
            let mut still_planes = still_dims.map(|(sw, sh)| vec![0u8; sw * sh * 3 / 2]);
            let mut next = monotonic_ns();
            let mut n = 0u64;
            while run.load(Ordering::Acquire) {
                let (y, chroma) = planes.split_at_mut(luma);
                let (cb, cr) = chroma.split_at_mut(luma / 4);
                test_picture(y, cb, cr, width, height, n);
                let picture = Yuv {
                    y: &planes[..luma],
                    cb: &planes[luma..luma + luma / 4],
                    cr: &planes[luma + luma / 4..],
                    y_stride: width,
                    c_stride: width / 2,
                    c_step: 1,
                    width,
                    height,
                };
                sink.frame(&picture, next);
                if let (Some((sw, sh)), Some(sbuf)) = (still_dims, still_planes.as_mut()) {
                    let req = pending_stills.lock().unwrap_or_else(PoisonError::into_inner).pop_front();
                    if let Some((bias_milli, tag)) = req {
                        let sluma = sw * sh;
                        let (sy, schroma) = sbuf.split_at_mut(sluma);
                        let (scb, scr) = schroma.split_at_mut(sluma / 4);
                        test_picture(sy, scb, scr, sw, sh, n.wrapping_add(u64::from(tag)));
                        let spicture = Yuv {
                            y: &sbuf[..sluma],
                            cb: &sbuf[sluma..sluma + sluma / 4],
                            cr: &sbuf[sluma + sluma / 4..],
                            y_stride: sw,
                            c_stride: sw / 2,
                            c_step: 1,
                            width: sw,
                            height: sh,
                        };
                        sink.still(&spicture, next, bias_milli, tag);
                    }
                }
                next += 1_000_000_000 / fps;
                sleep_until(next);
                n += 1;
            }
        });
        match thread {
            Ok(t) => {
                self.thread = Some(t);
                Ok(())
            }
            Err(_) => {
                self.still_active = None;
                self.run.store(false, Ordering::Release);
                Err(libc::EAGAIN)
            }
        }
    }

    fn stop(&mut self) {
        self.run.store(false, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.still_active = None;
        self.pending_stills.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }

    fn set_still(&mut self, size: Option<(i32, i32)>) {
        self.still_wanted = size;
    }

    fn still_size(&self) -> Option<(i32, i32)> {
        self.still_active
    }

    fn request_still(&mut self, bias_milli: i32, tag: u32) -> Result<(), i32> {
        if self.still_active.is_none() {
            return Err(libc::ENOSYS);
        }
        self.pending_stills.lock().unwrap_or_else(PoisonError::into_inner).push_back((bias_milli, tag));
        Ok(())
    }

    fn set_torch(&mut self, _camera: &CamInfo, level_milli: u32) -> Result<(), i32> {
        self.torch_level = level_milli.min(1000);
        Ok(())
    }

    fn set_control(&mut self, control: CameraControl) -> Result<(), i32> {
        self.controls.apply(control);
        Ok(())
    }
}

/// True when the picture is the test back end's for some frame number (its bar moves 8 pixels a frame): what
/// the tests check a frame with.
pub fn is_test_picture(f: &OcFrame, nv12: &[u8]) -> bool {
    let (w, h) = (f.width as usize, f.height as usize);
    let luma = w * h;
    let Some(marker) = nv12[..w].iter().position(|&v| v == 255) else { return false };
    if marker % 8 != 0 || f.bytes as usize != luma * 3 / 2 {
        return false;
    }
    let mut want = vec![0u8; luma * 3 / 2];
    let (y, chroma) = want.split_at_mut(luma);
    let (cb, cr) = chroma.split_at_mut(luma / 4);
    test_picture(y, cb, cr, w, h, marker as u64 / 8);
    nv12[..luma] == *y && (0..luma / 4).all(|i| nv12[luma + 2 * i] == cb[i] && nv12[luma + 2 * i + 1] == cr[i])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::RingReader;
    use std::sync::atomic::AtomicU64;

    fn nap(ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }

    #[test]
    fn shutdown_closes_capture_before_turning_the_torch_off() {
        struct CaptureTorch {
            running: bool,
        }
        impl Backend for CaptureTorch {
            fn name(&self) -> &'static str {
                "capture-torch"
            }
            fn list(&mut self, max: usize) -> Result<Vec<CamInfo>, i32> {
                TestBackend::default().list(max)
            }
            fn start(&mut self, _: &CamInfo, _: i32, _: i32, _: i32, _: i32, _: Arc<dyn FrameSink>) -> Result<(), i32> {
                self.running = true;
                Ok(())
            }
            fn stop(&mut self) {
                self.running = false;
            }
            fn set_torch(&mut self, _: &CamInfo, level: u32) -> Result<(), i32> {
                if self.running && level == 0 {
                    // The capture request path cannot guarantee an OFF before shutdown.
                    return Err(libc::EBUSY);
                }
                Ok(())
            }
        }

        let mut core = Core::with_backend(Box::new(CaptureTorch { running: false }), None, None).unwrap();
        core.list().unwrap();
        core.start(core.find("wide").unwrap(), 640, 480, 30).unwrap();
        core.set_torch(0, 1000).unwrap();
        assert_eq!(core.set_torch(0, 0), Err(libc::EBUSY));
        assert_eq!(core.shutdown(), Ok(()));
        assert_eq!(core.torch_level, 0);
    }

    #[test]
    fn unsupported_preview_mode_retries_one_smaller_same_lens_mode() {
        type Attempt = (String, i32, i32, i32, i32);
        struct Refusing {
            attempts: Arc<Mutex<Vec<Attempt>>>,
            first: i32,
            second: Result<(), i32>,
        }
        impl Backend for Refusing {
            fn name(&self) -> &'static str {
                "refusing"
            }
            fn list(&mut self, max: usize) -> Result<Vec<CamInfo>, i32> {
                TestBackend::default().list(max)
            }
            fn start(
                &mut self,
                c: &CamInfo,
                w: i32,
                h: i32,
                lo: i32,
                hi: i32,
                _: Arc<dyn FrameSink>,
            ) -> Result<(), i32> {
                let mut attempts = self.attempts.lock().unwrap();
                attempts.push((c.id.clone(), w, h, lo, hi));
                if attempts.len() == 1 {
                    Err(self.first)
                } else {
                    self.second
                }
            }
            fn stop(&mut self) {}
        }

        for (first, second, second_attempt, expected) in [
            (libc::EOPNOTSUPP, Ok(()), true, Ok(())),
            (libc::EOPNOTSUPP, Err(libc::EIO), true, Err(libc::EIO)),
            (libc::EACCES, Ok(()), false, Err(libc::EACCES)),
            (libc::EBUSY, Ok(()), false, Err(libc::EBUSY)),
        ] {
            let attempts = Arc::new(Mutex::new(Vec::new()));
            let backend = Refusing { attempts: Arc::clone(&attempts), first, second };
            let mut core = Core::with_backend(Box::new(backend), None, None).unwrap();
            core.list().unwrap();
            assert_eq!(core.start(core.find("front").unwrap(), 1920, 1080, 30), expected);
            let original = ("1".into(), 1920, 1080, 30, 30);
            let fallback = ("1".into(), 1280, 720, 30, 30);
            assert_eq!(
                *attempts.lock().unwrap(),
                if second_attempt { vec![original, fallback] } else { vec![original] }
            );
            assert_eq!(core.running(), expected.is_ok());
            assert_eq!((core.width(), core.height()), if expected.is_ok() { (1280, 720) } else { (0, 0) });
        }
    }

    #[test]
    fn core_with_the_test_backend() {
        let notes = Arc::new(AtomicU64::new(0));
        let n = Arc::clone(&notes);
        assert_eq!(Core::new(Some("nonsense"), None, None).err(), Some(libc::EINVAL));
        let mut core = Core::new(Some("test"), Some(Box::new(move |s| n.store(s, Ordering::Release))), None).unwrap();
        assert_eq!(core.list(), Ok(5));
        assert_eq!(core.find("wide"), Some(0));
        assert_eq!(core.find("front"), Some(1));
        assert_eq!(core.find("ultrawide"), Some(2));
        assert_eq!(core.find("tele3"), Some(3));
        assert_eq!(core.find("tele5"), Some(4));
        assert_eq!(core.find("id:2"), Some(2));
        assert_eq!(core.find("3"), Some(3));
        assert!(core.find("9").is_none() && core.find("id:x").is_none() && core.find("").is_none());
        let reader = RingReader::attach(core.ring_fd().unwrap()).unwrap();
        assert!(core.start(core.find("wide").unwrap(), 1280, 720, 60).is_ok());
        assert!(core.width() == 1280 && core.height() == 720 && core.fps() == 60);
        let mut picture = vec![0u8; OC_FRAME_BYTES_MAX as usize];
        let (mut f, mut before) = (OcFrame::default(), OcFrame::default());
        let mut last = 0;
        let (mut got, mut in_order, mut pictures) = (0, 0, 0);
        for _ in 0..3000 {
            if got == 12 {
                break;
            }
            if reader.read(&mut last, &mut f, &mut picture).is_err() {
                nap(1);
                continue;
            }
            got += 1;
            if f.sequence > before.sequence && f.timestamp_ns > before.timestamp_ns {
                in_order += 1;
            }
            if f.width == 1280
                && f.height == 720
                && f.stride == 1280
                && f.format == OC_FMT_NV12
                && f.role == Role::Wide as u32
                && f.orientation == 90
                && f.fps == 60
                && is_test_picture(&f, &picture)
            {
                pictures += 1;
            }
            before = f;
        }
        assert_eq!((got, in_order, pictures), (12, 12, 12));
        // 60 frames a second by the frames' own times.
        let st = core.stats();
        assert!(st.frames >= 12 && st.last_ns > st.first_ns);
        let fps = (st.frames - 1) as f64 * 1e9 / (st.last_ns - st.first_ns) as f64;
        assert!(fps > 59.0 && fps < 61.0, "{fps}");
        core.stop();
        let stopped = core.stats().sequence;
        nap(60);
        assert_eq!(core.stats().sequence, stopped);
        assert_eq!(notes.load(Ordering::Acquire), stopped);
        // Another camera, a size it does not have: the nearest; the numbering goes on. What the ring holds from
        // before the start is passed over, as xnuhost's end does.
        last = reader.newest();
        assert!(core.start(core.find("front").unwrap(), 1000, 750, 30).is_ok());
        assert!(core.width() == 640 && core.height() == 480 && core.fps() == 30);
        for _ in 0..3000 {
            if reader.read(&mut last, &mut f, &mut picture).is_ok() {
                break;
            }
            nap(1);
        }
        assert!(f.sequence > stopped && f.width == 640 && f.height == 480);
        assert!(f.role == Role::Front as u32 && f.orientation == 270 && is_test_picture(&f, &picture));
        core.stop();
        core.stop(); // twice is harmless
        assert_eq!(core.torch_level(), 0);
        assert_eq!(core.set_torch(0, 750), Ok(()));
        assert_eq!(core.torch_level(), 750);
        assert_eq!(core.set_torch(Role::Wide as u32, 1500), Ok(()));
        assert_eq!(core.torch_level(), 1000);
        assert_eq!(core.set_torch(0, 0), Ok(()));
        assert_eq!(core.torch_level(), 0);
    }

    #[test]
    fn fallback_uses_its_own_physical_id_geometry_and_still_size_after_switch() {
        #[derive(Default)]
        struct Inventory {
            secondary: bool,
            opened: Arc<Mutex<Vec<(String, String)>>>,
            still: Option<(i32, i32)>,
        }
        impl Backend for Inventory {
            fn name(&self) -> &'static str {
                if self.secondary {
                    "secondary"
                } else {
                    "primary"
                }
            }
            fn list(&mut self, max: usize) -> Result<Vec<CamInfo>, i32> {
                let mut cameras = TestBackend::default().list(max)?;
                if self.secondary {
                    cameras.retain(|c| c.id != "4");
                    let tele = cameras.iter_mut().find(|c| c.id == "3").unwrap();
                    tele.id = "6".into();
                    tele.parent = "0".into();
                    tele.sizes = vec![(4080, 3060), (1440, 1080), (1280, 720)];
                    tele.fps = vec![(24, 24)];
                    tele.orientation = 270;
                }
                Ok(cameras)
            }
            fn start(&mut self, c: &CamInfo, _: i32, _: i32, _: i32, _: i32, _: Arc<dyn FrameSink>) -> Result<(), i32> {
                if !self.secondary {
                    return Err(libc::EACCES);
                }
                self.opened.lock().unwrap().push((c.id.clone(), c.parent.clone()));
                Ok(())
            }
            fn stop(&mut self) {}
            fn set_still(&mut self, size: Option<(i32, i32)>) {
                self.still = size;
            }
            fn still_size(&self) -> Option<(i32, i32)> {
                self.still
            }
        }
        let secondary = Inventory { secondary: true, ..Inventory::default() };
        let opened = Arc::clone(&secondary.opened);
        let fb = FallbackBackend::new(Box::new(Inventory::default()), Box::new(secondary));
        let mut core = Core::with_backend(Box::new(fb), None, None).unwrap();
        core.list().unwrap();
        let (wide, tele3, tele5) =
            (core.find("wide").unwrap(), core.find("tele3").unwrap(), core.find("tele5").unwrap());
        core.start(wide, 1920, 1080, 30).unwrap();
        core.start_with_still(tele3, 1920, 1080, 30, Some((4096, 3072))).unwrap();
        assert_eq!(opened.lock().unwrap().as_slice(), &[("0".into(), "".into()), ("6".into(), "0".into())]);
        assert_eq!(core.camera().unwrap().id, "6");
        assert_eq!((core.width(), core.height(), core.fps()), (1280, 720, 24));
        assert_eq!(core.stream.lock().orientation, 270);
        assert_eq!(core.still_size(), Some((4080, 3060)));
        // An unavailable lens must never resolve to a different rear sensor and report tele5.
        assert_eq!(core.start(tele5, 1920, 1080, 30), Err(libc::EACCES));
        assert_eq!(opened.lock().unwrap().len(), 2);
    }

    #[test]
    fn fallback_backend_handles_hal_or_ndk_unavailability() {
        struct StubBackend {
            name: &'static str,
            list_res: Result<usize, i32>,
            start_err: Option<i32>,
            started: Arc<AtomicBool>,
        }
        impl Backend for StubBackend {
            fn name(&self) -> &'static str {
                self.name
            }
            fn list(&mut self, max: usize) -> Result<Vec<CamInfo>, i32> {
                match self.list_res {
                    Ok(0) => Ok(Vec::new()),
                    Ok(n) => Ok(TestBackend::default().list(max.min(n)).unwrap()),
                    Err(e) => Err(e),
                }
            }
            fn start(&mut self, _: &CamInfo, _: i32, _: i32, _: i32, _: i32, _: Arc<dyn FrameSink>) -> Result<(), i32> {
                if let Some(e) = self.start_err {
                    return Err(e);
                }
                self.started.store(true, Ordering::Release);
                Ok(())
            }
            fn stop(&mut self) {
                self.started.store(false, Ordering::Release);
            }
        }

        // Case 1: Primary HAL returns ENOENT (e.g. HIDL-only device without AIDL ICameraProvider) -> NDK fallback.
        let p_started = Arc::new(AtomicBool::new(false));
        let s_started = Arc::new(AtomicBool::new(false));
        let fb = FallbackBackend::new(
            Box::new(StubBackend { name: "hal", list_res: Err(libc::ENOENT), start_err: None, started: p_started }),
            Box::new(StubBackend { name: "ndk", list_res: Ok(2), start_err: None, started: Arc::clone(&s_started) }),
        );
        let mut core = Core::with_backend(Box::new(fb), None, None).unwrap();
        assert_eq!(core.list(), Ok(2));
        assert_eq!(core.backend_name(), "ndk");
        assert_eq!(core.start(core.find("wide").unwrap(), 1280, 720, 30), Ok(()));
        assert!(s_started.load(Ordering::Acquire));
        core.stop();
        assert!(!s_started.load(Ordering::Acquire));

        // Case 2: Primary NDK lists cameras but start() returns EACCES (permission denied) -> HAL fallback.
        let p_started = Arc::new(AtomicBool::new(false));
        let s_started = Arc::new(AtomicBool::new(false));
        let fb = FallbackBackend::new(
            Box::new(StubBackend { name: "ndk", list_res: Ok(2), start_err: Some(libc::EACCES), started: p_started }),
            Box::new(StubBackend { name: "hal", list_res: Ok(2), start_err: None, started: Arc::clone(&s_started) }),
        );
        let mut core = Core::with_backend(Box::new(fb), None, None).unwrap();
        assert_eq!(core.list(), Ok(2));
        assert_eq!(core.backend_name(), "ndk");
        assert_eq!(core.start(core.find("front").unwrap(), 1280, 720, 30), Ok(()));
        assert_eq!(core.backend_name(), "hal");
        assert!(s_started.load(Ordering::Acquire));
        core.stop();

        // The secondary lists a wide and front only. A shared facing is no proof of a telephoto.
        let s_started = Arc::new(AtomicBool::new(false));
        let fb = FallbackBackend::new(
            Box::new(StubBackend {
                name: "ndk",
                list_res: Ok(5),
                start_err: Some(libc::EACCES),
                started: Arc::new(AtomicBool::new(false)),
            }),
            Box::new(StubBackend { name: "hal", list_res: Ok(2), start_err: None, started: Arc::clone(&s_started) }),
        );
        let mut core = Core::with_backend(Box::new(fb), None, None).unwrap();
        assert_eq!(core.list(), Ok(5));
        assert_eq!(core.start(core.find("tele5").unwrap(), 1920, 1080, 30), Err(libc::EACCES));
        assert!(!s_started.load(Ordering::Acquire));

        // A failed fallback must not take over future opens from the primary.
        let fb = FallbackBackend::new(
            Box::new(StubBackend {
                name: "ndk",
                list_res: Ok(2),
                start_err: Some(libc::EACCES),
                started: Arc::new(AtomicBool::new(false)),
            }),
            Box::new(StubBackend {
                name: "hal",
                list_res: Ok(2),
                start_err: Some(libc::EIO),
                started: Arc::new(AtomicBool::new(false)),
            }),
        );
        let mut core = Core::with_backend(Box::new(fb), None, None).unwrap();
        core.list().unwrap();
        assert_eq!(core.start(core.find("wide").unwrap(), 1920, 1080, 30), Err(libc::EIO));
        let front = core.find("front").unwrap();
        let selected = core.backend.select_for_start(&core.cameras[front], None).unwrap();
        assert_eq!(selected.role, Role::Front);
        assert_eq!(core.backend_name(), "ndk");

        // Case 3: Primary start() returns EOPNOTSUPP -> must NOT switch backends (stays on primary for mode retry).
        let p_started = Arc::new(AtomicBool::new(false));
        let s_started = Arc::new(AtomicBool::new(false));
        let fb = FallbackBackend::new(
            Box::new(StubBackend {
                name: "hal",
                list_res: Ok(2),
                start_err: Some(libc::EOPNOTSUPP),
                started: p_started,
            }),
            Box::new(StubBackend { name: "ndk", list_res: Ok(2), start_err: None, started: Arc::clone(&s_started) }),
        );
        let mut core = Core::with_backend(Box::new(fb), None, None).unwrap();
        assert_eq!(core.list(), Ok(2));
        assert_eq!(core.start(core.find("wide").unwrap(), 1280, 720, 30), Err(libc::EOPNOTSUPP));
        assert_eq!(core.backend_name(), "hal");
        assert!(!s_started.load(Ordering::Acquire));

        // Case 4: Gate disabled (e.g. takeover mode with cameraserver stopped): HAL failure on list() or start()
        // must NEVER touch the secondary NDK backend (avoids multi-second cameraserver hangs).
        let sec_touched = Arc::new(AtomicBool::new(false));
        struct PanicIfUsed {
            touched: Arc<AtomicBool>,
        }
        impl Backend for PanicIfUsed {
            fn name(&self) -> &'static str {
                "ndk"
            }
            fn list(&mut self, _: usize) -> Result<Vec<CamInfo>, i32> {
                self.touched.store(true, Ordering::Release);
                Err(libc::EIO)
            }
            fn start(&mut self, _: &CamInfo, _: i32, _: i32, _: i32, _: i32, _: Arc<dyn FrameSink>) -> Result<(), i32> {
                self.touched.store(true, Ordering::Release);
                Err(libc::EIO)
            }
            fn stop(&mut self) {}
        }
        // 4a: HAL unavailable on list() with cameraserver stopped -> skips NDK.
        let fb = FallbackBackend::with_gate(
            Box::new(StubBackend {
                name: "hal",
                list_res: Err(libc::ENOENT),
                start_err: None,
                started: Arc::new(AtomicBool::new(false)),
            }),
            Box::new(PanicIfUsed { touched: Arc::clone(&sec_touched) }),
            Box::new(|| false),
        );
        let mut core = Core::with_backend(Box::new(fb), None, None).unwrap();
        assert_eq!(core.list(), Err(libc::ENOENT));
        assert!(!sec_touched.load(Ordering::Acquire));

        // 4b: HAL enumerated cameras, start() fails with EIO or EACCES while cameraserver stopped -> skips NDK.
        for err in [libc::EIO, libc::EBUSY, libc::EACCES, libc::ENODEV] {
            let fb = FallbackBackend::with_gate(
                Box::new(StubBackend {
                    name: "hal",
                    list_res: Ok(2),
                    start_err: Some(err),
                    started: Arc::new(AtomicBool::new(false)),
                }),
                Box::new(PanicIfUsed { touched: Arc::clone(&sec_touched) }),
                Box::new(|| false),
            );
            let mut core = Core::with_backend(Box::new(fb), None, None).unwrap();
            assert_eq!(core.list(), Ok(2));
            assert_eq!(core.start(core.find("wide").unwrap(), 1280, 720, 30), Err(err));
            assert_eq!(core.backend_name(), "hal");
            assert!(!sec_touched.load(Ordering::Acquire));
        }

        // Case 5: process_cmdline_matches detects both bare and full-path argv[0].
        assert!(process_cmdline_matches(b"system_server\0", b"system_server"));
        assert!(process_cmdline_matches(b"/system/bin/cameraserver\0--foo\0", b"cameraserver"));
        assert!(process_cmdline_matches(b"cameraserver\0", b"cameraserver"));
        assert!(!process_cmdline_matches(b"/system/bin/cameraserver2\0", b"cameraserver"));
        assert!(!process_cmdline_matches(b"", b"cameraserver"));
    }
}
