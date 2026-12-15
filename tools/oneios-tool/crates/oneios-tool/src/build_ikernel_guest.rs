// SPDX-License-Identifier: MIT

//! `oneios-tool build ikernel guest`: builds and ad-hoc signs iDroid's iOS-side guest helpers
//! (docs/port-handoff/guest.md) and guest/ABI test programs (`scripts/build-guest.sh`) with OneiOS's
//! iOS toolchain (`scripts/ios/ios-clang` + `oneios_ios::sign`), laid out under `guest/` as in the
//! iOS root:
//!
//! - `audio`: CoreAudio server plug-in (`arm64e`, iOS 27.0) -> `guest/Library/Audio/Plug-Ins/HAL/iDroidAudio.driver/`
//! - `camera`: capture provider dylib (`arm64e`, iOS 16.0) -> `guest/System/Library/MediaCapture/ISP.mediacapture`
//! - `clipboard`: foreground UIKit helper (`arm64`, iOS 15.0) -> `guest/usr/local/share/idroid/clip/Payload/Clip.app/`
//! - `dns`: UDP/configd bridge (`arm64e`, iOS 27.0, entitled) -> `guest/usr/libexec/idroid-dns`.
//!   Explicit `--fwprep-ref` keeps the upstream Mach listener required by Go fwprep.
//! - `oneios-app`: OneiOS Companion App (`arm64e`, iOS 27.0, entitled) -> `guest/Applications/OneiOS.app/`
//! - `installer`: app installer daemon (`arm64e`, iOS 27.0, entitled) -> `guest/usr/libexec/idroid-installd`
//! - `tests`: `tests/guest/*.{c,m}`, `aiocheck` and `clockcheck` -> `guest/usr/local/bin/<name>`,
//!   `tests/abi/*.c` -> `guest/usr/local/bin/abi-<name>`
//!
//! Build artifacts and SHA-256 input stamps are cached under `out/ikernel-cache/guest` and shared
//! across runs; independent targets compile and sign in parallel up to `--jobs` (all CPUs by default).

use crate::build_guest::IosEnv;
use crate::build_ikernel::{copy_into_place, ios_allocator, logged, run_parallel, Ctx, GuestPart, Result};
use crate::build_ikernel_gpu::parse_bundle_id;
use oneios_common::job;
use oneios_ios::macho::MachO;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

const DEFAULT_PARTS: [GuestPart; 10] = [
    GuestPart::Audio,
    GuestPart::Camera,
    GuestPart::Clipboard,
    GuestPart::Dns,
    GuestPart::Gpsd,
    GuestPart::UltraIsland,
    GuestPart::OneiosApp,
    GuestPart::Installer,
    GuestPart::Tests,
    GuestPart::Netbench,
];

const SHADER_TESTS: [&str; 4] = ["metaltri", "metalsurf", "metalblur", "metalfetch"];

const INSTALLER_HEADERS: [&str; 3] =
    ["guest/installer/adhoc_sign.h", "guest/installer/install_registration.h", "guest/installer/install_transaction.h"];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GuestUnit {
    pub cache_key: String,
    pub label: String,
    pub sources: Vec<PathBuf>,
    pub extra_inputs: Vec<PathBuf>,
    pub entitlements: Option<PathBuf>,
    pub plist_copy: Option<(PathBuf, PathBuf)>,
    pub dest_rel: PathBuf,
    pub expected_arch: &'static str,
    pub min_ios: String,
    pub target: String,
    pub flags: Vec<String>,
    pub sign_id: String,
}

/// Resolve the guest sub-steps to build in canonical order, deduplicated.
pub(crate) fn resolve_parts(requested: &[GuestPart]) -> Vec<GuestPart> {
    if requested.is_empty() {
        return DEFAULT_PARTS.to_vec();
    }
    DEFAULT_PARTS.into_iter().filter(|part| requested.contains(part)).collect()
}

/// Extra link flags for a `tests/guest/<name>` program (from iDroid's `scripts/build-guest.sh`).
/// Returns `None` when a shader-carrying Metal test needs `metaltri.metallib` and none is available.
pub(crate) fn test_extra_flags(name: &str, metallib: Option<&Path>) -> Option<Vec<String>> {
    match name {
        "surfaceport" => {
            Some(vec!["-framework".into(), "CoreFoundation".into(), "-framework".into(), "IOSurface".into()])
        }
        "metaldev" => Some(vec!["-framework".into(), "Metal".into()]),
        "tone" => Some(vec!["-framework".into(), "AVFAudio".into()]),
        "surfacetiles" => Some(vec!["-framework".into(), "IOSurface".into()]),
        "atxwrite" => Some(vec![
            "-framework".into(),
            "CoreGraphics".into(),
            "-framework".into(),
            "ImageIO".into(),
            "-framework".into(),
            "IOSurface".into(),
        ]),
        n if SHADER_TESTS.contains(&n) => metallib.map(|path| {
            vec![
                "-framework".into(),
                "Metal".into(),
                "-framework".into(),
                "IOSurface".into(),
                format!("-Wl,-sectcreate,__DATA,__metallib,{}", path.display()),
            ]
        }),
        _ => Some(Vec::new()),
    }
}

fn require_file(path: &Path) -> Result<PathBuf> {
    if !path.is_file() {
        return Err(format!("missing required iDroid guest source {}", path.display()));
    }
    Ok(path.to_path_buf())
}

fn replace_once(src: &str, needle: &str, replacement: &str, label: &str) -> Result<String> {
    let mut parts = src.splitn(2, needle);
    let head = parts.next().unwrap();
    let Some(tail) = parts.next() else {
        return Err(format!("guest source patch failed: missing anchor '{label}'"));
    };
    if tail.contains(needle) {
        return Err(format!("guest source patch failed: ambiguous anchor '{label}'"));
    }
    let mut out = String::with_capacity(head.len() + replacement.len() + tail.len());
    out.push_str(head);
    out.push_str(replacement);
    out.push_str(tail);
    Ok(out)
}

