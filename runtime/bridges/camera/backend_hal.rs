// SPDX-License-Identifier: MIT
//! The provider-HAL back end (backend_hal.c): android.hardware.camera.provider.ICameraProvider/internal/0 (AIDL, over
//! /dev/binder) called the way cameraserver calls it, the way a GSI's framework reaches Samsung's vendor half. It does
//! not go through cameraserver, so nothing of system_server is needed: this is the route for a session (README.md,
//! "Which route").
//!
//! libbinder_ndk carries the transactions (its C API); the parcels are written by hand here to the AIDL definitions
//! of hardware/interfaces/camera/{provider,device}/aidl (android15-release, interface versions 1 to 3; a later field
//! is behind each parcelable's size and is skipped). Layout rules of the NDK AIDL back end: a parcelable is int32 1
//! (not null), int32 size (counting itself), the fields; a union is int32 1, int32 tag, the value; an array is int32
//! count, the elements; a method is transaction FIRST_CALL_TRANSACTION + its place in the interface.
//!
//! One stream: YCbCr_420_888 at the asked size into gralloc buffers of our own (AHardwareBuffer), a request per free
//! buffer, the picture read with AHardwareBuffer_lockPlanes when the HAL returns it.
//!
//! The parcels' layouts are functions over a [`Parcel`] (AParcel on Android, `tests::Fake` on a host, where they are
//! tested); the binder calls and the buffers are Android's only (`ffi`).

#[cfg(any(target_os = "android", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallFailure {
    Transport,
    Service { exception: i32, status: i32 },
}

#[cfg(any(target_os = "android", test))]
pub(crate) fn preview_configuration_refused(failure: CallFailure) -> bool {
    // AIDL EX_SERVICE_SPECIFIC with camera.common.Status ILLEGAL_ARGUMENT
    // or OPERATION_NOT_SUPPORTED. Transport, permission and busy errors
    // must not be turned into a mode retry.
    matches!(failure, CallFailure::Service { exception: -8, status: 1 | 4 })
}

/// Whether a failed `configureStreams` / `configureStreamsV2` attempt should advance to the next
/// compatibility configuration (e.g. `configureStreamsV2` -> `configureStreams`, `DATASPACE_UNKNOWN` ->
/// `DATASPACE_JFIF`, or preview `sessionParams` -> empty `sessionParams`). Never retries `CAMERA_IN_USE (2)`,
/// `MAX_CAMERAS_IN_USE (3)`, `CAMERA_DISCONNECTED (5)`, or transport failures on v1 `configureStreams`.
#[cfg(any(target_os = "android", test))]
pub(crate) fn configure_attempt_retryable(failure: CallFailure, use_v2: bool) -> bool {
    match failure {
        CallFailure::Transport => use_v2,
        CallFailure::Service { exception: -8, status: 1 | 4 | 6 } => true,
        CallFailure::Service { .. } => false,
    }
}

pub const PROVIDER: &str = "android.hardware.camera.provider.ICameraProvider";
pub const PROVIDER_CALLBACK: &str = "android.hardware.camera.provider.ICameraProviderCallback";
pub const DEVICE: &str = "android.hardware.camera.device.ICameraDevice";
pub const SESSION: &str = "android.hardware.camera.device.ICameraDeviceSession";
pub const CALLBACK: &str = "android.hardware.camera.device.ICameraDeviceCallback";
/// The AIDL hash of android.hardware.camera.provider version 3 (aidl_api/.../3/.hash).
pub const PROVIDER_V3_HASH: &str = "261437c3d7d6ad09d5560eee5196a28c0b27106e";
/// The AIDL hash of android.hardware.camera.device version 3 (aidl_api/.../3/.hash).
pub const DEVICE_V3_HASH: &str = "ac7c7f74993871015f73daff1ea0c7f4d4f85ca7";

pub const PROVIDER_SET_CALLBACK: u32 = 0;
pub const PROVIDER_GET_ID_LIST: u32 = 2;
pub const PROVIDER_GET_DEVICE: u32 = 3;
pub const DEVICE_GET_CHARACTERISTICS: u32 = 0;
pub const DEVICE_GET_PHYSICAL_CHARACTERISTICS: u32 = 1;
pub const DEVICE_OPEN: u32 = 4;
/// `ICameraDevice::setTorchMode(boolean on)` (verified from S24U `camx.device-impl.so` vtable).
pub const DEVICE_SET_TORCH_MODE: u32 = 6;
/// `ICameraDevice::turnOnTorchWithStrengthLevel(int torchStrength)` (AIDL v1+/Android 13+).
pub const DEVICE_TURN_ON_TORCH_STRENGTH: u32 = 7;
/// `ICameraDevice::getTorchStrengthLevel() -> int`.
pub const DEVICE_GET_TORCH_STRENGTH: u32 = 8;
pub const SESSION_CLOSE: u32 = 0;
pub const SESSION_CONFIGURE_STREAMS: u32 = 1;
pub const SESSION_DEFAULT_SETTINGS: u32 = 2;
pub const SESSION_FLUSH: u32 = 3;
pub const SESSION_REQUEST_QUEUE: u32 = 4;
pub const SESSION_RESULT_QUEUE: u32 = 5;
pub const SESSION_PROCESS_REQUEST: u32 = 7;
/// `ICameraDeviceSession::configureStreamsV2(StreamConfiguration) -> ConfigureStreamsRet` (AIDL v3+).
pub const SESSION_CONFIGURE_STREAMS_V2: u32 = 11;
pub const CALLBACK_NOTIFY: u32 = 0;
pub const CALLBACK_RESULT: u32 = 1;
pub const CALLBACK_REQUEST_BUFFERS: u32 = 2;
pub const CALLBACK_RETURN_BUFFERS: u32 = 3;
/// What every AIDL interface answers.
pub const METHOD_INTERFACE_VERSION: u32 = 16_777_214;
pub const METHOD_INTERFACE_HASH: u32 = 16_777_213;
pub const FIRST_CALL_TRANSACTION: u32 = 1;
pub const FORMAT_YCBCR_420_888: i32 = 0x23;
pub const DATASPACE_UNKNOWN: i32 = 0;
pub const DATASPACE_JFIF: i32 = 0x08c2_0000;
/// `ANDROID_INFO_SUPPORTED_BUFFER_MANAGEMENT_VERSION_SESSION_CONFIGURABLE` (AIDL v2+/v3 `configureStreamsV2`).
pub const BUFFER_MANAGEMENT_SESSION_CONFIGURABLE: u8 = 1;
pub const MAX_BUFFERS: usize = 12;
/// Second output stream ID for optional still capture beside preview (PR #291).
pub const STILL_STREAM: i32 = 1;
/// Max gralloc buffers allocated for the optional still output stream.
pub const STILL_BUFFERS: usize = 2;
/// Max queued still capture asks before dropping the oldest unserved ask.
pub const STILL_ASKS_MAX: usize = 8;
const USAGE_CPU_READ_OFTEN: i64 = 3;
/// Android BufferUsage::CAMERA_OUTPUT / GRALLOC_USAGE_HW_CAMERA_WRITE (1 << 17).
pub const USAGE_CAMERA_OUTPUT: u64 = 1 << 17;

/// Resolves the AHardwareBuffer format from HalStream.overrideFormat (0 = no override -> YCbCr_420_888).
pub fn resolve_alloc_format(hal_format: i32) -> u32 {
    if hal_format > 0 {
        hal_format as u32
    } else {
        FORMAT_YCBCR_420_888 as u32
    }
}

/// Whether the active stream uses HAL buffer management (requestStreamBuffers): either the stream's
/// HalStream.enableHalBufferManager (AIDL v2+) or camera-wide HIDL_DEVICE_3_5.
pub fn resolve_hal_buffers(hal_stream_enabled: bool, camera_hidl_3_5: bool) -> bool {
    hal_stream_enabled || camera_hidl_3_5
}

/// `ICameraDevice::setTorchMode(boolean on)` parcel payload.
pub fn write_torch_mode(p: &mut impl Parcel, on: bool) {
    p.write_bool(on);
}

/// `ICameraDevice::turnOnTorchWithStrengthLevel(int32_t torchStrength)` parcel payload.
pub fn write_torch_strength(p: &mut impl Parcel, strength: i32) {
    p.write_i32(strength.max(1));
}

/// Scales a normalized torch level (`0..=1000` milli-units) into a Linux LED class `brightness` value
/// (`0` = off, `1..=max_brightness` = on).
pub fn sysfs_torch_brightness(level_milli: u32, max_brightness: u32) -> u32 {
    if level_milli == 0 || max_brightness == 0 {
        return 0;
    }
    let clamped = level_milli.min(1000);
    let scaled = ((u64::from(clamped) * u64::from(max_brightness) + 500) / 1000) as u32;
    scaled.clamp(1, max_brightness)
}

/// Linux LED class torch nodes (Qualcomm `pm8350c-flash-led` / S24 & S25 Ultra expose `led:torch_0` .. `led:torch_3`).
pub const SYSFS_TORCH_LEDS: [&str; 5] = [
    "/sys/class/leds/led:torch_0",
    "/sys/class/leds/led:torch_1",
    "/sys/class/leds/led:torch_2",
    "/sys/class/leds/led:torch_3",
    "/sys/class/leds/torch-light0",
];
/// Linux LED class torch switch nodes (Qualcomm flash LED drivers latch the torch enable via `led:switch_*`).
pub const SYSFS_TORCH_SWITCHES: [&str; 2] = ["/sys/class/leds/led:switch_0", "/sys/class/leds/led:switch_1"];
/// Samsung camera flash sysfs fallback (`0` = off, `1` = torch on).
pub const SYSFS_SAMSUNG_REAR_FLASH: &str = "/sys/class/camera/flash/rear_flash";

fn sysfs_path(root: &str, path: &str) -> String {
    if root.is_empty() || path.starts_with(root) {
        path.to_owned()
    } else {
        format!("{root}{path}")
    }
}

fn zero_if_nonzero(path: &str) -> bool {
    let nonzero = std::fs::read_to_string(path).ok().and_then(|s| s.trim().parse::<u32>().ok()).is_some_and(|v| v > 0);
    nonzero && std::fs::write(path, "0\n").is_ok()
}

/// Emergency sysfs torch-off sweep under `root` (pass `""` on device, temp dir in unit tests): writes `"0\n"` to
/// `active_path` (if any) and zeroes any non-zero brightness in [`SYSFS_TORCH_SWITCHES`] and
/// [`SYSFS_SAMSUNG_REAR_FLASH`], and in [`SYSFS_TORCH_LEDS`] only on a phone with no switch node. On a Qualcomm flash
/// driver the switch lights the LED and `led:torch_N/brightness` holds the torch current One UI's camera HAL set (10
/// with the torch off on an SM-S938B): zeroing it left One UI's flashlight dead until a restart (issue #121,
/// 2026-12-08). Returns `true` if at least one node was written.
pub fn force_sysfs_torch_off_at(root: &str, active_path: Option<&str>) -> bool {
    let has_switch =
        SYSFS_TORCH_SWITCHES.iter().any(|dir| std::path::Path::new(&format!("{root}{dir}/brightness")).is_file());
    let mut wrote = false;
    if let Some(p) = active_path {
        let full = sysfs_path(root, p);
        if std::fs::write(&full, "0\n").is_ok() {
            wrote = true;
        }
    }
    for dir in SYSFS_TORCH_LEDS {
        let brightness = format!("{root}{dir}/brightness");
        if !has_switch && zero_if_nonzero(&brightness) {
            wrote = true;
        }
    }
    for dir in SYSFS_TORCH_SWITCHES {
        let brightness = format!("{root}{dir}/brightness");
        if zero_if_nonzero(&brightness) {
            wrote = true;
        }
    }
    let rear_flash = format!("{root}{SYSFS_SAMSUNG_REAR_FLASH}");
    if zero_if_nonzero(&rear_flash) {
        wrote = true;
    }
    wrote
}

/// Clear the fallback node we actually enabled. A successful write to some other node, or an
/// AIDL success, cannot close this independent path. Keep the path after an error so a later
/// OFF or teardown can try again.
#[cfg(any(target_os = "android", test))]
pub(crate) fn clear_tracked_torch_at(root: &str, active_path: &mut Option<String>) -> std::io::Result<()> {
    if let Some(path) = active_path {
        std::fs::write(sysfs_path(root, path), "0\n")?;
        *active_path = None;
    }
    Ok(())
}

/// Emergency sysfs torch-off sweep on the live filesystem (used when AIDL `setTorchMode(off)` fails or on cleanup).
pub fn force_sysfs_torch_off(active_path: Option<&str>) -> bool {
    force_sysfs_torch_off_at("", active_path)
}

/// Best-effort sysfs torch fallback when AIDL/NDK torch control is unavailable. Returns the sysfs path written
/// (`Some(path)`) so callers can always restore it to `0` on turn-off or exit.
pub fn set_sysfs_torch(level_milli: u32, active_path: Option<&str>) -> Option<String> {
    set_sysfs_torch_at("", level_milli, active_path)
}

/// [`set_sysfs_torch`] under `root` (`""` on the device, a temp dir in unit tests). On a Qualcomm flash driver
/// (`led:switch_N` beside `led:torch_N`: S23, S24, S25, S26) `torch_N/brightness` only sets the current and the switch
/// lights the LED: before 2026-12-13 the fallback wrote the current alone, so the flashlight lit only on boots where
/// the HAL's `setTorchMode` answered (issue #248, Galaxy S25 "flashlight (some boots)"). The switch is then the path
/// returned, so turning off clears the switch and leaves the torch current One UI's HAL set (issue #121).
pub fn set_sysfs_torch_at(root: &str, level_milli: u32, active_path: Option<&str>) -> Option<String> {
    if level_milli == 0 {
        let _ = force_sysfs_torch_off_at(root, active_path);
        return None;
    }
    let switch = SYSFS_TORCH_SWITCHES
        .iter()
        .map(|dir| format!("{root}{dir}/brightness"))
        .find(|p| std::path::Path::new(p).is_file());
    for dir in SYSFS_TORCH_LEDS {
        let brightness = format!("{root}{dir}/brightness");
        let max_path = format!("{root}{dir}/max_brightness");
        let max = std::fs::read_to_string(&max_path)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&m| m > 0)
            .unwrap_or(100);
        let val = sysfs_torch_brightness(level_milli, max);
        if std::fs::write(&brightness, format!("{val}\n")).is_ok() {
            if let Some(switch) = switch {
                if std::fs::write(&switch, "1\n").is_ok() {
                    return Some(switch);
                }
                // Setting a current alone did not light the LED. Never report that node as
                // the active switch or a later OFF would zero One UI's current (#121).
                break;
            }
            return Some(brightness);
        }
    }
    let rear_flash = format!("{root}{SYSFS_SAMSUNG_REAR_FLASH}");
    if std::fs::write(&rear_flash, "1\n").is_ok() {
        return Some(rear_flash);
    }
    None
}

/// The parcel operations the layouts use (libbinder_ndk's AParcel_* of backend_hal.c). Reads give None on a failed
/// read; writes are not checked (as the C's).
pub trait Parcel {
    fn position(&mut self) -> i32;
    fn set_position(&mut self, at: i32) -> bool;
    fn write_i32(&mut self, v: i32);
    fn write_i64(&mut self, v: i64);
    fn write_bool(&mut self, v: bool);
    fn write_string(&mut self, s: &str);
    fn write_bytes(&mut self, b: &[u8]);
    fn write_i32_array(&mut self, a: &[i32]);
    fn write_fd(&mut self, fd: i32);
    fn read_i32(&mut self) -> Option<i32>;
    fn read_i64(&mut self) -> Option<i64>;
    fn read_bool(&mut self) -> Option<bool>;
    /// A string of at most 256 bytes; a null string is "".
    fn read_string(&mut self) -> Option<String>;
    fn read_bytes(&mut self) -> Option<Vec<u8>>;
    /// A file descriptor (ours to close), -1 for none.
    fn read_fd(&mut self) -> Option<i32>;
}

/// A gralloc buffer's handle as the HAL gets it (a NativeHandle: its descriptors and ints).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeHandle {
    pub fds: Vec<i32>,
    pub ints: Vec<i32>,
}

/// Starts a parcelable: int32 1, then its size, written by [`put_end`].
pub fn put_begin(p: &mut impl Parcel) -> i32 {
    p.write_i32(1);
    let start = p.position();
    p.write_i32(0);
    start
}

pub fn put_end(p: &mut impl Parcel, start: i32) {
    let end = p.position();
    p.set_position(start);
    p.write_i32(end - start);
    p.set_position(end);
}

/// Enters a parcelable: where it ends; None when it is null or broken.
pub fn get_begin(p: &mut impl Parcel) -> Option<i32> {
    if p.read_i32()? == 0 {
        return None;
    }
    let start = p.position();
    let size = p.read_i32()?;
    (4..=1 << 28).contains(&size).then_some(start + size)
}

pub fn skip_parcelable(p: &mut impl Parcel) -> bool {
    get_begin(p).is_some_and(|end| p.set_position(end))
}

/// CameraMetadata { byte[] metadata }.
pub fn put_metadata(p: &mut impl Parcel, data: &[u8]) {
    let s = put_begin(p);
    p.write_bytes(data);
    put_end(p, s);
}

pub fn get_metadata(p: &mut impl Parcel) -> Option<Vec<u8>> {
    let end = get_begin(p)?;
    let bytes = p.read_bytes()?;
    p.set_position(end).then_some(bytes)
}

/// NativeHandle { ParcelFileDescriptor[] fds, int[] ints }.
pub fn put_handle(p: &mut impl Parcel, h: Option<&NativeHandle>) {
    let s = put_begin(p);
    let empty = NativeHandle::default();
    let h = h.unwrap_or(&empty);
    p.write_i32(h.fds.len() as i32);
    for &fd in &h.fds {
        p.write_fd(fd);
    }
    p.write_i32_array(&h.ints);
    put_end(p, s);
}

/// StreamBuffer { streamId, bufferId, buffer, status OK, no acquire fence, no release fence }.
pub fn put_stream_buffer(p: &mut impl Parcel, stream: i32, id: i64, h: Option<&NativeHandle>) {
    let s = put_begin(p);
    p.write_i32(stream);
    p.write_i64(id);
    put_handle(p, h);
    p.write_i32(0); // BufferStatus.OK
    put_handle(p, None); // no acquire fence
    put_handle(p, None); // no release fence
    put_end(p, s);
}

/// Parameters for writing an AIDL `StreamConfiguration` for one YCbCr_420_888 preview output stream
/// and an optional second YCbCr_420_888 still output stream (`id = STILL_STREAM`).
#[derive(Clone, Copy, Debug)]
pub struct StreamConfigSpec<'a> {
    pub width: i32,
    pub height: i32,
    pub physical_camera_id: &'a str,
    pub dataspace: i32,
    pub session_params: &'a [u8],
    pub stream_config_counter: i32,
    pub still: Option<(i32, i32)>,
}

/// One stream-configuration attempt in [`configure_stream_plan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigureAttempt {
    pub use_v2: bool,
    pub dataspace: i32,
    pub use_session_params: bool,
}

/// Ordered `configureStreams*` attempts:
/// - On AIDL v3 with `SESSION_CONFIGURABLE`, tries `configureStreamsV2` first with `DATASPACE_UNKNOWN`
///   and preview `sessionParams`, then `DATASPACE_JFIF` / empty `sessionParams`, before falling back to
///   `configureStreams` v1.
/// - On AIDL v1/v2 or non-session-configurable cameras (including Galaxy S24 Ultra `session v2, session_cfg=0`
///   and S25 Ultra), starts with the phone-proven `(DATASPACE_JFIF, empty sessionParams)` configuration first
///   so Samsung's vendor HAL never receives an unexpected 3 KB preview template in `sessionParams`, then falls back
///   to `DATASPACE_UNKNOWN` / preview `sessionParams` if refused.
pub fn configure_stream_plan(
    session_version: i32,
    session_configurable: bool,
    has_session_params: bool,
) -> Vec<ConfigureAttempt> {
    let mut plan = Vec::with_capacity(6);
    let mut push_unique = |a: ConfigureAttempt| {
        if !plan.contains(&a) {
            plan.push(a);
        }
    };
    if session_version >= 3 && session_configurable {
        push_unique(ConfigureAttempt {
            use_v2: true,
            dataspace: DATASPACE_UNKNOWN,
            use_session_params: has_session_params,
        });
        push_unique(ConfigureAttempt {
            use_v2: true,
            dataspace: DATASPACE_JFIF,
            use_session_params: has_session_params,
        });
        push_unique(ConfigureAttempt { use_v2: true, dataspace: DATASPACE_UNKNOWN, use_session_params: false });
    }
    push_unique(ConfigureAttempt { use_v2: false, dataspace: DATASPACE_JFIF, use_session_params: false });
    push_unique(ConfigureAttempt {
        use_v2: false,
        dataspace: DATASPACE_UNKNOWN,
        use_session_params: has_session_params,
    });
    push_unique(ConfigureAttempt { use_v2: false, dataspace: DATASPACE_JFIF, use_session_params: has_session_params });
    plan
}

fn put_yuv_output_stream(
    p: &mut impl Parcel,
    id: i32,
    width: i32,
    height: i32,
    physical_camera_id: &str,
    dataspace: i32,
) {
    let stream = put_begin(p); //   Stream
    p.write_i32(id); //     id
    p.write_i32(0); //     streamType OUTPUT
    p.write_i32(width);
    p.write_i32(height);
    p.write_i32(FORMAT_YCBCR_420_888);
    p.write_i64(USAGE_CPU_READ_OFTEN); //     usage: the consumer's
    p.write_i32(dataspace);
    p.write_i32(0); //     rotation 0
    p.write_string(physical_camera_id); //     physicalCameraId
    p.write_i32(0); //     bufferSize
    p.write_i32(-1); //     groupId: none
    p.write_i32_array(&[0]); //     sensorPixelModesUsed: DEFAULT
    p.write_i64(1); //     dynamicRangeProfile STANDARD
    p.write_i64(0); //     useCase DEFAULT
    p.write_i32(-1); //     colorSpace: unspecified
    put_end(p, stream);
}

/// Writes an AIDL `StreamConfiguration` parcelable for one YCbCr_420_888 CPU-readable preview stream
/// and an optional second YCbCr_420_888 still stream (`STILL_STREAM`).
pub fn write_stream_configuration(p: &mut impl Parcel, spec: &StreamConfigSpec<'_>) {
    let config = put_begin(p); // StreamConfiguration
    p.write_i32(if spec.still.is_some() { 2 } else { 1 }); //   streams
    put_yuv_output_stream(p, 0, spec.width, spec.height, spec.physical_camera_id, spec.dataspace);
    if let Some((sw, sh)) = spec.still {
        put_yuv_output_stream(p, STILL_STREAM, sw, sh, spec.physical_camera_id, spec.dataspace);
    }
    p.write_i32(0); //   operationMode NORMAL_MODE
    put_metadata(p, spec.session_params); //   sessionParams
    p.write_i32(spec.stream_config_counter); //   streamConfigCounter
    p.write_bool(false); //   multiResolutionInputImage
    p.write_i64(0); //   logId
    put_end(p, config);
}

/// configureStreams' StreamConfiguration: one YCbCr_420_888 output stream of width x height that the CPU reads,
/// optionally targeting `physical_camera_id` (empty string for a standalone or logical camera stream).
pub fn write_configuration_for(p: &mut impl Parcel, width: i32, height: i32, physical_camera_id: &str) {
    write_stream_configuration(
        p,
        &StreamConfigSpec {
            width,
            height,
            physical_camera_id,
            dataspace: DATASPACE_JFIF,
            session_params: &[],
            stream_config_counter: 0,
            still: None,
        },
    );
}

/// configureStreams' StreamConfiguration: one YCbCr_420_888 output stream of width x height that the CPU reads.
pub fn write_configuration(p: &mut impl Parcel, width: i32, height: i32) {
    write_configuration_for(p, width, height, "");
}

/// The output buffer of a request: the HAL's to ask for (HAL buffer management), or one of ours (id 1..; its handle
/// the first time it goes out).
#[derive(Clone, Copy, Debug)]
pub enum RequestBuffer<'a> {
    HalAsks,
    Ours { id: i64, handle: Option<&'a NativeHandle> },
}

fn write_request_outputs(p: &mut impl Parcel, frame: u32, settings: &[u8], outputs: &[(i32, RequestBuffer<'_>)]) {
    let s = put_begin(p); // CaptureRequest
    p.write_i32(frame as i32);
    p.write_i64(0); //   fmqSettingsSize: the settings are here
    put_metadata(p, settings);
    put_stream_buffer(p, -1, 0, None); //   inputBuffer: none
    p.write_i32(0); //   inputWidth
    p.write_i32(0); //   inputHeight
    p.write_i32(outputs.len() as i32); //   outputBuffers
    for &(stream, buffer) in outputs {
        match buffer {
            RequestBuffer::HalAsks => put_stream_buffer(p, stream, 0, None), //   the HAL asks for it (requestStreamBuffers)
            RequestBuffer::Ours { id, handle } => put_stream_buffer(p, stream, id, handle),
        }
    }
    p.write_i32(0); //   physicalCameraSettings: none
    put_end(p, s);
}

/// processCaptureRequest's arguments: one CaptureRequest of `frame` with its settings (empty = as the request
/// before) and one output buffer, and no caches to remove.
pub fn write_request(p: &mut impl Parcel, frame: u32, settings: &[u8], buffer: RequestBuffer<'_>) {
    p.write_i32(1); // requests: one
    write_request_outputs(p, frame, settings, &[(0, buffer)]);
    p.write_i32(0); // cachesToRemove: none
}

/// processCaptureRequest's arguments for a request that targets both preview (`stream 0`) and still (`STILL_STREAM`).
pub fn write_still_request(
    p: &mut impl Parcel,
    frame: u32,
    settings: &[u8],
    buffer: RequestBuffer<'_>,
    still: RequestBuffer<'_>,
) {
    p.write_i32(1); // requests: one
    write_request_outputs(p, frame, settings, &[(0, buffer), (STILL_STREAM, still)]);
    p.write_i32(0); // cachesToRemove: none
}

/// Reads a NativeHandle that holds a fence and waits for it (at most a second).
fn wait_fence(p: &mut impl Parcel) {
    let Some(end) = get_begin(p) else { return };
    if let Some(count) = p.read_i32() {
        for _ in 0..count.clamp(0, 4) {
            let Some(fd) = p.read_fd() else { break };
            if fd >= 0 {
                let mut wait = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                // SAFETY: a pollfd of a descriptor the parcel gave us, closed right after.
                unsafe {
                    libc::poll(&mut wait, 1, 1000);
                    libc::close(fd);
                }
            }
        }
    }
    p.set_position(end);
}

/// A buffer the HAL gave back: its id (1.. are ours), the frame, whether it holds a picture of a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Returned {
    pub id: i64,
    pub frame: u32,
    pub picture: bool,
    pub result: bool,
}

/// One StreamBuffer of a result (`with_picture`) or of returnStreamBuffers, handed to `done`. False when the parcel
/// is broken.
fn take_stream_buffer(p: &mut impl Parcel, frame: u32, with_picture: bool, done: &mut impl FnMut(Returned)) -> bool {
    let Some(end) = get_begin(p) else { return false };
    let mut id = 0;
    let mut status = 1;
    let ok = (|| {
        p.read_i32()?; // streamId
        id = p.read_i64()?;
        skip_parcelable(p).then_some(())?;
        status = p.read_i32()?;
        skip_parcelable(p).then_some(())
    })()
    .is_some();
    if ok {
        wait_fence(p);
    }
    done(Returned { id, frame, picture: ok && with_picture && status == 0, result: with_picture });
    p.set_position(end)
}

/// A message of notify(): a shutter's time, or an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notify {
    /// ShutterMsg { frameNumber, timestamp, readoutTimestamp }
    Shutter { frame: u32, time: u64 },
    /// ErrorMsg { frameNumber, errorStreamId, errorCode }: 1 device, 2 request, 3 result, 4 buffer
    Error { frame: i32, code: i32 },
}

/// notify(NotifyMsg[]): the messages, as far as the parcel can be read.
pub fn read_notify(p: &mut impl Parcel) -> Vec<Notify> {
    let mut out = Vec::new();
    let Some(count) = p.read_i32() else { return out };
    for _ in 0..count.max(0) {
        let msg = (|| {
            if p.read_i32()? == 0 {
                return None;
            }
            let tag = p.read_i32()?;
            let end = get_begin(p)?;
            let frame = p.read_i32()?;
            let msg = match tag {
                1 => Some(Notify::Shutter { frame: frame as u32, time: p.read_i64()? as u64 }),
                0 => {
                    let _stream = p.read_i32();
                    let code = p.read_i32().unwrap_or(0);
                    Some(Notify::Error { frame, code })
                }
                _ => None,
            };
            Some((msg, end))
        })();
        let Some((msg, end)) = msg else { break };
        out.extend(msg);
        if !p.set_position(end) {
            break;
        }
    }
    out
}

/// processCaptureResult(CaptureResult[]): each result's output buffers, handed to `done` in order.
pub fn read_results(p: &mut impl Parcel, done: &mut impl FnMut(Returned)) {
    read_results_with_meta(p, false, &mut |_, _, _| {}, done);
}

/// processCaptureResult(CaptureResult[]) with optional inline metadata extraction (`on_meta(frame, fmq_size, bytes)`).
pub fn read_results_with_meta(
    p: &mut impl Parcel,
    want_meta: bool,
    on_meta: &mut impl FnMut(u32, i64, &[u8]),
    done: &mut impl FnMut(Returned),
) {
    let Some(count) = p.read_i32() else { return };
    for _ in 0..count.max(0) {
        let Some(end) = get_begin(p) else { return };
        // CaptureResult { frameNumber, fmqResultSize, result, outputBuffers, ... }
        let head = (|| {
            let frame = p.read_i32()?;
            let fmq_size = p.read_i64()?;
            if want_meta {
                let meta = get_metadata(p)?;
                on_meta(frame as u32, fmq_size, &meta);
            } else {
                skip_parcelable(p).then_some(())?;
            }
            Some((frame, p.read_i32()?))
        })();
        let Some((frame, buffers)) = head else { return };
        for _ in 0..buffers.max(0) {
            if !take_stream_buffer(p, frame as u32, true, done) {
                return;
            }
        }
        if !p.set_position(end) {
            return;
        }
    }
}

/// returnStreamBuffers(StreamBuffer[]): unused buffers coming back.
pub fn read_returned(p: &mut impl Parcel, done: &mut impl FnMut(Returned)) {
    if let Some(count) = p.read_i32() {
        for _ in 0..count.max(0) {
            if !take_stream_buffer(p, 0, false, done) {
                break;
            }
        }
    }
}

/// requestStreamBuffers(BufferRequest[]): (stream, buffers wanted), at most 4.
pub fn read_buffer_requests(p: &mut impl Parcel) -> Vec<(i32, i32)> {
    let count = p.read_i32().filter(|c| (0..=4).contains(c)).unwrap_or(0);
    let mut out = Vec::new();
    for _ in 0..count {
        let req = (|| {
            let end = get_begin(p)?;
            let r = (p.read_i32()?, p.read_i32()?);
            p.set_position(end).then_some(r)
        })();
        match req {
            Some(r) => out.push(r),
            None => break,
        }
    }
    out
}

/// One of our buffers as the HAL holds it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferState {
    /// with the HAL (in a request, or given to it)
    pub held: bool,
    /// its handle went out once: from then on the HAL knows it by its id
    pub sent: bool,
    /// which stream this buffer belongs to (`0` = preview, `STILL_STREAM` = still)
    pub stream: i32,
}

/// requestStreamBuffers' answer (after the status header): BufferRequestStatus and StreamBufferRet[]. Every free
/// buffer of ours belonging to the requested stream may go out (marked held and sent); `handle(i)` is buffer i's handle.
pub fn write_buffer_replies<'a>(
    out: &mut impl Parcel,
    requests: &[(i32, i32)],
    running: bool,
    buffers: &mut [BufferState],
    handle: impl Fn(usize) -> Option<&'a NativeHandle>,
) {
    let status_at = out.position();
    out.write_i32(0); // BufferRequestStatus, set below
    out.write_i32(requests.len() as i32);
    let mut all = true;
    for &(stream, wanted) in requests {
        let ret = put_begin(out); // StreamBufferRet { streamId, val }
        out.write_i32(stream);
        out.write_i32(1); // StreamBuffersVal: not null
        let known = buffers.iter().any(|b| b.stream == stream);
        let have = buffers.iter().filter(|b| !b.held && b.stream == stream).count() as i32;
        if !running || !known || have < wanted {
            out.write_i32(0); // tag error
            out.write_i32(if !running || !known { 3 } else { 1 }); // STREAM_DISCONNECTED : NO_BUFFER_AVAILABLE
            all = false;
        } else {
            out.write_i32(1); // tag buffers
            out.write_i32(wanted);
            let mut given = 0;
            for (i, b) in buffers.iter_mut().enumerate() {
                if given >= wanted {
                    break;
                }
                if b.held || b.stream != stream {
                    continue;
                }
                put_stream_buffer(out, stream, i as i64 + 1, if b.sent { None } else { handle(i) });
                (b.held, b.sent) = (true, true);
                given += 1;
            }
        }
        put_end(out, ret);
    }
    let end = out.position();
    out.set_position(status_at);
    out.write_i32(if all { 0 } else { 1 }); // OK : FAILED_PARTIAL
    out.set_position(end);
}