/// Patches upstream iDroid's `guest/camera/provider.m` in our build scratch directory (never touching
/// `out/ref/idroid/`) so `ISP.mediacapture`:
/// 1. Resolves `CMCapture.framework/<TARGET>/AVCaptureSession.plist` dynamically (`V54` on iPhone18,2, `D27`, etc.);
/// 2. Suppresses ANE-only SmartStyle/TextureStyle hooks AND boot-time Metal compute-pipeline prewarming
///    (`CMImagingShadersPrecompilation`, `PTEffect`, `CNUShaderPrewarm`, `CMIDemosaicStage`, `BWCoreImageFilterRenderer`,
///    `FigMetalContext`, etc.). Other prewarm paths still run on 24B156, including H13 dotFix.
/// 3. Supplies iOS 27 `ModuleInfo`, `WhiteBalanceGain`, `DeviceMethods` v3 (`request_streams`/`relinquish_streams`),
///    multi-lens stream creation (Wide, Front, Ultrawide, Telephoto), and full camera control (`SetProperty` ->
///    extended `[opcode >= 0x10, len, payload]` packets over `camera.sock` for AF/AE/Bias/ISO/Duration/Zoom/Flash/Torch).
pub(crate) fn patch_camera_provider(source: &str) -> Result<String> {
    let mut out = replace_once(
        source,
        "#import <Foundation/Foundation.h>",
        concat!(
            "#import <Foundation/Foundation.h>\n",
            "#import <objc/runtime.h>\n",
            "#include <Block.h>\n",
            "#include <dispatch/dispatch.h>\n",
            "#include <stdlib.h>\n",
            "#include <string.h>\n",
            "\n",
            "#define ONEIOS_ROLE_WIDE 1u\n",
            "#define ONEIOS_ROLE_FRONT 2u\n",
            "#define ONEIOS_ROLE_ULTRAWIDE 3u\n",
            "#define ONEIOS_ROLE_TELE3 4u\n",
            "#define ONEIOS_ROLE_TELE5 5u\n",
            "\n",
            "#define ONEIOS_OP_SELECT_ROLE 0x10u\n",
            "#define ONEIOS_OP_AF_MODE 0x14u\n",
            "#define ONEIOS_OP_AF_TRIGGER 0x15u\n",
            "#define ONEIOS_OP_AF_REGION 0x16u\n",
            "#define ONEIOS_OP_AE_MODE 0x18u\n",
            "#define ONEIOS_OP_AE_LOCK 0x19u\n",
            "#define ONEIOS_OP_AE_BIAS 0x1Au\n",
            "#define ONEIOS_OP_AE_REGION 0x1Bu\n",
            "#define ONEIOS_OP_ISO 0x1Cu\n",
            "#define ONEIOS_OP_EXPOSURE_DURATION 0x1Du\n",
            "#define ONEIOS_OP_ZOOM 0x1Eu\n",
            "#define ONEIOS_OP_FLASH_MODE 0x1Fu\n",
            "#define ONEIOS_OP_TORCH_LEVEL 0x20u\n",
            "#define ONEIOS_OP_RESET_CONTROLS 0x21u\n",
            "#define ONEIOS_OP_FOCUS_POSITION 0x23u\n",
            "#define ONEIOS_OP_SET_SIZE 0x22u\n",
            "#include <objc/message.h>\n",
            "#include <pthread.h>\n",
            "static NSString *const oneiosSecondaryConfig = @\"SynchronizedStreamsSecondaryStreamConfiguration\";\n",
            "struct StreamState;\n",
            "static pthread_mutex_t g_oneios_active_lock = PTHREAD_MUTEX_INITIALIZER;\n",
            "static struct StreamState *g_oneios_active_stream = NULL;\n",
            "static struct StreamState *oneios_lock_active_stream(int *outFd);\n",
            "static void oneios_unlock_active_stream(struct StreamState *st);\n",
            "extern const void *FigCaptureSynchronizedStreamsGroupGetClassID(void);"
        ),
        "Foundation import",
    )?;
    out = replace_once(
        &out,
        "  bool front;\n  int control; /* fd + 1 while active, zero-initialized by Core Media */",
        concat!(
            "  bool front;\n",
            "  uint8_t role;\n",
            "  uint8_t physicalRole;\n",
            "  CFTypeRef streamObject; // Borrowed while the pump owns the stream.\n",
            "  NSString *portType;\n",
            "  NSString *uniqueID;\n",
            "  uint32_t sensorID;\n",
            "  float zoomFactor;\n",
            "  uint16_t exposureBiasQ8; // Fig linear gain, zero means unset.\n",
            "  int32_t iso;\n",
            "  int64_t exposureDurationNs;\n",
            "  uint8_t aeMode;\n",
            "  bool hasAeMode;\n",
            "  bool aeLocked;\n",
            "  bool hasAeLock;\n",
            "  uint8_t afMode;\n",
            "  bool hasAfMode;\n",
            "  float focusPosition;\n",
            "  bool hasFocusPosition;\n",
            "  uint8_t flashMode;\n",
            "  bool hasFlashMode;\n",
            "  int32_t afRegion[5];\n",
            "  bool hasAfRegion;\n",
            "  int32_t aeRegion[5];\n",
            "  bool hasAeRegion;\n",
            "  int control; /* fd + 1 while active, zero-initialized by Core Media */"
        ),
        "StreamState fields",
    )?;
    out = replace_once(
        &out,
        "static int stream_copy(CFTypeRef o, CFStringRef k, CFAllocatorRef a,\n                       CFTypeRef *out) {",
        concat!(
            "static void oneios_send_ctrl(int fd, uint8_t opcode, const void *payload, uint8_t len) {\n",
            "  if (fd < 0 || len > 64) return;\n",
            "  uint8_t pkt[66];\n",
            "  pkt[0] = opcode;\n",
            "  pkt[1] = len;\n",
            "  if (len > 0 && payload) memcpy(pkt + 2, payload, len);\n",
            "  size_t total = (size_t)len + 2;\n",
            "  size_t sent = 0;\n",
            "  while (sent < total) {\n",
            "    ssize_t n = send(fd, pkt + sent, total - sent, MSG_DONTWAIT);\n",
            "    if (n < 0 && errno == EINTR) continue;\n",
            "    if (n <= 0) break;\n",
            "    sent += (size_t)n;\n",
            "  }\n",
            "}\n",
            "static void oneios_send_u8_ctrl(int fd, uint8_t op, uint8_t v) {\n",
            "  oneios_send_ctrl(fd, op, &v, 1);\n",
            "}\n",
            "static void oneios_send_i32_ctrl(int fd, uint8_t op, int32_t v) {\n",
            "  oneios_send_ctrl(fd, op, &v, 4);\n",
            "}\n",
            "static void oneios_send_u32_ctrl(int fd, uint8_t op, uint32_t v) {\n",
            "  oneios_send_ctrl(fd, op, &v, 4);\n",
            "}\n",
            "static void oneios_send_size_ctrl(int fd, uint32_t w, uint32_t h) {\n",
            "  uint32_t dims[2] = {w, h};\n",
            "  oneios_send_ctrl(fd, ONEIOS_OP_SET_SIZE, dims, 8);\n",
            "}\n",
            "static void oneios_send_f32_ctrl(int fd, uint8_t op, float v) {\n",
            "  oneios_send_ctrl(fd, op, &v, 4);\n",
            "}\n",
            "static void oneios_send_i64_ctrl(int fd, uint8_t op, int64_t v) {\n",
            "  oneios_send_ctrl(fd, op, &v, 8);\n",
            "}\n",
            "static void oneios_send_region_ctrl(int fd, uint8_t op, const int32_t r[5]) {\n",
            "  oneios_send_ctrl(fd, op, r, 20);\n",
            "}\n",
            "static bool oneios_num_double(id obj, double *outVal) {\n",
            "  if (!obj || ![obj isKindOfClass:[NSNumber class]]) return false;\n",
            "  double d = [(NSNumber *)obj doubleValue];\n",
            "  if (isnan(d) || isinf(d)) return false;\n",
            "  if (outVal) *outVal = d;\n",
            "  return true;\n",
            "}\n",
            "static int32_t oneios_norm10k(double v) {\n",
            "  if (v < 0.0) v = 0.0;\n",
            "  if (v > 1.0) v = 1.0;\n",
            "  return (int32_t)llround(v * 10000.0);\n",
            "}\n",
            "static bool oneios_parse_region(CFTypeRef v, int32_t out[5]) {\n",
            "  if (!v || ![(id)v isKindOfClass:[NSDictionary class]]) return false;\n",
            "  NSDictionary *d = (NSDictionary *)v;\n",
            "  NSDictionary *rect = d;\n",
            "  for (NSString *subKey in @[@\"Region\", @\"Rect\", @\"Window\", @\"FocusWindow\", @\"MeteringRect\"]) {\n",
            "    if ([d[subKey] isKindOfClass:[NSDictionary class]]) {\n",
            "      rect = d[subKey];\n",
            "      break;\n",
            "    }\n",
            "  }\n",
            "  double x = 0.0, y = 0.0, w = 0.0, h = 0.0;\n",
            "  bool hasX = oneios_num_double(rect[@\"X\"], &x) || oneios_num_double(rect[@\"x\"], &x);\n",
            "  bool hasY = oneios_num_double(rect[@\"Y\"], &y) || oneios_num_double(rect[@\"y\"], &y);\n",
            "  bool hasW = oneios_num_double(rect[@\"Width\"], &w) || oneios_num_double(rect[@\"width\"], &w)\n",
            "      || oneios_num_double(rect[@\"W\"], &w) || oneios_num_double(rect[@\"w\"], &w);\n",
            "  bool hasH = oneios_num_double(rect[@\"Height\"], &h) || oneios_num_double(rect[@\"height\"], &h)\n",
            "      || oneios_num_double(rect[@\"H\"], &h) || oneios_num_double(rect[@\"h\"], &h);\n",
            "  if (!hasX || !hasY) return false;\n",
            "  if (!hasW || !hasH || w <= 0.0 || h <= 0.0) {\n",
            "    /* Point-of-interest fallback: create a 15%x15% metering box around (x, y). */\n",
            "    double half = 0.075;\n",
            "    double x0 = x - half, y0 = y - half, x1 = x + half, y1 = y + half;\n",
            "    out[0] = oneios_norm10k(x0);\n",
            "    out[1] = oneios_norm10k(y0);\n",
            "    out[2] = oneios_norm10k(x1);\n",
            "    out[3] = oneios_norm10k(y1);\n",
            "  } else {\n",
            "    out[0] = oneios_norm10k(x);\n",
            "    out[1] = oneios_norm10k(y);\n",
            "    out[2] = oneios_norm10k(x + w);\n",
            "    out[3] = oneios_norm10k(y + h);\n",
            "  }\n",
            "  if (out[2] <= out[0]) out[2] = out[0] < 10000 ? out[0] + 1 : 10000;\n",
            "  if (out[3] <= out[1]) out[3] = out[1] < 10000 ? out[1] + 1 : 10000;\n",
            "  double wt = 1000.0;\n",
            "  if (oneios_num_double(rect[@\"Weight\"], &wt) || oneios_num_double(rect[@\"weight\"], &wt)) {\n",
            "    if (wt <= 1.0 && wt > 0.0) wt *= 1000.0;\n",
            "  }\n",
            "  int32_t iw = (int32_t)llround(wt);\n",
            "  out[4] = iw < 0 ? 0 : (iw > 1000 ? 1000 : iw);\n",
            "  return true;\n",
            "}\n",
            "static int64_t oneios_parse_duration_ns(CFTypeRef v) {\n",
            "  if (!v) return 0;\n",
            "  if ([(id)v isKindOfClass:[NSDictionary class]]) {\n",
            "    NSDictionary *d = (NSDictionary *)v;\n",
            "    double val = 0.0, scale = 0.0;\n",
            "    if (oneios_num_double(d[@\"value\"], &val) && oneios_num_double(d[@\"timescale\"], &scale) && scale > 0.0) {\n",
            "      if (val <= 0.0) return 0;\n",
            "      return (int64_t)llround((val / scale) * 1000000000.0);\n",
            "    }\n",
            "    return 0;\n",
            "  }\n",
            "  double num = 0.0;\n",
            "  if (!oneios_num_double((id)v, &num) || num <= 0.0) return 0;\n",
            "  if (num <= 60.0) return (int64_t)llround(num * 1000000000.0);\n",
            "  if (num <= 60000000.0) return (int64_t)llround(num * 1000.0);\n",
            "  return (int64_t)llround(num);\n",
            "}\n",
            "static bool oneios_focus_position_key(CFStringRef key) {\n",
            "  return key && (CFEqual(key, CFSTR(\"FocusPosition\")) || CFEqual(key, CFSTR(\"LensPosition\"))\n",
            "             || CFEqual(key, CFSTR(\"ManualFocusPosition\")));\n",
            "}\n",
            "static void oneios_set_focus_position_locked(struct StreamState *state, int fd, double pos) {\n",
            "  if (!isfinite(pos) || pos < 0.0 || pos > 1.0) return;\n",
            "  state->afMode = 0u;\n",
            "  state->hasAfMode = true;\n",
            "  state->focusPosition = (float)pos;\n",
            "  state->hasFocusPosition = true;\n",
            "  oneios_send_f32_ctrl(fd, ONEIOS_OP_FOCUS_POSITION, state->focusPosition);\n",
            "}\n",
            "// FigImageControl_SetExposureBias writes round(256 * exp2(EV)), including in command dictionaries.\n",
            "// Cache that exact representation so the BW request and its Fig echo produce only one HAL update.\n",
            "static int32_t oneios_bias_milli_ev(uint16_t gain) {\n",
            "  return (int32_t)lround(log2(gain / 256.0) * 1000.0);\n",
            "}\n",
            "static void oneios_set_bias_locked(struct StreamState *state, int fd, double value, bool isGain) {\n",
            "  if (!isfinite(value)) return;\n",
            "  if (isGain) {\n",
            "    if (value < 1 || value > 65535 || value != trunc(value)) return;\n",
            "  } else {\n",
            "    if (value < -8 || value > 8) return;\n",
            "    value = fmin(65535.0, round(256.0 * exp2(value)));\n",
            "  }\n",
            "  uint16_t gain = (uint16_t)value;\n",
            "  if (state->exposureBiasQ8 == gain) return;\n",
            "  state->exposureBiasQ8 = gain;\n",
            "  oneios_send_i32_ctrl(fd, ONEIOS_OP_AE_BIAS, oneios_bias_milli_ev(gain));\n",
            "}\n",
            "static void oneios_auto_focus_locked(struct StreamState *state, int fd, bool continuous, const int32_t *region) {\n",
            "  uint8_t mode = continuous ? 4u : 1u;\n",
            "  if (!state->hasAfMode || state->afMode != mode || state->hasFocusPosition) {\n",
            "    state->afMode = mode;\n",
            "    state->hasAfMode = true;\n",
            "    state->hasFocusPosition = false;\n",
            "    oneios_send_u8_ctrl(fd, ONEIOS_OP_AF_MODE, mode);\n",
            "  }\n",
            "  if (region && (!state->hasAfRegion || memcmp(state->afRegion, region, sizeof(state->afRegion)))) {\n",
            "    memcpy(state->afRegion, region, sizeof(state->afRegion));\n",
            "    state->hasAfRegion = true;\n",
            "    oneios_send_region_ctrl(fd, ONEIOS_OP_AF_REGION, region);\n",
            "  }\n",
            "  // START is an edge, even at the same point. The helper returns it to IDLE itself.\n",
            "  if (!continuous) oneios_send_u8_ctrl(fd, ONEIOS_OP_AF_TRIGGER, 1u);\n",
            "}\n",
            "static void oneios_group_role_locked(struct StreamState *state, int fd, uint8_t role) {\n",
            "  if (state->front || state->role == role) return;\n",
            "  // Both Samsung teles back the same V54 telephoto port. A Fig primary echo must\n",
            "  // not undo the BW zoom hook's 5x switch. The hook also handles zooming back out.\n",
            "  if (state->role == ONEIOS_ROLE_TELE5 && role == ONEIOS_ROLE_TELE3) return;\n",
            "  state->role = role;\n",
            "  state->zoomFactor = 1.0f;\n",
            "  if (fd >= 0) oneios_send_u8_ctrl(fd, ONEIOS_OP_SELECT_ROLE, role);\n",
            "}\n",
            "static void oneios_replay_controls_locked(struct StreamState *state, int fd) {\n",
            "  if (fd < 0) return;\n",
            "  if (state->hasAfMode && !state->hasFocusPosition) oneios_send_u8_ctrl(fd, ONEIOS_OP_AF_MODE, state->afMode);\n",
            "  if (state->hasAfRegion) oneios_send_region_ctrl(fd, ONEIOS_OP_AF_REGION, state->afRegion);\n",
            "  if (state->hasFocusPosition) oneios_send_f32_ctrl(fd, ONEIOS_OP_FOCUS_POSITION, state->focusPosition);\n",
            "  if (state->hasAeMode) oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_MODE, state->aeMode);\n",
            "  if (state->hasAeLock) oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_LOCK, state->aeLocked ? 1u : 0u);\n",
            "  if (state->exposureBiasQ8)\n",
            "    oneios_send_i32_ctrl(fd, ONEIOS_OP_AE_BIAS, oneios_bias_milli_ev(state->exposureBiasQ8));\n",
            "  if (state->hasAeRegion) oneios_send_region_ctrl(fd, ONEIOS_OP_AE_REGION, state->aeRegion);\n",
            "  if (state->iso > 0) oneios_send_i32_ctrl(fd, ONEIOS_OP_ISO, state->iso);\n",
            "  if (state->exposureDurationNs > 0)\n",
            "    oneios_send_i64_ctrl(fd, ONEIOS_OP_EXPOSURE_DURATION, state->exposureDurationNs);\n",
            "  if (state->zoomFactor > 0.0f && fabsf(state->zoomFactor - 1.0f) > 0.001f) {\n",
            "    uint32_t zm = (uint32_t)lroundf(state->zoomFactor * 1000.0f);\n",
            "    oneios_send_u32_ctrl(fd, ONEIOS_OP_ZOOM, zm < 500u ? 500u : zm);\n",
            "  }\n",
            "  if (state->hasFlashMode) oneios_send_u8_ctrl(fd, ONEIOS_OP_FLASH_MODE, state->flashMode);\n",
            "  if (state->torchLevel > 0.0f) {\n",
            "    uint32_t tm = (uint32_t)lroundf(state->torchLevel * 1000.0f);\n",
            "    oneios_send_u32_ctrl(fd, ONEIOS_OP_TORCH_LEVEL, tm > 1000u ? 1000u : tm);\n",
            "  }\n",
            "}\n",
            "static void oneios_handle_control_set(struct StreamState *state, CFStringRef k, CFTypeRef v) {\n",
            "  if (!state->lockInit || !k) return;\n",
            "  double d = 0.0;\n",
            "  int32_t region[5] = {0};\n",
            "  pthread_mutex_lock(&state->lock);\n",
            "  int fd = state->control ? state->control - 1 : -1;\n",
            "  if (CFEqual(k, CFSTR(\"ZoomFactor\")) || CFEqual(k, CFSTR(\"VideoZoomFactor\"))) {\n",
            "    if (oneios_num_double((id)v, &d) && d > 0.0) {\n",
            "      float z = (float)(d < 0.5 ? 0.5 : (d > 100.0 ? 100.0 : d));\n",
            "      state->zoomFactor = z;\n",
            "      oneios_send_u32_ctrl(fd, ONEIOS_OP_ZOOM, (uint32_t)lroundf(z * 1000.0f));\n",
            "    }\n",
            "  } else if (CFEqual(k, CFSTR(\"AutoFocusMode\")) || CFEqual(k, CFSTR(\"FocusMode\"))) {\n",
            "    if (oneios_num_double((id)v, &d)) {\n",
            "      int iosMode = (int)llround(d);\n",
            "      uint8_t af = (iosMode == 0) ? 0u : ((iosMode == 1) ? 1u : 4u);\n",
            "      if (!state->hasAfMode || state->afMode != af || (af && state->hasFocusPosition)) {\n",
            "        state->afMode = af;\n",
            "        state->hasAfMode = true;\n",
            "        if (af) state->hasFocusPosition = false;\n",
            "        oneios_send_u8_ctrl(fd, ONEIOS_OP_AF_MODE, af);\n",
            "      }\n",
            "    }\n",
            "  } else if (CFEqual(k, CFSTR(\"AutoFocusNow\")) || CFEqual(k, CFSTR(\"FocusNow\"))) {\n",
            "    oneios_auto_focus_locked(state, fd, false, oneios_parse_region(v, region) ? region : NULL);\n",
            "  } else if (CFEqual(k, CFSTR(\"ContinuousAutoFocusNow\"))) {\n",
            "    oneios_auto_focus_locked(state, fd, true, oneios_parse_region(v, region) ? region : NULL);\n",
            "  } else if (CFEqual(k, CFSTR(\"LockAFNow\"))) {\n",
            "    state->afMode = 0u;\n",
            "    state->hasAfMode = true;\n",
            "    oneios_send_u8_ctrl(fd, ONEIOS_OP_AF_TRIGGER, 2u);\n",
            "    oneios_send_u8_ctrl(fd, ONEIOS_OP_AF_MODE, 0u);\n",
            "  } else if (CFEqual(k, CFSTR(\"AFWindowParams\")) || CFEqual(k, CFSTR(\"FocusPointOfInterest\"))) {\n",
            "    if (oneios_parse_region(v, region) && (!state->hasAfRegion || memcmp(state->afRegion, region, sizeof(region)))) {\n",
            "      memcpy(state->afRegion, region, sizeof(region));\n",
            "      state->hasAfRegion = true;\n",
            "      oneios_send_region_ctrl(fd, ONEIOS_OP_AF_REGION, region);\n",
            "    }\n",
            "  } else if (CFEqual(k, CFSTR(\"RegionOfInterestForCameraControls\"))) {\n",
            "    if (oneios_parse_region(v, region)) {\n",
            "      // A START in continuous AF locks the previous focus. A tap needs an AUTO scan.\n",
            "      oneios_auto_focus_locked(state, fd, false, region);\n",
            "      memcpy(state->aeRegion, region, sizeof(region));\n",
            "      state->hasAeRegion = true;\n",
            "      oneios_send_region_ctrl(fd, ONEIOS_OP_AE_REGION, region);\n",
            "    }\n",
            "  } else if (oneios_focus_position_key(k)) {\n",
            "    if (oneios_num_double((id)v, &d)) oneios_set_focus_position_locked(state, fd, d);\n",
            "  } else if (CFEqual(k, CFSTR(\"ExposureBias\")) || CFEqual(k, CFSTR(\"ExposureTargetBias\"))\n",
            "             || CFEqual(k, CFSTR(\"SetExposureBias\"))) {\n",
            "    bool isGain = CFEqual(k, CFSTR(\"ExposureBias\"));\n",
            "    id evObj = (id)v;\n",
            "    if ([evObj isKindOfClass:[NSDictionary class]]) {\n",
            "      NSDictionary *ed = (NSDictionary *)evObj;\n",
            "      if (ed[@\"ExposureBias\"]) isGain = true;\n",
            "      else if (ed[@\"ExposureTargetBias\"]) isGain = false;\n",
            "      evObj = ed[@\"ExposureBias\"] ?: ed[@\"ExposureTargetBias\"] ?: ed[@\"Bias\"] ?: ed[@\"Value\"];\n",
            "    }\n",
            "    if (oneios_num_double(evObj, &d)) oneios_set_bias_locked(state, fd, d, isGain);\n",
            "  } else if (CFEqual(k, CFSTR(\"ExposureMode\")) || CFEqual(k, CFSTR(\"AEMode\"))) {\n",
            "    if (oneios_num_double((id)v, &d)) {\n",
            "      int iosMode = (int)llround(d);\n",
            "      if (iosMode == 0) {\n",
            "        state->aeLocked = true;\n",
            "        state->hasAeLock = true;\n",
            "        oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_LOCK, 1u);\n",
            "      } else if (iosMode == 3) {\n",
            "        state->aeMode = 0u;\n",
            "        state->hasAeMode = true;\n",
            "        state->aeLocked = false;\n",
            "        state->hasAeLock = true;\n",
            "        oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_LOCK, 0u);\n",
            "        oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_MODE, 0u);\n",
            "      } else {\n",
            "        state->aeMode = 1u;\n",
            "        state->hasAeMode = true;\n",
            "        state->aeLocked = false;\n",
            "        state->hasAeLock = true;\n",
            "        state->iso = 0;\n",
            "        state->exposureDurationNs = 0;\n",
            "        oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_LOCK, 0u);\n",
            "        oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_MODE, 1u);\n",
            "      }\n",
            "    }\n",
            "  } else if (CFEqual(k, CFSTR(\"LockAENow\"))) {\n",
            "    state->aeLocked = true;\n",
            "    state->hasAeLock = true;\n",
            "    oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_LOCK, 1u);\n",
            "  } else if (CFEqual(k, CFSTR(\"UnlockAENow\"))) {\n",
            "    state->aeLocked = false;\n",
            "    state->hasAeLock = true;\n",
            "    oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_LOCK, 0u);\n",
            "  } else if (CFEqual(k, CFSTR(\"AEWindowParams\")) || CFEqual(k, CFSTR(\"ExposurePointOfInterest\"))) {\n",
            "    if (oneios_parse_region(v, region)) {\n",
            "      memcpy(state->aeRegion, region, sizeof(region));\n",
            "      state->hasAeRegion = true;\n",
            "      oneios_send_region_ctrl(fd, ONEIOS_OP_AE_REGION, region);\n",
            "    }\n",
            "  } else if (CFEqual(k, CFSTR(\"ISO\")) || CFEqual(k, CFSTR(\"ISOSensitivity\")) || CFEqual(k, CFSTR(\"ManualISO\"))) {\n",
            "    if (oneios_num_double((id)v, &d)) {\n",
            "      int32_t iso = d <= 0.0 ? 0 : (int32_t)llround(d);\n",
            "      state->iso = iso;\n",
            "      oneios_send_i32_ctrl(fd, ONEIOS_OP_ISO, iso);\n",
            "    }\n",
            "  } else if (CFEqual(k, CFSTR(\"ExposureDuration\")) || CFEqual(k, CFSTR(\"IntegrationTime\"))\n",
            "             || CFEqual(k, CFSTR(\"ManualExposureDuration\"))) {\n",
            "    int64_t ns = oneios_parse_duration_ns(v);\n",
            "    state->exposureDurationNs = ns;\n",
            "    oneios_send_i64_ctrl(fd, ONEIOS_OP_EXPOSURE_DURATION, ns);\n",
            "  } else if (CFEqual(k, CFSTR(\"FlashMode\"))) {\n",
            "    if (oneios_num_double((id)v, &d)) {\n",
            "      int iosFlash = (int)llround(d);\n",
            "      /* iOS: 0=Off, 1=On/Single, 2=Auto, 3=Torch -> wire: 0=OFF, 1=SINGLE, 2=TORCH, 3=AUTO */\n",
            "      uint8_t fm = (iosFlash == 1) ? 1u : ((iosFlash == 2) ? 3u : ((iosFlash == 3) ? 2u : 0u));\n",
            "      state->flashMode = fm;\n",
            "      state->hasFlashMode = true;\n",
            "      oneios_send_u8_ctrl(fd, ONEIOS_OP_FLASH_MODE, fm);\n",
            "    }\n",
            "  }\n",
            "  pthread_mutex_unlock(&state->lock);\n",
            "}\n",
            "static bool oneios_rect_to_region(CGRect r, int32_t out[5]) {\n",
            "  if (isnan(r.origin.x) || isnan(r.origin.y) || isnan(r.size.width) || isnan(r.size.height)) return false;\n",
            "  if (r.size.width <= 0.0 || r.size.height <= 0.0) {\n",
            "    double half = 0.075;\n",
            "    out[0] = oneios_norm10k(r.origin.x - half);\n",
            "    out[1] = oneios_norm10k(r.origin.y - half);\n",
            "    out[2] = oneios_norm10k(r.origin.x + half);\n",
            "    out[3] = oneios_norm10k(r.origin.y + half);\n",
            "  } else {\n",
            "    out[0] = oneios_norm10k(r.origin.x);\n",
            "    out[1] = oneios_norm10k(r.origin.y);\n",
            "    out[2] = oneios_norm10k(r.origin.x + r.size.width);\n",
            "    out[3] = oneios_norm10k(r.origin.y + r.size.height);\n",
            "  }\n",
            "  if (out[2] <= out[0]) out[2] = out[0] < 10000 ? out[0] + 1 : 10000;\n",
            "  if (out[3] <= out[1]) out[3] = out[1] < 10000 ? out[1] + 1 : 10000;\n",
            "  out[4] = 1000;\n",
            "  return true;\n",
            "}\n",
            "static void oneios_apply_rear_zoom_and_lens_locked(struct StreamState *state, int fd, float totalZoom, float wideBase) {\n",
            "  // A standalone ultra-wide or tele stream reports lens-relative zoom, including 1x at its native FOV.\n",
            "  if (state->front || (wideBase <= 0 && state->physicalRole != ONEIOS_ROLE_WIDE)) {\n",
            "    float z = totalZoom < 1.0f ? 1.0f : (totalZoom > 10.0f ? 10.0f : totalZoom);\n",
            "    state->zoomFactor = z;\n",
            "    oneios_send_u32_ctrl(fd, ONEIOS_OP_ZOOM, (uint32_t)lroundf(z * 1000.0f));\n",
            "    return;\n",
            "  }\n",
            "  float optical = wideBase > 0 ? totalZoom / wideBase : totalZoom;\n",
            "  uint8_t targetRole = state->role ? state->role : ONEIOS_ROLE_WIDE;\n",
            "  float lensZoom = optical;\n",
            "  if (optical < 0.95f) {\n",
            "    targetRole = ONEIOS_ROLE_ULTRAWIDE;\n",
            "    lensZoom = optical / 0.6f;\n",
            "    if (lensZoom < 1.0f) lensZoom = 1.0f;\n",
            "  } else if (optical < 2.95f) {\n",
            "    targetRole = ONEIOS_ROLE_WIDE;\n",
            "    lensZoom = optical;\n",
            "  } else if (optical < 4.95f) {\n",
            "    targetRole = ONEIOS_ROLE_TELE3;\n",
            "    lensZoom = optical / 3.0f;\n",
            "  } else {\n",
            "    targetRole = ONEIOS_ROLE_TELE5;\n",
            "    lensZoom = optical / 5.0f;\n",
            "  }\n",
            "  if (lensZoom < 1.0f) lensZoom = 1.0f;\n",
            "  if (lensZoom > 20.0f) lensZoom = 20.0f;\n",
            "  if (targetRole != state->role) {\n",
            "    state->role = targetRole;\n",
            "    oneios_send_u8_ctrl(fd, ONEIOS_OP_SELECT_ROLE, targetRole);\n",
            "  }\n",
            "  state->zoomFactor = lensZoom;\n",
            "  oneios_send_u32_ctrl(fd, ONEIOS_OP_ZOOM, (uint32_t)lroundf(lensZoom * 1000.0f));\n",
            "}\n",
            "static int stream_copy(CFTypeRef o, CFStringRef k, CFAllocatorRef a,\n",
            "                       CFTypeRef *out) {"
        ),
        "stream_copy declaration",
    )?;
    out = replace_once(
        &out,
        concat!(
            "  NSDictionary *configuration =\n",
            "      @{@\"Width\" : @(state->width),\n",
            "        @\"Height\" : @(state->height),\n",
            "        @\"PixelFormat\" : @0x34323076};\n",
            "  NSDictionary *values = @{\n",
            "    @\"VideoOutputsColorInfo\" :\n",
            "        @{@\"PrimaryScaler\" : empty, @\"StillImage\" : empty},\n",
            "    @\"MultipleOutputSupportEnabled\" : @YES,\n",
            "    @\"VideoOutputConfigurations\" :\n",
            "        @{@\"PrimaryScaler\" : configuration, @\"StillImage\" : configuration},"
        ),
        concat!(
            "  int prevW = state->width > 1920 ? 1920 : state->width;\n",
            "  int prevH = state->height > 1080 ? 1080 : state->height;\n",
            "  // BWFigVideoCaptureStream.m:543 reads each active port before the group has a primary.\n",
            "  // All rear ports share the same cadence. Only the selected lens feeds the NV12 socket.\n",
            "  if (!state->front && [oneiosSecondaryConfig isEqualToString:(NSString *)k]) {\n",
            "    pthread_mutex_lock(&state->lock);\n",
            "    NSDictionary *config = [state->properties[oneiosSecondaryConfig] retain];\n",
            "    pthread_mutex_unlock(&state->lock);\n",
            "    *out = config ? (CFTypeRef)config : CFRetain((CFTypeRef)@{\n",
            "      @\"PrimaryToSecondaryFrameRateRatio\": @1, @\"FrameSkippingEnabled\": @0,\n",
            "      @\"StreamingOutputsEnabled\": @NO, @\"TimeMachineEnabled\": @NO\n",
            "    });\n",
            "    return 0;\n",
            "  }\n",
            "  if (oneios_focus_position_key(k)) {\n",
            "    pthread_mutex_lock(&state->lock);\n",
            "    bool hasPosition = state->hasFocusPosition;\n",
            "    float position = state->focusPosition;\n",
            "    pthread_mutex_unlock(&state->lock);\n",
            "    if (!hasPosition) return -12784;\n",
            "    *out = CFRetain((CFTypeRef) @(position));\n",
            "    return 0;\n",
            "  }\n",
            "  pthread_mutex_lock(&state->lock);\n",
            "  uint16_t biasQ8 = state->exposureBiasQ8 ?: 256u;\n",
            "  pthread_mutex_unlock(&state->lock);\n",
            "  NSDictionary *prevConfig =\n",
            "      @{@\"Width\" : @(prevW),\n",
            "        @\"Height\" : @(prevH),\n",
            "        @\"PixelFormat\" : @0x34323076};\n",
            "  NSDictionary *stillConfig =\n",
            "      @{@\"Width\" : @(state->width),\n",
            "        @\"Height\" : @(state->height),\n",
            "        @\"PixelFormat\" : @0x34323076};\n",
            "  NSDictionary *values = @{\n",
            "    @\"VideoOutputsColorInfo\" :\n",
            "        @{@\"PrimaryScaler\" : empty, @\"StillImage\" : empty},\n",
            "    @\"MultipleOutputSupportEnabled\" : @YES,\n",
            "    @\"VideoOutputConfigurations\" :\n",
            "        @{@\"PrimaryScaler\" : prevConfig, @\"StillImage\" : stillConfig},"
        ),
        "stream_copy preview/still configurations",
    )?;
    out = replace_once(
        &out,
        concat!(
            "    NSDictionary *output = @{\n",
            "      @\"NativeWidth\" : @(state->width),\n",
            "      @\"NativeHeight\" : @(state->height),\n",
            "      @\"SupportedPixelFormats\" : @[ @0x34323076, @0x34323066 ]\n",
            "    };\n",
            "    if (fmt) {\n",
            "      *out = CFRetain((CFTypeRef) @[ @{\n",
            "        @\"SupportedOutputs\" :\n",
            "            @{@\"PrimaryScaler\" : output, @\"StillImage\" : output},"
        ),
        concat!(
            "    NSDictionary *prevOut = @{\n",
            "      @\"NativeWidth\" : @(prevW),\n",
            "      @\"NativeHeight\" : @(prevH),\n",
            "      @\"SupportedPixelFormats\" : @[ @0x34323076, @0x34323066 ]\n",
            "    };\n",
            "    NSDictionary *stillOut = @{\n",
            "      @\"NativeWidth\" : @(state->width),\n",
            "      @\"NativeHeight\" : @(state->height),\n",
            "      @\"SupportedPixelFormats\" : @[ @0x34323076, @0x34323066 ]\n",
            "    };\n",
            "    if (fmt) {\n",
            "      *out = CFRetain((CFTypeRef) @[ @{\n",
            "        @\"SupportedOutputs\" :\n",
            "            @{@\"PrimaryScaler\" : prevOut, @\"StillImage\" : stillOut},"
        ),
        "stream_copy SupportedFormatsArray split outputs",
    )?;
    out = replace_once(
        &out,
        concat!(
            "    @\"SupportedColorSpaces\" : @[ @0 ],\n",
            "    @\"FormatIndex\" : @0,\n",
            "    @\"PortType\" : state->front ? @\"PortTypeFront\" : @\"PortTypeBack\",\n",
            "    @\"UniqueID\" : state->front ? @\"Front Camera\" : @\"Back Camera\"\n",
            "  };"
        ),
        concat!(
            "    @\"SupportedColorSpaces\" : @[ @0 ],\n",
            "    @\"FormatIndex\" : @0,\n",
            "    @\"PortType\" : state->portType ?: (state->front ? @\"PortTypeFront\" : @\"PortTypeBack\"),\n",
            "    @\"UniqueID\" : state->uniqueID ?: (state->front ? @\"Front Camera\" : @\"Back Camera\"),\n",
            "    @\"ModelID\" : state->uniqueID ?: (state->front ? @\"Front Camera\" : @\"Back Camera\"),\n",
            "    @\"LocalizedName\" : state->uniqueID ?: (state->front ? @\"Front Camera\" : @\"Back Camera\"),\n",
            "    @\"Manufacturer\" : @\"Apple Inc.\",\n",
            "    @\"MaxZoomFactor\" : @10.0,\n",
            "    @\"ZoomFactor\" : @(state->zoomFactor > 0.0f ? state->zoomFactor : 1.0f),\n",
            "    @\"ExposureBias\" : @(biasQ8),\n",
            "    @\"ExposureTargetBias\" : @(log2(biasQ8 / 256.0)),\n",
            "    @\"AutoFocusMode\" : @(state->hasAfMode ? state->afMode : 4),\n",
            "    @\"FlashMode\" : @(state->flashMode),\n",
            "    @\"HasAutoFocusPositionSensor\" : @(!state->front),\n",
            "    @\"SceneClassifierVersion\" : @0,\n",
            "    @\"WhiteBalanceGain\" : @{@\"RedGain\" : @4096, @\"GreenGain\" : @4096, @\"BlueGain\" : @4096},\n",
            "    @\"ModuleInfo\" : @{\n",
            "      @\"sensorID\" : @(state->sensorID ? state->sensorID : (state->front ? 0x0914u : 0x0903u)),\n",
            "      @\"ModuleLensID\" : @(state->sensorID ? state->sensorID : (state->front ? 0x0914u : 0x0903u)),\n",
            "      @\"ModuleActuatorID\" : @(state->sensorID ? state->sensorID : (state->front ? 0x0914u : 0x0903u)),\n",
            "      @\"ModuleIntegratorID\" : @(state->sensorID ? state->sensorID : (state->front ? 0x0914u : 0x0903u)),\n",
            "      @\"ModuleFocusID\" : @1,\n",
            "      @\"ModuleIRFilterID\" : @0\n",
            "    }\n",
            "  };"
        ),
        "stream_copy values",
    )?;
    out = replace_once(
        &out,
        "    props[@\"SupportedFormatsArray\"] = [NSDictionary dictionary];",
        concat!(
            "    if (!state->front) props[oneiosSecondaryConfig] =\n",
            "        @{@\"PropertyType\": @\"Collection\", @\"ReadWriteStatus\": @\"ReadWrite\"};\n",
            "    for (NSString *ctrlName in @[\n",
            "             @\"AutoFocusNow\", @\"ContinuousAutoFocusNow\", @\"FocusNow\", @\"LockAFNow\",\n",
            "             @\"AFWindowParams\", @\"FocusPointOfInterest\", @\"FocusPosition\", @\"LensPosition\",\n",
            "             @\"ManualFocusPosition\", @\"RegionOfInterestForCameraControls\", @\"ExposureMode\",\n",
            "             @\"AEMode\", @\"AEMeteringMode\", @\"AEWindowParams\", @\"ExposurePointOfInterest\",\n",
            "             @\"LockAENow\", @\"UnlockAENow\", @\"ISO\", @\"ISOSensitivity\", @\"ManualISO\",\n",
            "             @\"ExposureDuration\", @\"IntegrationTime\", @\"ManualExposureDuration\",\n",
            "             @\"VideoZoomFactor\"]) {\n",
            "      props[ctrlName] = empty;\n",
            "    }\n",
            "    props[@\"SupportedFormatsArray\"] = [NSDictionary dictionary];"
        ),
        "SupportedPropertiesDictionary controls",
    )?;
    out = replace_once(
        &out,
        concat!(
            "static int set(CFTypeRef o, CFStringRef k, CFTypeRef v) {\n",
            "  if (CFEqual(k, CFSTR(\"FormatIndex\")))\n",
            "    return [(NSNumber *)v intValue] == 0 ? 0 : -12784;\n",
            "  struct StreamState *state = CMBaseObjectGetDerivedStorage(o);\n",
            "  if (CFEqual(k, CFSTR(\"TorchLevel\")))\n",
            "    return torch_set_level(state, v);"
        ),
        concat!(
            "static int set(CFTypeRef o, CFStringRef k, CFTypeRef v) {\n",
            "  if (!k) return -12780;\n",
            "  if (CFEqual(k, CFSTR(\"FormatIndex\"))) {\n",
            "    if (!v || ![(id)v isKindOfClass:[NSNumber class]]) return -12780;\n",
            "    return [(NSNumber *)v intValue] == 0 ? 0 : -12784;\n",
            "  }\n",
            "  struct StreamState *state = CMBaseObjectGetDerivedStorage(o);\n",
            "  if (!state->front && [oneiosSecondaryConfig isEqualToString:(NSString *)k]) {\n",
            "    // setMasterStream:allStreams: can write the per-port dictionary directly.\n",
            "    if ((id)v == [NSNull null]) v = NULL;\n",
            "    if (v) {\n",
            "      if (![(id)v isKindOfClass:[NSDictionary class]]) return -12780;\n",
            "      id ratio = ((NSDictionary *)v)[@\"PrimaryToSecondaryFrameRateRatio\"];\n",
            "      if (![ratio isKindOfClass:[NSNumber class]] || [ratio intValue] < 1) return -12780;\n",
            "      v = (CFTypeRef)[[(id)v copy] autorelease];\n",
            "    }\n",
            "  }\n",
            "  if (CFEqual(k, CFSTR(\"TorchLevel\"))) {\n",
            "    int err = torch_set_level(state, v);\n",
            "    double tl = 0.0;\n",
            "    if (oneios_num_double((id)v, &tl) && state->lockInit) {\n",
            "      uint32_t milli = tl <= 0.0 ? 0u : (tl >= 1.0 ? 1000u : (uint32_t)llround(tl * 1000.0));\n",
            "      pthread_mutex_lock(&state->lock);\n",
            "      int cfd = state->control ? state->control - 1 : -1;\n",
            "      pthread_mutex_unlock(&state->lock);\n",
            "      if (cfd >= 0) {\n",
            "        oneios_send_u32_ctrl(cfd, ONEIOS_OP_TORCH_LEVEL, milli);\n",
            "        err = 0;\n",
            "      }\n",
            "    }\n",
            "    return err;\n",
            "  }\n",
            "  oneios_handle_control_set(state, k, v);\n",
            "  // Do not let a command dictionary shadow the numeric property readback.\n",
            "  if (CFEqual(k, CFSTR(\"ExposureBias\")) || CFEqual(k, CFSTR(\"ExposureTargetBias\"))) return 0;"
        ),
        "set() controls and TorchLevel",
    )?;
    out = replace_once(
        &out,
        concat!(
            "    int64_t first = 0;\n",
            "    CMTime base = kCMTimeInvalid;\n",
            "    while (buf) {\n",
            "      uint8_t tag = 0;\n",
            "      if (!read_all(fd, &tag, 1) || tag > 1) break;\n",
            "      int frameWidth = sizes[tag].width, frameHeight = sizes[tag].height;\n",
            "      if (!read_all(fd, buf, 8 + (size_t)frameWidth * frameHeight * 3 / 2)) break;\n",
            "      pthread_mutex_lock(&state->lock);\n",
            "      active = (state->session == session && state->control != 0);\n",
            "      pthread_mutex_unlock(&state->lock);\n",
            "      if (!active) break;\n",
            "      @autoreleasepool {\n",
            "        for (NSDictionary *output in outputs) {\n",
            "          BOOL still = [output[@\"StillImage\"] boolValue];\n",
            "          if (still != (tag == 1))\n",
            "            continue;\n",
            "          CVPixelBufferPoolRef pool = (CVPixelBufferPoolRef)output[@\"BufferPool\"];\n",
            "          FrameHandler emit = output[@\"PixelBufferHandler\"];\n",
            "          CVPixelBufferRef pixel = NULL;\n",
            "          if (CVPixelBufferPoolCreatePixelBuffer(NULL, pool, &pixel))\n",
            "            break;\n",
            "          if (!fill_nv12(pixel, buf + 8, frameWidth, frameHeight)) {\n",
            "            CVPixelBufferRelease(pixel);\n",
            "            continue;\n",
            "          }\n",
            "          int64_t ts;\n",
            "          memcpy(&ts, buf, sizeof(ts));\n",
            "          if (!first) {\n",
            "            first = ts;\n",
            "            base = CMClockGetTime(CMClockGetHostTimeClock());\n",
            "          }\n",
            "          CMTime pts = CMTimeAdd(base, CMTimeMake(ts - first, 1000000000));\n",
            "          CVBufferSetAttachment(pixel, kCVImageBufferYCbCrMatrixKey,\n",
            "                                kCVImageBufferYCbCrMatrix_ITU_R_601_4,\n",
            "                                kCVAttachmentMode_ShouldPropagate);\n",
            "          CVBufferSetAttachment(pixel, CFSTR(\"MetadataDictionary\"),\n",
            "                                (CFTypeRef) @{@\"PortType\" : front ? @\"PortTypeFront\" : @\"PortTypeBack\"},\n",
            "                                kCVAttachmentMode_ShouldPropagate);\n",
            "          emit(pixel, pts);\n",
            "          if (output == outputs.firstObject)\n",
            "            count++;\n",
            "          CVPixelBufferRelease(pixel);\n",
            "        }\n",
            "      }\n",
            "    }"
        ),
        concat!(
            "    static dispatch_queue_t stillQueue = NULL;\n",
            "    static dispatch_once_t stillQueueOnce;\n",
            "    dispatch_once(&stillQueueOnce, ^{\n",
            "      stillQueue = dispatch_queue_create(\"oneios.camera.still\", DISPATCH_QUEUE_SERIAL);\n",
            "    });\n",
            "    int64_t first = 0;\n",
            "    CMTime base = kCMTimeInvalid;\n",
            "    CMTime lastPts[2] = {kCMTimeInvalid, kCMTimeInvalid};\n",
            "    while (buf) {\n",
            "      uint8_t tag = 0;\n",
            "      if (!read_all(fd, &tag, 1) || tag > 1) break;\n",
            "      int frameWidth = sizes[tag].width, frameHeight = sizes[tag].height;\n",
            "      if (!read_all(fd, buf, 8 + (size_t)frameWidth * frameHeight * 3 / 2)) break;\n",
            "      pthread_mutex_lock(&state->lock);\n",
            "      active = (state->session == session && state->control != 0);\n",
            "      int frameFocusPosition = state->hasFocusPosition ? (int)lroundf(state->focusPosition * 255.0f) : 128;\n",
            "      uint16_t frameExposureBias = state->exposureBiasQ8 ?: 256u;\n",
            "      pthread_mutex_unlock(&state->lock);\n",
            "      if (!active) break;\n",
            "      @autoreleasepool {\n",
            "        int64_t ts = 0;\n",
            "        memcpy(&ts, buf, sizeof(ts));\n",
            "        if (!first && ts > 0) {\n",
            "          first = ts;\n",
            "          base = CMClockGetTime(CMClockGetHostTimeClock());\n",
            "        } else if (!CMTIME_IS_VALID(base)) {\n",
            "          base = CMClockGetTime(CMClockGetHostTimeClock());\n",
            "        }\n",
            "        int64_t deltaNs = (first && ts >= first) ? (ts - first) : 0;\n",
            "        CMTime pts = CMTimeAdd(base, CMTimeMake(deltaNs, 1000000000));\n",
            "        if (CMTIME_IS_VALID(lastPts[tag]) && CMTimeCompare(pts, lastPts[tag]) <= 0) {\n",
            "          pts = CMTimeAdd(lastPts[tag], CMTimeMake(1, 1000000000));\n",
            "        }\n",
            "        lastPts[tag] = pts;\n",
            "        for (NSDictionary *output in outputs) {\n",
            "          BOOL still = [output[@\"StillImage\"] boolValue];\n",
            "          if (still != (tag == 1))\n",
            "            continue;\n",
            "          CVPixelBufferPoolRef pool = (CVPixelBufferPoolRef)output[@\"BufferPool\"];\n",
            "          FrameHandler emit = output[@\"PixelBufferHandler\"];\n",
            "          CVPixelBufferRef pixel = NULL;\n",
            "          if (CVPixelBufferPoolCreatePixelBuffer(NULL, pool, &pixel))\n",
            "            continue;\n",
            "          if (!fill_nv12(pixel, buf + 8, frameWidth, frameHeight)) {\n",
            "            CVPixelBufferRelease(pixel);\n",
            "            continue;\n",
            "          }\n",
            "          CVBufferSetAttachment(pixel, kCVImageBufferYCbCrMatrixKey,\n",
            "                                kCVImageBufferYCbCrMatrix_ITU_R_601_4,\n",
            "                                kCVAttachmentMode_ShouldPropagate);\n",
            "          CVBufferSetAttachment(pixel, kCVImageBufferColorPrimariesKey,\n",
            "                                kCVImageBufferColorPrimaries_ITU_R_709_2,\n",
            "                                kCVAttachmentMode_ShouldPropagate);\n",
            "          CVBufferSetAttachment(pixel, kCVImageBufferTransferFunctionKey,\n",
            "                                kCVImageBufferTransferFunction_ITU_R_709_2,\n",
            "                                kCVAttachmentMode_ShouldPropagate);\n",
            "          NSString *metaPort = state->portType ?: (front ? @\"PortTypeFront\" : @\"PortTypeBack\");\n",
            "          CVBufferSetAttachment(pixel, CFSTR(\"MetadataDictionary\"),\n",
            "                                (CFTypeRef) @{\n",
            "                                  @\"PortType\" : metaPort,\n",
            "                                  @\"AFStatus\" : @4,\n",
            "                                  @\"AEStable\" : @YES,\n",
            "                                  @\"ExposureBias\" : @(frameExposureBias),\n",
            "                                  @\"FocusPosition\" : @(frameFocusPosition)\n",
            "                                },\n",
            "                                kCVAttachmentMode_ShouldPropagate);\n",
            "          if (still && stillQueue) {\n",
            "            CVPixelBufferRetain(pixel);\n",
            "            FrameHandler copiedEmit = Block_copy(emit);\n",
            "            dispatch_async(stillQueue, ^{\n",
            "              copiedEmit(pixel, pts);\n",
            "              CVPixelBufferRelease(pixel);\n",
            "              Block_release(copiedEmit);\n",
            "            });\n",
            "          } else {\n",
            "            emit(pixel, pts);\n",
            "          }\n",
            "          if (output == outputs.firstObject)\n",
            "            count++;\n",
            "          CVPixelBufferRelease(pixel);\n",
            "        }\n",
            "      }\n",
            "    }"
        ),
        "pump monotonic PTS, still queue, and MetadataDictionary",
    )?;
    out = replace_once(
        &out,
        concat!(
            "  bool front = state->front;\n",
            "  uint64_t expectedSession = state->session;\n",
            "  pthread_mutex_unlock(&state->lock);\n",
            "\n",
            "  int fd = open(front ? \"/dev/idroid-camera-front-stream\" : \"/dev/idroid-camera-stream\",\n",
            "                O_RDWR | O_CLOEXEC);\n",
            "  if (fd < 0) {\n",
            "    perror(\"camera-provider open\");\n",
            "    return -12780;\n",
            "  }\n",
            "  int control = fcntl(fd, F_DUPFD_CLOEXEC, 0);\n",
            "  if (control < 0) {\n",
            "    close(fd);\n",
            "    return -12780;\n",
            "  }"
        ),
        concat!(
            "  bool front = state->front;\n",
            "  uint64_t expectedSession = state->session;\n",
            "  pthread_mutex_unlock(&state->lock);\n",
            "\n",
            "  int fd = open(front ? \"/dev/idroid-camera-front-stream\" : \"/dev/idroid-camera-stream\",\n",
            "                O_RDWR | O_CLOEXEC);\n",
            "  if (fd < 0) {\n",
            "    perror(\"camera-provider open\");\n",
            "    return -12780;\n",
            "  }\n",
            "  int nosig = 1;\n",
            "  (void)setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &nosig, sizeof(nosig));\n",
            "  int control = fcntl(fd, F_DUPFD_CLOEXEC, 0);\n",
            "  if (control < 0) {\n",
            "    close(fd);\n",
            "    return -12780;\n",
            "  }\n",
            "  (void)setsockopt(control, SOL_SOCKET, SO_NOSIGPIPE, &nosig, sizeof(nosig));"
        ),
        "start_stream open and role select",
    )?;
    out = replace_once(
        &out,
        "  state->control = control + 1;\n  state->pumping = true;",
        concat!(
            "  // A group can change primary while open() is outside the lock. Commit its latest role here.\n",
            "  if (!state->front && state->role != ONEIOS_ROLE_WIDE)\n",
            "    oneios_send_u8_ctrl(control, ONEIOS_OP_SELECT_ROLE, state->role);\n",
            "  state->control = control + 1;\n",
            "  pthread_mutex_lock(&g_oneios_active_lock);\n",
            "  g_oneios_active_stream = state;\n",
            "  pthread_mutex_unlock(&g_oneios_active_lock);\n",
            "  oneios_replay_controls_locked(state, control);\n",
            "  state->pumping = true;"
        ),
        "start_stream replay controls",
    )?;
    out = replace_once(
        &out,
        "  int fd = state->control ? state->control - 1 : -1;\n  state->control = 0;",
        concat!(
            "  int fd = state->control ? state->control - 1 : -1;\n",
            "  state->control = 0;\n",
            "  if (state->role != state->physicalRole) {\n",
            "    state->role = state->physicalRole;\n",
            "    state->zoomFactor = 1.0f;\n",
            "  }\n",
            "  pthread_mutex_lock(&g_oneios_active_lock);\n",
            "  if (g_oneios_active_stream == state) g_oneios_active_stream = NULL;\n",
            "  pthread_mutex_unlock(&g_oneios_active_lock);"
        ),
        "stop_stream clear active stream",
    )?;
    out = replace_once(
        &out,
        "      staleControl = state->control - 1;",
        concat!(
            "      pthread_mutex_lock(&g_oneios_active_lock);\n",
            "      if (g_oneios_active_stream == state) g_oneios_active_stream = NULL;\n",
            "      pthread_mutex_unlock(&g_oneios_active_lock);\n",
            "      staleControl = state->control - 1;"
        ),
        "pump unpublish before releasing the stream",
    )?;
    out = replace_once(
        &out,
        "  [state->properties release];\n  state->properties = nil;",
        concat!(
            "  [state->properties release];\n",
            "  state->properties = nil;\n",
            "  [state->portType release];\n",
            "  state->portType = nil;\n",
            "  [state->uniqueID release];\n",
            "  state->uniqueID = nil;"
        ),
        "stream_dispose",
    )?;
    out = replace_once(
        &out,
        "static const uintptr_t device_methods[24] = {1};",
        concat!(
            "static int oneios_request_streams(CFTypeRef o, CFArrayRef streams, CFDictionaryRef options) {\n",
            "  (void)o; (void)streams; (void)options;\n",
            "  return 0;\n",
            "}\n",
            "static int oneios_relinquish_streams(CFTypeRef o, CFArrayRef streams, CFDictionaryRef options) {\n",
            "  (void)options;\n",
            "  CFArrayRef owned = o ? *(CFArrayRef *)CMBaseObjectGetDerivedStorage(o) : NULL;\n",
            "  if (owned && streams) {\n",
            "    CFIndex n = CFArrayGetCount(streams);\n",
            "    CFIndex ownedCount = CFArrayGetCount(owned);\n",
            "    for (CFIndex i = 0; i < n; i++) {\n",
            "      CFTypeRef s = CFArrayGetValueAtIndex(streams, i);\n",
            "      if (s && CFArrayContainsValue(owned, CFRangeMake(0, ownedCount), s))\n",
            "        (void)stop_stream(s);\n",
            "    }\n",
            "  }\n",
            "  return 0;\n",
            "}\n",
            "struct DeviceMethods {\n",
            "  uintptr_t version;\n",
            "  void *processing_session_create;\n",
            "  int (*request_streams)(CFTypeRef, CFArrayRef, CFDictionaryRef);\n",
            "  int (*relinquish_streams)(CFTypeRef, CFArrayRef, CFDictionaryRef);\n",
            "  void *reserved[20];\n",
            "};\n",
            "static const struct DeviceMethods device_methods = {\n",
            "    3, NULL, oneios_request_streams, oneios_relinquish_streams, {0}};"
        ),
        "device_methods v3",
    )?;
    out = replace_once(
        &out,
        concat!(
            "static int device_copy(CFTypeRef o, CFStringRef k, CFAllocatorRef a,\n",
            "                       CFTypeRef *out) {\n",
            "  (void)a;\n",
            "  *out = NULL;\n",
            "  if (CFEqual(k, CFSTR(\"SupportedPropertiesDictionary\")))\n",
            "    *out = CFRetain((CFTypeRef) @{\n",
            "      @\"StreamArray\" : [NSDictionary dictionary],\n",
            "      @\"Clock\" : [NSDictionary dictionary]\n",
            "    });\n",
            "  else if (CFEqual(k, CFSTR(\"Clock\")))\n",
            "    *out = CFRetain(CMClockGetHostTimeClock());\n",
            "  else if (CFEqual(k, CFSTR(\"StreamArray\")))\n",
            "    *out = CFRetain(*(CFArrayRef *)CMBaseObjectGetDerivedStorage(o));\n",
            "  return *out ? 0 : -12784;\n",
            "}\n",
            "static void dispose(CFTypeRef dev) {\n",
            "  CFArrayRef arr = *(CFArrayRef *)CMBaseObjectGetDerivedStorage(dev);\n",
            "  if (arr)\n",
            "    CFRelease(arr);\n",
            "}\n",
            "static const struct Base dev_base = {.version = 1,\n",
            "                                     .storage = sizeof(CFArrayRef),\n",
            "                                     .copy = device_copy,\n",
            "                                     .invalidate = stop,\n",
            "                                     .finalize = dispose};\n",
            "static const struct Table dev_table = {NULL, &dev_base, device_methods};"
        ),
        concat!(
            "struct SyncGroupState {\n",
            "  CFArrayRef streams;\n",
            "  CFTypeRef masterStream;\n",
            "  NSMutableDictionary *props;\n",
            "};\n",
            "// 24B156's legacy Master symbols resolve to these PrimaryStream strings.\n",
            "// CMCapture sends lens selection and the three control streams in separate writes.\n",
            "static NSArray *oneios_primary_keys(void) {\n",
            "  return @[@\"PrimaryStream\", @\"AutoFocusControlStream\", @\"AutoExposureControlStream\",\n",
            "           @\"AutoWhiteBalanceControlStream\", @\"SecondaryStreamConfigurationByPortType\"];\n",
            "}\n",
            "static int sync_group_copy(CFTypeRef o, CFStringRef k, CFAllocatorRef a, CFTypeRef *out) {\n",
            "  (void)a;\n",
            "  *out = NULL;\n",
            "  struct SyncGroupState *sg = CMBaseObjectGetDerivedStorage(o);\n",
            "  if (!sg || !k) return -12780;\n",
            "  @synchronized (sg->props) {\n",
            "    id primary = sg->props[@\"PrimaryStream\"] ?: sg->props[@\"SynchronizationPrimaryStream\"] ?: (id)sg->masterStream;\n",
            "    id value = nil;\n",
            "    if (CFEqual(k, CFSTR(\"SupportedPropertiesDictionary\"))) {\n",
            "      NSDictionary *ro = @{@\"PropertyType\": @\"Collection\", @\"ReadWriteStatus\": @\"ReadOnly\"};\n",
            "      NSDictionary *rw = @{@\"PropertyType\": @\"Collection\", @\"ReadWriteStatus\": @\"ReadWrite\"};\n",
            "      value = @{\n",
            "        @\"SupportedStreams\": ro, @\"ActiveStreams\": rw, @\"Extrinsics\": ro,\n",
            "        @\"SynchronizationPrimaryStream\": rw, @\"BaseZoomFactorsByPortType\": ro,\n",
            "        @\"PrimaryStreamConfigurationSupportedKeys\": ro, @\"PrimaryStreamConfiguration\": rw\n",
            "      };\n",
            "    } else if (CFEqual(k, CFSTR(\"SupportedStreams\"))) {\n",
            "      value = (id)sg->streams;\n",
            "    } else if (CFEqual(k, CFSTR(\"Extrinsics\"))) {\n",
            "      // Without per-stream CameraViewMatrix, 24B156 reads this port-pair map before\n",
            "      // starting the rear group. An unlisted key fails in BW with -12787. The HAL\n",
            "      // bridge supplies no calibrated pairs, so leave the relative poses unknown.\n",
            "      value = @{};\n",
            "    } else if (CFEqual(k, CFSTR(\"ActiveStreams\"))) {\n",
            "      value = sg->props[@\"ActiveStreams\"] ?: @[];\n",
            "    } else if (CFEqual(k, CFSTR(\"SynchronizationPrimaryStream\"))) {\n",
            "      value = sg->props[@\"SynchronizationPrimaryStream\"] ?: primary;\n",
            "    } else if (CFEqual(k, CFSTR(\"PrimaryStreamConfiguration\"))) {\n",
            "      value = @{\n",
            "        @\"PrimaryStream\": primary,\n",
            "        @\"AutoFocusControlStream\": sg->props[@\"AutoFocusControlStream\"] ?: primary,\n",
            "        @\"AutoExposureControlStream\": sg->props[@\"AutoExposureControlStream\"] ?: primary,\n",
            "        @\"AutoWhiteBalanceControlStream\": sg->props[@\"AutoWhiteBalanceControlStream\"] ?: primary,\n",
            "        @\"SecondaryStreamConfigurationByPortType\": sg->props[@\"SecondaryStreamConfigurationByPortType\"] ?: @{}\n",
            "      };\n",
            "    } else if (CFEqual(k, CFSTR(\"PrimaryStreamConfigurationSupportedKeys\"))) {\n",
            "      value = oneios_primary_keys();\n",
            "    } else {\n",
            "      value = sg->props[(NSString *)k];\n",
            "    }\n",
            "    if (value) *out = CFRetain((CFTypeRef)value);\n",
            "  }\n",
            "  return *out ? 0 : -12784;\n",
            "}\n",
            "static int sync_group_set(CFTypeRef o, CFStringRef k, CFTypeRef v) {\n",
            "  struct SyncGroupState *sg = CMBaseObjectGetDerivedStorage(o);\n",
            "  if (!sg || !k) return -12780;\n",
            "  if (CFEqual(k, CFSTR(\"Extrinsics\"))) return -12782;\n",
            "  NSArray *members = (NSArray *)sg->streams;\n",
            "  BOOL config = CFEqual(k, CFSTR(\"PrimaryStreamConfiguration\"));\n",
            "  BOOL sync = CFEqual(k, CFSTR(\"SynchronizationPrimaryStream\"));\n",
            "  BOOL activation = CFEqual(k, CFSTR(\"ActiveStreams\"));\n",
            "  NSString *key = (NSString *)k;\n",
            "  if (sync && v && (id)v != [NSNull null] && [members indexOfObjectIdenticalTo:(id)v] == NSNotFound) return -12780;\n",
            "  if (config && v && ![(id)v isKindOfClass:[NSDictionary class]]) return -12780;\n",
            "  NSDictionary *changes = config ? (NSDictionary *)v : (v ? @{key: (id)v} : nil);\n",
            "  for (NSString *name in oneios_primary_keys()) {\n",
            "    id master = changes[name];\n",
            "    if (!master || master == [NSNull null]) continue;\n",
            "    if ([name isEqualToString:@\"SecondaryStreamConfigurationByPortType\"]) {\n",
            "      if (![master isKindOfClass:[NSDictionary class]]) return -12780;\n",
            "    } else if ([members indexOfObjectIdenticalTo:master] == NSNotFound) return -12780;\n",
            "  }\n",
            "  NSArray *requested = changes[@\"ActiveStreams\"];\n",
            "  if (requested && ![requested isKindOfClass:[NSArray class]]) return -12780;\n",
            "  for (id stream in requested)\n",
            "    if ([members indexOfObjectIdenticalTo:stream] == NSNotFound) return -12780;\n",
            "  @synchronized (sg->props) {\n",
            "    if (config) {\n",
            "      if (!changes) [sg->props removeObjectsForKeys:oneios_primary_keys()];\n",
            "      else for (NSString *name in oneios_primary_keys()) {\n",
            "        // CMCapture clears the control streams with kCFNull.\n",
            "        if (changes[name] == [NSNull null]) [sg->props removeObjectForKey:name];\n",
            "        else if (changes[name]) sg->props[name] = changes[name];\n",
            "      }\n",
            "    } else if (v && (id)v != [NSNull null]) {\n",
            "      sg->props[key] = (id)v;\n",
            "    } else {\n",
            "      [sg->props removeObjectForKey:key];\n",
            "    }\n",
            "    // BW can activate a singleton before sending a primary configuration. Its synchronization\n",
            "    // source and AF/AE/AWB sources are separate from the selected imaging lens.\n",
            "    if (activation && !requested.count) {\n",
            "      [sg->props removeObjectsForKeys:oneios_primary_keys()];\n",
            "      [sg->props removeObjectForKey:@\"SynchronizationPrimaryStream\"];\n",
            "      return 0;\n",
            "    }\n",
            "    if (sync && sg->props[@\"PrimaryStream\"]) return 0;\n",
            "    if (!activation && !sync && !changes[@\"PrimaryStream\"] && !(config && !v)) return 0;\n",
            "    id selected = sg->props[@\"PrimaryStream\"] ?: sg->props[@\"SynchronizationPrimaryStream\"] ?: (id)sg->masterStream;\n",
            "    if (activation && [requested indexOfObjectIdenticalTo:selected] == NSNotFound) {\n",
            "      selected = requested.firstObject;\n",
            "      sg->props[@\"PrimaryStream\"] = selected;\n",
            "    }\n",
            "    CFTypeRef master = (CFTypeRef)selected;\n",
            "    struct StreamState *ms = CMBaseObjectGetDerivedStorage(master);\n",
            "    struct StreamState *wide = CMBaseObjectGetDerivedStorage(sg->masterStream);\n",
            "    // The group can be configured before start_stream, even while the front camera is running.\n",
            "    pthread_mutex_lock(&wide->lock);\n",
            "    if (!wide->control) oneios_group_role_locked(wide, -1, ms->physicalRole);\n",
            "    pthread_mutex_unlock(&wide->lock);\n",
            "    int fd = -1;\n",
            "    struct StreamState *active = oneios_lock_active_stream(&fd);\n",
            "    if (active) {\n",
            "      if ([members indexOfObjectIdenticalTo:(id)active->streamObject] != NSNotFound)\n",
            "        oneios_group_role_locked(active, fd, ms->physicalRole);\n",
            "      oneios_unlock_active_stream(active);\n",
            "    }\n",
            "  }\n",
            "  return 0;\n",
            "}\n",
            "static void sync_group_dispose(CFTypeRef o) {\n",
            "  struct SyncGroupState *sg = CMBaseObjectGetDerivedStorage(o);\n",
            "  if (!sg) return;\n",
            "  if (sg->streams) { CFRelease(sg->streams); sg->streams = NULL; }\n",
            "  if (sg->masterStream) { CFRelease(sg->masterStream); sg->masterStream = NULL; }\n",
            "  [sg->props release];\n",
            "  sg->props = nil;\n",
            "}\n",
            "static const struct Base sync_group_base = {.version = 1,\n",
            "                                            .storage = sizeof(struct SyncGroupState),\n",
            "                                            .copy = sync_group_copy,\n",
            "                                            .set = sync_group_set,\n",
            "                                            .invalidate = stop,\n",
            "                                            .finalize = sync_group_dispose};\n",
            "static const uintptr_t sync_group_methods[24] = {1};\n",
            "static const struct Table sync_group_table = {NULL, &sync_group_base, sync_group_methods};\n",
            "struct DeviceStorage {\n",
            "  CFArrayRef streams;\n",
            "  CFArrayRef syncGroups;\n",
            "};\n",
            "static int device_copy(CFTypeRef o, CFStringRef k, CFAllocatorRef a,\n",
            "                       CFTypeRef *out) {\n",
            "  (void)a;\n",
            "  *out = NULL;\n",
            "  struct DeviceStorage *ds = CMBaseObjectGetDerivedStorage(o);\n",
            "  if (CFEqual(k, CFSTR(\"SupportedPropertiesDictionary\")))\n",
            "    *out = CFRetain((CFTypeRef) @{\n",
            "      @\"StreamArray\" : [NSDictionary dictionary],\n",
            "      @\"Clock\" : [NSDictionary dictionary],\n",
            "      @\"SupportedSynchronizedStreamsGroups\" : [NSDictionary dictionary]\n",
            "    });\n",
            "  else if (CFEqual(k, CFSTR(\"Clock\")))\n",
            "    *out = CFRetain(CMClockGetHostTimeClock());\n",
            "  else if (CFEqual(k, CFSTR(\"StreamArray\")))\n",
            "    *out = ds && ds->streams ? CFRetain(ds->streams) : NULL;\n",
            "  else if (CFEqual(k, CFSTR(\"SupportedSynchronizedStreamsGroups\")))\n",
            "    *out = ds && ds->syncGroups ? CFRetain(ds->syncGroups) : CFRetain((CFTypeRef)@[]);\n",
            "  return *out ? 0 : -12784;\n",
            "}\n",
            "static void dispose(CFTypeRef dev) {\n",
            "  struct DeviceStorage *ds = CMBaseObjectGetDerivedStorage(dev);\n",
            "  if (!ds) return;\n",
            "  if (ds->streams) { CFRelease(ds->streams); ds->streams = NULL; }\n",
            "  if (ds->syncGroups) { CFRelease(ds->syncGroups); ds->syncGroups = NULL; }\n",
            "}\n",
            "static const struct Base dev_base = {.version = 1,\n",
            "                                     .storage = sizeof(struct DeviceStorage),\n",
            "                                     .copy = device_copy,\n",
            "                                     .invalidate = stop,\n",
            "                                     .finalize = dispose};\n",
            "static const struct Table dev_table = {NULL, &dev_base, &device_methods};"
        ),
        "device_copy and SupportedSynchronizedStreamsGroups",
    )?;
    out = replace_once(
        &out,
        concat!(
            "int ISPCaptureDeviceCreate(CFAllocatorRef alloc, CFTypeRef deviceID,\n",
            "                           CFTypeRef *out) {\n",
            "  (void)deviceID;\n",
            "  NSDictionary *profile = [NSDictionary dictionaryWithContentsOfFile:\n",
            "      @\"/System/Library/PrivateFrameworks/CMCapture.framework/D27/AVCaptureSession.plist\"];\n",
            "  NSMutableArray *streams = [NSMutableArray array];\n",
            "  NSArray *devices = profile[@\"AVCaptureDevices\"];\n",
            "  for (NSDictionary *device in devices) {\n",
            "    NSString *name = device[@\"uniqueName\"];\n",
            "    BOOL front = [name isEqualToString:@\"Front Camera\"];\n",
            "    if (!front && ![name isEqualToString:@\"Back Camera\"]) continue;\n",
            "    NSDictionary *formats = device[@\"MultiStream\"][@\"FigCaptureStreamFormats\"];\n",
            "    // Prepared profiles have one physical stream format per wide-angle lens.\n",
            "    NSDictionary *format = formats.count == 1 ? [formats allValues].firstObject : nil;\n",
            "    if (!format) continue;\n",
            "    CFTypeRef stream = NULL;\n",
            "    int err = CMDerivedObjectCreate(alloc, &stream_table, FigCaptureStreamGetClassID(), &stream);\n",
            "    if (err) return err;\n",
            "    struct StreamState *state = CMBaseObjectGetDerivedStorage(stream);\n",
            "    pthread_mutex_init(&state->lock, NULL);\n",
            "    pthread_cond_init(&state->done, NULL);\n",
            "    state->lockInit = true;\n",
            "    state->width = [format[@\"SensorWidth\"] intValue];\n",
            "    state->height = [format[@\"SensorHeight\"] intValue];\n",
            "    state->front = front;\n",
            "    state->properties = [device[@\"iDroidLensProperties\"] mutableCopy];\n",
            "    [streams addObject:(id)stream];\n",
            "    CFRelease(stream);\n",
            "  }"
        ),
        concat!(
            "static void oneios_ret_void(id self, SEL _cmd) {\n",
            "  (void)self;\n",
            "  (void)_cmd;\n",
            "}\n",
            "static int oneios_ret_zero_int(id self, SEL _cmd) {\n",
            "  (void)self;\n",
            "  (void)_cmd;\n",
            "  return 0;\n",
            "}\n",
            "static BOOL oneios_ret_false_bool(id self, SEL _cmd) {\n",
            "  (void)self;\n",
            "  (void)_cmd;\n",
            "  return NO;\n",
            "}\n",
            "static id oneios_ret_nil(id self, SEL _cmd) {\n",
            "  (void)self;\n",
            "  (void)_cmd;\n",
            "  return nil;\n",
            "}\n",
            "static id oneios_ret_empty_array(id self, SEL _cmd) {\n",
            "  (void)self;\n",
            "  (void)_cmd;\n",
            "  static NSArray *empty = nil;\n",
            "  static dispatch_once_t once;\n",
            "  dispatch_once(&once, ^{ empty = [[NSArray alloc] init]; });\n",
            "  return empty;\n",
            "}\n",
            "static bool oneios_patch_method_imp(const char *cls, const char *sel, bool isClassMethod, IMP imp) {\n",
            "  Class c = objc_getClass(cls);\n",
            "  if (!c || !imp) return false;\n",
            "  Method m = isClassMethod ? class_getClassMethod(c, sel_registerName(sel))\n",
            "                           : class_getInstanceMethod(c, sel_registerName(sel));\n",
            "  if (!m || method_getImplementation(m) == imp) return false;\n",
            "  method_setImplementation(m, imp);\n",
            "  return true;\n",
            "}\n",
            "static bool oneios_patch_method(const char *cls, const char *sel, bool isClassMethod) {\n",
            "  Class c = objc_getClass(cls);\n",
            "  if (!c) return false;\n",
            "  Method m = isClassMethod ? class_getClassMethod(c, sel_registerName(sel))\n",
            "                           : class_getInstanceMethod(c, sel_registerName(sel));\n",
            "  if (!m) return false;\n",
            "  const char *enc = method_getTypeEncoding(m);\n",
            "  if (!enc) return false;\n",
            "  while (*enc == 'r' || *enc == 'n' || *enc == 'N' || *enc == 'o' || *enc == 'O' || *enc == 'R' || *enc == 'V')\n",
            "    enc++;\n",
            "  IMP imp = NULL;\n",
            "  switch (*enc) {\n",
            "    case 'v': imp = (IMP)oneios_ret_void; break;\n",
            "    case 'B': case 'c': case 'C': imp = (IMP)oneios_ret_false_bool; break;\n",
            "    case 'i': case 'I': case 's': case 'S': case 'l': case 'L': case 'q': case 'Q':\n",
            "      imp = (IMP)oneios_ret_zero_int;\n",
            "      break;\n",
            "    case '@': imp = (IMP)oneios_ret_nil; break;\n",
            "    default: return false;\n",
            "  }\n",
            "  if (method_getImplementation(m) == imp) return false;\n",
            "  method_setImplementation(m, imp);\n",
            "  return true;\n",
            "}\n",
            "static void oneios_disable_ane_smartstyle(void) {\n",
            "  static const struct {\n",
            "    const char *cls;\n",
            "    const char *sel;\n",
            "    bool isClass;\n",
            "  } hooks[] = {\n",
            "    {\"FigCaptureSourceCommonSettings\", \"smartStyleRenderingVersion\", false},\n",
            "    {\"FigCaptureSourceCommonSettings\", \"textureStyleRenderingVersion\", false},\n",
            "    {\"FigCaptureSourceCommonSettings\", \"semanticRenderingVersion\", false},\n",
            "    {\"FigCaptureSourceVideoFormat\", \"isSmartStyleRenderingSupported\", false},\n",
            "    {\"FigCaptureSourceVideoFormat\", \"isTextureStyleSupported\", false},\n",
            "    {\"FigCaptureSourceVideoFormat\", \"isDeferredPhotoProcessingSupported\", false},\n",
            "    {\"FigCaptureSourceVideoFormat\", \"isDeepFusionSupported\", false},\n",
            "    {\"FigCaptureSourceVideoFormat\", \"isDigitalFlashSupported\", false},\n",
            "    {\"FigCaptureSourceVideoFormat\", \"isSoftISPSupported\", false},\n",
            "    {\"FigCaptureSourceVideoFormat\", \"isLearnedNRSupported\", false},\n",
            "    {\"FigCaptureSourceVideoFormat\", \"intelligentDistortionCorrectionSupported\", false},\n",
            "    {\"FigCaptureIrisSinkConfiguration\", \"intelligentDistortionCorrectionEnabled\", false},\n",
            "    {\"FigCaptureIrisSinkConfiguration\", \"semanticStylesEnabled\", false},\n",
            "    {\"FigCaptureStillImageSettings\", \"autoIntelligentDistortionCorrectionEnabled\", false},\n",
            "    {\"FigCaptureSessionConfiguration\", \"smartStyleRenderingEnabled\", false},\n",
            "    {\"FigCaptureSessionConfiguration\", \"smartStyleReversibilityEnabled\", false},\n",
            "    {\"FigCaptureSessionConfiguration\", \"textureStyleEnabled\", false},\n",
            "    {\"FigCaptureSessionParsedConfiguration\", \"smartStyleRenderingEnabled\", false},\n",
            "    {\"FigCaptureSessionParsedConfiguration\", \"smartStyleReversibilityEnabled\", false},\n",
            "    {\"FigCaptureSessionParsedConfiguration\", \"textureStyleEnabled\", false},\n",
            "    {\"FigCaptureStillImageUnifiedBracketingSinkPipelineConfiguration\", \"deferredProcessingSupported\", false},\n",
            "    {\"FigCapturePhotonicEngineSinkPipelineConfiguration\", \"deferredProcessingSupported\", false},\n",
            "    {\"BWFigVideoCaptureDevice\", \"learnedNRMode\", false},\n",
            "    {\"BWFigVideoCaptureDevice\", \"sensorRawStillImageOutputsEnabled\", false},\n",
            "    {\"BWFigVideoCaptureDevice\", \"setSensorRawStillImageOutputsEnabled:\", false},\n",
            "    {\"BWPhotonicEngineNodeConfiguration\", \"learnedNRMode\", false},\n",
            "    {\"BWPhotonicEngineNodeConfiguration\", \"intelligentDistortionCorrectionProcessorControllerConfiguration\", false},\n",
            "    {\"BWPhotonicEngineNodeConfiguration\", \"inferenceControllerConfiguration\", false},\n",
            "    {\"BWPhotonicEngineNodeConfiguration\", \"areInferencesRequiredByProcessorControllersForSettings:\", false},\n",
            "    {\"BWPhotonicEngineNodeConfiguration\", \"shouldProvideInferenceAttachedMediaWithSettings:\", false},\n",
            "    {\"BWPhotonicEngineNodeConfiguration\", \"isInferenceInputImageRequiredForSettings:portType:\", false},\n",
            "    {\"BWNRFProcessorControllerConfiguration\", \"learnedNRMode\", false},\n",
            "    {\"BWUBNRFProcessorControllerConfiguration\", \"learnedNRMode\", false},\n",
            "    {\"BWUBNodeConfiguration\", \"learnedNRMode\", false},\n",
            "    {\"SoftLTM\", \"isHazeCorrectionEnabled:\", false},\n",
            "    {\"SoftLTM\", \"isHazeCorrectionEnabledForPortType:\", false},\n",
            "    {\"CMIStyleEngineProcessor\", \"setup\", false},\n",
            "    {\"CMIStyleEngineProcessor\", \"prepareToProcess:\", false},\n",
            "    {\"CMIDemosaicStage\", \"prepareToProcess:\", false},\n",
            "    {\"H13FastPostDemosaicProc\", \"prepareToProcess:\", false},\n",
            "  };\n",
            "  unsigned patched = 0;\n",
            "  for (size_t i = 0; i < sizeof(hooks) / sizeof(hooks[0]); i++) {\n",
            "    if (oneios_patch_method(hooks[i].cls, hooks[i].sel, hooks[i].isClass))\n",
            "      patched++;\n",
            "  }\n",
            "  if (oneios_patch_method_imp(\"BWPhotonicEngineNodeConfiguration\",\n",
            "                              \"portTypesWithIntelligentDistortionCorrectionEnabled\",\n",
            "                              false, (IMP)oneios_ret_empty_array))\n",
            "    patched++;\n",
            "  if (patched > 0)\n",
            "    fprintf(stderr, \"camera-provider disabled ANE SmartStyle/IDC/RAW-demosaic (%u hooks)\\n\", patched);\n",
            "}\n",
            "static void oneios_disable_boot_shader_prewarm(void) {\n",
            "  static const struct {\n",
            "    const char *cls;\n",
            "    const char *sel;\n",
            "    bool isClass;\n",
            "  } hooks[] = {\n",
            "    {\"CMImagingShadersPrecompilation\", \"prewarmShaders\", true},\n",
            "    {\"CMImagingShadersPrecompilation\", \"prewarmShadersForFeatures:\", true},\n",
            "    {\"PTEffect\", \"prewarmForCameraCaptured\", true},\n",
            "    {\"PTEffect\", \"prewarmWithFormat:metalCommandQueue:effectType:sharedResources:\", true},\n",
            "    {\"CNUShaderPrewarm\", \"prewarmForCameraCaptured\", true},\n",
            "    {\"CNCShaderPrewarm\", \"prewarmForCameraCaptured\", true},\n",
            "    {\"PTDisparityPostProcessing\", \"prewarmForCameraCaptured\", true},\n",
            "    {\"PTMonocularDisparityProvider\", \"prewarmForCameraCaptured\", true},\n",
            "    {\"PTRenderPipeline\", \"prewarmForCameraCaptured\", true},\n",
            "    {\"CMIDemosaicStage\", \"prewarmShaders:\", true},\n",
            "    {\"CMIDraftDemosaicStage\", \"prewarmShaders:\", true},\n",
            "    {\"CMISubjectRelightingStage\", \"prewarmShaders:\", true},\n",
            "    {\"CMIRawNightModeRegistrationStage\", \"prewarmShaders:\", true},\n",
            "    {\"SemanticStylesStage\", \"prewarmShaders:\", true},\n",
            "    {\"CMIImagePyramid\", \"prewarmShaders:\", true},\n",
            "    {\"FigRegWarpPPGPU\", \"prewarmShaders:\", true},\n",
            "    {\"DenoiseFusePipeline\", \"prewarmShaders:\", true},\n",
            "    {\"DeepFusionPyramidBaseClass\", \"prewarmShaders:\", true},\n",
            "    {\"ToneMappingStage\", \"prewarmShaders:\", true},\n",
            "    {\"FigMetalContext\", \"prewarmInternalMetalShadersForFormatsList:\", false},\n",
            "    {\"BWCoreImageFilterRenderer\", \"prewarmCoreImageSDOFRenderingFilter\", true},\n",
            "    {\"BWCoreImageFilterRenderer\", \"_prewarmCoreImagePortraitFilterV1\", true},\n",
            "    {\"BWCoreImageFilterRenderer\", \"prewarmPortraitFilterVersion:semanticStyleFilters:\", true},\n",
            "    {\"BWPreviewStitcherNode\", \"prewarmCoreImageShaders\", true},\n",
            "    {\"BWVideoPIPOverlayNode\", \"prewarmCoreImageShaders\", true},\n",
            "    {\"BWPocketDetectionFFTProcessor\", \"prewarmShaders\", true},\n",
            "    {\"BWRedEyeReductionController\", \"prewarm\", true},\n",
            "    {\"BWStillImageFilterNodeResourceCoordinator\", \"prewarmWithSharedMetalAllocatorBackend:\", false},\n",
            "    {\"BWInferenceEngine\", \"prewarmInferencesUsingLimitedMemory:\", false},\n",
            "    {\"BWDeferredProcessingContainerManager\", \"waitForShaderCompilation\", false},\n",
            "    {\"FigCaptureLockScreenPrewarmingMonitor\", \"_prewarmAfterDelay:\", false},\n",
            "    {\"FigCaptureLockScreenPrewarmingMonitor\", \"_evaluatePrewarmingConditions\", false},\n",
            "    {\"FigCaptureDeferredProcessingEngine\", \"ensurePrewarmedGraphForSettings:processingSettings:applicationID:\", false},\n",
            "    {\"BWFigCaptureDeviceVendor\", \"prewarmDefaultVideoDeviceForPID:completionHandler:\", false},\n",
            "  };\n",
            "  unsigned patched = 0;\n",
            "  for (size_t i = 0; i < sizeof(hooks) / sizeof(hooks[0]); i++) {\n",
            "    if (oneios_patch_method(hooks[i].cls, hooks[i].sel, hooks[i].isClass))\n",
            "      patched++;\n",
            "  }\n",
            "  if (patched > 0)\n",
            "    fprintf(stderr, \"camera-provider disabled boot Metal shader prewarming (%u hooks)\\n\", patched);\n",
            "}\n",
            include_str!("../../../../../userland/ikernel-camera/still_ports.inc"),
            "\n",
            "typedef int (*oneios_set_bias_fn)(id, SEL, float, int);\n",
            "typedef int (*oneios_set_ae_auto_fn)(id, SEL, CGRect, BOOL);\n",
            "typedef int (*oneios_set_ae_lock_fn)(id, SEL);\n",
            "typedef int (*oneios_set_ae_custom_fn)(id, SEL, id, CGRect);\n",
            "typedef int (*oneios_set_af_custom_fn)(id, SEL, id);\n",
            "typedef int (*oneios_set_af_auto_fn)(id, SEL, CGRect, BOOL, BOOL, BOOL, BOOL, float, CGPoint, float, float, BOOL);\n",
            "typedef int (*oneios_set_zoom_fn)(id, SEL, float, BOOL);\n",
            "static oneios_set_bias_fn g_orig_set_bias = NULL;\n",
            "static oneios_set_ae_auto_fn g_orig_set_ae_auto = NULL;\n",
            "static oneios_set_ae_lock_fn g_orig_set_ae_lock = NULL;\n",
            "static oneios_set_ae_custom_fn g_orig_set_ae_custom = NULL;\n",
            "static oneios_set_af_custom_fn g_orig_set_af_custom = NULL;\n",
            "static oneios_set_af_auto_fn g_orig_set_af_auto = NULL;\n",
            "static oneios_set_zoom_fn g_orig_set_zoom = NULL;\n",
            "static void oneios_unlock_active_stream(struct StreamState *st) {\n",
            "  CFTypeRef stream = st->streamObject;\n",
            "  pthread_mutex_unlock(&st->lock);\n",
            "  CFRelease(stream);\n",
            "}\n",
            "static struct StreamState *oneios_lock_active_stream(int *outFd) {\n",
            "  if (outFd) *outFd = -1;\n",
            "  // Start/stop publish under the stream lock. Pin before dropping the registry\n",
            "  // lock, then recheck in the same lock order as start/stop.\n",
            "  pthread_mutex_lock(&g_oneios_active_lock);\n",
            "  struct StreamState *st = g_oneios_active_stream;\n",
            "  if (st) CFRetain(st->streamObject);\n",
            "  pthread_mutex_unlock(&g_oneios_active_lock);\n",
            "  if (!st) return NULL;\n",
            "  pthread_mutex_lock(&st->lock);\n",
            "  pthread_mutex_lock(&g_oneios_active_lock);\n",
            "  bool current = g_oneios_active_stream == st && st->control;\n",
            "  pthread_mutex_unlock(&g_oneios_active_lock);\n",
            "  if (!current) {\n",
            "    oneios_unlock_active_stream(st);\n",
            "    return NULL;\n",
            "  }\n",
            "  if (outFd) *outFd = st->control - 1;\n",
            "  return st;\n",
            "}\n",
            "static int oneios_hook_set_bias(id self, SEL _cmd, float bias, int reqID) {\n",
            "  int fd = -1;\n",
            "  struct StreamState *st = oneios_lock_active_stream(&fd);\n",
            "  if (st) {\n",
            "    oneios_set_bias_locked(st, fd, bias, false);\n",
            "    oneios_unlock_active_stream(st);\n",
            "  }\n",
            "  return g_orig_set_bias ? g_orig_set_bias(self, _cmd, bias, reqID) : 0;\n",
            "}\n",
            "static int oneios_hook_set_ae_auto(id self, SEL _cmd, CGRect rect, BOOL isDefault) {\n",
            "  int fd = -1;\n",
            "  struct StreamState *st = oneios_lock_active_stream(&fd);\n",
            "  if (st) {\n",
            "    st->aeMode = 1u;\n",
            "    st->hasAeMode = true;\n",
            "    st->aeLocked = false;\n",
            "    st->hasAeLock = true;\n",
            "    st->iso = 0;\n",
            "    st->exposureDurationNs = 0;\n",
            "    oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_LOCK, 0u);\n",
            "    oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_MODE, 1u);\n",
            "    int32_t region[5] = {0, 0, 0, 0, 0};\n",
            "    if (!isDefault && oneios_rect_to_region(rect, region)) {\n",
            "      memcpy(st->aeRegion, region, sizeof(region));\n",
            "      st->hasAeRegion = true;\n",
            "      oneios_send_region_ctrl(fd, ONEIOS_OP_AE_REGION, region);\n",
            "    } else {\n",
            "      st->hasAeRegion = false;\n",
            "      oneios_send_region_ctrl(fd, ONEIOS_OP_AE_REGION, region);\n",
            "    }\n",
            "    oneios_unlock_active_stream(st);\n",
            "  }\n",
            "  return g_orig_set_ae_auto ? g_orig_set_ae_auto(self, _cmd, rect, isDefault) : 0;\n",
            "}\n",
            "static int oneios_hook_set_ae_lock(id self, SEL _cmd) {\n",
            "  int fd = -1;\n",
            "  struct StreamState *st = oneios_lock_active_stream(&fd);\n",
            "  if (st) {\n",
            "    st->aeLocked = true;\n",
            "    st->hasAeLock = true;\n",
            "    oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_LOCK, 1u);\n",
            "    oneios_unlock_active_stream(st);\n",
            "  }\n",
            "  return g_orig_set_ae_lock ? g_orig_set_ae_lock(self, _cmd) : 0;\n",
            "}\n",
            "static int oneios_hook_set_ae_custom(id self, SEL _cmd, id cfg, CGRect rect) {\n",
            "  int fd = -1;\n",
            "  struct StreamState *st = oneios_lock_active_stream(&fd);\n",
            "  if (st && cfg) {\n",
            "    float iso = 0.0f;\n",
            "    SEL isoSel = sel_registerName(\"ISO\");\n",
            "    if ([cfg respondsToSelector:isoSel])\n",
            "      iso = ((float (*)(id, SEL))objc_msgSend)(cfg, isoSel);\n",
            "    CMTime dur = kCMTimeInvalid;\n",
            "    SEL durSel = sel_registerName(\"exposureDuration\");\n",
            "    if ([cfg respondsToSelector:durSel])\n",
            "      dur = ((CMTime (*)(id, SEL))objc_msgSend)(cfg, durSel);\n",
            "    int64_t ns = (CMTIME_IS_NUMERIC(dur) && dur.timescale > 0 && dur.value > 0)\n",
            "        ? (int64_t)llround(((double)dur.value / (double)dur.timescale) * 1000000000.0) : 0;\n",
            "    if (iso > 0.0f || ns > 0) {\n",
            "      st->aeMode = 0u;\n",
            "      st->hasAeMode = true;\n",
            "      st->aeLocked = false;\n",
            "      st->hasAeLock = true;\n",
            "      oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_LOCK, 0u);\n",
            "      oneios_send_u8_ctrl(fd, ONEIOS_OP_AE_MODE, 0u);\n",
            "      if (iso > 0.0f) {\n",
            "        st->iso = (int32_t)lroundf(iso);\n",
            "        oneios_send_i32_ctrl(fd, ONEIOS_OP_ISO, st->iso);\n",
            "      }\n",
            "      if (ns > 0) {\n",
            "        st->exposureDurationNs = ns;\n",
            "        oneios_send_i64_ctrl(fd, ONEIOS_OP_EXPOSURE_DURATION, ns);\n",
            "      }\n",
            "    }\n",
            "    int32_t region[5] = {0};\n",
            "    if (oneios_rect_to_region(rect, region)) {\n",
            "      memcpy(st->aeRegion, region, sizeof(region));\n",
            "      st->hasAeRegion = true;\n",
            "      oneios_send_region_ctrl(fd, ONEIOS_OP_AE_REGION, region);\n",
            "    }\n",
            "    oneios_unlock_active_stream(st);\n",
            "  } else if (st) {\n",
            "    oneios_unlock_active_stream(st);\n",
            "  }\n",
            "  return g_orig_set_ae_custom ? g_orig_set_ae_custom(self, _cmd, cfg, rect) : 0;\n",
            "}\n",
            "static int oneios_hook_set_af_custom(id self, SEL _cmd, id cfg) {\n",
            "  int fd = -1;\n",
            "  struct StreamState *st = oneios_lock_active_stream(&fd);\n",
            "  if (st && cfg) {\n",
            "    SEL posSel = sel_registerName(\"lensPosition\");\n",
            "    if ([cfg respondsToSelector:posSel]) {\n",
            "      float pos = ((float (*)(id, SEL))objc_msgSend)(cfg, posSel);\n",
            "      oneios_set_focus_position_locked(st, fd, pos);\n",
            "    }\n",
            "    oneios_unlock_active_stream(st);\n",
            "  } else if (st) {\n",
            "    oneios_unlock_active_stream(st);\n",
            "  }\n",
            "  return g_orig_set_af_custom ? g_orig_set_af_custom(self, _cmd, cfg) : 0;\n",
            "}\n",
            "static int oneios_hook_set_af_auto(id self, SEL _cmd, CGRect rect, BOOL restrictToRect,\n",
            "                                   BOOL continuous, BOOL smooth, BOOL tracking,\n",
            "                                   float bias, CGPoint seedPt, float nearR, float farR, BOOL inOverscan) {\n",
            "  int fd = -1;\n",
            "  struct StreamState *st = oneios_lock_active_stream(&fd);\n",
            "  if (st) {\n",
            "    int32_t region[5] = {0};\n",
            "    oneios_auto_focus_locked(st, fd, continuous, oneios_rect_to_region(rect, region) ? region : NULL);\n",
            "    oneios_unlock_active_stream(st);\n",
            "  }\n",
            "  return g_orig_set_af_auto\n",
            "      ? g_orig_set_af_auto(self, _cmd, rect, restrictToRect, continuous, smooth, tracking, bias, seedPt, nearR, farR, inOverscan)\n",
            "      : 0;\n",
            "}\n",
            "static int oneios_hook_set_zoom(id self, SEL _cmd, float zoom, BOOL cont) {\n",
            "  // The active subset changes during a zoom ramp. Its membership cannot define the zoom origin.\n",
            "  // Query the device before taking the stream mutex since the getters can re-enter stream_copy.\n",
            "  double wideBase = 0;\n",
            "  for (NSString *name in @[@\"clientBaseZoomFactorsByPortType\", @\"baseZoomFactorsByPortType\"]) {\n",
            "    SEL getter = NSSelectorFromString(name);\n",
            "    if (![self respondsToSelector:getter]) continue;\n",
            "    id bases = ((id (*)(id, SEL))objc_msgSend)(self, getter);\n",
            "    if ([bases isKindOfClass:[NSDictionary class]] && oneios_num_double(bases[@\"PortTypeBack\"], &wideBase)\n",
            "        && wideBase > 0) break;\n",
            "  }\n",
            "  if (wideBase <= 0) {\n",
            "    SEL activeSel = sel_registerName(\"activePortTypes\");\n",
            "    id ports = [self respondsToSelector:activeSel] ? ((id (*)(id, SEL))objc_msgSend)(self, activeSel) : nil;\n",
            "    if ([ports respondsToSelector:@selector(containsObject:)] && [ports containsObject:@\"PortTypeBack\"]\n",
            "        && [ports containsObject:@\"PortTypeBackSuperWide\"]) wideBase = 2;\n",
            "  }\n",
            "  int fd = -1;\n",
            "  struct StreamState *st = oneios_lock_active_stream(&fd);\n",
            "  if (st && isfinite(zoom) && zoom > 0.0f) {\n",
            "    oneios_apply_rear_zoom_and_lens_locked(st, fd, zoom, (float)wideBase);\n",
            "    oneios_unlock_active_stream(st);\n",
            "  } else if (st) {\n",
            "    oneios_unlock_active_stream(st);\n",
            "  }\n",
            "  return g_orig_set_zoom ? g_orig_set_zoom(self, _cmd, zoom, cont) : 0;\n",
            "}\n",
            "static void oneios_install_camera_control_hooks(void) {\n",
            "  oneios_install_still_sink();\n",
            "  static bool installed = false;\n",
            "  if (installed) return;\n",
            "  Class cls = objc_getClass(\"BWFigVideoCaptureDevice\");\n",
            "  if (!cls) return;\n",
            "  unsigned hooked = 0;\n",
            "  Method m;\n",
            "  if ((m = class_getInstanceMethod(cls, sel_registerName(\"setExposureTargetBias:requestID:\")))) {\n",
            "    g_orig_set_bias = (oneios_set_bias_fn)method_setImplementation(m, (IMP)oneios_hook_set_bias);\n",
            "    hooked++;\n",
            "  }\n",
            "  if ((m = class_getInstanceMethod(cls, sel_registerName(\"_setExposureModeAutoWithRect:isDefaultRect:\")))) {\n",
            "    g_orig_set_ae_auto = (oneios_set_ae_auto_fn)method_setImplementation(m, (IMP)oneios_hook_set_ae_auto);\n",
            "    hooked++;\n",
            "  }\n",
            "  if ((m = class_getInstanceMethod(cls, sel_registerName(\"setExposureModeLocked\")))) {\n",
            "    g_orig_set_ae_lock = (oneios_set_ae_lock_fn)method_setImplementation(m, (IMP)oneios_hook_set_ae_lock);\n",
            "    hooked++;\n",
            "  }\n",
            "  if ((m = class_getInstanceMethod(cls, sel_registerName(\"setExposureModeCustomWithConfiguration:normalizedRectOfInterest:\")))) {\n",
            "    g_orig_set_ae_custom = (oneios_set_ae_custom_fn)method_setImplementation(m, (IMP)oneios_hook_set_ae_custom);\n",
            "    hooked++;\n",
            "  }\n",
            "  if ((m = class_getInstanceMethod(cls, sel_registerName(\"setFocusModeCustomWithConfiguration:\")))) {\n",
            "    g_orig_set_af_custom = (oneios_set_af_custom_fn)method_setImplementation(m, (IMP)oneios_hook_set_af_custom);\n",
            "    hooked++;\n",
            "  }\n",
            "  if ((m = class_getInstanceMethod(cls, sel_registerName(\"setFocusModeAutoWithRect:restrictToRect:continuous:smooth:tracking:trackingLensPositionBias:trackingSeedingPoint:rangeRestrictionNear:rangeRestrictionFar:isFocusRectInOverscanSpace:\")))) {\n",
            "    g_orig_set_af_auto = (oneios_set_af_auto_fn)method_setImplementation(m, (IMP)oneios_hook_set_af_auto);\n",
            "    hooked++;\n",
            "  }\n",
            "  if ((m = class_getInstanceMethod(cls, sel_registerName(\"setZoomFactor:continueExistingRamp:\")))) {\n",
            "    g_orig_set_zoom = (oneios_set_zoom_fn)method_setImplementation(m, (IMP)oneios_hook_set_zoom);\n",
            "    hooked++;\n",
            "  }\n",
            "  installed = hooked > 0;\n",
            "  if (hooked > 0)\n",
            "    fprintf(stderr, \"camera-provider hooked BWFigVideoCaptureDevice AF/MF/AE/Zoom (%u hooks)\\n\", hooked);\n",
            "}\n",
            "__attribute__((constructor))\n",
            "static void oneios_camera_provider_init(void) {\n",
            "  oneios_disable_ane_smartstyle();\n",
            "  oneios_disable_boot_shader_prewarm();\n",
            "  oneios_install_camera_control_hooks();\n",
            "}\n",
            "static void oneios_add_target(NSMutableArray *targets, NSString *raw) {\n",
            "  NSString *val = [raw stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];\n",
            "  if (!val.length) return;\n",
            "  if (![targets containsObject:val]) [targets addObject:val];\n",
            "  if ([val hasSuffix:@\"AP\"] && val.length > 2) {\n",
            "    NSString *s = [val substringToIndex:val.length - 2];\n",
            "    if (![targets containsObject:s]) [targets addObject:s];\n",
            "  } else if ([val hasSuffix:@\"DEV\"] && val.length > 3) {\n",
            "    NSString *s = [val substringToIndex:val.length - 3];\n",
            "    if (![targets containsObject:s]) [targets addObject:s];\n",
            "  }\n",
            "}\n",
            "static NSDictionary *oneios_load_camera_profile(NSString **outDir) {\n",
            "  NSString *base = @\"/System/Library/PrivateFrameworks/CMCapture.framework\";\n",
            "  NSMutableArray *targets = [NSMutableArray array];\n",
            "  NSString *ident = [NSString stringWithContentsOfFile:@\"/System/Library/Caches/idroid/identity\"\n",
            "                                              encoding:NSUTF8StringEncoding\n",
            "                                                 error:nil];\n",
            "  if (ident.length) {\n",
            "    NSArray *lines = [ident componentsSeparatedByCharactersInSet:[NSCharacterSet newlineCharacterSet]];\n",
            "    for (NSString *prefix in @[@\"target_type=\", @\"board=\"]) {\n",
            "      for (NSString *line in lines) {\n",
            "        if ([line hasPrefix:prefix])\n",
            "          oneios_add_target(targets, [line substringFromIndex:prefix.length]);\n",
            "      }\n",
            "    }\n",
            "  }\n",
            "  oneios_add_target(targets, @\"V54\");\n",
            "  oneios_add_target(targets, @\"V68\");\n",
            "  oneios_add_target(targets, @\"D27\");\n",
            "  NSFileManager *fm = [NSFileManager defaultManager];\n",
            "  for (NSString *target in targets) {\n",
            "    NSString *dir = [base stringByAppendingPathComponent:target];\n",
            "    NSString *path = [dir stringByAppendingPathComponent:@\"AVCaptureSession.plist\"];\n",
            "    if ([fm fileExistsAtPath:path]) {\n",
            "      NSDictionary *dict = [NSDictionary dictionaryWithContentsOfFile:path];\n",
            "      if (dict) {\n",
            "        if (outDir) *outDir = dir;\n",
            "        fprintf(stderr, \"camera-provider profile %s\\n\", path.UTF8String);\n",
            "        return dict;\n",
            "      }\n",
            "    }\n",
            "  }\n",
            "  NSArray *entries = [[fm contentsOfDirectoryAtPath:base error:nil]\n",
            "      sortedArrayUsingSelector:@selector(compare:)];\n",
            "  NSDictionary *fallbackDict = nil;\n",
            "  NSString *fallbackDir = nil;\n",
            "  NSString *fallbackPath = nil;\n",
            "  for (NSString *entry in entries) {\n",
            "    NSString *dir = [base stringByAppendingPathComponent:entry];\n",
            "    NSString *path = [dir stringByAppendingPathComponent:@\"AVCaptureSession.plist\"];\n",
            "    if (![fm fileExistsAtPath:path]) continue;\n",
            "    NSDictionary *dict = [NSDictionary dictionaryWithContentsOfFile:path];\n",
            "    if (!dict) continue;\n",
            "    NSArray *devs = dict[@\"AVCaptureDevices\"];\n",
            "    for (NSDictionary *d in devs) {\n",
            "      if ([d isKindOfClass:[NSDictionary class]] && d[@\"iDroidLensProperties\"]) {\n",
            "        if (outDir) *outDir = dir;\n",
            "        fprintf(stderr, \"camera-provider profile %s\\n\", path.UTF8String);\n",
            "        return dict;\n",
            "      }\n",
            "    }\n",
            "    if (!fallbackDict) {\n",
            "      fallbackDict = dict;\n",
            "      fallbackDir = dir;\n",
            "      fallbackPath = path;\n",
            "    }\n",
            "  }\n",
            "  if (fallbackDict) {\n",
            "    if (outDir) *outDir = fallbackDir;\n",
            "    fprintf(stderr, \"camera-provider profile %s\\n\", fallbackPath.UTF8String);\n",
            "  }\n",
            "  return fallbackDict;\n",
            "}\n",
            "static uint32_t oneios_parse_sensor_id(id val) {\n",
            "  if ([val isKindOfClass:[NSNumber class]]) return (uint32_t)[(NSNumber *)val unsignedIntValue];\n",
            "  if ([val isKindOfClass:[NSString class]]) {\n",
            "    unsigned long parsed = strtoul([(NSString *)val UTF8String], NULL, 0);\n",
            "    if (parsed > 0 && parsed <= 0xFFFFFFFFUL) return (uint32_t)parsed;\n",
            "  }\n",
            "  return 0;\n",
            "}\n",
            "static uint32_t oneios_default_sensor_id(NSString *modelDir, NSString *portType, uint8_t role) {\n",
            "  if (modelDir.length) {\n",
            "    NSDictionary *setup = [NSDictionary dictionaryWithContentsOfFile:\n",
            "        [modelDir stringByAppendingPathComponent:@\"CameraSetup.plist\"]];\n",
            "    NSDictionary *defaults = setup[@\"DefaultSensorIDs\"];\n",
            "    if ([defaults isKindOfClass:[NSDictionary class]]) {\n",
            "      uint32_t sid = oneios_parse_sensor_id(defaults[portType]);\n",
            "      if (sid) return sid;\n",
            "      if (role == ONEIOS_ROLE_FRONT) {\n",
            "        sid = oneios_parse_sensor_id(defaults[@\"PortTypeFrontSuperWide\"]);\n",
            "        if (sid) return sid;\n",
            "        sid = oneios_parse_sensor_id(defaults[@\"PortTypeFront\"]);\n",
            "        if (sid) return sid;\n",
            "      }\n",
            "    }\n",
            "  }\n",
            "  if (role == ONEIOS_ROLE_FRONT) return 0x0914u;\n",
            "  if (role == ONEIOS_ROLE_ULTRAWIDE) return 0x0972u;\n",
            "  if (role == ONEIOS_ROLE_TELE3 || role == ONEIOS_ROLE_TELE5) return 0x0973u;\n",
            "  return 0x0903u;\n",
            "}\n",
            "static NSDictionary *oneios_pick_stream_format(NSDictionary *formats) {\n",
            "  if (![formats isKindOfClass:[NSDictionary class]] || formats.count == 0) return nil;\n",
            "  if (formats.count == 1) {\n",
            "    id only = [formats allValues].firstObject;\n",
            "    return [only isKindOfClass:[NSDictionary class]] ? (NSDictionary *)only : nil;\n",
            "  }\n",
            "  NSDictionary *best = nil;\n",
            "  long long bestArea = -1;\n",
            "  for (id key in [[formats allKeys] sortedArrayUsingSelector:@selector(compare:)]) {\n",
            "    id cand = formats[key];\n",
            "    if (![cand isKindOfClass:[NSDictionary class]]) continue;\n",
            "    NSDictionary *d = (NSDictionary *)cand;\n",
            "    int w = [d[@\"SensorWidth\"] intValue];\n",
            "    int h = [d[@\"SensorHeight\"] intValue];\n",
            "    if (w <= 0 || h <= 0 || w > 4096 || h > 3072) continue;\n",
            "    long long area = (long long)w * (long long)h;\n",
            "    if (!best || area > bestArea) {\n",
            "      best = d;\n",
            "      bestArea = area;\n",
            "    }\n",
            "  }\n",
            "  return best;\n",
            "}\n",
            "int ISPCaptureDeviceCreate(CFAllocatorRef alloc, CFTypeRef deviceID,\n",
            "                           CFTypeRef *out) {\n",
            "  (void)deviceID;\n",
            "  oneios_disable_ane_smartstyle();\n",
            "  oneios_disable_boot_shader_prewarm();\n",
            "  oneios_install_camera_control_hooks();\n",
            "  NSString *modelDir = nil;\n",
            "  NSDictionary *profile = oneios_load_camera_profile(&modelDir);\n",
            "  NSMutableArray *streams = [NSMutableArray array];\n",
            "  NSArray *devices = [profile isKindOfClass:[NSDictionary class]] ? profile[@\"AVCaptureDevices\"] : nil;\n",
            "  if (![devices isKindOfClass:[NSArray class]]) return -12780;\n",
            "  for (NSDictionary *device in devices) {\n",
            "    if (![device isKindOfClass:[NSDictionary class]]) continue;\n",
            "    NSString *name = device[@\"uniqueName\"];\n",
            "    if (![name isKindOfClass:[NSString class]]) continue;\n",
            "    uint8_t role = 0;\n",
            "    NSString *defaultPort = @\"PortTypeBack\";\n",
            "    if ([name isEqualToString:@\"Back Camera\"]) {\n",
            "      role = ONEIOS_ROLE_WIDE;\n",
            "      defaultPort = @\"PortTypeBack\";\n",
            "    } else if ([name isEqualToString:@\"Front Camera\"] || [name isEqualToString:@\"Front Ultra Wide Camera\"]) {\n",
            "      role = ONEIOS_ROLE_FRONT;\n",
            "      defaultPort = @\"PortTypeFront\";\n",
            "    } else if ([name isEqualToString:@\"Back Ultra Wide Camera\"]) {\n",
            "      role = ONEIOS_ROLE_ULTRAWIDE;\n",
            "      defaultPort = @\"PortTypeBackSuperWide\";\n",
            "    } else if ([name isEqualToString:@\"Back Telephoto Camera\"]) {\n",
            "      role = ONEIOS_ROLE_TELE3;\n",
            "      defaultPort = @\"PortTypeBackTelephoto\";\n",
            "    } else {\n",
            "      continue;\n",
            "    }\n",
            "    if ([device[@\"iDroidCameraRole\"] isKindOfClass:[NSNumber class]]) {\n",
            "      int r = [(NSNumber *)device[@\"iDroidCameraRole\"] intValue];\n",
            "      if (r >= 1 && r <= 5) role = (uint8_t)r;\n",
            "    }\n",
            "    BOOL front = (role == ONEIOS_ROLE_FRONT);\n",
            "    NSDictionary *ms = [device[@\"MultiStream\"] isKindOfClass:[NSDictionary class]] ? device[@\"MultiStream\"] : nil;\n",
            "    NSDictionary *formats = [ms[@\"FigCaptureStreamFormats\"] isKindOfClass:[NSDictionary class]]\n",
            "        ? ms[@\"FigCaptureStreamFormats\"] : nil;\n",
            "    NSDictionary *format = oneios_pick_stream_format(formats);\n",
            "    if (![format isKindOfClass:[NSDictionary class]]) continue;\n",
            "    CFTypeRef stream = NULL;\n",
            "    int err = CMDerivedObjectCreate(alloc, &stream_table, FigCaptureStreamGetClassID(), &stream);\n",
            "    if (err) return err;\n",
            "    struct StreamState *state = CMBaseObjectGetDerivedStorage(stream);\n",
            "    pthread_mutex_init(&state->lock, NULL);\n",
            "    pthread_cond_init(&state->done, NULL);\n",
            "    state->lockInit = true;\n",
            "    state->width = [format[@\"SensorWidth\"] intValue];\n",
            "    state->height = [format[@\"SensorHeight\"] intValue];\n",
            "    state->front = front;\n",
            "    state->role = role;\n",
            "    state->physicalRole = role;\n",
            "    state->streamObject = stream;\n",
            "    state->zoomFactor = 1.0f;\n",
            "    NSString *port = [device[@\"iDroidPortType\"] isKindOfClass:[NSString class]]\n",
            "        ? device[@\"iDroidPortType\"]\n",
            "        : defaultPort;\n",
            "    state->portType = [port copy];\n",
            "    state->uniqueID = [name copy];\n",
            "    state->sensorID = oneios_default_sensor_id(modelDir, state->portType, role);\n",
            "    state->properties = [device[@\"iDroidLensProperties\"] isKindOfClass:[NSDictionary class]]\n",
            "        ? [device[@\"iDroidLensProperties\"] mutableCopy] : [[NSMutableDictionary alloc] init];\n",
            "    [streams addObject:(id)stream];\n",
            "    CFRelease(stream);\n",
            "  }"
        ),
        "ISPCaptureDeviceCreate",
    )?;
    out = replace_once(
        &out,
        concat!(
            "  int err = CMDerivedObjectCreate(alloc, &dev_table, FigCaptureDeviceGetClassID(), out);\n",
            "  if (!err)\n",
            "    *(CFArrayRef *)CMBaseObjectGetDerivedStorage(*out) = CFArrayCreateCopy(alloc, (CFArrayRef)streams);"
        ),
        concat!(
            "  int err = CMDerivedObjectCreate(alloc, &dev_table, FigCaptureDeviceGetClassID(), out);\n",
            "  if (!err) {\n",
            "    struct DeviceStorage *ds = CMBaseObjectGetDerivedStorage(*out);\n",
            "    ds->streams = CFArrayCreateCopy(alloc, (CFArrayRef)streams);\n",
            "    NSMutableDictionary *byPort = [NSMutableDictionary dictionary];\n",
            "    for (id s in streams) {\n",
            "      struct StreamState *ss = CMBaseObjectGetDerivedStorage((CFTypeRef)s);\n",
            "      if (ss && !ss->front && ss->portType) byPort[ss->portType] = s;\n",
            "    }\n",
            "    NSMutableArray *groups = [NSMutableArray array];\n",
            "    // V54 requests dual, dual-wide and triple separately, each with its own zoom origin.\n",
            "    for (NSDictionary *device in devices) {\n",
            "      if (![device isKindOfClass:[NSDictionary class]]) continue;\n",
            "      NSDictionary *zoom = device[@\"synchronizedStreamsClientBaseZoomFactorsByPortType\"];\n",
            "      if (![zoom isKindOfClass:[NSDictionary class]] || zoom.count < 2 || !zoom[@\"PortTypeBack\"]) continue;\n",
            "      NSMutableArray *rearStreams = [NSMutableArray array];\n",
            "      for (NSString *port in @[@\"PortTypeBack\", @\"PortTypeBackSuperWide\", @\"PortTypeBackTelephoto\"]) {\n",
            "        if (zoom[port] && byPort[port]) [rearStreams addObject:byPort[port]];\n",
            "      }\n",
            "      if (rearStreams.count != zoom.count) continue;\n",
            "      CFTypeRef sgObj = NULL;\n",
            "      if (CMDerivedObjectCreate(alloc, &sync_group_table, FigCaptureSynchronizedStreamsGroupGetClassID(), &sgObj) == 0 && sgObj) {\n",
            "        struct SyncGroupState *sg = CMBaseObjectGetDerivedStorage(sgObj);\n",
            "        sg->streams = CFArrayCreateCopy(alloc, (CFArrayRef)rearStreams);\n",
            "        sg->masterStream = CFRetain((CFTypeRef)byPort[@\"PortTypeBack\"]);\n",
            "        sg->props = [[NSMutableDictionary alloc] init];\n",
            "        sg->props[@\"BaseZoomFactorsByPortType\"] = zoom;\n",
            "        // 24B156 copySynchronizedStreamsGroupForStreams:error: tests only firstObject.\n",
            "        // V54 lists dual before triple. A wide-first request would always hit wide + tele,\n",
            "        // whose member checks then reject every ultra-wide stream. Publish the superset first.\n",
            "        if (rearStreams.count == 3) [groups insertObject:(id)sgObj atIndex:0];\n",
            "        else [groups addObject:(id)sgObj];\n",
            "        CFRelease(sgObj);\n",
            "      }\n",
            "    }\n",
            "    ds->syncGroups = CFArrayCreateCopy(alloc, (CFArrayRef)groups);\n",
            "  }"
        ),
        "ISPCaptureDeviceCreate DeviceStorage and syncGroups",
    )?;
    Ok(out)
}