/// What configureStreams answered of the stream (HalStream).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HalStream {
    pub format: i32,
    pub producer: i64,
    pub consumer: i64,
    pub max_buffers: i32,
    pub hal_buffers: bool,
}

fn read_one_hal_stream(p: &mut impl Parcel) -> Option<(i32, HalStream)> {
    let end = get_begin(p)?;
    let id = p.read_i32()?;
    let mut s =
        HalStream { format: p.read_i32()?, producer: p.read_i64()?, consumer: p.read_i64()?, ..Default::default() };
    s.max_buffers = p.read_i32()?;
    let rest = (|| {
        p.read_i32()?; // overrideDataSpace
        p.read_string()?; // physicalCameraId
        p.read_bool()?; // supportOffline
        if p.position() < end {
            s.hal_buffers = p.read_bool().unwrap_or(false);
        }
        Some(())
    })();
    let _ = rest;
    let _ = p.set_position(end);
    Some((id, s))
}

/// configureStreams' answer for 1..=4 configured streams: `(stream_id, HalStream)` pairs.
pub fn read_hal_streams(p: &mut impl Parcel) -> Option<Vec<(i32, HalStream)>> {
    let count = p.read_i32()?;
    if !(1..=4).contains(&count) {
        return None;
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        out.push(read_one_hal_stream(p)?);
    }
    Some(out)
}

/// configureStreams' answer for a single stream. None when it is not one stream or cannot be read.
pub fn read_hal_stream(p: &mut impl Parcel) -> Option<HalStream> {
    match read_hal_streams(p)?.as_slice() {
        [(_, s)] => Some(*s),
        _ => None,
    }
}

/// configureStreamsV2's answer (AIDL v3+) for 1..=4 configured streams: `ConfigureStreamsRet { HalStream[] halStreams }`.
pub fn read_configure_streams_ret_streams(p: &mut impl Parcel) -> Option<Vec<(i32, HalStream)>> {
    let end = get_begin(p)?;
    let streams = read_hal_streams(p)?;
    let _ = p.set_position(end);
    Some(streams)
}

/// configureStreamsV2's answer (AIDL v3+) for a single stream: `ConfigureStreamsRet { HalStream[] halStreams }`.
pub fn read_configure_streams_ret(p: &mut impl Parcel) -> Option<HalStream> {
    match read_configure_streams_ret_streams(p)?.as_slice() {
        [(_, s)] => Some(*s),
        _ => None,
    }
}

/// A camera's id from its provider name: "device@1.1/internal/0" -> "0" (what follows the last slash).
pub fn camera_id(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// Standard AIDL `ICameraProvider` instance suffixes tried in order when VINTF does not list others.
/// `internal/0` stays first so Samsung / Qualcomm phones take the exact same first lookup.
pub const DEFAULT_PROVIDER_INSTANCES: [&str; 8] =
    ["internal/0", "legacy/0", "default", "internal/1", "external/0", "qti/0", "mtk/0", "sec/0"];

fn push_unique_service(out: &mut Vec<String>, svc: String) {
    if !svc.is_empty() && !out.iter().any(|existing| existing == &svc) {
        out.push(svc);
    }
}

fn normalize_provider_service(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let prefix = format!("{PROVIDER}/");
    if trimmed.starts_with(&prefix) {
        trimmed.to_owned()
    } else if let Some(rest) = trimmed.strip_prefix("ICameraProvider/") {
        format!("{PROVIDER}/{rest}")
    } else {
        format!("{PROVIDER}/{trimmed}")
    }
}

/// Parses AIDL `android.hardware.camera.provider.ICameraProvider/*` instance names from one VINTF XML string.
fn parse_vintf_camera_providers(xml: &str) -> Vec<String> {
    let mut clean = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find("<!--") {
        clean.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        match after.find("-->") {
            Some(end) => rest = &after[end + 3..],
            None => break,
        }
    }
    clean.push_str(rest);

    let mut found = Vec::new();
    let mut slice = clean.as_str();
    while let Some(pos) = slice.find("<hal") {
        let after_name = &slice[pos + 4..];
        let Some(first) = after_name.as_bytes().first().copied() else { break };
        if !first.is_ascii_whitespace() && first != b'>' {
            slice = after_name;
            continue;
        }
        let Some(gt) = after_name.find('>') else { break };
        let attrs = &after_name[..gt];
        let body_start = &after_name[gt + 1..];
        let Some(end) = body_start.find("</hal>") else { break };
        let body = &body_start[..end];
        slice = &body_start[end + 6..];

        let is_aidl = attrs.contains("format=\"aidl\"") || attrs.contains("format='aidl'");
        if !is_aidl || !body.contains("android.hardware.camera.provider") {
            continue;
        }
        // <fqname>ICameraProvider/internal/0</fqname>
        let mut fq = body;
        while let Some(s) = fq.find("<fqname>") {
            let after = &fq[s + 8..];
            let Some(e) = after.find("</fqname>") else { break };
            let text = after[..e].trim();
            if text.starts_with("ICameraProvider/") || text.starts_with(&format!("{PROVIDER}/")) {
                push_unique_service(&mut found, normalize_provider_service(text));
            }
            fq = &after[e + 9..];
        }
        // <interface><name>ICameraProvider</name><instance>legacy/0</instance></interface>
        let mut iface = body;
        while let Some(s) = iface.find("<interface") {
            let Some(igt) = iface[s..].find('>') else { break };
            let after = &iface[s + igt + 1..];
            let Some(e) = after.find("</interface>") else { break };
            let block = &after[..e];
            iface = &after[e + 12..];
            if !block.contains("ICameraProvider") {
                continue;
            }
            let mut inst = block;
            while let Some(is) = inst.find("<instance>") {
                let iafter = &inst[is + 10..];
                let Some(ie) = iafter.find("</instance>") else { break };
                let name = iafter[..ie].trim();
                if !name.is_empty() {
                    push_unique_service(&mut found, normalize_provider_service(name));
                }
                inst = &iafter[ie + 11..];
            }
        }
    }
    found
}

/// Discovers candidate AIDL `ICameraProvider` service names for Project Treble devices:
/// 1. Explicit `env_override` (`ONEIOS_CAMERA_PROVIDER`), if set;
/// 2. `internal/0` first if declared in VINTF (or as first default), preserving S24 Ultra behavior;
/// 3. Remaining AIDL `ICameraProvider/*` instances declared in `/vendor/etc/vintf`, `/odm/etc/vintf`,
///    `/system_ext/etc/vintf`, and `/product/etc/vintf` (including SKU `manifest_*.xml` and `manifest/*.xml`) under `root`;
/// 4. Standard Treble & vendor fallbacks (`legacy/0`, `default`, `internal/1`, `external/0`, `qti/0`, `mtk/0`, `sec/0`).
pub fn discover_provider_instances(root: &str, env_override: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(over) = env_override.filter(|s| !s.trim().is_empty()) {
        push_unique_service(&mut out, normalize_provider_service(over));
    }

    let mut vintf_found = Vec::new();
    let mut read_one = |path: &std::path::Path| {
        if let Ok(bytes) = xh_core::fs::read_bytes(path, 512 * 1024) {
            let text = String::from_utf8_lossy(&bytes);
            for svc in parse_vintf_camera_providers(&text) {
                push_unique_service(&mut vintf_found, svc);
            }
        }
    };
    for base in ["/vendor/etc/vintf", "/odm/etc/vintf", "/system_ext/etc/vintf", "/product/etc/vintf"] {
        let base_dir = std::path::PathBuf::from(format!("{root}{base}"));
        read_one(&base_dir.join("manifest.xml"));
        // SKU-specific manifests such as manifest_kalama.xml / manifest_sun.xml (Qualcomm/Pixel/Xiaomi).
        if let Ok(entries) = std::fs::read_dir(&base_dir) {
            let mut sku_paths: Vec<std::path::PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("manifest_") && n.ends_with(".xml"))
                })
                .collect();
            sku_paths.sort();
            for p in sku_paths.into_iter().take(64) {
                read_one(&p);
            }
        }
        let frag_dir = base_dir.join("manifest");
        if let Ok(entries) = std::fs::read_dir(&frag_dir) {
            let mut paths: Vec<std::path::PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("xml")))
                .collect();
            paths.sort();
            for p in paths.into_iter().take(128) {
                read_one(&p);
            }
        }
    }

    // Prefer internal/0 first whenever VINTF declares it, or as the first default when VINTF is absent.
    let internal0 = format!("{PROVIDER}/internal/0");
    if vintf_found.iter().any(|s| s == &internal0) {
        push_unique_service(&mut out, internal0.clone());
    }
    for svc in vintf_found {
        push_unique_service(&mut out, svc);
    }
    for suffix in DEFAULT_PROVIDER_INSTANCES {
        push_unique_service(&mut out, format!("{PROVIDER}/{suffix}"));
    }
    out
}

// ---- Camera2 capture-request metadata tags (verified against Android NDK 28 NdkCameraMetadataTags.h) ------------
pub const TAG_CONTROL_AE_EXPOSURE_COMPENSATION: u32 = 0x0001_0001; // int32
pub const TAG_CONTROL_AE_LOCK: u32 = 0x0001_0002; // byte (0=OFF, 1=ON)
pub const TAG_CONTROL_AE_MODE: u32 = 0x0001_0003; // byte (0=OFF, 1=ON, 2=ON_AUTO_FLASH, 3=ON_ALWAYS_FLASH)
pub const TAG_CONTROL_AE_REGIONS: u32 = 0x0001_0004; // int32[5] ([x0, y0, x1, y1, weight])
pub const TAG_CONTROL_AE_PRECAPTURE_TRIGGER: u32 = 0x0001_0006; // byte (0=IDLE, 1=START, 2=CANCEL)
pub const TAG_CONTROL_AF_MODE: u32 = 0x0001_0007; // byte (0=OFF, 1=AUTO, 2=MACRO, 3=CONT_VIDEO, 4=CONT_PICTURE)
pub const TAG_CONTROL_AF_REGIONS: u32 = 0x0001_0008; // int32[5] ([x0, y0, x1, y1, weight])
pub const TAG_CONTROL_AF_TRIGGER: u32 = 0x0001_0009; // byte (0=IDLE, 1=START, 2=CANCEL)
pub const TAG_CONTROL_CAPTURE_INTENT: u32 = 0x0001_000d; // byte
pub const INTENT_STILL_CAPTURE: u8 = 2;
pub const TAG_CONTROL_MODE: u32 = 0x0001_000f; // byte (0=OFF, 1=AUTO, 2=USE_SCENE_MODE)
pub const TAG_CONTROL_AE_STATE: u32 = 0x0001_001f; // byte
pub const TAG_CONTROL_AF_STATE: u32 = 0x0001_0020; // byte
pub const TAG_CONTROL_ZOOM_RATIO: u32 = 0x0001_002f; // float
pub const TAG_FLASH_MODE: u32 = 0x0004_0002; // byte (0=OFF, 1=SINGLE, 2=TORCH)
pub const TAG_LENS_FOCUS_DISTANCE: u32 = 0x0008_0003; // float (diopters)
pub const TAG_SCALER_CROP_REGION: u32 = 0x000d_0000; // int32[4] ([x, y, width, height])
pub const TAG_SENSOR_EXPOSURE_TIME: u32 = 0x000e_0000; // int64 (nanoseconds)
pub const TAG_SENSOR_SENSITIVITY: u32 = 0x000e_0002; // int32 (ISO)

const META_TYPE_SIZE: [usize; 6] = [1, 4, 4, 8, 8, 8];
const META_FLAG_SORTED: u32 = 1;

/// One typed entry to upsert into an Android `camera_metadata_t` capture-request buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaOverride {
    pub tag: u32,
    pub ty: u8,
    pub count: u32,
    pub data: Vec<u8>,
}

impl MetaOverride {
    pub fn byte(tag: u32, value: u8) -> Self {
        Self { tag, ty: crate::meta::CAM_META_BYTE, count: 1, data: vec![value] }
    }

    pub fn i32_val(tag: u32, value: i32) -> Self {
        Self { tag, ty: crate::meta::CAM_META_INT32, count: 1, data: value.to_ne_bytes().to_vec() }
    }

    pub fn i32s(tag: u32, values: &[i32]) -> Self {
        let mut data = Vec::with_capacity(values.len() * 4);
        for v in values {
            data.extend_from_slice(&v.to_ne_bytes());
        }
        Self { tag, ty: crate::meta::CAM_META_INT32, count: values.len() as u32, data }
    }

    pub fn f32_val(tag: u32, value: f32) -> Self {
        Self { tag, ty: crate::meta::CAM_META_FLOAT, count: 1, data: value.to_ne_bytes().to_vec() }
    }

    pub fn i64_val(tag: u32, value: i64) -> Self {
        Self { tag, ty: crate::meta::CAM_META_INT64, count: 1, data: value.to_ne_bytes().to_vec() }
    }
}

fn align8(n: usize) -> usize {
    (n + 7) & !7
}

/// Rebuilds an Android `camera_metadata_t` buffer from `base`, replacing or inserting every entry in `overrides`.
/// Preserves the base buffer's `version` and `vendor_id` (required by Samsung/Qualcomm vendor HALs), aligns all
/// out-of-line data blocks to 8 bytes, and sorts entries ascending by tag with `FLAG_SORTED` set.
pub fn patch_camera_metadata(base: &[u8], overrides: &[MetaOverride]) -> Option<Vec<u8>> {
    if base.len() < 48 {
        return None;
    }
    let read_u32 = |off: usize| -> u32 { u32::from_ne_bytes(base[off..off + 4].try_into().unwrap()) };
    let total = read_u32(0) as usize;
    let version = read_u32(4);
    let entry_count = read_u32(12) as usize;
    let entries_start = read_u32(20) as usize;
    let data_count = read_u32(24) as usize;
    let data_start = read_u32(32) as usize;
    let vendor_id = u64::from_ne_bytes(base[40..48].try_into().unwrap());
    if total > base.len()
        || entries_start > total
        || entry_count.saturating_mul(16) > total - entries_start
        || data_start > total
        || data_count > total - data_start
    {
        return None;
    }
    if overrides.is_empty() {
        return Some(base[..total].to_vec());
    }

    let mut entries: Vec<MetaOverride> = Vec::with_capacity(entry_count + overrides.len());
    for i in 0..entry_count {
        let at = entries_start + i * 16;
        let tag = read_u32(at);
        let count = read_u32(at + 4);
        let ty = base[at + 12];
        if ty > crate::meta::CAM_META_RATIONAL {
            return None;
        }
        let elem_size = META_TYPE_SIZE[ty as usize];
        let byte_len = (count as usize).checked_mul(elem_size)?;
        let data = if byte_len <= 4 {
            base[at + 8..at + 8 + byte_len].to_vec()
        } else {
            let offset = read_u32(at + 8) as usize;
            if offset > data_count || byte_len > data_count - offset {
                return None;
            }
            base[data_start + offset..data_start + offset + byte_len].to_vec()
        };
        entries.push(MetaOverride { tag, ty, count, data });
    }

    for ov in overrides {
        if ov.ty > crate::meta::CAM_META_RATIONAL {
            return None;
        }
        let expected_len = (ov.count as usize).checked_mul(META_TYPE_SIZE[ov.ty as usize])?;
        if ov.data.len() != expected_len {
            return None;
        }
        if let Some(existing) = entries.iter_mut().find(|e| e.tag == ov.tag) {
            *existing = ov.clone();
        } else {
            entries.push(ov.clone());
        }
    }
    entries.sort_by_key(|e| e.tag);

    let new_entries_start = 48usize;
    let new_entry_count = entries.len();
    let new_data_start = align8(new_entries_start + new_entry_count * 16);
    let mut new_data_count = 0usize;
    for e in &entries {
        if e.data.len() > 4 {
            new_data_count = align8(new_data_count + e.data.len());
        }
    }
    let new_total = align8(new_data_start + new_data_count);
    let mut out = vec![0u8; new_total];
    let write_u32 = |buf: &mut [u8], off: usize, v: u32| buf[off..off + 4].copy_from_slice(&v.to_ne_bytes());
    write_u32(&mut out, 0, new_total as u32);
    write_u32(&mut out, 4, version);
    write_u32(&mut out, 8, META_FLAG_SORTED);
    write_u32(&mut out, 12, new_entry_count as u32);
    write_u32(&mut out, 16, new_entry_count as u32);
    write_u32(&mut out, 20, new_entries_start as u32);
    write_u32(&mut out, 24, new_data_count as u32);
    write_u32(&mut out, 28, new_data_count as u32);
    write_u32(&mut out, 32, new_data_start as u32);
    write_u32(&mut out, 36, 0);
    out[40..48].copy_from_slice(&vendor_id.to_ne_bytes());

    let mut data_cursor = 0usize;
    for (idx, e) in entries.iter().enumerate() {
        let at = new_entries_start + idx * 16;
        write_u32(&mut out, at, e.tag);
        write_u32(&mut out, at + 4, e.count);
        out[at + 12] = e.ty;
        if e.data.len() <= 4 {
            out[at + 8..at + 8 + e.data.len()].copy_from_slice(&e.data);
        } else {
            write_u32(&mut out, at + 8, data_cursor as u32);
            let dst = new_data_start + data_cursor;
            out[dst..dst + e.data.len()].copy_from_slice(&e.data);
            data_cursor = align8(data_cursor + e.data.len());
        }
    }
    Some(out)
}