// The HAL hands WriteMix the native, packed stream. A zero-length SOCK_SEQPACKET
// record looks like EOF to the reader. Only EINTR permits a retry without risking
// duplicate PCM, and the real-time callback must never wait for space.
fn patch_audio_driver(source: &str) -> Result<String> {
    let source = replace_once(
        source,
        "static int gSpeaker = -1;",
        r#"static bool speaker_record(int fd, const void *data, size_t size) {
  if (!data || !size || fd < 0) return false;
  ssize_t n = write(fd, data, size);
  if (n < 0 && errno == EINTR) n = write(fd, data, size);
  return n == (ssize_t)size;
}
static int gSpeaker = -1;"#,
        "speaker descriptor",
    )?;
    let source = replace_once(
        &source,
        "if (gSpeaker >= 0) write(gSpeaker, format, sizeof format);",
        "if (gSpeaker >= 0 && !speaker_record(gSpeaker, format, sizeof format)) { close(gSpeaker); gSpeaker = -1; }",
        "speaker IDAU",
    )?;
    let source = replace_once(
        &source,
        "if (gSpeaker >= 0) write(gSpeaker, mainBuffer, (size_t)frames * kBytesPerFrame);",
        "speaker_record(gSpeaker, mainBuffer, (size_t)frames * kBytesPerFrame);",
        "speaker WriteMix",
    )?;
    let source = replace_once(
        &source,
        "f->mBitsPerChannel == own->mBitsPerChannel;",
        r#"f->mBitsPerChannel == own->mBitsPerChannel &&
                  (object != kObjStream || (f->mBytesPerFrame == own->mBytesPerFrame &&
                                            f->mFramesPerPacket == own->mFramesPerPacket &&
                                            f->mBytesPerPacket == own->mBytesPerPacket));"#,
        "speaker packed PCM stride",
    )?;
    // CoreAudio uses the seed to detect a new timeline. Like the hosted engine,
    // each device starts a generation only on the transition from zero clients.
    let source = replace_once(
        &source,
        "static Float64 gHostTicksPerFrame;",
        r#"static Float64 gHostTicksPerFrame;
static UInt64 gClockSeed[kDeviceCount];        // guarded by gLock
static UInt64 gStoppedHostTime[kDeviceCount];  // final client's stop, guarded by gLock"#,
        "audio clock state",
    )?;
    let source = replace_once(
        &source,
        "gAnchorHostTime[i] = mach_absolute_time();",
        "gAnchorHostTime[i] = mach_absolute_time();\n    ++gClockSeed[i];",
        "audio clock start",
    )?;
    // A timestamp requested while stopped covers the last complete period at
    // StopIO, including periods that elapsed after the final active query.
    let source = replace_once(
        &source,
        "if (gIOClients[i]) --gIOClients[i];",
        "if (gIOClients[i] && --gIOClients[i] == 0) gStoppedHostTime[i] = mach_absolute_time();",
        "audio clock stop",
    )?;
    let source = replace_once(
        &source,
        "UInt64 now = mach_absolute_time();",
        "UInt64 now = gIOClients[i] ? mach_absolute_time() : gStoppedHostTime[i];",
        "audio clock observation",
    )?;
    replace_once(&source, "*outSeed = 1;", "*outSeed = gClockSeed[i];", "audio clock seed")
}