/// Per-camera control capabilities derived from `CamInfo` characteristics so capture-request metadata matches the
/// active sensor's exact active-array coordinates, EV step/range, AF modes, focus diopter range, and zoom limits.
#[derive(Clone, Debug, PartialEq)]
pub struct ControlCaps {
    /// `ANDROID_SENSOR_INFO_ACTIVE_ARRAY_SIZE` `[left, top, width, height]`.
    pub active_array: [i32; 4],
    /// Actual preview dimensions in sensor orientation, before guest rotation.
    pub preview_size: [i32; 2],
    /// `ANDROID_CONTROL_AE_COMPENSATION_STEP` `(num, den)` EV per step.
    pub ae_comp_step: (i32, i32),
    /// `ANDROID_CONTROL_AE_COMPENSATION_RANGE` `[min_step, max_step]`.
    pub ae_comp_range: [i32; 2],
    pub ae_lock_available: bool,
    pub max_ae_regions: i32,
    pub max_af_regions: i32,
    pub af_modes: Vec<u8>,
    pub min_focus_distance: Option<f32>,
    pub manual_focus_supported: Option<bool>,
    pub manual_exposure_supported: Option<bool>,
    pub zoom_range: Option<(f32, f32)>,
    pub iso_range: Option<(i32, i32)>,
    pub exposure_time_range: Option<(i64, i64)>,
    /// Optical baseline zoom applied when a secondary physical role falls back to its logical parent camera.
    pub base_zoom_ratio: f32,
}

impl ControlCaps {
    pub const fn empty() -> Self {
        Self {
            active_array: [0, 0, 0, 0],
            preview_size: [0, 0],
            ae_comp_step: (1, 3),
            ae_comp_range: [-12, 12],
            ae_lock_available: true,
            max_ae_regions: 1,
            max_af_regions: 1,
            af_modes: Vec::new(),
            min_focus_distance: None,
            manual_focus_supported: None,
            manual_exposure_supported: None,
            zoom_range: None,
            iso_range: None,
            exposure_time_range: None,
            base_zoom_ratio: 1.0,
        }
    }

    pub fn for_dimensions(array_w: i32, array_h: i32) -> Self {
        Self { active_array: [0, 0, array_w, array_h], ..Self::empty() }
    }

    pub fn from_cam_info(cam: &crate::meta::CamInfo, fallback_w: i32, fallback_h: i32) -> Self {
        let active_array = if cam.active_array[2] > 0 && cam.active_array[3] > 0 {
            cam.active_array
        } else if cam.pixel_w > 0 && cam.pixel_h > 0 {
            [0, 0, cam.pixel_w, cam.pixel_h]
        } else {
            [0, 0, fallback_w, fallback_h]
        };
        let ae_comp_step = if cam.ae_comp_step.0 > 0 && cam.ae_comp_step.1 > 0 { cam.ae_comp_step } else { (1, 3) };
        let ae_comp_range = if cam.ae_comp_range[0] <= cam.ae_comp_range[1] { cam.ae_comp_range } else { [-12, 12] };
        Self {
            active_array,
            preview_size: [fallback_w, fallback_h],
            ae_comp_step,
            ae_comp_range,
            ae_lock_available: cam.ae_lock_available,
            max_ae_regions: cam.max_ae_regions,
            max_af_regions: cam.max_af_regions,
            af_modes: cam.af_modes.clone(),
            min_focus_distance: cam.min_focus_distance,
            manual_focus_supported: cam.manual_focus_supported,
            manual_exposure_supported: cam.manual_exposure_supported,
            zoom_range: cam.zoom_range,
            iso_range: cam.iso_range,
            exposure_time_range: cam.exposure_time_range,
            base_zoom_ratio: 1.0,
        }
    }

    /// Gets the AF mode and distance to write together. The old distance opcode retains its original fallback
    /// range. A normalized request requires a variable-focus lens and a supported manual request.
    pub fn focus_settings(&self, controls: &crate::msg::ControlState) -> (Option<u8>, Option<f32>) {
        use crate::msg::ManualFocus;

        if controls.manual_focus.is_some()
            && (self.manual_focus_supported == Some(false)
                || self.min_focus_distance == Some(0.0)
                || self.resolve_af_mode(0) != 0)
        {
            return (None, None);
        }
        let distance = match controls.manual_focus {
            Some(ManualFocus::Distance(d)) => {
                Some(d.min(self.min_focus_distance.filter(|d| *d > 0.0).unwrap_or(100.0)))
            }
            Some(ManualFocus::Position(p)) => {
                let max = self.min_focus_distance.filter(|d| *d > 0.0);
                let Some(max) = max else { return (None, None) };
                Some((1.0 - p) * max)
            }
            _ => None,
        };
        (controls.af_mode.map(|mode| self.resolve_af_mode(mode)), distance)
    }

    /// Resolves a requested `ANDROID_CONTROL_AF_MODE` against `self.af_modes`, falling back cleanly when a lens
    /// omits a mode (e.g. fixed-focus or continuous-video-only sensors) so the HAL never rejects the request.
    pub fn resolve_af_mode(&self, requested: u8) -> u8 {
        if self.min_focus_distance == Some(0.0) {
            return 0;
        }
        if self.af_modes.is_empty() || self.af_modes.contains(&requested) {
            return requested;
        }
        let fallback_order: &[u8] = match requested {
            4 => &[3, 1, 0],
            3 => &[4, 1, 0],
            1 => &[2, 4, 3, 0],
            2 => &[1, 4, 0],
            _ => &[0, 4, 1],
        };
        fallback_order.iter().copied().find(|m| self.af_modes.contains(m)).unwrap_or(self.af_modes[0])
    }

    /// Don't turn AE off on lenses that cannot honor the manual sensor requests.
    /// ControlState may have been replayed from a different lens.
    pub(crate) fn exposure_settings(&self, mut controls: crate::msg::ControlState) -> crate::msg::ControlState {
        if self.manual_exposure_supported == Some(false) && controls.ae_mode == Some(0) {
            controls.ae_mode = Some(1);
            controls.iso = None;
            controls.exposure_duration_ns = None;
        }
        controls
    }

    /// Camera2 AF/AE regions are relative to the post-zoom field of view. Remove the part
    /// outside the preview aspect ratio, even if a full-size 4:3 still is also configured.
    pub fn metering_array(&self, zoom_ratio: Option<f32>) -> [i32; 4] {
        let [pw, ph] = self.preview_size.map(i64::from);
        if pw <= 0 || ph <= 0 {
            return self.active_array;
        }
        let mut area = self.active_array;
        if !self.zoom_range.is_some_and(|(_, max)| max > 1.0) {
            // Older devices use a scaler crop instead of CONTROL_ZOOM_RATIO.
            let zoom = zoom_ratio.unwrap_or(1.0) * self.base_zoom_ratio;
            if zoom > 1.001 {
                area = self.crop_region_for_zoom(zoom).unwrap_or(area);
            }
        }
        let [x, y, w, h] = area;
        if w <= 0 || h <= 0 {
            return area;
        }
        let cw = ((i64::from(h) * pw + ph / 2) / ph).clamp(1, i64::from(w)) as i32;
        let ch = ((i64::from(w) * ph + pw / 2) / pw).clamp(1, i64::from(h)) as i32;
        [x + (w - cw) / 2, y + (h - ch) / 2, cw, ch]
    }

    /// Computes a centered `ANDROID_SCALER_CROP_REGION` `[x, y, width, height]` inside `active_array` for `zoom >= 1`.
    pub fn crop_region_for_zoom(&self, zoom: f32) -> Option<[i32; 4]> {
        let [ax, ay, aw, ah] = self.active_array;
        if aw < 2 || ah < 2 {
            return None;
        }
        if zoom <= 1.001 {
            return Some([ax, ay, aw, ah]);
        }
        let cw = ((aw as f32 / zoom).round() as i32).clamp(2, aw) & !1;
        let ch = ((ah as f32 / zoom).round() as i32).clamp(2, ah) & !1;
        let cx = ax + (aw - cw) / 2;
        let cy = ay + (ah - ch) / 2;
        Some([cx, cy, cw, ch])
    }
}

impl Default for ControlCaps {
    fn default() -> Self {
        Self::empty()
    }
}

/// Builds a capture-request metadata buffer from `base` (the preview template) with all active `ControlState` and
/// `torch_level` overrides scaled to the camera's real [`ControlCaps`]. When `force_af_trigger_idle` is true,
/// explicitly emits `ANDROID_CONTROL_AF_TRIGGER = 0` so a prior one-shot trigger returns to `IDLE` on the next
/// repeating request.
pub fn build_control_settings_with_caps(
    base: &[u8],
    controls: &crate::msg::ControlState,
    torch_level: u32,
    caps: &ControlCaps,
    force_af_trigger_idle: bool,
) -> Option<Vec<u8>> {
    build_settings_for_capture(
        base,
        controls,
        torch_level,
        caps,
        force_af_trigger_idle,
        crate::msg::CaptureIntent::Preview,
    )
}

pub(crate) fn build_settings_for_capture(
    base: &[u8],
    controls: &crate::msg::ControlState,
    torch_level: u32,
    caps: &ControlCaps,
    force_af_trigger_idle: bool,
    intent: crate::msg::CaptureIntent,
) -> Option<Vec<u8>> {
    let controls = &caps.exposure_settings(*controls);
    let mut overrides = Vec::with_capacity(16);
    if intent == crate::msg::CaptureIntent::Still {
        // Some HALs can configure a dedicated stream but omit the still template.
        // Even with the preview template as a base, tell the ISP this is a photo.
        overrides.push(MetaOverride::byte(TAG_CONTROL_CAPTURE_INTENT, INTENT_STILL_CAPTURE));
    }
    let fixed_focus = caps.min_focus_distance == Some(0.0);
    let (af_mode, focus_distance) = caps.focus_settings(controls);
    let any_3a_override = af_mode.is_some()
        || controls.af_trigger != 0
        || controls.af_region.is_some()
        || focus_distance.is_some()
        || controls.ae_mode.is_some()
        || controls.ae_lock.is_some()
        || controls.ae_bias_milli_ev.is_some()
        || controls.ae_region.is_some()
        || controls.iso.is_some()
        || controls.exposure_duration_ns.is_some();
    if any_3a_override {
        // Keep ANDROID_CONTROL_MODE = AUTO (1) so individual AF_MODE / AE_MODE / EV / region tags always apply
        // without disabling AWB or the non-manual halves of 3A.
        overrides.push(MetaOverride::byte(TAG_CONTROL_MODE, 1));
    }
    if let Some(af_mode) = af_mode {
        overrides.push(MetaOverride::byte(TAG_CONTROL_AF_MODE, af_mode));
    }
    if !fixed_focus && (controls.af_trigger != 0 || force_af_trigger_idle) {
        overrides.push(MetaOverride::byte(TAG_CONTROL_AF_TRIGGER, controls.af_trigger));
    }
    let [ax, ay, aw, ah] = caps.metering_array(controls.zoom_ratio);
    if !fixed_focus && caps.max_af_regions > 0 {
        if let Some(region) = controls.af_region.and_then(|r| r.to_active_array(ax, ay, aw, ah)) {
            overrides.push(MetaOverride::i32s(TAG_CONTROL_AF_REGIONS, &region));
        }
    }
    if let Some(distance) = focus_distance {
        overrides.push(MetaOverride::f32_val(TAG_LENS_FOCUS_DISTANCE, distance));
    }
    let (ae_mode, flash_mode) = controls.effective_ae_and_flash(torch_level, intent);
    if let Some(ae) = ae_mode {
        overrides.push(MetaOverride::byte(TAG_CONTROL_AE_MODE, ae));
    }
    if let Some(locked) = controls.ae_lock {
        if caps.ae_lock_available {
            overrides.push(MetaOverride::byte(TAG_CONTROL_AE_LOCK, u8::from(locked)));
        }
    }
    if let Some(steps) = controls.ae_compensation_steps_for(
        caps.ae_comp_step.0,
        caps.ae_comp_step.1,
        caps.ae_comp_range[0],
        caps.ae_comp_range[1],
    ) {
        overrides.push(MetaOverride::i32_val(TAG_CONTROL_AE_EXPOSURE_COMPENSATION, steps));
    }
    if caps.max_ae_regions > 0 {
        if let Some(region) = controls.ae_region.and_then(|r| r.to_active_array(ax, ay, aw, ah)) {
            overrides.push(MetaOverride::i32s(TAG_CONTROL_AE_REGIONS, &region));
        }
    }
    if let Some(iso) = controls.iso {
        let clamped = match caps.iso_range {
            Some((lo, hi)) => iso.clamp(lo, hi),
            None => iso,
        };
        overrides.push(MetaOverride::i32_val(TAG_SENSOR_SENSITIVITY, clamped));
    }
    if let Some(ns) = controls.exposure_duration_ns {
        let clamped = match caps.exposure_time_range {
            Some((lo, hi)) => ns.clamp(lo, hi),
            None => ns,
        };
        overrides.push(MetaOverride::i64_val(TAG_SENSOR_EXPOSURE_TIME, clamped));
    }
    let base_z =
        if caps.base_zoom_ratio.is_finite() && caps.base_zoom_ratio > 0.0 { caps.base_zoom_ratio } else { 1.0 };
    let effective_zoom =
        controls.zoom_ratio.map(|z| z * base_z).or_else(|| ((base_z - 1.0).abs() > 1e-3).then_some(base_z));
    if let Some(zoom) = effective_zoom {
        let [ax, ay, aw, ah] = caps.active_array;
        match caps.zoom_range {
            Some((zmin, zmax)) if zmax > 1.0 => {
                let clamped = zoom.clamp(zmin, zmax);
                overrides.push(MetaOverride::f32_val(TAG_CONTROL_ZOOM_RATIO, clamped));
                // Keep SCALER_CROP_REGION at full active array when CONTROL_ZOOM_RATIO is used (prevents double zoom).
                if aw > 0 && ah > 0 {
                    overrides.push(MetaOverride::i32s(TAG_SCALER_CROP_REGION, &[ax, ay, aw, ah]));
                }
            }
            _ => {
                let clamped = zoom.clamp(0.5, 100.0);
                overrides.push(MetaOverride::f32_val(TAG_CONTROL_ZOOM_RATIO, clamped));
                if clamped > 1.001 {
                    if let Some(crop) = caps.crop_region_for_zoom(clamped) {
                        overrides.push(MetaOverride::i32s(TAG_SCALER_CROP_REGION, &crop));
                    }
                }
            }
        }
    }
    if let Some(flash) = flash_mode {
        overrides.push(MetaOverride::byte(TAG_FLASH_MODE, flash));
    }
    patch_camera_metadata(base, &overrides)
}

/// Camera3 reuses the preceding settings for an empty request. Always pair a shutter request
/// with an explicit preview restore, preserving the selected lens, exposure and focus.
#[cfg(any(target_os = "android", test))]
fn still_and_restore(
    preview_base: &[u8],
    still_base: &[u8],
    preview: crate::msg::ControlState,
    torch_level: u32,
    caps: &ControlCaps,
    bias_milli: i32,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let restore = build_control_settings_with_caps(preview_base, &preview, torch_level, caps, false)?;
    let mut controls = preview;
    if bias_milli != 0 {
        controls.ae_bias_milli_ev = Some(bias_milli.clamp(-12_000, 12_000));
    }
    // A vendor photo template may default to automatic flash. Only fire when requested.
    controls.flash_mode.get_or_insert(0);
    let photo = |base: &[u8]| {
        build_settings_for_capture(base, &controls, torch_level, caps, false, crate::msg::CaptureIntent::Still)
    };
    Some((photo(still_base).or_else(|| photo(preview_base))?, restore))
}

/// Convenience wrapper for [`build_control_settings_with_caps`] using default `(1/3 EV, [-12..12])` capabilities and
/// an active array of `[0, 0, array_w, array_h]`.
pub fn build_control_settings(
    base: &[u8],
    controls: &crate::msg::ControlState,
    torch_level: u32,
    array_w: i32,
    array_h: i32,
    force_af_trigger_idle: bool,
) -> Option<Vec<u8>> {
    let caps = ControlCaps::for_dimensions(array_w, array_h);
    build_control_settings_with_caps(base, controls, torch_level, &caps, force_af_trigger_idle)
}

/// Unbiased capture result AE / AF / zoom telemetry read continuously from HAL `CaptureResult.result` metadata
/// (so AE/AF values never go stale after the first ~22 frames).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ResultAe {
    pub frame: u32,
    pub exposure_ns: i64,
    pub iso: i32,
    pub zoom_ratio: f32,
    pub ae_state: u8,
    pub af_state: u8,
    pub ae_comp: i32,
    /// Zero is a real infinity reading, distinct from no lens result yet.
    pub focus_distance: Option<f32>,
}

impl ResultAe {
    pub const fn new() -> Self {
        Self {
            frame: 0,
            exposure_ns: 0,
            iso: 0,
            zoom_ratio: 0.0,
            ae_state: 0,
            af_state: 0,
            ae_comp: 0,
            focus_distance: None,
        }
    }

    #[cfg(any(target_os = "android", test))]
    fn capture_locks(&mut self, live: &Self, prev: &crate::msg::ControlState, next: &crate::msg::ControlState) {
        if next.af_mode == Some(0) && prev.af_mode != Some(0) {
            self.focus_distance = live.focus_distance;
        }
        if next.ae_mode == Some(0) && prev.ae_mode != Some(0) {
            self.iso = live.iso;
            self.exposure_ns = live.exposure_ns;
        }
    }

    /// The preview template can contain infinity and a default ISO/time unrelated to
    /// the current scene. Snapshot the live values on lock or a partial manual request.
    /// Keep these defaults separate from guest controls so clearing ISO or duration
    /// can still restore auto exposure.
    #[cfg(any(target_os = "android", test))]
    fn manual_defaults(&self, mut controls: crate::msg::ControlState) -> crate::msg::ControlState {
        if controls.af_mode == Some(0) && controls.manual_focus.is_none() {
            controls.manual_focus = self.focus_distance.map(crate::msg::ManualFocus::Distance);
        }
        if controls.ae_mode == Some(0) {
            if self.iso > 0 {
                controls.iso.get_or_insert(self.iso);
            }
            if self.exposure_ns > 0 {
                controls.exposure_duration_ns.get_or_insert(self.exposure_ns);
            }
        }
        controls
    }

    /// Updates any tags present in `meta` (partial results may carry only a subset of tags).
    pub fn update_from_metadata(&mut self, frame: u32, meta: &[u8]) {
        use crate::meta::{find, CAM_META_BYTE, CAM_META_FLOAT, CAM_META_INT32, CAM_META_INT64};
        if meta.len() < 48 {
            return;
        }
        if let Ok(e) = find(meta, TAG_SENSOR_EXPOSURE_TIME) {
            if e.ty == CAM_META_INT64 && e.count >= 1 && e.data.len() >= 8 {
                let ns = i64::from_ne_bytes(e.data[0..8].try_into().unwrap());
                if ns > 0 {
                    self.exposure_ns = ns;
                    self.frame = frame;
                }
            }
        }
        if let Ok(e) = find(meta, TAG_SENSOR_SENSITIVITY) {
            if e.ty == CAM_META_INT32 && e.count >= 1 {
                let iso = e.i32_at(0);
                if iso > 0 {
                    self.iso = iso;
                    self.frame = frame;
                }
            }
        }
        if let Ok(e) = find(meta, TAG_CONTROL_ZOOM_RATIO) {
            if e.ty == CAM_META_FLOAT && e.count >= 1 {
                let z = e.f32_at(0);
                if z.is_finite() && z > 0.0 {
                    self.zoom_ratio = z;
                    self.frame = frame;
                }
            }
        }
        if let Ok(e) = find(meta, TAG_CONTROL_AE_STATE) {
            if e.ty == CAM_META_BYTE && e.count >= 1 {
                self.ae_state = e.data[0];
                self.frame = frame;
            }
        }
        if let Ok(e) = find(meta, TAG_CONTROL_AF_STATE) {
            if e.ty == CAM_META_BYTE && e.count >= 1 {
                self.af_state = e.data[0];
                self.frame = frame;
            }
        }
        if let Ok(e) = find(meta, TAG_CONTROL_AE_EXPOSURE_COMPENSATION) {
            if e.ty == CAM_META_INT32 && e.count >= 1 {
                self.ae_comp = e.i32_at(0);
                self.frame = frame;
            }
        }
        if let Ok(e) = find(meta, TAG_LENS_FOCUS_DISTANCE) {
            if e.ty == CAM_META_FLOAT && e.count >= 1 {
                let fd = e.f32_at(0);
                if fd.is_finite() && fd >= 0.0 {
                    self.focus_distance = Some(fd);
                    self.frame = frame;
                }
            }
        }
    }
}

/// Tracks queued and in-flight still capture requests on `STILL_STREAM` (adapted from PR #291 `StillPlan`).
#[derive(Debug, Default)]
pub struct StillPlan {
    asks: std::collections::VecDeque<(i32, u32)>,
    armed: Option<(i32, u32)>,
    inflight: Vec<(u32, i32, u32)>,
}

impl StillPlan {
    pub const fn new() -> Self {
        Self { asks: std::collections::VecDeque::new(), armed: None, inflight: Vec::new() }
    }

    /// Enqueues a still request `(bias_milli, tag)`, keeping at most [`STILL_ASKS_MAX`] pending asks.
    pub fn ask(&mut self, bias_milli: i32, tag: u32) {
        if self.asks.len() >= STILL_ASKS_MAX {
            self.asks.pop_front();
        }
        self.asks.push_back((bias_milli, tag));
    }

    /// Arms the oldest queued still when none is armed and a still buffer is free.
    pub fn arm(&mut self, buffer_free: bool) -> Option<(i32, u32)> {
        if self.armed.is_some() || !buffer_free {
            return None;
        }
        self.armed = self.asks.pop_front();
        self.armed
    }

    /// Binds the armed still to capture request `frame` and returns `(bias_milli, tag)`.
    pub fn attach(&mut self, frame: u32) -> Option<(i32, u32)> {
        let (bias, tag) = self.armed.take()?;
        self.inflight.retain(|&(f, _, _)| (frame.wrapping_sub(f) as i32) < 64);
        self.inflight.push((frame, bias, tag));
        Some((bias, tag))
    }

    /// Re-queues an in-flight still at the front if `processCaptureRequest` failed to send `frame`.
    pub fn unsent(&mut self, frame: u32) {
        if let Some(i) = self.inflight.iter().position(|&(f, _, _)| f == frame) {
            let (_, bias, tag) = self.inflight.swap_remove(i);
            self.asks.push_front((bias, tag));
        }
    }

    /// Completes the still bound to `frame`, returning `(bias_milli, tag)`.
    pub fn done(&mut self, frame: u32) -> Option<(i32, u32)> {
        let i = self.inflight.iter().position(|&(f, _, _)| f == frame)?;
        let (_, bias, tag) = self.inflight.swap_remove(i);
        Some((bias, tag))
    }

    /// Number of in-flight still requests awaiting completion from the HAL.
    pub fn inflight(&self) -> usize {
        self.inflight.len()
    }
}

/// Bounded exponential backoff on consecutive HAL start failures (250 ms .. 5 s; PR #291 `StartBackoff`).
#[derive(Debug, Default)]
pub struct StartBackoff {
    failures: u32,
    until: Option<std::time::Instant>,
}

impl StartBackoff {
    pub fn check(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        self.until.and_then(|u| u.checked_duration_since(now))
    }

    pub fn fail(&mut self, now: std::time::Instant) -> (u32, std::time::Duration) {
        self.failures = self.failures.saturating_add(1);
        let shift = (self.failures - 1).min(5);
        let wait = std::time::Duration::from_millis((250u64 << shift).min(5_000));
        self.until = Some(now + wait);
        (self.failures, wait)
    }

    pub fn reset(&mut self) {
        self.failures = 0;
        self.until = None;
    }
}

#[cfg(target_os = "android")]
pub use ffi::{restore_cameraserver, HalBackend};

#[cfg(not(target_os = "android"))]
pub fn restore_cameraserver() {}