// Keep the pinned helper's UDP server and lease reader. Only stock mDNSResponder
// can serve the full scoped DNS-SD API, including results from its multicast cache.
fn patch_dns_bridge(src: &str) -> Result<String> {
    let (headers, body) = src.split_once("#include <xpc/xpc.h>").ok_or("missing DNS XPC header")?;
    let (listener, udp) = body.split_once("enum { kDnsHeader").ok_or("missing DNS UDP implementation")?;
    if !listener.contains("\"com.apple.dnssd.service\"") || !udp.contains("\"net.idroid.resolve4\"") {
        return Err("unexpected iDroid DNS transports".into());
    }
    let (udp, publisher) = udp.split_once("// Sets en0's service (lease)").ok_or("missing DNS service publisher")?;
    if !publisher.contains("static void publish_service(void) {") || !publisher.contains("still_published(store)") {
        return Err("unexpected iDroid DNS publisher".into());
    }
    // Drop the obsolete two-transport description while retaining the license and includes.
    let headers = match headers.split_once("// iOS's name lookups") {
        Some((license, description)) => {
            let (_, includes) = description.split_once("#include").ok_or("missing DNS includes")?;
            format!("{license}#include{includes}")
        }
        None => headers.to_owned(),
    };
    let mut out = format!(
        r#"{headers}#include <strings.h>

static int serve_queries(void);
static void publish_service(void);
int main(void) {{
  if (!serve_queries()) return 1;
  publish_service();
  dispatch_main();
}}

enum {{ kDnsHeader{udp}"#
    );
    out = replace_once(&out, "dev.idroid.dns.udp", oneios_phone::ikernel::DNS_UDP_MARKER, "UDP-only bridge marker")?;
    // reply() has validated label boundaries and appended the root dot. Refuse
    // accidental unicast .local questions, preserving the question and transaction ID.
    out = replace_once(
        &out,
        "if (!rcode && type == 1 && qclass == 1 && name_len) {",
        r#"if (!rcode && name_len >= 6 && (name_len == 6 || name[name_len - 7] == '.') &&
      !strncasecmp(name + name_len - 6, "local.", 6)) {
    out[3] |= 5;  // REFUSED
  } else if (!rcode && type == 1 && qclass == 1 && name_len) {"#,
        "local DNS boundary",
    )?;
    // A successful empty address list is NODATA. A failed sysctl (including
    // upstream exhaustion) must not turn into a negative answer for that name.
    out = replace_once(
        &out,
        r#"if (sysctlbyname("net.idroid.resolve4", addresses, &size, name, name_len)) size = 0;"#,
        r#"if (sysctlbyname("net.idroid.resolve4", addresses, &size, name, name_len)) {
      out[3] |= 2;  // SERVFAIL
      size = 0;
    }"#,
        "DNS lookup failure",
    )?;
    // Keep cellular fallback and the pinned PF_ROUTE lookup. The bridge below
    // binds Wi-Fi to configd's configured en0 service whenever available.
    out = replace_once(
        &out,
        "struct in_addr addr, mask, router;",
        "struct in_addr addr, mask, router;\n  int cellular;",
        "DNS lease",
    )?;
    out = replace_once(
        &out,
        r#"    if (strcmp(i->ifa_name, "en0") || !i->ifa_addr || i->ifa_addr->sa_family != AF_INET) continue;
    lease->addr = ((struct sockaddr_in*)i->ifa_addr)->sin_addr;
    if (i->ifa_netmask) lease->mask = ((struct sockaddr_in*)i->ifa_netmask)->sin_addr;
    break;"#,
        r#"    if (!i->ifa_addr || i->ifa_addr->sa_family != AF_INET || !i->ifa_name) continue;
    int cell = !strcmp(i->ifa_name, "pdp_ip0");
    if (!cell && strcmp(i->ifa_name, "en0")) continue;
    struct in_addr ip = ((struct sockaddr_in*)i->ifa_addr)->sin_addr;
    uint32_t v4 = ntohl(ip.s_addr);
    if (!v4 || (v4 >> 24) == 127 || (v4 >> 16) == 0xa9fe || (v4 >> 28) >= 14) continue;
    lease->cellular = cell;
    lease->addr = ip;
    lease->mask = i->ifa_netmask ? ((struct sockaddr_in*)i->ifa_netmask)->sin_addr : (struct in_addr){0};
    if (!cell) break;"#,
        "DNS interface selection",
    )?;
    out = replace_once(
        &out,
        r#"if_nametoindex("en0")"#,
        r#"if_nametoindex(lease->cellular ? "pdp_ip0" : "en0")"#,
        "DNS gateway",
    )?;
    out.push_str(include_str!("../../../../../userland/ikernel-dns/lease.inc"));
    Ok(out)
}

fn prepare_dns_bridge(cache: &Path, src: &Path) -> Result<PathBuf> {
    let raw = fs::read_to_string(src).map_err(|e| format!("{}: {e}", src.display()))?;
    let patched = patch_dns_bridge(&raw)?;
    let dir = cache.join("guest/dns");
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let dst = dir.join("idroid-dns.c");
    if fs::read_to_string(&dst).ok().as_deref() != Some(&patched) {
        fs::write(&dst, patched).map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    Ok(dst)
}

fn prepare_audio_driver(cache: &Path, src: &Path) -> Result<PathBuf> {
    let raw = fs::read_to_string(src).map_err(|e| format!("{}: {e}", src.display()))?;
    let patched = patch_audio_driver(&raw)?;
    let dir = cache.join("guest/audio");
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let dst = dir.join("idroid_audio.c");
    if fs::read_to_string(&dst).ok().as_deref() != Some(&patched) {
        fs::write(&dst, patched).map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    Ok(dst)
}

fn prepare_camera_provider(cache: &Path, src: &Path) -> Result<PathBuf> {
    let raw = fs::read_to_string(src).map_err(|e| format!("{}: {e}", src.display()))?;
    let patched = patch_camera_provider(&raw)?;
    let dst = cache.join("guest/camera/provider.m");
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    if fs::read_to_string(&dst).ok().as_deref() != Some(patched.as_str()) {
        fs::write(&dst, &patched).map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    Ok(dst)
}

fn sorted_sources(dir: &Path, exts: &[&str]) -> Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        return Err(format!("missing iDroid source directory {}", dir.display()));
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()).is_some_and(|e| exts.contains(&e)) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Plan every iOS guest unit for the selected parts. Returns `(units, skipped_shader_tests)`.
pub(crate) fn plan_units(
    repo_root: &Path,
    idroid_src: &Path,
    cache: &Path,
    parts: &[GuestPart],
    ios_min: &str,
    metallib: Option<&Path>,
    fwprep_ref: bool,
) -> Result<(Vec<GuestUnit>, Vec<String>)> {
    let mut units = Vec::new();
    let mut skipped = Vec::new();
    let target27 = format!("arm64e-apple-ios{ios_min}");

    for &part in parts {
        match part {
            GuestPart::Audio => {
                let src = require_file(&idroid_src.join("guest/audio/idroid_audio.c"))?;
                let driver = prepare_audio_driver(cache, &src)?;
                let plist = require_file(&idroid_src.join("guest/audio/Info.plist"))?;
                let plist_text = fs::read_to_string(&plist).map_err(|e| format!("{}: {e}", plist.display()))?;
                let sign_id = parse_bundle_id(&plist_text, "dev.idroid.audio");
                units.push(GuestUnit {
                    cache_key: "audio".into(),
                    label: "iDroidAudio.driver".into(),
                    sources: vec![driver],
                    extra_inputs: vec![src, plist.clone()],
                    entitlements: None,
                    plist_copy: Some((
                        plist,
                        PathBuf::from("guest/Library/Audio/Plug-Ins/HAL/iDroidAudio.driver/Info.plist"),
                    )),
                    dest_rel: PathBuf::from("guest/Library/Audio/Plug-Ins/HAL/iDroidAudio.driver/iDroidAudio"),
                    expected_arch: "arm64e",
                    min_ios: ios_min.to_owned(),
                    target: target27.clone(),
                    flags: [
                        "-O1",
                        "-Wall",
                        "-Wno-unused-parameter",
                        "-bundle",
                        "-framework",
                        "CoreFoundation",
                        "-framework",
                        "CoreAudio",
                        "-lobjc",
                    ]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                    sign_id,
                });
            }
            GuestPart::Camera => {
                let upstream_provider = require_file(&idroid_src.join("guest/camera/provider.m"))?;
                let provider = prepare_camera_provider(cache, &upstream_provider)?;
                let preview = require_file(&idroid_src.join("guest/camera/preview-layer.m"))?;
                units.push(GuestUnit {
                    cache_key: "camera".into(),
                    label: "ISP.mediacapture".into(),
                    sources: vec![provider, preview],
                    extra_inputs: vec![upstream_provider],
                    entitlements: None,
                    plist_copy: None,
                    dest_rel: PathBuf::from("guest/System/Library/MediaCapture/ISP.mediacapture"),
                    expected_arch: "arm64e",
                    min_ios: "16.0".into(),
                    target: "arm64e-apple-ios16.0".into(),
                    flags: [
                        "-O2",
                        "-dynamiclib",
                        "-Wl,-not_for_dyld_shared_cache",
                        "-fno-objc-arc",
                        "-fno-objc-msgsend-selector-stubs",
                        "-framework",
                        "Foundation",
                        "-framework",
                        "CoreMedia",
                        "-framework",
                        "CoreVideo",
                        "-framework",
                        "Accelerate",
                        "-framework",
                        "CoreFoundation",
                        "-framework",
                        "VideoToolbox",
                        "-Wl,-U,_BWCMSampleBufferCreateCopyWithNewPixelBuffer",
                        "-Wl,-U,_CMBaseObjectGetDerivedStorage,-U,_CMDerivedObjectCreate",
                        "-Wl,-U,_FigCaptureDeviceGetClassID,-U,_FigCaptureStreamGetClassID,-U,_FigCaptureSynchronizedStreamsGroupGetClassID",
                        "-Wl,-install_name,/System/Library/MediaCapture/ISP.mediacapture",
                    ]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                    sign_id: "ISP.mediacapture".into(),
                });
            }
            GuestPart::Clipboard => {
                let src = require_file(&idroid_src.join("guest/clipboard/main.m"))?;
                let plist = require_file(&idroid_src.join("guest/clipboard/Info.plist"))?;
                let plist_text = fs::read_to_string(&plist).map_err(|e| format!("{}: {e}", plist.display()))?;
                let sign_id = parse_bundle_id(&plist_text, "dev.idroid.clip");
                units.push(GuestUnit {
                    cache_key: "clipboard".into(),
                    label: "Clip.app".into(),
                    sources: vec![src],
                    extra_inputs: vec![plist.clone()],
                    entitlements: None,
                    plist_copy: Some((
                        plist,
                        PathBuf::from("guest/usr/local/share/idroid/clip/Payload/Clip.app/Info.plist"),
                    )),
                    dest_rel: PathBuf::from("guest/usr/local/share/idroid/clip/Payload/Clip.app/Clip"),
                    expected_arch: "arm64",
                    min_ios: "15.0".into(),
                    target: "arm64-apple-ios15.0".into(),
                    flags: ["-O1", "-Wall", "-fobjc-arc", "-framework", "Foundation", "-framework", "UIKit"]
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                    sign_id,
                });
            }
            GuestPart::Dns => {
                let src = require_file(&idroid_src.join("guest/dns/idroid-dns.c"))?;
                let ent = if fwprep_ref {
                    require_file(&idroid_src.join("guest/dns/idroid-dns.entitlements"))?
                } else {
                    require_file(&repo_root.join("userland/ikernel-dns/entitlements.plist"))?
                };
                // The pinned Go reference still assigns the Mach service to this binary.
                let (bridge, extra_inputs) =
                    if fwprep_ref { (src, Vec::new()) } else { (prepare_dns_bridge(cache, &src)?, vec![src]) };
                units.push(GuestUnit {
                    cache_key: "dns".into(),
                    label: "idroid-dns".into(),
                    sources: vec![bridge],
                    extra_inputs,
                    entitlements: Some(ent),
                    plist_copy: None,
                    dest_rel: PathBuf::from("guest/usr/libexec/idroid-dns"),
                    expected_arch: "arm64e",
                    min_ios: ios_min.to_owned(),
                    target: target27.clone(),
                    flags: [
                        "-O1",
                        "-Wall",
                        "-fblocks",
                        "-framework",
                        "CoreFoundation",
                        "-framework",
                        "SystemConfiguration",
                    ]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                    sign_id: "idroid-dns".into(),
                });
            }
            GuestPart::Gpsd => {
                let dir = repo_root.join("userland/ikernel-gpsd");
                let proto = require_file(&dir.join("coregps_proto.c"))?;
                let main = require_file(&dir.join("ikernel-gpsd.m"))?;
                let hdr = require_file(&dir.join("coregps_proto.h"))?;
                let ent = require_file(&dir.join("entitlements.plist"))?;
                units.push(GuestUnit {
                    cache_key: "gpsd".into(),
                    label: "ikernel-gpsd".into(),
                    sources: vec![proto, main],
                    extra_inputs: vec![hdr],
                    entitlements: Some(ent),
                    plist_copy: None,
                    dest_rel: PathBuf::from("guest/usr/libexec/ikernel-gpsd"),
                    expected_arch: "arm64e",
                    min_ios: ios_min.to_owned(),
                    target: target27.clone(),
                    flags: ["-O2", "-Wall", "-Wextra", "-fobjc-arc", "-framework", "Foundation"]
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                    sign_id: "com.apple.gpsd".into(),
                });
            }
            GuestPart::Netbench => {
                units.push(GuestUnit {
                    cache_key: "netbench".into(),
                    label: "iOS loopback TCP benchmark".into(),
                    sources: vec![require_file(&repo_root.join("runtime/ikernel/tests/netbench.c"))?],
                    extra_inputs: vec![],
                    entitlements: None,
                    plist_copy: None,
                    // Never include diagnostic binaries in the prepared root or shipping runtime.
                    dest_rel: PathBuf::from("bench/netbench-ios"),
                    expected_arch: "arm64e",
                    min_ios: ios_min.to_owned(),
                    target: target27.clone(),
                    flags: ["-O2", "-Wall", "-Wextra"].into_iter().map(str::to_owned).collect(),
                    sign_id: "org.oneios.netbench".into(),
                });
            }
            GuestPart::UltraIsland => {
                let dir = repo_root.join("userland/ultra-island");
                units.push(GuestUnit {
                    cache_key: "ultra-island".into(),
                    label: "Ultra Island".into(),
                    sources: vec![
                        require_file(&dir.join("ultra_island_geometry.c"))?,
                        require_file(&dir.join("UltraIslandTweak.m"))?,
                    ],
                    extra_inputs: vec![
                        require_file(&dir.join("ultra_island_geometry.h"))?,
                        require_file(&dir.join("ultra_island_targets.h"))?,
                    ],
                    entitlements: None,
                    plist_copy: None,
                    dest_rel: PathBuf::from("guest/usr/local/lib/liboneios-ultra-island.dylib"),
                    expected_arch: "arm64e",
                    min_ios: ios_min.to_owned(),
                    target: target27.clone(),
                    flags: [
                        "-O2",
                        "-Wall",
                        "-Wextra",
                        "-Werror",
                        "-fobjc-arc",
                        "-dynamiclib",
                        "-install_name",
                        "/usr/local/lib/liboneios-ultra-island.dylib",
                        "-framework",
                        "Foundation",
                        "-framework",
                        "UIKit",
                        "-framework",
                        "CoreGraphics",
                    ]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                    sign_id: "org.oneios.UltraIsland".into(),
                });
            }
            GuestPart::OneiosApp => {
                let dir = repo_root.join("userland/OneiOSApp/LinuxUIKit");
                let src = require_file(&dir.join("main.m"))?;
                let plist = require_file(&dir.join("Info.plist"))?;
                let ent = require_file(&repo_root.join("userland/OneiOSApp/OneiOS/entitlements.plist"))?;
                let plist_text = fs::read_to_string(&plist).map_err(|e| format!("{}: {e}", plist.display()))?;
                let sign_id = parse_bundle_id(&plist_text, "org.oneios.ControlCenter");
                units.push(GuestUnit {
                    cache_key: "oneios-app".into(),
                    label: "OneiOS.app".into(),
                    sources: vec![src],
                    extra_inputs: vec![plist.clone()],
                    entitlements: Some(ent),
                    plist_copy: Some((plist, PathBuf::from("guest/Applications/OneiOS.app/Info.plist"))),
                    dest_rel: PathBuf::from("guest/Applications/OneiOS.app/OneiOS"),
                    expected_arch: "arm64e",
                    min_ios: ios_min.to_owned(),
                    target: target27.clone(),
                    flags: [
                        "-O2",
                        "-Wall",
                        "-Wextra",
                        "-Werror",
                        "-fobjc-arc",
                        "-framework",
                        "Foundation",
                        "-framework",
                        "UIKit",
                        "-framework",
                        "CoreFoundation",
                        "-framework",
                        "CoreGraphics",
                        "-framework",
                        "QuartzCore",
                    ]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                    sign_id,
                });
            }
            GuestPart::Installer => {
                let src = require_file(&idroid_src.join("guest/installer/idroid-installd.m"))?;
                let ent = require_file(&idroid_src.join("guest/installer/entitlements.plist"))?;
                let mut headers = Vec::new();
                for rel in INSTALLER_HEADERS {
                    let path = idroid_src.join(rel);
                    if path.is_file() {
                        headers.push(path);
                    }
                }
                units.push(GuestUnit {
                    cache_key: "installer".into(),
                    label: "idroid-installd".into(),
                    sources: vec![src],
                    extra_inputs: headers,
                    entitlements: Some(ent),
                    plist_copy: None,
                    dest_rel: PathBuf::from("guest/usr/libexec/idroid-installd"),
                    expected_arch: "arm64e",
                    min_ios: ios_min.to_owned(),
                    target: target27.clone(),
                    flags: ["-O1", "-g", "-Wall", "-fobjc-arc", "-framework", "Foundation"]
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                    sign_id: "idroid-installd".into(),
                });
            }
            GuestPart::Tests => {
                units.push(GuestUnit {
                    cache_key: "test-aiocheck".into(),
                    label: "native asynchronous file I/O check".into(),
                    sources: vec![require_file(&repo_root.join("runtime/ikernel/tests/aiocheck.c"))?],
                    extra_inputs: vec![],
                    entitlements: None,
                    plist_copy: None,
                    dest_rel: PathBuf::from("guest/usr/local/bin/aiocheck"),
                    expected_arch: "arm64e",
                    min_ios: ios_min.to_owned(),
                    target: target27.clone(),
                    flags: ["-O2", "-Wall", "-Wextra"].into_iter().map(str::to_owned).collect(),
                    sign_id: "aiocheck".into(),
                });
                units.push(GuestUnit {
                    cache_key: "test-clockcheck".into(),
                    label: "native Mach and TimeSync clock check".into(),
                    sources: vec![require_file(&repo_root.join("runtime/ikernel/tests/clockcheck.c"))?],
                    extra_inputs: vec![],
                    entitlements: None,
                    plist_copy: None,
                    dest_rel: PathBuf::from("guest/usr/local/bin/clockcheck"),
                    expected_arch: "arm64e",
                    min_ios: ios_min.to_owned(),
                    target: target27.clone(),
                    flags: ["-O2", "-Wall", "-Wextra", "-framework", "CoreFoundation", "-framework", "IOKit"]
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                    sign_id: "clockcheck".into(),
                });
                for src in sorted_sources(&idroid_src.join("tests/guest"), &["c", "m"])? {
                    let name = src
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .ok_or_else(|| format!("non-UTF-8 test source {}", src.display()))?
                        .to_owned();
                    if matches!(name.as_str(), "clockcheck" | "aiocheck") {
                        return Err(format!("upstream {name} conflicts with the native guest test"));
                    }
                    let Some(extra) = test_extra_flags(&name, metallib) else {
                        skipped.push(name);
                        continue;
                    };
                    let mut flags: Vec<String> =
                        ["-O1", "-g", "-fobjc-arc", "-framework", "Foundation", "-framework", "IOKit"]
                            .into_iter()
                            .map(str::to_owned)
                            .collect();
                    flags.extend(extra);
                    flags.push("-lsqlite3".into());
                    let mut extra_inputs = Vec::new();
                    if name == "bootfixes" {
                        // The iOS 27 libSystem stubs export both calls. SDK 26.5 lacks the
                        // declarations and Darwin 27's O_CLOFORK (also in iDroid kernel/darwin.h).
                        const DECLS: &str = r#"#include <fcntl.h>
#include <unistd.h>
#ifndef O_CLOFORK
#define O_CLOFORK 0x08000000
extern int pipe2(int [2], int);
extern int dup3(int, int, int);
#endif
"#;
                        let dir = cache.join("guest/include");
                        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                        let header = dir.join("bootfixes_sdk.h");
                        if fs::read_to_string(&header).ok().as_deref() != Some(DECLS) {
                            fs::write(&header, DECLS).map_err(|e| format!("{}: {e}", header.display()))?;
                        }
                        flags.extend(["-include".into(), header.display().to_string()]);
                        extra_inputs.push(header);
                    }
                    if name == "installtxn" {
                        for rel in ["guest/installer/install_transaction.h", "guest/installer/install_registration.h"] {
                            let h = idroid_src.join(rel);
                            if h.is_file() {
                                extra_inputs.push(h);
                            }
                        }
                    }
                    if SHADER_TESTS.contains(&name.as_str()) {
                        if let Some(lib) = metallib {
                            extra_inputs.push(lib.to_path_buf());
                        }
                    }
                    units.push(GuestUnit {
                        cache_key: format!("test-{name}"),
                        label: format!("tests/guest/{name}"),
                        sources: vec![src],
                        extra_inputs,
                        entitlements: None,
                        plist_copy: None,
                        dest_rel: PathBuf::from(format!("guest/usr/local/bin/{name}")),
                        expected_arch: "arm64e",
                        min_ios: ios_min.to_owned(),
                        target: target27.clone(),
                        flags,
                        sign_id: name,
                    });
                }

                let abi_header = idroid_src.join("tests/abi/abi.h");
                for src in sorted_sources(&idroid_src.join("tests/abi"), &["c"])? {
                    let name = src
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .ok_or_else(|| format!("non-UTF-8 ABI test source {}", src.display()))?
                        .to_owned();
                    let bin_name = format!("abi-{name}");
                    let extra_inputs = if abi_header.is_file() { vec![abi_header.clone()] } else { Vec::new() };
                    units.push(GuestUnit {
                        cache_key: format!("abi-{name}"),
                        label: format!("tests/abi/{name}"),
                        sources: vec![src],
                        extra_inputs,
                        entitlements: None,
                        plist_copy: None,
                        dest_rel: PathBuf::from(format!("guest/usr/local/bin/{bin_name}")),
                        expected_arch: "arm64e",
                        min_ios: ios_min.to_owned(),
                        target: target27.clone(),
                        flags: ["-O1", "-g"].into_iter().map(str::to_owned).collect(),
                        sign_id: bin_name,
                    });
                }
            }
        }
    }

    Ok((units, skipped))
}

/// Stable SHA-256 cache stamp over a guest unit's target, flags, toolchain identity, and every input file.
pub(crate) fn unit_stamp(unit: &GuestUnit, sdk: &Path, tbd: &Path, ld_version: &str) -> Result<String> {
    let mut hasher = Sha256::new();
    for field in [
        "oneios-ikernel-guest-v1",
        unit.cache_key.as_str(),
        unit.expected_arch,
        unit.min_ios.as_str(),
        unit.target.as_str(),
        unit.sign_id.as_str(),
        ld_version,
    ] {
        hasher.update(field.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(sdk.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    if tbd.join("usr/lib/libSystem.B.tbd").is_file() {
        hasher.update(tbd.to_string_lossy().as_bytes());
    }
    hasher.update(b"\0");
    for flag in &unit.flags {
        hasher.update(flag.as_bytes());
        hasher.update(b"\0");
    }
    for path in unit.sources.iter().chain(unit.extra_inputs.iter()).chain(unit.entitlements.iter()) {
        hasher.update(path.file_name().unwrap_or_default().to_string_lossy().as_bytes());
        hasher.update(b"\0");
        let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        hasher.update(&bytes);
        hasher.update(b"\0");
    }
    Ok(oneios_common::hex(&hasher.finalize()))
}

fn resolve_metallib(ctx: &Ctx, idroid_src: &Path, ios_min: &str) -> Result<Option<PathBuf>> {
    if let Some(prebuilt) = std::env::var_os("IOS_METALLIB").filter(|v| !v.is_empty()).map(PathBuf::from) {
        if !prebuilt.is_file() {
            return Err(format!("IOS_METALLIB={} does not exist", prebuilt.display()));
        }
        return Ok(Some(prebuilt));
    }
    let shader = idroid_src.join("tests/guest/metaltri.metal");
    if !shader.is_file() || !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let shader_dir = ctx.cache.join("guest/shaders");
    fs::create_dir_all(&shader_dir).map_err(|e| format!("{}: {e}", shader_dir.display()))?;
    let air = shader_dir.join("metaltri.air");
    let lib = shader_dir.join("metaltri.metallib");
    let stamp_path = shader_dir.join("metaltri.sha256");

    let mut hasher = Sha256::new();
    hasher.update(ios_min.as_bytes());
    hasher.update(b"\0");
    hasher.update(fs::read(&shader).map_err(|e| format!("{}: {e}", shader.display()))?);
    let stamp = oneios_common::hex(&hasher.finalize());
    if lib.is_file() && fs::read_to_string(&stamp_path).ok().as_deref() == Some(stamp.as_str()) {
        return Ok(Some(lib));
    }

    job::step("compile metaltri.metallib (xcrun metal)");
    logged(
        Command::new("xcrun")
            .args(["-sdk", "iphoneos", "metal", &format!("-mios-version-min={ios_min}"), "-c"])
            .arg(&shader)
            .arg("-o")
            .arg(&air),
        &ctx.cache.join("logs/guest-metaltri-air.log"),
        "xcrun metal (metaltri.metal)",
        |_| {},
    )?;
    logged(
        Command::new("xcrun").args(["-sdk", "iphoneos", "metallib"]).arg(&air).arg("-o").arg(&lib),
        &ctx.cache.join("logs/guest-metaltri-lib.log"),
        "xcrun metallib (metaltri.air)",
        |_| {},
    )?;
    fs::write(&stamp_path, &stamp).map_err(|e| format!("{}: {e}", stamp_path.display()))?;
    Ok(Some(lib))
}

fn audio_plugin_include_dir(ctx: &Ctx, ios_sdk: &Path) -> Option<PathBuf> {
    if ios_sdk.join("System/Library/Frameworks/CoreAudio.framework/Headers/AudioServerPlugIn.h").is_file() {
        return None;
    }
    // iPhoneOS 26.x SDKs omit AudioServerPlugIn.h / AudioHardwareBase.h even though iOS's
    // CoreAudio HAL implements the same ABI; borrow those two headers from the sibling MacOSX.sdk
    // inside the same Platforms directory when present.
    let platforms = ios_sdk.parent()?.parent()?.parent()?.parent()?;
    let mac_headers = platforms.join(
        "MacOSX.platform/Developer/SDKs/MacOSX.sdk/System/Library/Frameworks/CoreAudio.framework/Versions/A/Headers",
    );
    let asp = mac_headers.join("AudioServerPlugIn.h");
    let ahb = mac_headers.join("AudioHardwareBase.h");
    if !asp.is_file() || !ahb.is_file() {
        return None;
    }
    let inc_root = ctx.cache.join("guest/include");
    let ca_dir = inc_root.join("CoreAudio");
    fs::create_dir_all(&ca_dir).ok()?;
    for (name, src) in [("AudioServerPlugIn.h", asp), ("AudioHardwareBase.h", ahb)] {
        let dst = ca_dir.join(name);
        if fs::read_link(&dst).ok().as_deref() != Some(src.as_path()) {
            let _ = fs::remove_file(&dst);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&src, &dst).ok()?;
        }
    }
    Some(inc_root)
}

fn build_unit(ctx: &Ctx, ios: &IosEnv, clang: &Path, allocate: &Path, unit: &GuestUnit) -> Result<Vec<PathBuf>> {
    let stamp = unit_stamp(unit, &ios.sdk, &ios.tbd, &ios.ld_version)?;
    let staged = ctx.cache.join("guest/stage").join(&unit.dest_rel);
    let stamp_path = ctx.cache.join("guest/stamps").join(format!("{}.sha256", unit.cache_key));

    let cached_ok = staged.is_file()
        && fs::read_to_string(&stamp_path).ok().as_deref() == Some(stamp.as_str())
        && fs::read(&staged)
            .ok()
            .is_some_and(|bytes| MachO::parse(&bytes).is_ok_and(|m| m.arch() == unit.expected_arch));

    if !cached_ok {
        if let Some(parent) = staged.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        if let Some(parent) = stamp_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let staged_name = staged.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let staged_tmp = staged.with_file_name(format!(".{staged_name}.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&staged_tmp);
        let temp = job::temp(staged_tmp.clone());

        let mut cmd = Command::new(clang);
        cmd.current_dir(&ctx.root);
        ios.apply(&mut cmd);
        cmd.env("IOS_MIN", &unit.min_ios).env("IOS_TARGET", &unit.target).arg("-target").arg(&unit.target);
        if unit.cache_key == "audio" {
            if let Some(inc_dir) = audio_plugin_include_dir(ctx, &ios.sdk) {
                cmd.arg("-isystem").arg(inc_dir);
            }
        }
        cmd.args(&unit.flags).args(&unit.sources).arg("-o").arg(&staged_tmp);
        let log = ctx.cache.join(format!("logs/guest-{}.log", unit.cache_key));
        logged(&mut cmd, &log, &format!("ios-clang ({})", unit.label), |_| {})?;

        let dsym = PathBuf::from(format!("{}.dSYM", staged_tmp.display()));
        if dsym.exists() {
            let _ = fs::remove_dir_all(&dsym);
        }

        let bytes = fs::read(&staged_tmp).map_err(|e| format!("{}: {e}", staged_tmp.display()))?;
        let macho = MachO::parse(&bytes).map_err(|e| format!("{}: invalid Mach-O: {e:#}", unit.label))?;
        if macho.arch() != unit.expected_arch {
            return Err(format!(
                "{}: built Mach-O arch is {}, expected {}",
                unit.label,
                macho.arch(),
                unit.expected_arch
            ));
        }

        let ent_bytes = match &unit.entitlements {
            Some(path) => Some(fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?),
            None => None,
        };
        let staged_str = staged_tmp.to_str().ok_or_else(|| format!("{}: non-UTF-8 path", staged_tmp.display()))?;
        oneios_ios::sign::sign(staged_str, &unit.sign_id, ent_bytes.as_deref(), allocate)
            .map_err(|e| format!("sign {}: {e:#}", unit.label))?;

        fs::rename(temp.path(), &staged)
            .map_err(|e| format!("{} -> {}: {e}", temp.path().display(), staged.display()))?;
        temp.keep();
        fs::write(&stamp_path, &stamp).map_err(|e| format!("{}: {e}", stamp_path.display()))?;
    }

    let mut outputs = Vec::new();
    let dest = ctx.out.join(&unit.dest_rel);
    copy_into_place(&staged, &dest, 0o755)?;
    outputs.push(dest.clone());

    if let Some((src_plist, dest_plist_rel)) = &unit.plist_copy {
        let dest_plist = ctx.out.join(dest_plist_rel);
        copy_into_place(src_plist, &dest_plist, 0o644)?;
        outputs.push(dest_plist);
    }

    if unit.cache_key == "oneios-app" {
        let bundle_dir = dest.parent().ok_or_else(|| format!("{}: missing parent directory", dest.display()))?;
        for (name, size) in [("AppIcon60x60@3x.png", 180u32), ("AppIcon60x60@2x.png", 120u32)] {
            let icon_path = bundle_dir.join(name);
            write_png_atomic(&icon_path, &render_oneios_icon_png(size))?;
            outputs.push(icon_path);
        }
    }

    Ok(outputs)
}

fn png_crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    out.extend_from_slice(&png_crc32(chunk_type, data).to_be_bytes());
}

fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    let mut z = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
    // Zlib header: CMF=0x78 (deflate, 32K window), FLG=0x01 (no dict, FCHECK passes mod 31).
    z.push(0x78);
    z.push(0x01);

    let mut offset = 0usize;
    if raw.is_empty() {
        z.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    } else {
        while offset < raw.len() {
            let end = (offset + 65535).min(raw.len());
            let chunk = &raw[offset..end];
            let bfinal = u8::from(end == raw.len());
            let len = chunk.len() as u16;
            let nlen = !len;
            z.push(bfinal);
            z.extend_from_slice(&len.to_le_bytes());
            z.extend_from_slice(&nlen.to_le_bytes());
            z.extend_from_slice(chunk);
            offset = end;
        }
    }

    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in raw {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    z.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
    z
}

/// Renders the OneiOS mark at Home Screen or asset-catalog scale as an opaque PNG.
pub(crate) fn render_oneios_icon_png(size: u32) -> Vec<u8> {
    let w = size.max(1);
    let h = w;
    let stride = 1 + (w as usize) * 3;
    let mut raw = Vec::with_capacity(stride * (h as usize));
    let inv = 1.0 / f64::from(w);
    let strokes =
        [((0.361, 0.394), (0.526, 0.260)), ((0.526, 0.260), (0.526, 0.742)), ((0.372, 0.742), (0.668, 0.742))];

    for y in 0..h {
        raw.push(0); // PNG filter: None.
        let fy = (f64::from(y) + 0.5) * inv;
        for x in 0..w {
            let fx = (f64::from(x) + 0.5) * inv;
            let distance = strokes.iter().fold(f64::INFINITY, |nearest, &((ax, ay), (bx, by))| {
                let (dx, dy) = (bx - ax, by - ay);
                let at = (((fx - ax) * dx + (fy - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
                nearest.min((fx - ax - at * dx).hypot(fy - ay - at * dy))
            });
            let coverage = ((0.066 - distance) / inv + 0.5).clamp(0.0, 1.0);
            let glow = (1.0 - (fx - 0.27).hypot(fy - 0.19) * 1.18).max(0.0).powi(2);
            let background = [10.0 + 14.0 * glow, 24.0 + 47.0 * glow, 27.0 + 43.0 * glow];
            let mark = [111.0 + 133.0 * (1.0 - fy), 216.0 + 37.0 * (1.0 - fy), 175.0 + 74.0 * (1.0 - fy)];
            for (background, mark) in background.into_iter().zip(mark) {
                raw.push((background + (mark - background) * coverage).round() as u8);
            }
        }
    }

    let mut png = Vec::with_capacity(raw.len() + 128);
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 2; // RGB
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    let idat = zlib_stored(&raw);
    push_png_chunk(&mut png, b"IDAT", &idat);
    push_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_png_atomic(destination: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let name = destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = destination.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, destination).map_err(|e| format!("{} -> {}: {e}", tmp.display(), destination.display()))
}

fn android_netbench(ctx: &Ctx, unit: &GuestUnit) -> Result<PathBuf> {
    let (ndk, tools) = crate::build_runtime::android_ndk().map_err(|e| e.to_string())?;
    let cc = tools.join("aarch64-linux-android30-clang");
    let stamp = unit_stamp(unit, &ndk, &tools, "netbench-android30-static-v1")?;
    let dir = ctx.cache.join("guest/android").join(stamp);
    let cached = dir.join("netbench");
    let dest = ctx.out.join("bench/netbench-android");
    if cached.is_file() && crate::build_ikernel::stage(&cached, &dest).is_ok() {
        return Ok(dest);
    }
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!("netbench.{}.tmp", std::process::id()));
    let mut cmd = Command::new(cc);
    cmd.args(&unit.flags).args(["-std=c11", "-static"]).args(&unit.sources).arg("-o").arg(&tmp);
    let result = logged(&mut cmd, &ctx.cache.join("logs/netbench-android.log"), "build Android TCP benchmark", |_| {})
        .and_then(|()| crate::build_ikernel::stage(&tmp, &cached));
    let _ = fs::remove_file(&tmp);
    result?;
    crate::build_ikernel::stage(&cached, &dest)?;
    Ok(dest)
}

pub(crate) fn build(ctx: &Ctx) -> Result<Vec<PathBuf>> {
    let parts = resolve_parts(&ctx.guest_parts);
    let needs_idroid = parts
        .iter()
        .any(|p| !matches!(p, GuestPart::Gpsd | GuestPart::UltraIsland | GuestPart::OneiosApp | GuestPart::Netbench));
    let idroid_src = if needs_idroid { ctx.source()? } else { ctx.root.clone() };
    let clang = ctx.root.join("scripts/ios/ios-clang");
    if !oneios_ios::is_executable(&clang) {
        return Err(format!("missing iOS clang wrapper at {}", clang.display()));
    }
    let ios = IosEnv::load(&ctx.root).map_err(|e| e.to_string())?;
    let allocate = ios_allocator(&ctx.root)?;
    let ios_min = std::env::var("IOS_MIN").unwrap_or_else(|_| "27.0".to_owned());

    let metallib = if parts.contains(&GuestPart::Tests) { resolve_metallib(ctx, &idroid_src, &ios_min)? } else { None };

    let (units, skipped) =
        plan_units(&ctx.root, &idroid_src, &ctx.cache, &parts, &ios_min, metallib.as_deref(), ctx.fwprep_ref)?;
    if !skipped.is_empty() {
        eprintln!(
            "build ikernel: guest: skipping {} (Metal shader compilation needs macOS Xcode or IOS_METALLIB=FILE)",
            skipped.join(", ")
        );
    }

    job::step(&format!("compile & sign iKernel guest ({} binaries)", units.len()));
    let progress = job::Progress::new("build ikernel guest", "binaries", units.len() as u64);
    let results: Vec<Mutex<Option<Vec<PathBuf>>>> = (0..units.len()).map(|_| Mutex::new(None)).collect();
    let indexed: Vec<(usize, &GuestUnit)> = units.iter().enumerate().collect();

    let status = run_parallel(&indexed, ctx.jobs, |(idx, unit)| {
        let mut built = build_unit(ctx, &ios, &clang, &allocate, unit)?;
        if unit.cache_key == "netbench" {
            if ctx.guest_parts.is_empty() && crate::build_runtime::android_ndk().is_err() {
                eprintln!("build ikernel: guest: skipping Android netbench peer (no Android NDK)");
            } else {
                built.push(android_netbench(ctx, unit)?);
            }
        }
        *results[*idx].lock().unwrap() = Some(built);
        progress.add(1);
        Ok(())
    });
    if status.is_ok() {
        progress.finish();
    }
    status?;

    let mut outputs = Vec::new();
    for slot in results {
        if let Some(paths) = slot.into_inner().unwrap() {
            outputs.extend(paths);
        }
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUDIO_FIXTURE: &str = r#"
static int gSpeaker = -1;
static void start(void) {
  const uint32_t format[4] = {0x55414449, 48000, 2, 16};
  if (gSpeaker >= 0) write(gSpeaker, format, sizeof format);
}
static void mix(const void *mainBuffer, unsigned frames) {
  if (gSpeaker >= 0) write(gSpeaker, mainBuffer, (size_t)frames * kBytesPerFrame);
}
static bool accepts(const Format *f, const Format *own, int object) {
  return f->mBitsPerChannel == own->mBitsPerChannel;
}
static UInt32 gIOClients[kDeviceCount];
static UInt64 gAnchorHostTime[kDeviceCount], gPeriods[kDeviceCount];
static Float64 gHostTicksPerFrame;
static void start_clock(int i) {
  if (gIOClients[i]++ == 0) {
    gPeriods[i] = 0;
    gAnchorHostTime[i] = mach_absolute_time();
  }
}
static void stop_clock(int i) {
  if (gIOClients[i]) --gIOClients[i];
}
static void stamp(int i, Float64 *outSampleTime, UInt64 *outHostTime, UInt64 *outSeed) {
  const Float64 ticks_per_period = gHostTicksPerFrame * kPeriodFrames;
  UInt64 now = mach_absolute_time();
  if (gAnchorHostTime[i] && ticks_per_period > 0 && now > gAnchorHostTime[i]) {
    UInt64 periods = (UInt64)((now - gAnchorHostTime[i]) / ticks_per_period);
    if (periods > gPeriods[i]) gPeriods[i] = periods;
  }
  *outSampleTime = (Float64)(gPeriods[i] * kPeriodFrames);
  *outHostTime = gAnchorHostTime[i] + (UInt64)(gPeriods[i] * ticks_per_period);
  *outSeed = 1;
}
"#;

    const DNS_FIXTURE: &str = r#"#include <xpc/xpc.h>
int main(void) { mach_listener("com.apple.dnssd.service"); }
enum { kDnsHeader = 12 };
static int answer(const char *name, size_t name_len, int type, int qclass, int rcode) {
  unsigned char out[4] = {0, 0, 0, 0x80};
  if (!rcode && type == 1 && qclass == 1 && name_len) {
    uint32_t addresses[16];
    size_t size = sizeof addresses;
    if (sysctlbyname("net.idroid.resolve4", addresses, &size, name, name_len)) size = 0;
    if (size) return -(int)(size / 4);
  }
  assert(out[3] & 0x80);
  return out[3] & 15;
}
static const char *queue = "dev.idroid.dns.udp";
struct Lease { struct in_addr addr, mask, router; };
static void choose(struct Lease *lease, struct ifaddrs *list) {
  for (struct ifaddrs* i = list; i; i = i->ifa_next) {
    if (strcmp(i->ifa_name, "en0") || !i->ifa_addr || i->ifa_addr->sa_family != AF_INET) continue;
    lease->addr = ((struct sockaddr_in*)i->ifa_addr)->sin_addr;
    if (i->ifa_netmask) lease->mask = ((struct sockaddr_in*)i->ifa_netmask)->sin_addr;
    break;
  }
}
// if_nametoindex("en0")
// Sets en0's service (lease)
static void publish_service(void) { still_published(store); }
"#;

    #[cfg(unix)]
    #[test]
    fn dns_bridge_keeps_unicast_and_never_forwards_local_names() {
        let patched = patch_dns_bridge(DNS_FIXTURE).unwrap();
        assert!(!patched.contains("com.apple.dnssd.service"));
        assert!(patched.contains(oneios_phone::ikernel::DNS_UDP_MARKER));
        assert!(patched.contains(r#"if_nametoindex(lease->cellular ? "pdp_ip0" : "en0")"#));
        assert!(patched.contains(r#"lease->cellular ? CFSTR("pdp_ip0") : CFSTR("en0")"#));
        assert!(!patched.contains("still_published(store)"));
        assert!(patch_dns_bridge(&DNS_FIXTURE.replace("still_published(store)", "")).is_err());
        assert!(patch_dns_bridge(&DNS_FIXTURE.replace("type == 1", "type == 2")).is_err());
        assert!(patch_dns_bridge(&DNS_FIXTURE.replace("size = 0;", "size = 4;")).is_err());
        let source = [
            r#"#include <assert.h>
#include <ifaddrs.h>
#include <netinet/in.h>
#include <string.h>
#include <strings.h>
static int calls, fail;
static size_t count;
#define sysctlbyname fixture_sysctl
static int fixture_sysctl(const char *oid, uint32_t *out, size_t *size, const char *name, size_t name_len) {
  assert(!strcmp(oid, "net.idroid.resolve4"));
  assert(!strcmp(name, "notlocal.") || !strcmp(name, "local.example."));
  assert(name_len == strlen(name) && *size >= count * 4);
  ++calls;
  if (fail) return -1;
  *size = count * 4;
  memset(out, 0, *size);
  return 0;
}
"#,
            &patched[patched.find("enum { kDnsHeader").unwrap()..patched.find("// if_nametoindex").unwrap()],
            r#"
#define query(name, type) answer(name, sizeof(name) - 1, type, 1, 0)
int main(void) {
  assert(query("local.", 1) == 5);
  assert(query("tv.LoCaL.", 1) == 5);
  assert(query("_airplay._tcp.local.", 33) == 5);
  assert(query("example.", 28) == 0 && !calls);
  fail = 1;
  assert(query("notlocal.", 1) == 2 && calls == 1);
  fail = 0;
  assert(query("notlocal.", 1) == 0 && calls == 2);
  count = 2;
  assert(query("notlocal.", 1) == -2 && query("local.example.", 1) == -2 && calls == 4);
  struct sockaddr_in a = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(0xc0000201)};
  struct ifaddrs wifi = {.ifa_name = "en0", .ifa_addr = (struct sockaddr *)&a};
  struct ifaddrs cell = {.ifa_name = "pdp_ip0", .ifa_addr = (struct sockaddr *)&a};
  struct Lease lease = {0};
  choose(&lease, NULL);
  assert(!lease.addr.s_addr);
  choose(&lease, &cell);
  assert(lease.addr.s_addr && lease.cellular);
  cell.ifa_next = &wifi;
  choose(&lease, &cell);
  assert(lease.addr.s_addr && !lease.cellular);
  a.sin_addr.s_addr = htonl(0xa9fe0102);
  lease = (struct Lease){0};
  choose(&lease, &wifi);
  assert(!lease.addr.s_addr);
  return 0;
}
"#,
        ]
        .concat();
        let dir = std::env::temp_dir().join(format!("oneios-dns-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("test.c");
        let bin = dir.join("test");
        fs::write(&src, source).unwrap();
        assert!(Command::new("cc").arg(&src).arg("-o").arg(&bin).status().unwrap().success());
        assert!(Command::new(bin).status().unwrap().success());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn dns_bridge_reconciles_configured_en0_lease_with_core_foundation() {
        // SystemConfiguration isn't available on Linux. Test the real CF dictionary
        // changes on macOS and with Swift's CoreFoundation when present on Linux.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../userland/ikernel-dns");
        let bin = std::env::temp_dir().join(format!("oneios-dns-lease-test-{}", std::process::id()));
        let mut cc = Command::new("clang");
        cc.current_dir(dir).args(["-fblocks", "-Wall", "-Wextra", "-Werror", "test_lease.c", "-o"]).arg(&bin);
        if cfg!(target_os = "macos") {
            cc.args(["-framework", "CoreFoundation"]);
        } else {
            let Ok(swift) = Command::new("swiftc").arg("-print-target-info").output() else {
                eprintln!("Skipping the CoreFoundation fixture because swiftc is unavailable");
                return;
            };
            let info: serde_json::Value = serde_json::from_slice(&swift.stdout).unwrap();
            let include = Path::new(info["paths"]["runtimeResourcePath"].as_str().unwrap());
            let lib = include.join("linux");
            cc.arg("-isystem").arg(include).arg("-L").arg(&lib).arg(format!("-Wl,-rpath,{}", lib.display()));
            cc.args(["-lFoundation", "-lBlocksRuntime"]);
        }
        assert!(cc.status().unwrap().success());
        let result = Command::new(&bin).status().unwrap();
        fs::remove_file(bin).unwrap();
        assert!(result.success());
    }

    fn write_fixture_idroid(root: &Path) {
        for (rel, content) in [
            ("guest/audio/idroid_audio.c", AUDIO_FIXTURE),
            (
                "guest/audio/Info.plist",
                "<plist><dict><key>CFBundleIdentifier</key><string>dev.idroid.audio</string></dict></plist>",
            ),
            (
                "guest/camera/provider.m",
                concat!(
                    "#import <Foundation/Foundation.h>\n",
                    "struct StreamState {\n",
                    "  bool front;\n",
                    "  int control; /* fd + 1 while active, zero-initialized by Core Media */\n",
                    "};\n",
                    "static int stream_copy(CFTypeRef o, CFStringRef k, CFAllocatorRef a,\n",
                    "                       CFTypeRef *out) {\n",
                    "  NSDictionary *configuration =\n",
                    "      @{@\"Width\" : @(state->width),\n",
                    "        @\"Height\" : @(state->height),\n",
                    "        @\"PixelFormat\" : @0x34323076};\n",
                    "  NSDictionary *values = @{\n",
                    "    @\"VideoOutputsColorInfo\" :\n",
                    "        @{@\"PrimaryScaler\" : empty, @\"StillImage\" : empty},\n",
                    "    @\"MultipleOutputSupportEnabled\" : @YES,\n",
                    "    @\"VideoOutputConfigurations\" :\n",
                    "        @{@\"PrimaryScaler\" : configuration, @\"StillImage\" : configuration},\n",
                    "    @\"SupportedColorSpaces\" : @[ @0 ],\n",
                    "    @\"FormatIndex\" : @0,\n",
                    "    @\"PortType\" : state->front ? @\"PortTypeFront\" : @\"PortTypeBack\",\n",
                    "    @\"UniqueID\" : state->front ? @\"Front Camera\" : @\"Back Camera\"\n",
                    "  };\n",
                    "    props[@\"SupportedFormatsArray\"] = [NSDictionary dictionary];\n",
                    "    NSDictionary *output = @{\n",
                    "      @\"NativeWidth\" : @(state->width),\n",
                    "      @\"NativeHeight\" : @(state->height),\n",
                    "      @\"SupportedPixelFormats\" : @[ @0x34323076, @0x34323066 ]\n",
                    "    };\n",
                    "    if (fmt) {\n",
                    "      *out = CFRetain((CFTypeRef) @[ @{\n",
                    "        @\"SupportedOutputs\" :\n",
                    "            @{@\"PrimaryScaler\" : output, @\"StillImage\" : output},\n",
                    "  return 0;\n",
                    "}\n",
                    "static int set(CFTypeRef o, CFStringRef k, CFTypeRef v) {\n",
                    "  if (CFEqual(k, CFSTR(\"FormatIndex\")))\n",
                    "    return [(NSNumber *)v intValue] == 0 ? 0 : -12784;\n",
                    "  struct StreamState *state = CMBaseObjectGetDerivedStorage(o);\n",
                    "  if (CFEqual(k, CFSTR(\"TorchLevel\")))\n",
                    "    return torch_set_level(state, v);\n",
                    "  return 0;\n",
                    "}\n",
                    "static void pump(void) {\n",
                    "      staleControl = state->control - 1;\n",
                    "    int64_t first = 0;\n",
                    "    CMTime base = kCMTimeInvalid;\n",
                    "    while (buf) {\n",
                    "      uint8_t tag = 0;\n",
                    "      if (!read_all(fd, &tag, 1) || tag > 1) break;\n",
                    "      int frameWidth = sizes[tag].width, frameHeight = sizes[tag].height;\n",
                    "      if (!read_all(fd, buf, 8 + (size_t)frameWidth * frameHeight * 3 / 2)) break;\n",
                    "      pthread_mutex_lock(&state->lock);\n",
                    "      active = (state->session == session && state->control != 0);\n",
                    "      pthread_mutex_unlock(&state->lock);\n",
                    "      if (!active) break;\n",
                    "      @autoreleasepool {\n",
                    "        for (NSDictionary *output in outputs) {\n",
                    "          BOOL still = [output[@\"StillImage\"] boolValue];\n",
                    "          if (still != (tag == 1))\n",
                    "            continue;\n",
                    "          CVPixelBufferPoolRef pool = (CVPixelBufferPoolRef)output[@\"BufferPool\"];\n",
                    "          FrameHandler emit = output[@\"PixelBufferHandler\"];\n",
                    "          CVPixelBufferRef pixel = NULL;\n",
                    "          if (CVPixelBufferPoolCreatePixelBuffer(NULL, pool, &pixel))\n",
                    "            break;\n",
                    "          if (!fill_nv12(pixel, buf + 8, frameWidth, frameHeight)) {\n",
                    "            CVPixelBufferRelease(pixel);\n",
                    "            continue;\n",
                    "          }\n",
                    "          int64_t ts;\n",
                    "          memcpy(&ts, buf, sizeof(ts));\n",
                    "          if (!first) {\n",
                    "            first = ts;\n",
                    "            base = CMClockGetTime(CMClockGetHostTimeClock());\n",
                    "          }\n",
                    "          CMTime pts = CMTimeAdd(base, CMTimeMake(ts - first, 1000000000));\n",
                    "          CVBufferSetAttachment(pixel, kCVImageBufferYCbCrMatrixKey,\n",
                    "                                kCVImageBufferYCbCrMatrix_ITU_R_601_4,\n",
                    "                                kCVAttachmentMode_ShouldPropagate);\n",
                    "          CVBufferSetAttachment(pixel, CFSTR(\"MetadataDictionary\"),\n",
                    "                                (CFTypeRef) @{@\"PortType\" : front ? @\"PortTypeFront\" : @\"PortTypeBack\"},\n",
                    "                                kCVAttachmentMode_ShouldPropagate);\n",
                    "          emit(pixel, pts);\n",
                    "          if (output == outputs.firstObject)\n",
                    "            count++;\n",
                    "          CVPixelBufferRelease(pixel);\n",
                    "        }\n",
                    "      }\n",
                    "    }\n",
                    "}\n",
                    "static int start_stream(void) {\n",
                    "  bool front = state->front;\n",
                    "  uint64_t expectedSession = state->session;\n",
                    "  pthread_mutex_unlock(&state->lock);\n",
                    "\n",
                    "  int fd = open(front ? \"/dev/idroid-camera-front-stream\" : \"/dev/idroid-camera-stream\",\n",
                    "                O_RDWR | O_CLOEXEC);\n",
                    "  if (fd < 0) {\n",
                    "    perror(\"camera-provider open\");\n",
                    "    return -12780;\n",
                    "  }\n",
                    "  int control = fcntl(fd, F_DUPFD_CLOEXEC, 0);\n",
                    "  if (control < 0) {\n",
                    "    close(fd);\n",
                    "    return -12780;\n",
                    "  }\n",
                    "  state->control = control + 1;\n",
                    "  state->pumping = true;\n",
                    "  return 0;\n",
                    "}\n",
                    "static int stop_stream(CFTypeRef stream) {\n",
                    "  int fd = state->control ? state->control - 1 : -1;\n",
                    "  state->control = 0;\n",
                    "  return 0;\n",
                    "}\n",
                    "static void stream_dispose(void) {\n",
                    "  [state->properties release];\n",
                    "  state->properties = nil;\n",
                    "}\n",
                    "static const uintptr_t device_methods[24] = {1};\n",
                    "static int device_copy(CFTypeRef o, CFStringRef k, CFAllocatorRef a,\n",
                    "                       CFTypeRef *out) {\n",
                    "  (void)a;\n",
                    "  *out = NULL;\n",
                    "  if (CFEqual(k, CFSTR(\"SupportedPropertiesDictionary\")))\n",
                    "    *out = CFRetain((CFTypeRef) @{\n",
                    "      @\"StreamArray\" : [NSDictionary dictionary],\n",
                    "      @\"Clock\" : [NSDictionary dictionary]\n",
                    "    });\n",
                    "  else if (CFEqual(k, CFSTR(\"Clock\")))\n",
                    "    *out = CFRetain(CMClockGetHostTimeClock());\n",
                    "  else if (CFEqual(k, CFSTR(\"StreamArray\")))\n",
                    "    *out = CFRetain(*(CFArrayRef *)CMBaseObjectGetDerivedStorage(o));\n",
                    "  return *out ? 0 : -12784;\n",
                    "}\n",
                    "static void dispose(CFTypeRef dev) {\n",
                    "  CFArrayRef arr = *(CFArrayRef *)CMBaseObjectGetDerivedStorage(dev);\n",
                    "  if (arr)\n",
                    "    CFRelease(arr);\n",
                    "}\n",
                    "static const struct Base dev_base = {.version = 1,\n",
                    "                                     .storage = sizeof(CFArrayRef),\n",
                    "                                     .copy = device_copy,\n",
                    "                                     .invalidate = stop,\n",
                    "                                     .finalize = dispose};\n",
                    "static const struct Table dev_table = {NULL, &dev_base, device_methods};\n",
                    "int ISPCaptureDeviceCreate(CFAllocatorRef alloc, CFTypeRef deviceID,\n",
                    "                           CFTypeRef *out) {\n",
                    "  (void)deviceID;\n",
                    "  NSDictionary *profile = [NSDictionary dictionaryWithContentsOfFile:\n",
                    "      @\"/System/Library/PrivateFrameworks/CMCapture.framework/D27/AVCaptureSession.plist\"];\n",
                    "  NSMutableArray *streams = [NSMutableArray array];\n",
                    "  NSArray *devices = profile[@\"AVCaptureDevices\"];\n",
                    "  for (NSDictionary *device in devices) {\n",
                    "    NSString *name = device[@\"uniqueName\"];\n",
                    "    BOOL front = [name isEqualToString:@\"Front Camera\"];\n",
                    "    if (!front && ![name isEqualToString:@\"Back Camera\"]) continue;\n",
                    "    NSDictionary *formats = device[@\"MultiStream\"][@\"FigCaptureStreamFormats\"];\n",
                    "    // Prepared profiles have one physical stream format per wide-angle lens.\n",
                    "    NSDictionary *format = formats.count == 1 ? [formats allValues].firstObject : nil;\n",
                    "    if (!format) continue;\n",
                    "    CFTypeRef stream = NULL;\n",
                    "    int err = CMDerivedObjectCreate(alloc, &stream_table, FigCaptureStreamGetClassID(), &stream);\n",
                    "    if (err) return err;\n",
                    "    struct StreamState *state = CMBaseObjectGetDerivedStorage(stream);\n",
                    "    pthread_mutex_init(&state->lock, NULL);\n",
                    "    pthread_cond_init(&state->done, NULL);\n",
                    "    state->lockInit = true;\n",
                    "    state->width = [format[@\"SensorWidth\"] intValue];\n",
                    "    state->height = [format[@\"SensorHeight\"] intValue];\n",
                    "    state->front = front;\n",
                    "    state->properties = [device[@\"iDroidLensProperties\"] mutableCopy];\n",
                    "    [streams addObject:(id)stream];\n",
                    "    CFRelease(stream);\n",
                    "  }\n",
                    "  int err = CMDerivedObjectCreate(alloc, &dev_table, FigCaptureDeviceGetClassID(), out);\n",
                    "  if (!err)\n",
                    "    *(CFArrayRef *)CMBaseObjectGetDerivedStorage(*out) = CFArrayCreateCopy(alloc, (CFArrayRef)streams);\n",
                    "  return 0;\n",
                    "}\n"
                ),
            ),
            ("guest/camera/preview-layer.m", "void preview(void) {}\n"),
            ("guest/clipboard/main.m", "int main(void) { return 0; }\n"),
            (
                "guest/clipboard/Info.plist",
                "<plist><dict><key>CFBundleIdentifier</key><string>dev.idroid.clip</string></dict></plist>",
            ),
            ("guest/dns/idroid-dns.c", DNS_FIXTURE),
            ("userland/ikernel-dns/entitlements.plist", include_str!("../../../../../userland/ikernel-dns/entitlements.plist")),
            (
                "guest/dns/idroid-dns.entitlements",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>com.apple.SystemConfiguration.SCDynamicStore-write-access</key>
  <dict><key>keys</key><array>
    <string>State:/Network/Service/dev.idroid.en0/IPv4</string>
    <string>State:/Network/Service/dev.idroid.en0/DNS</string>
  </array></dict>
</dict></plist>"#,
            ),
            ("guest/installer/idroid-installd.m", "int main(void) { return 0; }\n"),
            ("userland/ultra-island/ultra_island_geometry.c", ""),
            ("userland/ultra-island/UltraIslandTweak.m", ""),
            ("userland/ultra-island/ultra_island_geometry.h", ""),
            ("userland/ultra-island/ultra_island_targets.h", ""),
            ("runtime/ikernel/tests/netbench.c", ""),
            ("runtime/ikernel/tests/clockcheck.c", ""),
            ("runtime/ikernel/tests/aiocheck.c", ""),
            ("userland/OneiOSApp/LinuxUIKit/main.m", "int main(void) { return 0; }\n"),
            (
                "userland/OneiOSApp/LinuxUIKit/Info.plist",
                "<plist><dict><key>CFBundleIdentifier</key><string>org.oneios.ControlCenter</string></dict></plist>",
            ),
            ("userland/OneiOSApp/OneiOS/entitlements.plist", "<plist><dict/></plist>"),
            ("userland/ikernel-gpsd/coregps_proto.h", "int cg(void);\n"),
            ("userland/ikernel-gpsd/coregps_proto.c", "#include \"coregps_proto.h\"\nint cg(void) { return 0; }\n"),
            ("userland/ikernel-gpsd/ikernel-gpsd.m", "int main(void) { return 0; }\n"),
            ("userland/ikernel-gpsd/entitlements.plist", "<plist><dict/></plist>"),
            ("guest/installer/adhoc_sign.h", "// header\n"),
            ("guest/installer/install_registration.h", "// reg\n"),
            ("guest/installer/install_transaction.h", "// txn\n"),
            (
                "guest/installer/entitlements.plist",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>platform-application</key><true/>
  <key>com.apple.private.security.no-sandbox</key><true/>
</dict></plist>"#,
            ),
            ("tests/guest/hello.c", "int main(void) { return 0; }\n"),
            ("tests/guest/bootfixes.c", "int main(void) { return 0; }\n"),
            ("tests/guest/surfaceport.c", "int main(void) { return 0; }\n"),
            ("tests/guest/installtxn.m", "int main(void) { return 0; }\n"),
            ("tests/guest/metaltri.m", "int main(void) { return 0; }\n"),
            ("tests/guest/metaltri.metal", "kernel void k() {}\n"),
            ("tests/abi/abi.h", "// abi\n"),
            ("tests/abi/deadname.c", "int main(void) { return 0; }\n"),
        ] {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
    }

    #[test]
    fn ultra_island_is_default_and_selectable() {
        assert!(resolve_parts(&[]).contains(&GuestPart::UltraIsland));
        assert_eq!(resolve_parts(&[GuestPart::UltraIsland]), [GuestPart::UltraIsland]);
    }

    #[test]
    fn oneios_app_is_default_and_selectable() {
        assert!(resolve_parts(&[]).contains(&GuestPart::OneiosApp));
        assert_eq!(resolve_parts(&[GuestPart::OneiosApp]), [GuestPart::OneiosApp]);
    }

    #[test]
    fn render_oneios_icon_png_produces_valid_png_chunks_and_dimensions() {
        for size in [120u32, 180u32] {
            let png = render_oneios_icon_png(size);
            assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
            let mut pos = 8usize;
            let mut saw_ihdr = false;
            let mut saw_idat = false;
            let mut saw_iend = false;
            while pos < png.len() {
                let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
                let ctype: [u8; 4] = png[pos + 4..pos + 8].try_into().unwrap();
                let data = &png[pos + 8..pos + 8 + len];
                let got_crc = u32::from_be_bytes(png[pos + 8 + len..pos + 12 + len].try_into().unwrap());
                assert_eq!(got_crc, png_crc32(&ctype, data), "CRC mismatch for {:?}", ctype);
                match &ctype {
                    b"IHDR" => {
                        assert_eq!(len, 13);
                        assert_eq!(u32::from_be_bytes(data[0..4].try_into().unwrap()), size);
                        assert_eq!(u32::from_be_bytes(data[4..8].try_into().unwrap()), size);
                        assert_eq!(data[8], 8);
                        assert_eq!(data[9], 2);
                        saw_ihdr = true;
                    }
                    b"IDAT" => {
                        assert_eq!(data[0], 0x78);
                        assert_eq!(data[1], 0x01);
                        assert_eq!((u16::from(data[0]) * 256 + u16::from(data[1])) % 31, 0);
                        saw_idat = true;
                    }
                    b"IEND" => {
                        assert_eq!(len, 0);
                        saw_iend = true;
                    }
                    _ => {}
                }
                pos += 12 + len;
            }
            assert_eq!(pos, png.len());
            assert!(saw_ihdr && saw_idat && saw_iend);
        }
    }

    #[test]
    fn resolve_parts_defaults_to_all_and_deduplicates_in_order() {
        assert_eq!(resolve_parts(&[]), DEFAULT_PARTS);
        assert_eq!(
            resolve_parts(&[GuestPart::Installer, GuestPart::Audio, GuestPart::Installer]),
            [GuestPart::Audio, GuestPart::Installer]
        );
    }

    #[test]
    fn test_extra_flags_matches_idroid_script() {
        assert_eq!(
            test_extra_flags("surfaceport", None).unwrap(),
            ["-framework", "CoreFoundation", "-framework", "IOSurface"]
        );
        assert_eq!(test_extra_flags("metaldev", None).unwrap(), ["-framework", "Metal"]);
        assert_eq!(test_extra_flags("tone", None).unwrap(), ["-framework", "AVFAudio"]);
        assert_eq!(test_extra_flags("surfacetiles", None).unwrap(), ["-framework", "IOSurface"]);
        assert_eq!(
            test_extra_flags("atxwrite", None).unwrap(),
            ["-framework", "CoreGraphics", "-framework", "ImageIO", "-framework", "IOSurface"]
        );
        assert!(test_extra_flags("metaltri", None).is_none());
        let with_lib = test_extra_flags("metaltri", Some(Path::new("/cache/metaltri.metallib"))).unwrap();
        assert!(with_lib.iter().any(|f| f == "-Wl,-sectcreate,__DATA,__metallib,/cache/metaltri.metallib"));
        assert!(test_extra_flags("hello", None).unwrap().is_empty());
    }

    #[test]
    fn plan_units_preserves_arches_targets_entitlements_and_paths() {
        let dir = std::env::temp_dir().join(format!("oneios-ikernel-guest-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_idroid(&dir);

        let cache = dir.join("cache");
        let (units, skipped) = plan_units(&dir, &dir, &cache, &DEFAULT_PARTS, "27.0", None, false).unwrap();
        assert_eq!(skipped, ["metaltri"]);

        let by_key = |k: &str| units.iter().find(|u| u.cache_key == k).unwrap();

        let bench = by_key("netbench");
        assert_eq!(bench.dest_rel, Path::new("bench/netbench-ios"));
        assert_eq!(bench.sign_id, "org.oneios.netbench");
        assert_eq!(bench.sources, [dir.join("runtime/ikernel/tests/netbench.c")]);
        let island = by_key("ultra-island");
        assert_eq!(island.expected_arch, "arm64e");
        assert_eq!(island.sign_id, "org.oneios.UltraIsland");
        assert_eq!(island.dest_rel, Path::new("guest/usr/local/lib/liboneios-ultra-island.dylib"));
        assert_eq!(island.sources.len(), 2);
        assert_eq!(
            island.extra_inputs,
            [
                dir.join("userland/ultra-island/ultra_island_geometry.h"),
                dir.join("userland/ultra-island/ultra_island_targets.h"),
            ]
        );

        let app = by_key("oneios-app");
        assert_eq!(app.expected_arch, "arm64e");
        assert_eq!(app.target, "arm64e-apple-ios27.0");
        assert_eq!(app.sign_id, "org.oneios.ControlCenter");
        assert_eq!(app.dest_rel, Path::new("guest/Applications/OneiOS.app/OneiOS"));
        assert_eq!(
            app.plist_copy.as_ref().map(|(_, dst)| dst.as_path()),
            Some(Path::new("guest/Applications/OneiOS.app/Info.plist"))
        );
        assert!(app.entitlements.is_some());
        let audio = by_key("audio");
        assert_eq!(audio.sources, [cache.join("guest/audio/idroid_audio.c")]);
        assert_eq!(fs::read_to_string(&audio.sources[0]).unwrap(), patch_audio_driver(AUDIO_FIXTURE).unwrap());
        assert_eq!(fs::read_to_string(dir.join("guest/audio/idroid_audio.c")).unwrap(), AUDIO_FIXTURE);
        assert_eq!(audio.expected_arch, "arm64e");
        assert_eq!(audio.target, "arm64e-apple-ios27.0");
        assert_eq!(audio.sign_id, "dev.idroid.audio");
        assert_eq!(audio.dest_rel, Path::new("guest/Library/Audio/Plug-Ins/HAL/iDroidAudio.driver/iDroidAudio"));
        assert!(audio.plist_copy.is_some());
        assert!(audio.entitlements.is_none());

        let camera = by_key("camera");
        assert_eq!(camera.expected_arch, "arm64e");
        assert_eq!(camera.target, "arm64e-apple-ios16.0");
        assert_eq!(camera.sources.len(), 2);
        assert_eq!(camera.sources[0], cache.join("guest/camera/provider.m"));
        assert_eq!(camera.dest_rel, Path::new("guest/System/Library/MediaCapture/ISP.mediacapture"));
        let patched_provider = fs::read_to_string(&camera.sources[0]).unwrap();
        assert!(patched_provider.contains(r#"oneios_add_target(targets, @"V68");"#));
        assert!(patched_provider.contains("oneios_load_camera_profile"));
        assert!(patched_provider.contains("oneios_disable_ane_smartstyle"));
        assert!(patched_provider.contains("ModuleInfo"));
        assert!(patched_provider.contains("WhiteBalanceGain"));
        assert!(!patched_provider.contains("CMCapture.framework/D27/AVCaptureSession.plist"));

        let clip = by_key("clipboard");
        assert_eq!(clip.expected_arch, "arm64");
        assert_eq!(clip.target, "arm64-apple-ios15.0");
        assert_eq!(clip.sign_id, "dev.idroid.clip");
        assert_eq!(clip.dest_rel, Path::new("guest/usr/local/share/idroid/clip/Payload/Clip.app/Clip"));
        assert!(clip.plist_copy.is_some());

        let dns = by_key("dns");
        assert_eq!(dns.expected_arch, "arm64e");
        assert_eq!(dns.dest_rel, Path::new("guest/usr/libexec/idroid-dns"));
        assert_eq!(dns.entitlements, Some(dir.join("userland/ikernel-dns/entitlements.plist")));
        assert_eq!(dns.sources, [cache.join("guest/dns/idroid-dns.c")]);
        assert_eq!(dns.extra_inputs, [dir.join("guest/dns/idroid-dns.c")]);
        assert_eq!(fs::read_to_string(&dns.extra_inputs[0]).unwrap(), DNS_FIXTURE);
        let (reference, _) = plan_units(&dir, &dir, &cache, &[GuestPart::Dns], "27.0", None, true).unwrap();
        assert_eq!(reference[0].sources, dns.extra_inputs);
        assert_eq!(reference[0].entitlements, Some(dir.join("guest/dns/idroid-dns.entitlements")));
        assert!(reference[0].extra_inputs.is_empty());
        let stamp = |unit| unit_stamp(unit, Path::new("/sdk"), Path::new("/tbd"), "956.6").unwrap();
        assert_ne!(stamp(dns), stamp(&reference[0]));

        let gpsd = by_key("gpsd");
        assert_eq!(gpsd.expected_arch, "arm64e");
        assert_eq!(gpsd.dest_rel, Path::new("guest/usr/libexec/ikernel-gpsd"));
        assert_eq!(gpsd.sign_id, "com.apple.gpsd");
        assert!(gpsd.entitlements.is_some());

        let inst = by_key("installer");
        assert_eq!(inst.expected_arch, "arm64e");
        assert_eq!(inst.dest_rel, Path::new("guest/usr/libexec/idroid-installd"));
        assert!(inst.entitlements.is_some());
        assert_eq!(inst.extra_inputs.len(), 3);

        let txn = by_key("test-installtxn");
        assert_eq!(txn.dest_rel, Path::new("guest/usr/local/bin/installtxn"));
        assert_eq!(txn.extra_inputs.len(), 2);

        let aio = by_key("test-aiocheck");
        assert_eq!(aio.sources, [dir.join("runtime/ikernel/tests/aiocheck.c")]);
        assert_eq!(aio.dest_rel, Path::new("guest/usr/local/bin/aiocheck"));
        assert_eq!(aio.sign_id, "aiocheck");
        assert!(aio.entitlements.is_none());
        let clock = by_key("test-clockcheck");
        assert_eq!(clock.sources, [dir.join("runtime/ikernel/tests/clockcheck.c")]);
        assert_eq!(clock.dest_rel, Path::new("guest/usr/local/bin/clockcheck"));
        assert_eq!(clock.sign_id, "clockcheck");
        assert!(clock.flags.iter().any(|flag| flag == "IOKit"));
        assert!(clock.flags.iter().any(|flag| flag == "CoreFoundation"));
        assert!(clock.entitlements.is_none());
        let bootfixes = by_key("test-bootfixes");
        let header = cache.join("guest/include/bootfixes_sdk.h");
        assert_eq!(bootfixes.extra_inputs, [header.clone()]);
        assert!(bootfixes.flags.ends_with(&["-include".into(), header.display().to_string()]));
        assert!(fs::read_to_string(header).unwrap().contains("#ifndef O_CLOFORK"));
        assert!(by_key("test-hello").extra_inputs.is_empty());

        let abi = by_key("abi-deadname");
        assert_eq!(abi.dest_rel, Path::new("guest/usr/local/bin/abi-deadname"));
        assert_eq!(abi.sign_id, "abi-deadname");
        assert_eq!(abi.extra_inputs.len(), 1);

        // With a metallib, metaltri is included and not skipped.
        let lib = dir.join("metaltri.metallib");
        fs::write(&lib, b"MTLB").unwrap();
        let (units2, skipped2) =
            plan_units(&dir, &dir, &cache, &[GuestPart::Tests], "27.0", Some(&lib), false).unwrap();
        assert!(skipped2.is_empty());
        let tri = units2.iter().find(|u| u.cache_key == "test-metaltri").unwrap();
        assert!(tri.extra_inputs.contains(&lib));
        assert_eq!(units2.iter().filter(|u| u.dest_rel == clock.dest_rel).count(), 1);
        fs::write(dir.join("tests/guest/clockcheck.c"), "").unwrap();
        assert!(plan_units(&dir, &dir, &cache, &[GuestPart::Tests], "27.0", None, false).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn camera_provider_translates_fig_gain_and_coalesces_continuous_controls() {
        // Run the actual provider's pure C helpers against a recording transport, without an iOS SDK.
        let dir = std::env::temp_dir().join(format!("oneios-cam-controls-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_idroid(&dir);
        let patched = patch_camera_provider(&fs::read_to_string(dir.join("guest/camera/provider.m")).unwrap()).unwrap();
        let section = |start: &str, end: &str| {
            let body = &patched[patched.find(start).unwrap()..];
            &body[..body.find(end).unwrap()]
        };
        let source = [
            r#"#include <assert.h>
#include <math.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
struct StreamState {
  uint16_t exposureBiasQ8;
  uint8_t afMode, role, physicalRole;
  bool hasAfMode, hasFocusPosition, hasAfRegion, front;
  int32_t afRegion[5];
  float zoomFactor;
};
static int sends[256], last[256];
static void record(int fd, int op, int value) { sends[op]++; last[op] = value; }
#define oneios_send_i32_ctrl record
#define oneios_send_u8_ctrl record
#define oneios_send_u32_ctrl record
#define oneios_send_region_ctrl(fd, op, r) record(fd, op, r[0])
"#,
            section("#define ONEIOS_ROLE_WIDE", "#include <objc/message.h>"),
            section("static int32_t oneios_bias_milli_ev", "static void oneios_replay_controls_locked"),
            section("static void oneios_apply_rear_zoom_and_lens_locked", "static int stream_copy"),
            section("enum { STILL_WIDE", "static unsigned oneios_still_port(id"),
            r#"
int main(void) {
  // Boot 47: three preview sources, one or two real still inputs. Never lose
  // a primary, an independently selected physical lens, or a foreign graph.
  assert(oneios_still_port_mask(7, STILL_WIDE, 0) == STILL_WIDE);
  assert(oneios_still_port_mask(7, STILL_WIDE, STILL_TELE) == (STILL_WIDE | STILL_TELE));
  assert(oneios_still_port_mask(7, STILL_ULTRA, 0) == STILL_ULTRA);
  assert(oneios_still_port_mask(7, STILL_TELE, 0) == STILL_TELE);
  for (unsigned mask = 1; mask <= 7; ++mask) {
    assert(oneios_still_port_mask(mask, 0, 0) == mask);
    for (unsigned base = 1; base <= 4; base *= 2) {
      unsigned selected = oneios_still_port_mask(mask, base, 0);
      assert(selected == ((mask & base) ? base : mask));
      assert(oneios_still_port_mask(mask | 8, base, 0) == (mask | 8));
    }
  }
  struct StreamState s = { .front = true };
  int32_t region[] = {4600, 4467, 5400, 5533, 1000};
  for (int i = 0; i < 23; ++i) {
    oneios_auto_focus_locked(&s, 1, true, region);
    oneios_set_bias_locked(&s, 1, 0, false);
    oneios_set_bias_locked(&s, 1, 256, true);
  }
  assert(sends[ONEIOS_OP_AF_MODE] == 1 && sends[ONEIOS_OP_AF_REGION] == 1 && !sends[ONEIOS_OP_AF_TRIGGER]);
  assert(sends[ONEIOS_OP_AE_BIAS] == 1 && last[ONEIOS_OP_AE_BIAS] == 0);
  oneios_set_bias_locked(&s, 1, 128, true);
  assert(last[ONEIOS_OP_AE_BIAS] == -1000);
  oneios_set_bias_locked(&s, 1, 1, false);
  oneios_set_bias_locked(&s, 1, 512, true);
  oneios_set_bias_locked(&s, 1, 0, true);
  oneios_set_bias_locked(&s, 1, NAN, false);
  assert(sends[ONEIOS_OP_AE_BIAS] == 3 && last[ONEIOS_OP_AE_BIAS] == 1000);
  region[0]++;
  oneios_auto_focus_locked(&s, 1, true, region);
  oneios_auto_focus_locked(&s, 1, false, region);
  oneios_auto_focus_locked(&s, 1, false, region);
  assert(sends[ONEIOS_OP_AF_REGION] == 2 && sends[ONEIOS_OP_AF_TRIGGER] == 2);
  assert(s.afMode == 1 && sends[ONEIOS_OP_AF_MODE] == 2);
  oneios_auto_focus_locked(&s, 1, true, region);
  assert(s.afMode == 4 && sends[ONEIOS_OP_AF_MODE] == 3);
  oneios_apply_rear_zoom_and_lens_locked(&s, 1, 6, 2);
  assert(!sends[ONEIOS_OP_SELECT_ROLE]);
  s.front = false;
  s.physicalRole = ONEIOS_ROLE_WIDE;
  oneios_apply_rear_zoom_and_lens_locked(&s, 1, 1, 2);
  assert(s.role == ONEIOS_ROLE_ULTRAWIDE);
  oneios_apply_rear_zoom_and_lens_locked(&s, 1, 2, 2);
  assert(s.role == ONEIOS_ROLE_WIDE);
  oneios_apply_rear_zoom_and_lens_locked(&s, 1, 6, 2);
  assert(s.role == ONEIOS_ROLE_TELE3);
  oneios_apply_rear_zoom_and_lens_locked(&s, 1, 10, 2);
  assert(s.role == ONEIOS_ROLE_TELE5 && sends[ONEIOS_OP_SELECT_ROLE] == 4);
  oneios_apply_rear_zoom_and_lens_locked(&s, 1, 1, 1);
  assert(s.role == ONEIOS_ROLE_WIDE);
  oneios_apply_rear_zoom_and_lens_locked(&s, 1, 3, 1);
  assert(s.role == ONEIOS_ROLE_TELE3 && s.zoomFactor == 1);
  s.physicalRole = s.role = ONEIOS_ROLE_ULTRAWIDE;
  oneios_apply_rear_zoom_and_lens_locked(&s, 1, 1, 0);
  assert(s.role == ONEIOS_ROLE_ULTRAWIDE && sends[ONEIOS_OP_SELECT_ROLE] == 6);
  s.physicalRole = s.role = ONEIOS_ROLE_TELE3;
  oneios_apply_rear_zoom_and_lens_locked(&s, 1, 1, 0);
  assert(s.role == ONEIOS_ROLE_TELE3 && sends[ONEIOS_OP_SELECT_ROLE] == 6);
  // A pre-start group write may arrive while the front camera owns the transport.
  struct StreamState front = { .front = true, .role = ONEIOS_ROLE_FRONT };
  struct StreamState rear = { .role = ONEIOS_ROLE_WIDE, .physicalRole = ONEIOS_ROLE_WIDE };
  oneios_group_role_locked(&front, 1, ONEIOS_ROLE_ULTRAWIDE);
  oneios_group_role_locked(&rear, -1, ONEIOS_ROLE_ULTRAWIDE);
  assert(front.role == ONEIOS_ROLE_FRONT && rear.role == ONEIOS_ROLE_ULTRAWIDE);
  assert(sends[ONEIOS_OP_SELECT_ROLE] == 6);
  oneios_group_role_locked(&rear, 1, ONEIOS_ROLE_WIDE);
  oneios_group_role_locked(&rear, 1, ONEIOS_ROLE_WIDE);
  assert(sends[ONEIOS_OP_SELECT_ROLE] == 7 && last[ONEIOS_OP_SELECT_ROLE] == ONEIOS_ROLE_WIDE);
  oneios_apply_rear_zoom_and_lens_locked(&rear, 1, 10, 2);
  oneios_group_role_locked(&rear, 1, ONEIOS_ROLE_TELE3);
  assert(rear.role == ONEIOS_ROLE_TELE5 && sends[ONEIOS_OP_SELECT_ROLE] == 8);
  oneios_apply_rear_zoom_and_lens_locked(&rear, 1, 6, 2);
  assert(rear.role == ONEIOS_ROLE_TELE3 && sends[ONEIOS_OP_SELECT_ROLE] == 9);
}
"#,
        ]
        .concat();
        fs::write(dir.join("controls.c"), source).unwrap();
        let binary = dir.join("controls");
        assert!(Command::new("cc")
            .current_dir(&dir)
            .args(["-std=c11", "controls.c", "-lm", "-o"])
            .arg(&binary)
            .status()
            .unwrap()
            .success());
        let status = Command::new(&binary).current_dir(&dir).status().unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(status.success());
    }

    #[test]
    fn audio_driver_preserves_stereo_cycles_and_restarts_its_clock() {
        assert!(patch_audio_driver("").is_err());
        assert!(patch_audio_driver(&AUDIO_FIXTURE.repeat(2)).is_err());
        let dir = std::env::temp_dir().join(format!("oneios-speaker-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let source = [
            r#"
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>
enum { kSpeaker, kActuator, kDeviceCount, kObjStream = 3, kBytesPerFrame = 4, kPeriodFrames = 4800 };
typedef uint32_t UInt32;
typedef uint64_t UInt64;
typedef double Float64;
static UInt64 tick;
static UInt64 mach_absolute_time(void) { return tick; }
typedef struct { unsigned mBitsPerChannel, mBytesPerFrame, mFramesPerPacket, mBytesPerPacket; } Format;
static unsigned calls;
static unsigned closes;
static int error;
static unsigned char record[2048];
static int close_speaker(int fd) {
  assert(fd == 42);
  closes++;
  return 0;
}
static ssize_t capture(int fd, const void *src, size_t n) {
  assert(fd == 42 && n && n <= sizeof record);
  calls++;
  if (error) { errno = error; error = 0; return -1; }
  memcpy(record, src, n);
  return n;
}
#define write capture
#define close close_speaker
"#,
            &patch_audio_driver(AUDIO_FIXTURE).unwrap(),
            r#"
static UInt64 check_stamp(int i, UInt64 frames, UInt64 ticks) {
  Float64 sample;
  UInt64 host, seed;
  stamp(i, &sample, &host, &seed);
  assert(sample == frames && host == ticks);
  return seed;
}
static void check_clock(int i, UInt32 numer, UInt32 denom, UInt64 period) {
  gHostTicksPerFrame = (1e9 / 48000.0) * denom / numer;
  assert(gHostTicksPerFrame * kPeriodFrames == period);
  const UInt64 anchor = tick;
  start_clock(i);
  const UInt64 first = check_stamp(i, 0, anchor);
  tick += period - 1;
  assert(check_stamp(i, 0, anchor) == first);
  start_clock(i);
  ++tick;
  assert(check_stamp(i, kPeriodFrames, anchor + period) == first);
  stop_clock(i);
  // A second client still owns the device. A late read must catch up immediately.
  tick += 5 * period + 1;
  assert(check_stamp(i, 6 * kPeriodFrames, anchor + 6 * period) == first);
  tick += 2 * period;
  stop_clock(i);
  tick += 15 * period;
  stop_clock(i);
  assert(check_stamp(i, 8 * kPeriodFrames, anchor + 8 * period) == first);
  start_clock(i);
  const UInt64 second = check_stamp(i, 0, tick);
  assert(second != first);
  stop_clock(i);
  // The generation identifies the run even if two starts share the same host tick.
  start_clock(i);
  assert(check_stamp(i, 0, tick) != second);
  stop_clock(i);
}
int main(void) {
  const Format fmt = {16, 4, 1, 4};
  Format padded = fmt;
  padded.mBytesPerFrame = 8;
  assert(accepts(&fmt, &fmt, kObjStream) && !accepts(&padded, &fmt, kObjStream));
  padded = fmt;
  padded.mBytesPerPacket = 8;
  assert(!accepts(&padded, &fmt, kObjStream));
  padded.mFramesPerPacket = 2;
  padded.mBytesPerPacket = 4;
  assert(!accepts(&padded, &fmt, kObjStream));
  tick = 1234567890123ULL;
  check_clock(kSpeaker, 125, 3, 2400000);
  check_clock(kActuator, 125, 3, 2400000);
  check_clock(kSpeaker, 1, 1, 100000000);
  check_clock(kActuator, 625, 12, 1920000);
  gSpeaker = 42;
  start();
  const uint32_t header[] = {0x55414449, 48000, 2, 16};
  assert(calls == 1 && !memcmp(header, record, sizeof header));
  int16_t pcm[512][2];
  for (int i = 0; i < 512; ++i) { pcm[i][0] = -32768 + i; pcm[i][1] = 32767 - i; }
  mix(pcm, 0);
  mix(NULL, 512);
  assert(calls == 1);
  error = EINTR;
  mix(pcm, 512);
  assert(calls == 3 && !memcmp(record, pcm, sizeof pcm));
  error = EAGAIN;
  mix(pcm, 512);
  assert(calls == 4);
  error = EINTR;
  start();
  assert(calls == 6 && !memcmp(header, record, sizeof header));
  error = EAGAIN;
  start();
  assert(calls == 7 && closes == 1 && gSpeaker == -1);
  mix(pcm, 512);
  assert(calls == 7);
}
"#,
        ]
        .concat();
        fs::write(dir.join("speaker.c"), source).unwrap();
        assert!(Command::new("cc")
            .current_dir(&dir)
            .args(["-std=c11", "speaker.c", "-o", "speaker"])
            .status()
            .unwrap()
            .success());
        let status = Command::new(dir.join("speaker")).status().unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(status.success());
    }

    #[test]
    fn patch_camera_provider_fails_loudly_on_missing_anchor() {
        assert!(patch_camera_provider("void provider(void) {}\n").is_err());
    }

    #[test]
    fn patch_camera_provider_adds_boot_prewarm_hooks_v3_table_multilens_and_controls() {
        // Test against the real upstream idroid/guest/camera/provider.m if present in the repo checkout,
        // otherwise fall back to the test fixture.
        let real_candidates = [
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../out/ref/idroid/guest/camera/provider.m"),
            Path::new("/home/akshay/Documents/GitHub/OneiOS/out/ref/idroid/guest/camera/provider.m").to_path_buf(),
        ];
        let raw = if let Some(path) = real_candidates.into_iter().find(|p| p.is_file()) {
            fs::read_to_string(&path).unwrap()
        } else {
            let dir = std::env::temp_dir().join(format!("oneios-cam-patch-test-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            write_fixture_idroid(&dir);
            let s = fs::read_to_string(dir.join("guest/camera/provider.m")).unwrap();
            let _ = fs::remove_dir_all(&dir);
            s
        };

        let patched = patch_camera_provider(&raw).expect("patch_camera_provider must succeed");
        // Boot 39 failed on the first Back stream, before the group received a port map.
        let stream = patched.split_once("static int stream_copy(").unwrap().1;
        let (read, write) = stream.split_once("static int set(").unwrap();
        assert!(patched.contains(r#"oneiosSecondaryConfig = @"SynchronizedStreamsSecondaryStreamConfiguration";"#));
        assert!(read.contains("if (!state->front) props[oneiosSecondaryConfig]"));
        let check = "if (!state->front && [oneiosSecondaryConfig isEqualToString:(NSString *)k])";
        let get = read.split_once(check).unwrap().1.split_once("return 0;").unwrap().0;
        assert!(get.contains("[state->properties[oneiosSecondaryConfig] retain]"));
        assert!(get.contains(r#"@"PrimaryToSecondaryFrameRateRatio": @1, @"FrameSkippingEnabled": @0"#));
        let put = write.split_once(check).unwrap().1.split_once("CFSTR(\"TorchLevel\")").unwrap().0;
        assert!(put.contains(r#"((NSDictionary *)v)[@"PrimaryToSecondaryFrameRateRatio"]"#));
        assert!(put.contains("if ((id)v == [NSNull null]) v = NULL;"));
        // BW checks the property list *before* calling copyProperty. Both steps must
        // work for the V54 group, even when no pair of cameras has a measured pose.
        let group = patched.split_once("static int sync_group_copy(").unwrap().1;
        let (copy, set) = group.split_once("static int sync_group_set(").unwrap();
        let (supported, reads) = copy.split_once("} else if").unwrap();
        assert!(supported.contains("@\"Extrinsics\": ro"));
        let extrinsics = reads.split_once("CFSTR(\"Extrinsics\")").unwrap().1.split_once("} else").unwrap().0;
        assert!(extrinsics.contains("value = @{};"));
        assert!(set.contains("if (CFEqual(k, CFSTR(\"Extrinsics\"))) return -12782;"));
        for needle in [
            "__attribute__((constructor))",
            "oneios_camera_provider_init",
            "oneios_disable_ane_smartstyle",
            "oneios_disable_boot_shader_prewarm",
            "CMImagingShadersPrecompilation",
            "PTEffect",
            "CNUShaderPrewarm",
            "CMIDemosaicStage",
            "FigCaptureLockScreenPrewarmingMonitor",
            "BWFigCaptureDeviceVendor",
            "oneios_request_streams",
            "oneios_relinquish_streams",
            "SO_NOSIGPIPE",
            "Back Ultra Wide Camera",
            "indexOfObjectIdenticalTo:master",
            "SynchronizationPrimaryStream",
            "PrimaryStreamConfigurationSupportedKeys",
            "SecondaryStreamConfigurationByPortType",
            "AutoExposureControlStream",
            "AutoFocusControlStream",
            "AutoWhiteBalanceControlStream",
            "if (!wide->control) oneios_group_role_locked(wide, -1, ms->physicalRole);",
            "indexOfObjectIdenticalTo:(id)active->streamObject",
            "oneios_set_bias_locked(state, fd, d, isGain)",
            "oneios_set_bias_locked(st, fd, bias, false)",
            "synchronizedStreamsClientBaseZoomFactorsByPortType",
            "if (rearStreams.count != zoom.count) continue;",
            "if (rearStreams.count == 3) [groups insertObject:(id)sgObj atIndex:0];",
            "clientBaseZoomFactorsByPortType",
            "if (activation && [requested indexOfObjectIdenticalTo:selected] == NSNotFound)",
            "oneios_send_u8_ctrl(control, ONEIOS_OP_SELECT_ROLE, state->role)",
            "oneios_auto_focus_locked(state, fd, false, region);",
            "sg->props[@\"BaseZoomFactorsByPortType\"] = zoom;",
            "oneios_group_role_locked(active, fd, ms->physicalRole)",
            "oneios_unlock_active_stream(active)",
            "Back Telephoto Camera",
            "ONEIOS_OP_SELECT_ROLE",
            "ONEIOS_OP_AF_MODE",
            "ONEIOS_OP_AF_TRIGGER",
            "ONEIOS_OP_AF_REGION",
            "ONEIOS_OP_FOCUS_POSITION",
            "oneios_set_focus_position_locked(state, fd, d)",
            "oneios_set_focus_position_locked(st, fd, pos)",
            "state->focusPosition * 255.0f",
            "ONEIOS_OP_AE_MODE",
            "ONEIOS_OP_AE_LOCK",
            "ONEIOS_OP_AE_BIAS",
            "ONEIOS_OP_AE_REGION",
            "ONEIOS_OP_ISO",
            "ONEIOS_OP_EXPOSURE_DURATION",
            "ONEIOS_OP_ZOOM",
            "ONEIOS_OP_FLASH_MODE",
            "ONEIOS_OP_TORCH_LEVEL",
            "ONEIOS_OP_RESET_CONTROLS",
            "oneios_replay_controls",
            "oneios.camera.still",
            "lastPts[tag]",
            "oneios_pick_stream_format",
            "oneios_install_still_sink();",
            "oneios_still_sources(device, outputs)",
            "oneios_ret_empty_array",
            "sensorRawStillImageOutputsEnabled",
            "isLearnedNRSupported",
            "intelligentDistortionCorrectionSupported",
            "portTypesWithIntelligentDistortionCorrectionEnabled",
            "H13FastPostDemosaicProc",
            "CMIStyleEngineProcessor",
        ] {
            assert!(patched.contains(needle), "patched provider.m missing expected symbol/hook: {needle}");
        }
        assert!(!patched.contains("MSG_NOSIGNAL"), "iOS lacks MSG_NOSIGNAL; must use SO_NOSIGPIPE");
        assert!(!patched.contains("CMCapture.framework/D27/AVCaptureSession.plist"));
    }

    #[test]
    fn unit_stamp_changes_when_inputs_or_toolchain_change() {
        let dir = std::env::temp_dir().join(format!("oneios-ikernel-guest-stamp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_fixture_idroid(&dir);

        let cache = dir.join("cache");
        let (units, _) = plan_units(&dir, &dir, &cache, &[GuestPart::Installer], "27.0", None, false).unwrap();
        let u = &units[0];
        let s1 = unit_stamp(u, Path::new("/sdk/27"), Path::new("/tbd"), "956.6").unwrap();
        let s2 = unit_stamp(u, Path::new("/sdk/27"), Path::new("/tbd"), "956.6").unwrap();
        assert_eq!(s1, s2);

        // Changing a sibling header invalidates the stamp.
        fs::write(dir.join("guest/installer/adhoc_sign.h"), "// modified\n").unwrap();
        let s3 = unit_stamp(u, Path::new("/sdk/27"), Path::new("/tbd"), "956.6").unwrap();
        assert_ne!(s1, s3);

        // Changing the SDK path invalidates the stamp.
        let s4 = unit_stamp(u, Path::new("/sdk/28"), Path::new("/tbd"), "956.6").unwrap();
        assert_ne!(s3, s4);

        let _ = fs::remove_dir_all(&dir);
    }
}