#[cfg(target_os = "android")]
mod ffi;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn preview_retry_only_matches_explicit_hal_configuration_refusal() {
        for status in [1, 4] {
            assert!(preview_configuration_refused(CallFailure::Service { exception: -8, status }));
        }
        for status in [0, 2, 3, 5, 6] {
            assert!(!preview_configuration_refused(CallFailure::Service { exception: -8, status }));
        }
        for status in [1, 4] {
            assert!(!preview_configuration_refused(CallFailure::Service { exception: -1, status }));
        }
        assert!(!preview_configuration_refused(CallFailure::Transport));
    }

    /// A parcel of 4-byte words in memory: i32 one word, i64 two, a bool a word, a string or byte array its length
    /// and its bytes padded to a word, a descriptor a word.
    #[derive(Default)]
    pub struct Fake {
        pub data: Vec<u8>,
        pub at: usize,
    }

    impl Fake {
        fn put(&mut self, bytes: &[u8]) {
            let padded = bytes.len().div_ceil(4) * 4;
            if self.data.len() < self.at + padded {
                self.data.resize(self.at + padded, 0);
            }
            self.data[self.at..self.at + bytes.len()].copy_from_slice(bytes);
            self.at += padded;
        }
        fn take(&mut self, n: usize) -> Option<&[u8]> {
            let padded = n.div_ceil(4) * 4;
            if self.at + padded > self.data.len() {
                return None;
            }
            let at = self.at;
            self.at += padded;
            Some(&self.data[at..at + n])
        }
        /// Back to the start, for reading what was written.
        pub fn rewind(&mut self) -> &mut Self {
            self.at = 0;
            self
        }
    }

    impl Parcel for Fake {
        fn position(&mut self) -> i32 {
            self.at as i32
        }
        fn set_position(&mut self, at: i32) -> bool {
            if at < 0 || at as usize > self.data.len() {
                return false;
            }
            self.at = at as usize;
            true
        }
        fn write_i32(&mut self, v: i32) {
            self.put(&v.to_le_bytes())
        }
        fn write_i64(&mut self, v: i64) {
            self.put(&v.to_le_bytes())
        }
        fn write_bool(&mut self, v: bool) {
            self.write_i32(i32::from(v))
        }
        fn write_string(&mut self, s: &str) {
            self.write_i32(s.len() as i32);
            self.put(s.as_bytes())
        }
        fn write_bytes(&mut self, b: &[u8]) {
            self.write_i32(b.len() as i32);
            self.put(b)
        }
        fn write_i32_array(&mut self, a: &[i32]) {
            self.write_i32(a.len() as i32);
            for &v in a {
                self.write_i32(v);
            }
        }
        fn write_fd(&mut self, fd: i32) {
            self.write_i32(fd)
        }
        fn read_i32(&mut self) -> Option<i32> {
            self.take(4).map(|b| i32::from_le_bytes(b.try_into().unwrap()))
        }
        fn read_i64(&mut self) -> Option<i64> {
            self.take(8).map(|b| i64::from_le_bytes(b.try_into().unwrap()))
        }
        fn read_bool(&mut self) -> Option<bool> {
            self.read_i32().map(|v| v != 0)
        }
        fn read_string(&mut self) -> Option<String> {
            let n = self.read_i32()?;
            if n < 0 {
                return Some(String::new());
            }
            if n > 256 {
                return None;
            }
            self.take(n as usize).map(|b| String::from_utf8_lossy(b).into_owned())
        }
        fn read_bytes(&mut self) -> Option<Vec<u8>> {
            let n = usize::try_from(self.read_i32()?).ok()?;
            self.take(n).map(<[u8]>::to_vec)
        }
        fn read_fd(&mut self) -> Option<i32> {
            self.read_i32()
        }
    }

    #[test]
    fn parcelables_carry_their_size() {
        let mut p = Fake::default();
        let s = put_begin(&mut p);
        p.write_i64(7);
        put_end(&mut p, s);
        p.write_i32(99);
        p.rewind();
        let end = get_begin(&mut p).unwrap();
        assert_eq!(end, 4 + 4 + 8); // the size counts itself
        assert!(p.set_position(end));
        assert_eq!(p.read_i32(), Some(99));
        // null, and a size that is no size
        let mut p = Fake::default();
        p.write_i32(0);
        p.write_i32(1);
        p.write_i32(2);
        p.rewind();
        assert_eq!(get_begin(&mut p), None);
        assert_eq!(get_begin(&mut p), None);
    }

    #[test]
    fn the_configuration() {
        let mut p = Fake::default();
        write_configuration(&mut p, 1280, 720);
        p.rewind();
        let config_end = get_begin(&mut p).unwrap();
        assert_eq!(p.read_i32(), Some(1)); // one stream
        let stream_end = get_begin(&mut p).unwrap();
        let ints: Vec<_> = (0..5).map(|_| p.read_i32().unwrap()).collect();
        assert_eq!(ints, [0, 0, 1280, 720, 0x23]);
        assert_eq!(p.read_i64(), Some(3)); // CPU_READ_OFTEN
        assert_eq!(p.read_i32(), Some(DATASPACE_JFIF));
        assert!(p.set_position(stream_end));
        assert_eq!(p.read_i32(), Some(0)); // NORMAL_MODE
        assert_eq!(get_metadata(&mut p), Some(Vec::new()));
        assert_eq!((p.read_i32(), p.read_bool(), p.read_i64()), (Some(0), Some(false), Some(0)));
        assert_eq!(p.position(), config_end);
    }

    #[test]
    fn a_request() {
        let handle = NativeHandle { fds: vec![5, 6], ints: vec![1, 2, 3] };
        let mut p = Fake::default();
        write_request(&mut p, 9, &[1, 2, 3, 4, 5], RequestBuffer::Ours { id: 3, handle: Some(&handle) });
        p.rewind();
        assert_eq!(p.read_i32(), Some(1));
        let end = get_begin(&mut p).unwrap();
        assert_eq!((p.read_i32(), p.read_i64()), (Some(9), Some(0)));
        assert_eq!(get_metadata(&mut p), Some(vec![1, 2, 3, 4, 5]));
        assert!(skip_parcelable(&mut p)); // no input buffer
        assert_eq!((p.read_i32(), p.read_i32(), p.read_i32()), (Some(0), Some(0), Some(1)));
        // the output buffer: stream 0, id 3, its handle
        get_begin(&mut p).unwrap();
        assert_eq!((p.read_i32(), p.read_i64()), (Some(0), Some(3)));
        get_begin(&mut p).unwrap();
        assert_eq!((p.read_i32(), p.read_fd(), p.read_fd()), (Some(2), Some(5), Some(6)));
        assert_eq!((p.read_i32(), p.read_i32(), p.read_i32(), p.read_i32()), (Some(3), Some(1), Some(2), Some(3)));
        assert!(p.set_position(end));
        assert_eq!(p.read_i32(), Some(0)); // no caches to remove
    }

    /// A StreamBuffer as the HAL writes one back: stream 0, `id`, no handle, `status`, no fences.
    fn returned_buffer(p: &mut Fake, id: i64, status: i32) {
        let s = put_begin(p);
        p.write_i32(0);
        p.write_i64(id);
        put_handle(p, None);
        p.write_i32(status);
        put_handle(p, None);
        put_handle(p, None);
        put_end(p, s);
    }

    #[test]
    fn results_and_returns() {
        let mut p = Fake::default();
        p.write_i32(2); // two results
        for (frame, ids) in [(4, vec![(1, 0), (2, 1)]), (5, vec![(3, 0)])] {
            let s = put_begin(&mut p);
            p.write_i32(frame);
            p.write_i64(0);
            put_metadata(&mut p, &[0; 6]);
            p.write_i32(ids.len() as i32);
            for (id, status) in ids {
                returned_buffer(&mut p, id, status);
            }
            p.write_i32(77); // a later field, skipped by the size
            put_end(&mut p, s);
        }
        let mut got = Vec::new();
        read_results(p.rewind(), &mut |r| got.push(r));
        let r = |id, frame, picture| Returned { id, frame, picture, result: true };
        assert_eq!(got, [r(1, 4, true), r(2, 4, false), r(3, 5, true)]);
        let mut p = Fake::default();
        p.write_i32(1);
        returned_buffer(&mut p, 2, 0);
        let mut got = Vec::new();
        read_returned(p.rewind(), &mut |r| got.push(r));
        assert_eq!(got, [Returned { id: 2, frame: 0, picture: false, result: false }]);
    }

    #[test]
    fn notify_messages() {
        let mut p = Fake::default();
        p.write_i32(3);
        // a shutter, an error, an unknown tag
        for (tag, fields) in [(1, vec![12i64]), (0, vec![]), (7, vec![])] {
            p.write_i32(1);
            p.write_i32(tag);
            let s = put_begin(&mut p);
            p.write_i32(12); // frame
            if tag == 1 {
                p.write_i64(fields[0] * 1000);
                p.write_i64(0);
            } else {
                p.write_i32(0);
                p.write_i32(1); // a device error
            }
            put_end(&mut p, s);
        }
        let got = read_notify(p.rewind());
        assert_eq!(got, [Notify::Shutter { frame: 12, time: 12000 }, Notify::Error { frame: 12, code: 1 }]);
    }

    #[test]
    fn buffers_asked_for() {
        let mut p = Fake::default();
        p.write_i32(2);
        for (stream, wanted) in [(0, 2), (1, 1)] {
            let s = put_begin(&mut p);
            p.write_i32(stream);
            p.write_i32(wanted);
            put_end(&mut p, s);
        }
        let requests = read_buffer_requests(p.rewind());
        assert_eq!(requests, [(0, 2), (1, 1)]);
        let handle = NativeHandle { fds: vec![9], ints: vec![] };
        let mut buffers = [
            BufferState { held: true, sent: true, stream: 0 },
            BufferState::default(),
            BufferState { held: false, sent: true, stream: 0 },
        ];
        let mut out = Fake::default();
        write_buffer_replies(&mut out, &requests, true, &mut buffers, |_| Some(&handle));
        assert!(buffers.iter().all(|b| b.held && b.sent));
        out.rewind();
        assert_eq!((out.read_i32(), out.read_i32()), (Some(1), Some(2))); // FAILED_PARTIAL, two answers
        get_begin(&mut out).unwrap();
        assert_eq!(
            (out.read_i32(), out.read_i32(), out.read_i32(), out.read_i32()),
            (Some(0), Some(1), Some(1), Some(2))
        );
        // buffer 2 (index 1) with its handle, buffer 3 known already
        get_begin(&mut out).unwrap();
        assert_eq!((out.read_i32(), out.read_i64()), (Some(0), Some(2)));
        get_begin(&mut out).unwrap();
        assert_eq!((out.read_i32(), out.read_fd()), (Some(1), Some(9)));
        // Not running: every answer is STREAM_DISCONNECTED.
        let mut out = Fake::default();
        write_buffer_replies(&mut out, &[(0, 1)], false, &mut [BufferState::default()], |_| None);
        out.rewind();
        out.read_i32();
        out.read_i32();
        get_begin(&mut out).unwrap();
        assert_eq!(
            (out.read_i32(), out.read_i32(), out.read_i32(), out.read_i32()),
            (Some(0), Some(1), Some(0), Some(3))
        );
    }

    #[test]
    fn the_hal_stream() {
        let hal_stream = |with_manager: bool| {
            let mut p = Fake::default();
            p.write_i32(1);
            let s = put_begin(&mut p);
            p.write_i32(0);
            p.write_i32(0x23);
            p.write_i64(0x100);
            p.write_i64(0x3);
            p.write_i32(6);
            p.write_i32(0);
            p.write_string("");
            p.write_bool(false);
            if with_manager {
                p.write_bool(true);
            }
            put_end(&mut p, s);
            p.rewind();
            read_hal_stream(&mut p).unwrap()
        };
        assert_eq!(
            hal_stream(false),
            HalStream { format: 0x23, producer: 0x100, consumer: 3, max_buffers: 6, hal_buffers: false }
        );
        assert!(hal_stream(true).hal_buffers);
        assert_eq!(resolve_alloc_format(0), FORMAT_YCBCR_420_888 as u32);
        assert_eq!(resolve_alloc_format(-1), FORMAT_YCBCR_420_888 as u32);
        assert_eq!(resolve_alloc_format(0x23), 0x23);
        assert!(!resolve_hal_buffers(false, false));
        assert!(resolve_hal_buffers(true, false));
        assert!(resolve_hal_buffers(false, true));
        assert_eq!(camera_id("device@1.1/internal/0"), "0");
        assert_eq!(camera_id("7"), "7");
    }

    #[test]
    fn treble_camera_provider_discovery() {
        let dir = std::env::temp_dir().join(format!("oneios-cam-vintf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.display().to_string();

        // No VINTF files -> standard defaults starting with internal/0 (S24 Ultra first hit unchanged).
        let defs = discover_provider_instances(&root, None);
        assert_eq!(
            defs,
            [
                "android.hardware.camera.provider.ICameraProvider/internal/0",
                "android.hardware.camera.provider.ICameraProvider/legacy/0",
                "android.hardware.camera.provider.ICameraProvider/default",
                "android.hardware.camera.provider.ICameraProvider/internal/1",
                "android.hardware.camera.provider.ICameraProvider/external/0",
                "android.hardware.camera.provider.ICameraProvider/qti/0",
                "android.hardware.camera.provider.ICameraProvider/mtk/0",
                "android.hardware.camera.provider.ICameraProvider/sec/0",
            ]
        );

        // SKU manifest (manifest_sku.xml) and vendor VINTF fragment declaring custom providers.
        let vintf_root = dir.join("vendor/etc/vintf");
        let vintf_dir = vintf_root.join("manifest");
        std::fs::create_dir_all(&vintf_dir).unwrap();
        std::fs::write(
            vintf_root.join("manifest_kalama.xml"),
            "<manifest><hal format=\"aidl\"><name>android.hardware.camera.provider</name>\
             <fqname>ICameraProvider/qti_sku/0</fqname></hal></manifest>",
        )
        .unwrap();
        std::fs::write(
            vintf_dir.join("camera.xml"),
            "<manifest><hal format=\"aidl\"><name>android.hardware.camera.provider</name>\
             <fqname>ICameraProvider/legacy/0</fqname>\
             <interface><name>ICameraProvider</name><instance>mtk/0</instance></interface></hal></manifest>",
        )
        .unwrap();
        let found = discover_provider_instances(&root, None);
        assert_eq!(found[0], "android.hardware.camera.provider.ICameraProvider/qti_sku/0");
        assert_eq!(found[1], "android.hardware.camera.provider.ICameraProvider/legacy/0");
        assert_eq!(found[2], "android.hardware.camera.provider.ICameraProvider/mtk/0");
        assert!(found.contains(&"android.hardware.camera.provider.ICameraProvider/internal/0".to_owned()));

        // Explicit ONEIOS_CAMERA_PROVIDER override always comes first.
        let over = discover_provider_instances(&root, Some("vendor/1"));
        assert_eq!(over[0], "android.hardware.camera.provider.ICameraProvider/vendor/1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn torch_parcels_and_sysfs_scaling() {
        let mut p = Fake::default();
        write_torch_mode(&mut p, true);
        write_torch_mode(&mut p, false);
        write_torch_strength(&mut p, 4);
        write_torch_strength(&mut p, 0); // clamped to 1
        p.rewind();
        assert_eq!(p.read_bool(), Some(true));
        assert_eq!(p.read_bool(), Some(false));
        assert_eq!(p.read_i32(), Some(4));
        assert_eq!(p.read_i32(), Some(1));

        assert_eq!(sysfs_torch_brightness(0, 500), 0);
        assert_eq!(sysfs_torch_brightness(1, 500), 1);
        assert_eq!(sysfs_torch_brightness(500, 500), 250);
        assert_eq!(sysfs_torch_brightness(1000, 500), 500);
        assert_eq!(sysfs_torch_brightness(1500, 500), 500);
        assert_eq!(sysfs_torch_brightness(500, 0), 0);
    }

    #[test]
    fn write_configuration_for_physical_camera() {
        let mut p = Fake::default();
        write_configuration_for(&mut p, 1920, 1080, "58");
        p.rewind();
        let config_end = get_begin(&mut p).unwrap();
        assert_eq!(p.read_i32(), Some(1));
        let stream_end = get_begin(&mut p).unwrap();
        let ints: Vec<_> = (0..5).map(|_| p.read_i32().unwrap()).collect();
        assert_eq!(ints, [0, 0, 1920, 1080, FORMAT_YCBCR_420_888]);
        assert_eq!(p.read_i64(), Some(USAGE_CPU_READ_OFTEN));
        assert_eq!(p.read_i32(), Some(DATASPACE_JFIF));
        assert_eq!(p.read_i32(), Some(0)); // rotation
        assert_eq!(p.read_string().as_deref(), Some("58"));
        assert!(p.set_position(stream_end));
        assert_eq!(p.read_i32(), Some(0)); // NORMAL_MODE
        assert_eq!(get_metadata(&mut p), Some(Vec::new()));
        assert_eq!((p.read_i32(), p.read_bool(), p.read_i64()), (Some(0), Some(false), Some(0)));
        assert_eq!(p.position(), config_end);
    }

    #[test]
    fn physical_camera_ids() {
        use crate::meta::tests::Builder;
        use crate::meta::{CamInfo, CAM_TAG_LOGICAL_MULTI_CAMERA_PHYSICAL_IDS};

        let meta = Builder::new().bytes(CAM_TAG_LOGICAL_MULTI_CAMERA_PHYSICAL_IDS, b"2\x005\x0052\x0058\x00").finish();
        assert_eq!(CamInfo::physical_ids(&meta[..]), vec!["2", "5", "52", "58"]);
    }

    #[test]
    fn a_failed_tracked_torch_off_keeps_the_path_for_retry() {
        let dir = std::env::temp_dir().join(format!("oneios-cam-tracked-torch-{}", std::process::id()));
        let path = "/sys/class/leds/custom/brightness";
        let write_path = dir.join(path.trim_start_matches('/'));
        let root = dir.to_str().unwrap();
        let mut active = Some(path.to_owned());

        // An unavailable control is not a successful OFF.
        assert!(clear_tracked_torch_at(root, &mut active).is_err());
        assert_eq!(active.as_deref(), Some(path));

        std::fs::create_dir_all(write_path.parent().unwrap()).unwrap();
        std::fs::write(&write_path, "18\n").unwrap();
        assert!(clear_tracked_torch_at(root, &mut active).is_ok());
        assert_eq!(std::fs::read_to_string(&write_path).unwrap(), "0\n");
        assert!(active.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn set_sysfs_torch_at_lights_the_switch_on_qualcomm_flash_drivers() {
        let dir = std::env::temp_dir().join(format!("oneios-cam-torch-on-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.display().to_string();
        let t0 = dir.join("sys/class/leds/led:torch_0");
        let sw0 = dir.join("sys/class/leds/led:switch_0");
        for p in [&t0, &sw0] {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(t0.join("brightness"), "10\n").unwrap();
        std::fs::write(t0.join("max_brightness"), "200\n").unwrap();
        std::fs::write(sw0.join("brightness"), "0\n").unwrap();

        // S25-style: the current goes to torch_0 and the switch lights it; the switch is the tracked path.
        let active = set_sysfs_torch_at(&root, 500, None).unwrap();
        assert_eq!(active, format!("{root}/sys/class/leds/led:switch_0/brightness"));
        assert_eq!(std::fs::read_to_string(t0.join("brightness")).unwrap(), "100\n");
        assert_eq!(std::fs::read_to_string(sw0.join("brightness")).unwrap(), "1\n");

        // Off clears the switch and keeps the torch current (issue #121).
        assert_eq!(set_sysfs_torch_at(&root, 0, Some(&active)), None);
        assert_eq!(std::fs::read_to_string(sw0.join("brightness")).unwrap(), "0\n");
        assert_eq!(std::fs::read_to_string(t0.join("brightness")).unwrap(), "100\n");

        // No switch node: the torch brightness itself is the path (other flash drivers).
        std::fs::remove_dir_all(&sw0).unwrap();
        let active = set_sysfs_torch_at(&root, 1000, None).unwrap();
        assert_eq!(active, format!("{root}/sys/class/leds/led:torch_0/brightness"));
        assert_eq!(std::fs::read_to_string(t0.join("brightness")).unwrap(), "200\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn force_sysfs_torch_off_at_keeps_torch_current_beside_a_switch() {
        let dir = std::env::temp_dir().join(format!("oneios-cam-torch-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.display().to_string();

        let t0 = dir.join("sys/class/leds/led:torch_0/brightness");
        let t2 = dir.join("sys/class/leds/led:torch_2/brightness");
        let sw0 = dir.join("sys/class/leds/led:switch_0/brightness");
        let rear = dir.join("sys/class/camera/flash/rear_flash");
        let custom = dir.join("sys/class/leds/custom/brightness");
        for p in [&t0, &t2, &sw0, &rear, &custom] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        std::fs::write(&t0, "150\n").unwrap();
        std::fs::write(&t2, "0\n").unwrap();
        std::fs::write(&sw0, "1\n").unwrap();
        std::fs::write(&rear, "1\n").unwrap();
        std::fs::write(&custom, "80\n").unwrap();

        // A switch node lights the LED: it and rear_flash go to 0, the torch current (One UI's 150) stays.
        assert!(force_sysfs_torch_off_at(&root, Some("/sys/class/leds/custom/brightness")));
        assert_eq!(std::fs::read_to_string(&t0).unwrap().trim(), "150");
        assert_eq!(std::fs::read_to_string(&t2).unwrap().trim(), "0");
        assert_eq!(std::fs::read_to_string(&sw0).unwrap().trim(), "0");
        assert_eq!(std::fs::read_to_string(&rear).unwrap().trim(), "0");
        assert_eq!(std::fs::read_to_string(&custom).unwrap().trim(), "0");

        // Second sweep with no active_path and all nodes already 0 does nothing and returns false.
        assert!(!force_sysfs_torch_off_at(&root, None));
        // No switch node: led:torch_N lights the LED itself and is zeroed.
        std::fs::remove_dir_all(dir.join("sys/class/leds/led:switch_0")).unwrap();
        assert!(force_sysfs_torch_off_at(&root, None));
        assert_eq!(std::fs::read_to_string(&t0).unwrap().trim(), "0");
        assert!(!force_sysfs_torch_off_at(&root, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_configuration_with_session_params_and_v2_return() {
        let params = [0x30u8; 48];
        let mut p = Fake::default();
        write_stream_configuration(
            &mut p,
            &StreamConfigSpec {
                width: 1280,
                height: 720,
                physical_camera_id: "2",
                dataspace: DATASPACE_UNKNOWN,
                session_params: &params,
                stream_config_counter: 7,
                still: None,
            },
        );
        p.rewind();
        let config_end = get_begin(&mut p).unwrap();
        assert_eq!(p.read_i32(), Some(1));
        let stream_end = get_begin(&mut p).unwrap();
        let ints: Vec<_> = (0..5).map(|_| p.read_i32().unwrap()).collect();
        assert_eq!(ints, [0, 0, 1280, 720, FORMAT_YCBCR_420_888]);
        assert_eq!(p.read_i64(), Some(USAGE_CPU_READ_OFTEN));
        assert_eq!(p.read_i32(), Some(DATASPACE_UNKNOWN));
        assert_eq!(p.read_i32(), Some(0)); // rotation
        assert_eq!(p.read_string().as_deref(), Some("2"));
        assert!(p.set_position(stream_end));
        assert_eq!(p.read_i32(), Some(0)); // NORMAL_MODE
        assert_eq!(get_metadata(&mut p).as_deref(), Some(params.as_slice()));
        assert_eq!((p.read_i32(), p.read_bool(), p.read_i64()), (Some(7), Some(false), Some(0)));
        assert_eq!(p.position(), config_end);

        // ConfigureStreamsRet { HalStream[] halStreams } from AIDL v3 configureStreamsV2.
        let mut r = Fake::default();
        let ret_start = put_begin(&mut r);
        r.write_i32(1); // one HalStream
        let hs = put_begin(&mut r);
        r.write_i32(0); // id
        r.write_i32(FORMAT_YCBCR_420_888); // overrideFormat
        r.write_i64(USAGE_CAMERA_OUTPUT as i64); // producerUsage
        r.write_i64(USAGE_CPU_READ_OFTEN); // consumerUsage
        r.write_i32(8); // maxBuffers
        r.write_i32(DATASPACE_UNKNOWN); // overrideDataSpace
        r.write_string(""); // physicalCameraId
        r.write_bool(false); // supportOffline
        r.write_bool(true); // enableHalBufferManager
        put_end(&mut r, hs);
        put_end(&mut r, ret_start);
        r.rewind();
        let parsed = read_configure_streams_ret(&mut r).expect("ConfigureStreamsRet");
        assert_eq!(
            parsed,
            HalStream {
                format: FORMAT_YCBCR_420_888,
                producer: USAGE_CAMERA_OUTPUT as i64,
                consumer: USAGE_CPU_READ_OFTEN,
                max_buffers: 8,
                hal_buffers: true,
            }
        );
    }

    #[test]
    fn configure_stream_plan_prefers_v2_on_aidl_v3_session_configurable() {
        let v3 = configure_stream_plan(3, true, true);
        assert_eq!(v3[0], ConfigureAttempt { use_v2: true, dataspace: DATASPACE_UNKNOWN, use_session_params: true });
        assert!(v3.iter().any(|a| !a.use_v2 && a.dataspace == DATASPACE_JFIF && !a.use_session_params));

        // AIDL v2 (S24 Ultra: session v2, session_cfg=0) MUST try proven (DATASPACE_JFIF, empty sessionParams) first.
        let v2 = configure_stream_plan(2, false, true);
        assert!(v2.iter().all(|a| !a.use_v2));
        assert_eq!(v2[0], ConfigureAttempt { use_v2: false, dataspace: DATASPACE_JFIF, use_session_params: false });
        assert!(v2.iter().any(|a| !a.use_v2 && a.dataspace == DATASPACE_UNKNOWN && a.use_session_params));

        let no_params = configure_stream_plan(3, false, false);
        assert!(no_params.iter().all(|a| !a.use_v2 && !a.use_session_params));
        assert_eq!(
            no_params[0],
            ConfigureAttempt { use_v2: false, dataspace: DATASPACE_JFIF, use_session_params: false }
        );

        assert!(configure_attempt_retryable(CallFailure::Transport, true));
        assert!(!configure_attempt_retryable(CallFailure::Transport, false));
        assert!(configure_attempt_retryable(CallFailure::Service { exception: -8, status: 1 }, false));
        assert!(configure_attempt_retryable(CallFailure::Service { exception: -8, status: 4 }, false));
        assert!(configure_attempt_retryable(CallFailure::Service { exception: -8, status: 6 }, false));
        assert!(!configure_attempt_retryable(CallFailure::Service { exception: -8, status: 2 }, true));
        assert!(!configure_attempt_retryable(CallFailure::Service { exception: -8, status: 5 }, true));
    }

    #[test]
    fn still_stream_config_request_buffer_replies_and_plan() {
        let mut p = Fake::default();
        write_stream_configuration(
            &mut p,
            &StreamConfigSpec {
                width: 1280,
                height: 720,
                physical_camera_id: "",
                dataspace: DATASPACE_JFIF,
                session_params: &[],
                stream_config_counter: 0,
                still: Some((1920, 1080)),
            },
        );
        p.rewind();
        let config_end = get_begin(&mut p).unwrap();
        assert_eq!(p.read_i32(), Some(2)); // preview + still
        let s0_end = get_begin(&mut p).unwrap();
        assert_eq!((p.read_i32(), p.read_i32(), p.read_i32(), p.read_i32()), (Some(0), Some(0), Some(1280), Some(720)));
        assert!(p.set_position(s0_end));
        let s1_end = get_begin(&mut p).unwrap();
        assert_eq!(
            (p.read_i32(), p.read_i32(), p.read_i32(), p.read_i32()),
            (Some(STILL_STREAM), Some(0), Some(1920), Some(1080))
        );
        assert!(p.set_position(s1_end));
        assert_eq!(p.read_i32(), Some(0)); // NORMAL_MODE
        assert_eq!(get_metadata(&mut p), Some(Vec::new()));
        assert_eq!((p.read_i32(), p.read_bool(), p.read_i64()), (Some(0), Some(false), Some(0)));
        assert_eq!(p.position(), config_end);

        // Two-stream HalStream[] reply parsing.
        let mut r = Fake::default();
        r.write_i32(2);
        for (id, max_b) in [(0, 6), (STILL_STREAM, 2)] {
            let s = put_begin(&mut r);
            r.write_i32(id);
            r.write_i32(FORMAT_YCBCR_420_888);
            r.write_i64(USAGE_CAMERA_OUTPUT as i64);
            r.write_i64(USAGE_CPU_READ_OFTEN);
            r.write_i32(max_b);
            r.write_i32(DATASPACE_JFIF);
            r.write_string("");
            r.write_bool(false);
            r.write_bool(true);
            put_end(&mut r, s);
        }
        let streams = read_hal_streams(r.rewind()).expect("two HalStreams");
        assert_eq!(streams.len(), 2);
        assert_eq!((streams[0].0, streams[0].1.max_buffers), (0, 6));
        assert_eq!((streams[1].0, streams[1].1.max_buffers), (STILL_STREAM, 2));

        // write_still_request targets both stream 0 and STILL_STREAM.
        let mut req = Fake::default();
        write_still_request(
            &mut req,
            17,
            &[],
            RequestBuffer::Ours { id: 1, handle: None },
            RequestBuffer::Ours { id: 5, handle: None },
        );
        req.rewind();
        assert_eq!(req.read_i32(), Some(1));
        let req_end = get_begin(&mut req).unwrap();
        assert_eq!((req.read_i32(), req.read_i64()), (Some(17), Some(0)));
        assert_eq!(get_metadata(&mut req), Some(Vec::new()));
        assert!(skip_parcelable(&mut req));
        assert_eq!((req.read_i32(), req.read_i32(), req.read_i32()), (Some(0), Some(0), Some(2)));
        let b0_end = get_begin(&mut req).unwrap();
        assert_eq!((req.read_i32(), req.read_i64()), (Some(0), Some(1)));
        assert!(req.set_position(b0_end));
        let b1_end = get_begin(&mut req).unwrap();
        assert_eq!((req.read_i32(), req.read_i64()), (Some(STILL_STREAM), Some(5)));
        assert!(req.set_position(b1_end));
        assert!(req.set_position(req_end));

        // write_buffer_replies hands out stream 1 buffers only for stream 1 requests.
        let mut bufs = [
            BufferState { held: false, sent: true, stream: 0 },
            BufferState { held: false, sent: true, stream: STILL_STREAM },
        ];
        let mut out = Fake::default();
        write_buffer_replies(&mut out, &[(STILL_STREAM, 1)], true, &mut bufs, |_| None);
        assert!(!bufs[0].held);
        assert!(bufs[1].held);

        // StillPlan arm -> attach -> unsent -> re-arm -> attach -> done.
        let mut plan = StillPlan::new();
        plan.ask(-2000, 77);
        assert_eq!(plan.arm(false), None);
        assert_eq!(plan.arm(true), Some((-2000, 77)));
        assert_eq!(plan.attach(10), Some((-2000, 77)));
        assert_eq!(plan.inflight(), 1);
        plan.unsent(10);
        assert_eq!(plan.inflight(), 0);
        assert_eq!(plan.arm(true), Some((-2000, 77)));
        assert_eq!(plan.attach(11), Some((-2000, 77)));
        assert_eq!(plan.done(11), Some((-2000, 77)));
        assert_eq!(plan.inflight(), 0);
    }

    #[test]
    fn result_ae_tracks_continuous_inline_metadata() {
        use crate::meta::tests::Builder;
        let meta = Builder::new().i32s(TAG_SENSOR_SENSITIVITY, &[400]).finish();
        let meta = patch_camera_metadata(
            &meta,
            &[
                MetaOverride::i64_val(TAG_SENSOR_EXPOSURE_TIME, 12_500_000),
                MetaOverride::f32_val(TAG_CONTROL_ZOOM_RATIO, 2.0),
            ],
        )
        .unwrap();
        let mut p = Fake::default();
        p.write_i32(1);
        let s = put_begin(&mut p);
        p.write_i32(35);
        p.write_i64(0);
        put_metadata(&mut p, &meta);
        p.write_i32(1);
        returned_buffer(&mut p, 1, 0);
        put_end(&mut p, s);

        let mut ae = ResultAe::default();
        let mut got = Vec::new();
        read_results_with_meta(
            p.rewind(),
            true,
            &mut |frame, _fmq, bytes| ae.update_from_metadata(frame, bytes),
            &mut |r| got.push(r),
        );
        assert_eq!(ae.frame, 35);
        assert_eq!(ae.exposure_ns, 12_500_000);
        assert_eq!(ae.iso, 400);
        assert!((ae.zoom_ratio - 2.0).abs() < 1e-6);
        assert_eq!(got, [Returned { id: 1, frame: 35, picture: true, result: true }]);
    }

    #[test]
    fn patch_camera_metadata_replaces_inserts_sorts_and_preserves_vendor_id() {
        use crate::meta::tests::Builder;
        use crate::meta::{
            find, CAM_META_BYTE, CAM_META_FLOAT, CAM_META_INT32, CAM_META_INT64, CAM_TAG_AE_TARGET_FPS_RANGE,
        };

        let mut base =
            Builder::new().bytes(TAG_CONTROL_AF_MODE, &[4]).i32s(CAM_TAG_AE_TARGET_FPS_RANGE, &[15, 30]).finish();
        let vendor_id = 0x1122_3344_5566_7788u64;
        base[40..48].copy_from_slice(&vendor_id.to_ne_bytes());

        let overrides = [
            MetaOverride::byte(TAG_CONTROL_AF_MODE, 1),
            MetaOverride::f32_val(TAG_CONTROL_ZOOM_RATIO, 2.5),
            MetaOverride::i32s(TAG_CONTROL_AF_REGIONS, &[100, 200, 500, 600, 1000]),
            MetaOverride::i64_val(TAG_SENSOR_EXPOSURE_TIME, 16_666_666),
        ];
        let patched = patch_camera_metadata(&base, &overrides).expect("patched metadata");
        assert_eq!(patched.len() % 8, 0);
        assert_eq!(u32::from_ne_bytes(patched[8..12].try_into().unwrap()), META_FLAG_SORTED);
        assert_eq!(u64::from_ne_bytes(patched[40..48].try_into().unwrap()), vendor_id);

        // Verify entries are strictly sorted ascending by tag.
        let count = u32::from_ne_bytes(patched[12..16].try_into().unwrap()) as usize;
        let entries_start = u32::from_ne_bytes(patched[20..24].try_into().unwrap()) as usize;
        assert_eq!(count, 5);
        let tags: Vec<u32> = (0..count)
            .map(|i| {
                u32::from_ne_bytes(patched[entries_start + i * 16..entries_start + i * 16 + 4].try_into().unwrap())
            })
            .collect();
        assert!(tags.windows(2).all(|w| w[0] < w[1]), "entries must be sorted ascending: {tags:x?}");

        let fps = find(&patched, CAM_TAG_AE_TARGET_FPS_RANGE).unwrap();
        assert_eq!((fps.ty, fps.count, fps.i32_at(0), fps.i32_at(1)), (CAM_META_INT32, 2, 15, 30));
        let af = find(&patched, TAG_CONTROL_AF_MODE).unwrap();
        assert_eq!((af.ty, af.count, af.data[0]), (CAM_META_BYTE, 1, 1));
        let zoom = find(&patched, TAG_CONTROL_ZOOM_RATIO).unwrap();
        assert_eq!((zoom.ty, zoom.count), (CAM_META_FLOAT, 1));
        assert!((zoom.f32_at(0) - 2.5).abs() < 1e-6);
        let reg = find(&patched, TAG_CONTROL_AF_REGIONS).unwrap();
        assert_eq!(
            (reg.ty, reg.count, reg.i32_at(0), reg.i32_at(1), reg.i32_at(2), reg.i32_at(3), reg.i32_at(4)),
            (CAM_META_INT32, 5, 100, 200, 500, 600, 1000)
        );
        let exp = find(&patched, TAG_SENSOR_EXPOSURE_TIME).unwrap();
        assert_eq!((exp.ty, exp.count), (CAM_META_INT64, 1));
        assert_eq!(i64::from_ne_bytes(exp.data[0..8].try_into().unwrap()), 16_666_666);

        // Corrupt / truncated inputs and mismatched override sizes are rejected cleanly.
        assert!(patch_camera_metadata(&base[..12], &overrides).is_none());
        assert!(patch_camera_metadata(
            &base,
            &[MetaOverride { tag: TAG_CONTROL_ZOOM_RATIO, ty: CAM_META_FLOAT, count: 1, data: vec![0, 1] }]
        )
        .is_none());
    }

    #[test]
    fn ordinary_shutter_requests_still_intent_then_restores_preview() {
        use crate::meta::{find, tests::Builder};
        use crate::msg::ControlState;
        let intent = TAG_CONTROL_CAPTURE_INTENT;
        // Different vendor defaults must remain with their own request.
        let vendor = 0x8000_0001;
        let base = Builder::new().bytes(intent, &[1]).bytes(vendor, &[5]).finish();
        let photo_base =
            Builder::new().bytes(intent, &[2]).bytes(vendor, &[7]).bytes(TAG_CONTROL_AE_MODE, &[2]).finish();
        let caps = ControlCaps::for_dimensions(4080, 3060);
        let ctl = ControlState::default();
        for (template, quality) in [(&photo_base[..], 7), (&[][..], 5), (&photo_base[..30], 5)] {
            let (still, preview) = still_and_restore(&base, template, ctl, 0, &caps, 0).unwrap();
            assert_eq!(find(&still, intent).unwrap().data[0], 2);
            assert_eq!(find(&still, vendor).unwrap().data[0], quality);
            assert_eq!(find(&still, TAG_CONTROL_AE_MODE).unwrap().data[0], 1);
            assert_eq!(find(&still, TAG_FLASH_MODE).unwrap().data[0], 0);
            assert_eq!(find(&preview, intent).unwrap().data[0], 1);
            assert_eq!(find(&preview, vendor).unwrap().data[0], 5);
        }
        assert!(still_and_restore(&[], &photo_base, ctl, 0, &caps, 0).is_none());
    }

    #[test]
    fn still_bracket_keeps_lens_and_focus_and_restores_flash_and_ev() {
        use crate::meta::{find, tests::Builder};
        use crate::msg::{CameraControl, ControlState};
        let preview = Builder::new().bytes(TAG_CONTROL_CAPTURE_INTENT, &[1]).finish();
        let photo = Builder::new().bytes(TAG_CONTROL_CAPTURE_INTENT, &[2]).finish();
        let mut caps = ControlCaps::for_dimensions(4000, 3000);
        caps.base_zoom_ratio = 3.0;
        let mut ctl = ControlState::default();
        ctl.apply(CameraControl::AfMode(1));
        ctl.apply(CameraControl::FlashMode(1));
        ctl.apply(CameraControl::AeBiasMilliEv(-1000));
        let (still, restore) = still_and_restore(&preview, &photo, ctl, 0, &caps, 1000).unwrap();
        for (settings, ev, flash) in [(&still, 3, 1), (&restore, -3, 0)] {
            assert_eq!(find(settings, TAG_CONTROL_AF_MODE).unwrap().data[0], 1);
            assert_eq!(find(settings, TAG_CONTROL_AE_EXPOSURE_COMPENSATION).unwrap().i32_at(0), ev);
            assert_eq!(find(settings, TAG_FLASH_MODE).unwrap().data[0], flash);
            assert!((find(settings, TAG_CONTROL_ZOOM_RATIO).unwrap().f32_at(0) - 3.0).abs() < 1e-6);
        }
    }

    #[test]
    fn build_control_settings_encodes_af_ae_zoom_flash_and_idle_reset() {
        use crate::meta::find;
        use crate::meta::tests::Builder;
        use crate::msg::{CameraControl, CaptureIntent, ControlState, MeteringRegion};

        let base = Builder::new().bytes(TAG_CONTROL_AF_MODE, &[4]).bytes(TAG_CONTROL_AE_MODE, &[1]).finish();
        let mut st = ControlState::default();
        st.apply(CameraControl::AfMode(1));
        st.apply(CameraControl::AfTrigger(1));
        st.apply(CameraControl::AfRegion(MeteringRegion { x0: 4000, y0: 2000, x1: 6000, y1: 4000, weight: 900 }));
        st.apply(CameraControl::AeBiasMilliEv(1500));
        st.apply(CameraControl::AeLock(true));
        st.apply(CameraControl::ZoomRatio(3.0));
        st.apply(CameraControl::FlashMode(1));

        let buf = build_control_settings(&base, &st, 0, 4000, 3000, false).expect("settings");
        assert_eq!(find(&buf, TAG_CONTROL_AF_MODE).unwrap().data[0], 1);
        assert_eq!(find(&buf, TAG_CONTROL_AF_TRIGGER).unwrap().data[0], 1);
        let af_r = find(&buf, TAG_CONTROL_AF_REGIONS).unwrap();
        assert_eq!(af_r.count, 5);
        assert_eq!(
            (af_r.i32_at(0), af_r.i32_at(1), af_r.i32_at(2), af_r.i32_at(3), af_r.i32_at(4)),
            (1600, 600, 2400, 1200, 900)
        );
        assert_eq!(find(&buf, TAG_CONTROL_AE_LOCK).unwrap().data[0], 1);
        assert_eq!(find(&buf, TAG_CONTROL_AE_EXPOSURE_COMPENSATION).unwrap().i32_at(0), 5); // +1.5 EV / (1/3 EV)
        assert!((find(&buf, TAG_CONTROL_ZOOM_RATIO).unwrap().f32_at(0) - 3.0).abs() < 1e-6);
        assert_eq!(find(&buf, TAG_CONTROL_AE_MODE).unwrap().data[0], 1); // AE_MODE_ON
        assert_eq!(find(&buf, TAG_FLASH_MODE).unwrap().data[0], 0); // Preview keeps flash off.

        // The dedicated still carries the selected mode, and returning to preview clears it again.
        let caps = ControlCaps::for_dimensions(4000, 3000);
        for (mode, still_ae, still_flash) in [(1, 1, 1), (3, 2, 0)] {
            st.apply(CameraControl::FlashMode(mode));
            let photo = build_settings_for_capture(&base, &st, 0, &caps, false, CaptureIntent::Still).unwrap();
            assert_eq!(find(&photo, TAG_CONTROL_AE_MODE).unwrap().data[0], still_ae);
            assert_eq!(find(&photo, TAG_FLASH_MODE).unwrap().data[0], still_flash);
            let preview = build_control_settings_with_caps(&base, &st, 0, &caps, false).unwrap();
            assert_eq!(find(&preview, TAG_CONTROL_AE_MODE).unwrap().data[0], 1);
            assert_eq!(find(&preview, TAG_FLASH_MODE).unwrap().data[0], 0);
        }

        // Idle reset after one-shot AF trigger explicitly emits AF_TRIGGER = 0.
        st.af_trigger = 0;
        let idle = build_control_settings(&base, &st, 500, 4000, 3000, true).expect("idle settings");
        assert_eq!(find(&idle, TAG_CONTROL_AF_TRIGGER).unwrap().data[0], 0);
        // Active torch_level forces FLASH_MODE_TORCH (2).
        assert_eq!(find(&idle, TAG_FLASH_MODE).unwrap().data[0], 2);
        let torch_photo = build_settings_for_capture(&base, &st, 500, &caps, false, CaptureIntent::Still).unwrap();
        assert_eq!(find(&torch_photo, TAG_FLASH_MODE).unwrap().data[0], 2);

        // Manual focus distance + manual ISO & exposure duration force AF_MODE=0 and AE_MODE=0.
        st.apply(CameraControl::FocusDistance(2.25));
        st.apply(CameraControl::Iso(800));
        st.apply(CameraControl::ExposureDurationNs(10_000_000));
        let manual = build_control_settings(&base, &st, 0, 4000, 3000, false).expect("manual settings");
        assert_eq!(find(&manual, TAG_CONTROL_AF_MODE).unwrap().data[0], 0);
        assert!((find(&manual, TAG_LENS_FOCUS_DISTANCE).unwrap().f32_at(0) - 2.25).abs() < 1e-6);
        assert_eq!(find(&manual, TAG_CONTROL_AE_MODE).unwrap().data[0], 0);
        assert_eq!(find(&manual, TAG_SENSOR_SENSITIVITY).unwrap().i32_at(0), 800);
        let exp = find(&manual, TAG_SENSOR_EXPOSURE_TIME).unwrap();
        assert_eq!(i64::from_ne_bytes(exp.data[0..8].try_into().unwrap()), 10_000_000);
    }

    #[test]
    fn metering_follows_visible_preview_for_af_and_ae_after_rotation() {
        use crate::meta::{find, tests::Builder, CamInfo};
        use crate::msg::{CameraControl, ControlState, MeteringRegion};

        // Boot 27 front: a 16:9 preview rotates 180 degrees before the guest sees it.
        let lens = CamInfo {
            active_array: [0, 0, 4000, 3000],
            max_af_regions: 1,
            max_ae_regions: 1,
            zoom_range: Some((1.0, 8.0)),
            ..Default::default()
        };
        let caps = ControlCaps::from_cam_info(&lens, 1920, 1080);
        let top_left = MeteringRegion { x0: 0, y0: 0, x1: 1000, y1: 1000, weight: 900 };
        let region = top_left.rotate_from_guest(180);
        let mut controls = ControlState::default();
        controls.apply(CameraControl::AfRegion(region));
        controls.apply(CameraControl::AeRegion(region));
        let base = Builder::new().bytes(TAG_CONTROL_AF_MODE, &[4]).finish();
        for zoom in [1.0, 1.585] {
            controls.apply(CameraControl::ZoomRatio(zoom));
            let settings = build_control_settings_with_caps(&base, &controls, 0, &caps, false).unwrap();
            for tag in [TAG_CONTROL_AF_REGIONS, TAG_CONTROL_AE_REGIONS] {
                let r = find(&settings, tag).unwrap();
                assert_eq!([0, 1, 2, 3, 4].map(|i| r.i32_at(i)), [3600, 2400, 4000, 2625, 900]);
            }
            let crop = find(&settings, TAG_SCALER_CROP_REGION).unwrap();
            assert_eq!([0, 1, 2, 3].map(|i| crop.i32_at(i)), lens.active_array);
        }
        // Boot 21 wide, a square preview, and an older crop-only device.
        let mut wide = ControlCaps { active_array: [0, 0, 4080, 3060], preview_size: [1280, 720], ..caps };
        assert_eq!(wide.metering_array(None), [0, 382, 4080, 2295]);
        wide.preview_size = [1080, 1080];
        assert_eq!(wide.metering_array(None), [510, 0, 3060, 3060]);
        wide.zoom_range = None;
        assert_eq!(wide.metering_array(Some(2.0)), [1275, 765, 1530, 1530]);
    }

    #[test]
    fn switching_to_continuous_or_manual_drops_unsent_tap_and_lock_holds_live_distance() {
        use crate::meta::{find, tests::Builder};
        use crate::msg::{CameraControl, ControlState};

        let caps = ControlCaps { min_focus_distance: Some(5.0), af_modes: vec![0, 1, 4], ..Default::default() };
        let base = Builder::new()
            .bytes(TAG_CONTROL_AF_MODE, &[4])
            .bytes(TAG_CONTROL_AF_TRIGGER, &[0])
            .f32s(TAG_LENS_FOCUS_DISTANCE, &[0.0])
            .finish();
        let mut live = ResultAe::default();
        let mut locked = ResultAe::default();
        assert_eq!(live.focus_distance, None);
        let mut tap = ControlState::default();
        tap.apply(CameraControl::AfMode(1));
        tap.apply(CameraControl::AfTrigger(1));
        for (next, mode, fd) in [
            (CameraControl::AfMode(4), 4, 0.0),
            (CameraControl::FocusPosition(0.5), 0, 2.5),
            (CameraControl::AfMode(0), 0, 1.38),
        ] {
            live.update_from_metadata(488, &Builder::new().f32s(TAG_LENS_FOCUS_DISTANCE, &[1.38]).finish());
            let mut updated = tap;
            updated.apply(next);
            locked.capture_locks(&live, &tap, &updated);
            assert_eq!(updated.af_trigger, 0);
            let settings =
                build_control_settings_with_caps(&base, &locked.manual_defaults(updated), 0, &caps, false).unwrap();
            assert_eq!(find(&settings, TAG_CONTROL_AF_TRIGGER).unwrap().data[0], 0);
            assert_eq!(find(&settings, TAG_CONTROL_AF_MODE).unwrap().data[0], mode);
            assert_eq!(find(&settings, TAG_LENS_FOCUS_DISTANCE).unwrap().f32_at(0), fd);
        }
        live.update_from_metadata(489, &base);
        assert_eq!(live.focus_distance, Some(0.0));
        let mut raw = ControlState::default();
        raw.apply(CameraControl::FocusDistance(2.5));
        assert_eq!(ControlCaps { manual_focus_supported: Some(false), ..caps }.focus_settings(&raw), (None, None));
    }

    #[test]
    fn partial_manual_exposure_keeps_the_other_live_value_until_auto_resumes() {
        use crate::meta::{find, tests::Builder};
        use crate::msg::{CameraControl, ControlState};

        let base = Builder::new().bytes(TAG_CONTROL_AE_MODE, &[1]).finish();
        let caps = ControlCaps {
            iso_range: Some((50, 3200)),
            exposure_time_range: Some((100_000, 50_000_000)),
            ..Default::default()
        };
        let mut live = ResultAe::default();
        live.update_from_metadata(
            488,
            &Builder::new()
                .i32s(TAG_SENSOR_SENSITIVITY, &[2023])
                .i64s(TAG_SENSOR_EXPOSURE_TIME, &[29_994_000])
                .finish(),
        );
        for (control, clear, iso, ns) in [
            (CameraControl::Iso(4000), CameraControl::Iso(0), 3200, 29_994_000),
            (CameraControl::ExposureDurationNs(80_000_000), CameraControl::ExposureDurationNs(0), 2023, 50_000_000),
        ] {
            let mut locked = ResultAe::default();
            let mut state = ControlState::default();
            state.apply(control);
            locked.capture_locks(&live, &ControlState::default(), &state);
            let previous = state;
            state.apply(CameraControl::ZoomRatio(1.5));
            locked.capture_locks(&ResultAe::default(), &previous, &state);
            let effective = locked.manual_defaults(state);
            let settings = build_control_settings_with_caps(&base, &effective, 0, &caps, false).unwrap();
            assert_eq!(find(&settings, TAG_CONTROL_AE_MODE).unwrap().data[0], 0);
            assert_eq!(find(&settings, TAG_SENSOR_SENSITIVITY).unwrap().i32_at(0), iso);
            assert_eq!(find(&settings, TAG_SENSOR_EXPOSURE_TIME).unwrap().i64_at(0), ns);
            let auto_only = ControlCaps { manual_exposure_supported: Some(false), ..caps.clone() };
            let fallback = build_control_settings_with_caps(&base, &effective, 0, &auto_only, false).unwrap();
            assert_eq!(find(&fallback, TAG_CONTROL_AE_MODE).unwrap().data[0], 1);
            assert!(find(&fallback, TAG_SENSOR_SENSITIVITY).is_err());
            assert!(find(&fallback, TAG_SENSOR_EXPOSURE_TIME).is_err());
            state.apply(clear);
            assert_eq!(locked.manual_defaults(state).ae_mode, Some(1));
        }
    }

    #[test]
    fn normalized_focus_uses_each_lens_range_and_checks_manual_support() {
        use crate::meta::{find, tests::Builder};
        use crate::msg::{CameraControl, ControlState, ManualFocus};

        let base = Builder::new().bytes(TAG_CONTROL_AF_MODE, &[4]).finish();
        let mut controls = ControlState::default();
        for (position, ultrawide, telephoto) in [(0.0, 20.0, 1.25), (0.6, 8.0, 0.5), (1.0, 0.0, 0.0)] {
            let request = CameraControl::FocusPosition(position);
            assert_eq!(CameraControl::from_msg(&request.to_msg()), Some(request));
            controls.apply(request);
            for (max, expected) in [(20.0, ultrawide), (1.25, telephoto)] {
                let caps = ControlCaps { min_focus_distance: Some(max), af_modes: vec![0, 4], ..Default::default() };
                let settings = build_control_settings_with_caps(&base, &controls, 0, &caps, false).unwrap();
                assert_eq!(find(&settings, TAG_CONTROL_AF_MODE).unwrap().data[0], 0);
                assert!((find(&settings, TAG_LENS_FOCUS_DISTANCE).unwrap().f32_at(0) - expected).abs() < 0.00001);
            }
        }
        for invalid in [f32::NAN, f32::INFINITY, -0.1, 1.01] {
            controls.apply(CameraControl::FocusPosition(invalid));
            assert_eq!(controls.manual_focus, Some(ManualFocus::Position(1.0)));
        }
        for caps in [
            ControlCaps::default(),
            ControlCaps { min_focus_distance: Some(0.0), ..Default::default() },
            ControlCaps { min_focus_distance: Some(1.25), manual_focus_supported: Some(false), ..Default::default() },
            ControlCaps { min_focus_distance: Some(1.25), af_modes: vec![4], ..Default::default() },
        ] {
            let settings = build_control_settings_with_caps(&base, &controls, 0, &caps, false).unwrap();
            assert_eq!(find(&settings, TAG_CONTROL_AF_MODE).unwrap().data[0], 4);
            assert!(find(&settings, TAG_LENS_FOCUS_DISTANCE).is_err());
        }
        controls.apply(CameraControl::FocusDistance(2.25));
        assert_eq!(ControlCaps::default().focus_settings(&controls), (Some(0), Some(2.25)));
        controls.apply(CameraControl::AfMode(4));
        assert_eq!(controls.manual_focus, None);
    }

    #[test]
    fn build_control_settings_with_caps_respects_s24u_ev_step_active_array_and_zoom() {
        use crate::meta::find;
        use crate::meta::tests::Builder;
        use crate::msg::{CameraControl, ControlState, MeteringRegion};

        let base = Builder::new().bytes(TAG_CONTROL_AF_MODE, &[4]).bytes(TAG_CONTROL_AE_MODE, &[1]).finish();
        let caps = ControlCaps {
            active_array: [16, 12, 4000, 3000],
            preview_size: [1440, 1080],
            ae_comp_step: (1, 10), // Samsung 0.1 EV per step
            ae_comp_range: [-20, 20],
            ae_lock_available: true,
            max_ae_regions: 1,
            max_af_regions: 1,
            af_modes: vec![0, 1, 3, 4],
            min_focus_distance: Some(10.0),
            manual_focus_supported: Some(true),
            manual_exposure_supported: Some(true),
            zoom_range: Some((0.6, 100.0)),
            iso_range: Some((50, 3200)),
            exposure_time_range: Some((100_000, 10_000_000_000)),
            base_zoom_ratio: 1.0,
        };
        let mut st = ControlState::default();
        st.apply(CameraControl::AfMode(1));
        st.apply(CameraControl::AfTrigger(1));
        st.apply(CameraControl::AfRegion(MeteringRegion { x0: 2500, y0: 5000, x1: 7500, y1: 10000, weight: 1000 }));
        st.apply(CameraControl::AeBiasMilliEv(1500)); // +1.5 EV -> step 15 at 1/10 EV
        st.apply(CameraControl::ZoomRatio(5.0));

        let buf = build_control_settings_with_caps(&base, &st, 0, &caps, false).expect("s24u settings");
        assert_eq!(find(&buf, TAG_CONTROL_MODE).unwrap().data[0], 1);
        assert_eq!(find(&buf, TAG_CONTROL_AE_EXPOSURE_COMPENSATION).unwrap().i32_at(0), 15);
        let af_r = find(&buf, TAG_CONTROL_AF_REGIONS).unwrap();
        assert_eq!(
            (af_r.i32_at(0), af_r.i32_at(1), af_r.i32_at(2), af_r.i32_at(3), af_r.i32_at(4)),
            (1016, 1512, 3016, 3012, 1000)
        );
        // When CONTROL_ZOOM_RATIO_RANGE is advertised, SCALER_CROP_REGION stays full active array (no double zoom).
        assert!((find(&buf, TAG_CONTROL_ZOOM_RATIO).unwrap().f32_at(0) - 5.0).abs() < 1e-6);
        let crop = find(&buf, TAG_SCALER_CROP_REGION).unwrap();
        assert_eq!((crop.i32_at(0), crop.i32_at(1), crop.i32_at(2), crop.i32_at(3)), (16, 12, 4000, 3000));

        // Base zoom ratio (e.g. logical-parent fallback for Tele5 at 5x) composes cleanly with user zoom.
        let mut tele5_caps = caps.clone();
        tele5_caps.base_zoom_ratio = 5.0;
        let mut tele_st = ControlState::default();
        tele_st.apply(CameraControl::ZoomRatio(2.0));
        let tele_buf = build_control_settings_with_caps(&base, &tele_st, 0, &tele5_caps, false).expect("tele5");
        assert!((find(&tele_buf, TAG_CONTROL_ZOOM_RATIO).unwrap().f32_at(0) - 10.0).abs() < 1e-6);

        // Fixed-focus camera ignores AF_REGIONS / LENS_FOCUS_DISTANCE and clamps AF_MODE to 0.
        let mut ff_caps = caps;
        ff_caps.min_focus_distance = Some(0.0);
        ff_caps.af_modes = vec![0];
        let mut ff_st = ControlState::default();
        ff_st.apply(CameraControl::AfMode(4));
        ff_st.apply(CameraControl::AfRegion(MeteringRegion { x0: 4000, y0: 4000, x1: 6000, y1: 6000, weight: 1000 }));
        let ff_buf = build_control_settings_with_caps(&base, &ff_st, 0, &ff_caps, false).expect("fixed focus");
        assert_eq!(find(&ff_buf, TAG_CONTROL_AF_MODE).unwrap().data[0], 0);
        assert!(find(&ff_buf, TAG_CONTROL_AF_REGIONS).is_err());
    }
}
