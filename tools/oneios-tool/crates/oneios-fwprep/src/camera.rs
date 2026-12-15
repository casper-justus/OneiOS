// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use plist::{Dictionary, Value as PlistValue};
use serde_json::Value as JsonValue;

use crate::plistx::{b, dict, int, marshal_binary, s, unmarshal};
use crate::registry::{
    camera_services, node_value, serialize_registry, v_str, Ids, Value as RegValue, REGISTRY_DIR, REGISTRY_FILE,
};
use crate::registry_migrate::{max_registry_id, read_registry};
use crate::util::{errorf, mkdir_all, quote, read_file, write_file_atomic, Result};

#[derive(Clone, Debug, Default)]
pub struct CameraLens {
    pub width: i64,
    pub height: i64,
    /// Fig PixelSize in micrometres, as supplied by iDroid CameraLink.
    pub pixel_size: Option<f64>,
    /// Fig FocalLength in millimetres.
    pub focal_length: Option<f64>,
    pub lens_f_number: Option<f64>,
    pub has_auto_focus: Option<bool>,
    pub minimum_focus_distance_mm: Option<i64>,
}

const DEFAULT_CAMERA_PROFILE: &str = "System/Library/PrivateFrameworks/CMCapture.framework/D27/AVCaptureSession.plist";

const CMCAPTURE_REL: &str = "System/Library/PrivateFrameworks/CMCapture.framework";

/// ANE/Apple-ISP/Prewarm boolean capability flags disabled in both `AVCaptureDeviceCommonSettings` and per-device
/// entries (including nested sub-dictionaries) for 8-bit SDR NV12 passthrough. Some prewarming
/// still happens on 24B156 even with these flags cleared.
const DISABLED_BOOL_SETTINGS: &[&str] = &[
    "BackgroundBlurSupported",
    "BackgroundReplacementSupported",
    "ReactionEffectsSupported",
    "StudioLightingSupported",
    "smartCameraSupported",
    "softISPSupported",
    "SoftISPSupported",
    "SoftwareFlashRenderingSupported",
    "livePhotoVitalityScoringSupported",
    "objectDetectionSupported",
    "faceTrackingSupported",
    "SmartStyleRenderingSupported",
    "SmartStyleReversibilitySupported",
    "SmartStyleLearningSupported",
    "StyleEngineSupported",
    "TextureStyleSupported",
    "PhotographicStylesSupported",
    "SemanticStylesSupported",
    "DeepFusionSupported",
    "DeepZoomSupported",
    "DemosaicSupported",
    "LearnedFusionSupported",
    "LearnedHRNRSupported",
    "NightModeSupported",
    "RawNightModeSupported",
    "DepthSupported",
    "DepthDataDeliverySupported",
    "DisparitySupported",
    "PortraitModeSupported",
    "PortraitLightingSupported",
    "SDOFSupported",
    "DigitalFlashSupported",
    "ResponsiveShutterSupported",
    "ZeroShutterLagSupported",
    "QuadraSupported",
    "QuadraHighResolutionStillImageCaptureEnabled",
    "ConstantColorSupported",
    "UltraHighResolutionZeroShutterLagSupported",
    "SpatialOverCaptureSupported",
    "StereoPhotoCaptureSupported",
    "StereoVideoCaptureSupported",
    "GeometricDistortionCorrectionSupported",
    "CinematicFramingSupported",
    "CinematicVideoSupported",
    "ActionModeSupported",
    "CenterStageSupported",
    "TimeOfFlightSupported",
    "LiDARSupported",
    "PortraitEffectsMatteDeliverySupported",
    "SemanticSegmentationMatteDeliverySupported",
    "DeferredProcessingSupported",
    "DeferredPhotoProcessingSupported",
    "AutoDeferredProcessingSupported",
    "BackgroundDeferredProcessingSupported",
    "PrewarmingSupported",
    "PrewarmingEnabled",
    "CameraLaunchPrewarmingSupported",
    "DeferredPhotoProcessorPrewarmingSupported",
    "ShaderPrewarmingEnabled",
    "ShaderPrecompilationEnabled",
    "ShaderPrecompilationSupported",
    "DemosaicSupported",
    "PrewarmShaders",
    "RAWCaptureSupported",
    "ProRAWSupported",
    "AppleProRAWSupported",
    "sensorRawStillImageOutputEnabled",
    "WideColorSupported",
    "HDR10BitVideoSupported",
    "AppleLogSupported",
    "DolbyVisionSupported",
];

/// ANE/Apple-ISP version integers zeroed when present in `AVCaptureDeviceCommonSettings` or per-device entries.
const ZEROED_VERSION_SETTINGS: &[&str] = &[
    "SemanticRenderingVersion",
    "SemanticDevelopmentVersion",
    "SmartStyleRenderingVersion",
    "TextureStyleRenderingVersion",
    "PhotographicStylesVersion",
    "DeepFusionVersion",
    "NRFVersion",
    "SoftISPVersion",
    "SoftwareFlashRenderingVersion",
    "DemosaicVersion",
    "PortraitRenderingVersion",
    "SDOFRenderingVersion",
    "DeferredProcessingVersion",
];

/// High-impact common settings explicitly written into `AVCaptureDeviceCommonSettings` even when absent from the
/// model's base plist (CMCapture defaults several of these to enabled when omitted).
const FORCED_COMMON_DISABLED_BOOLS: &[&str] = &[
    "SmartStyleRenderingSupported",
    "TextureStyleSupported",
    "PhotographicStylesSupported",
    "SoftISPSupported",
    "softISPSupported",
    "SoftwareFlashRenderingSupported",
    "DeepFusionSupported",
    "DeferredProcessingSupported",
    "DeferredPhotoProcessingSupported",
    "PrewarmingSupported",
    "CameraLaunchPrewarmingSupported",
    "DeferredPhotoProcessorPrewarmingSupported",
    "ShaderPrewarmingEnabled",
    "ShaderPrecompilationEnabled",
    "BackgroundBlurSupported",
    "BackgroundReplacementSupported",
    "StudioLightingSupported",
    "ReactionEffectsSupported",
    "HDR10BitVideoSupported",
    "DolbyVisionSupported",
    "AppleLogSupported",
    "CinematicVideoSupported",
    "ActionModeSupported",
    "SpatialOverCaptureSupported",
    "StereoVideoCaptureSupported",
];

const FORCED_COMMON_ZEROED_VERSIONS: &[&str] = &[
    "SemanticRenderingVersion",
    "SmartStyleRenderingVersion",
    "TextureStyleRenderingVersion",
    "DeepFusionVersion",
    "SoftISPVersion",
];

fn supported_lens_name(name: &str) -> bool {
    matches!(name, "Back Camera" | "Front Camera" | "Back Ultra Wide Camera" | "Back Telephoto Camera")
}

/// Virtual multi-camera devices in Apple's `AVCaptureSession.plist` and the physical lenses required to enable each.
fn virtual_camera_requirements(name: &str) -> Option<&'static [&'static str]> {
    match name {
        "Back Dual Camera" => Some(&["Back Camera", "Back Telephoto Camera"]),
        "Back Dual Wide Camera" => Some(&["Back Camera", "Back Ultra Wide Camera"]),
        "Back Triple Camera" => Some(&["Back Camera", "Back Ultra Wide Camera", "Back Telephoto Camera"]),
        _ => None,
    }
}

fn lens_port_and_role(name: &str) -> (&'static str, i64) {
    match name {
        "Front Camera" => ("PortTypeFront", 2),
        "Back Ultra Wide Camera" => ("PortTypeBackSuperWide", 3),
        "Back Telephoto Camera" => ("PortTypeBackTelephoto", 4),
        _ => ("PortTypeBack", 1),
    }
}

/// Default Samsung Galaxy S24 Ultra physical camera lens map at 12 MP (4000x3000). Nominal effective
/// pitches describe the readout seen by Fig. Boot 38 reported 22/14/61/25 mm equivalent for wide,
/// ultrawide, 3x and front. The 5x lens shares the telephoto port. Boot 27 HAL min_fd in diopters was
/// 10 / 20 / 2.5 / 5 respectively. V54 minimumFocusDistance is in millimetres (1000 / min_fd).
pub fn s24_ultra_default_lenses() -> HashMap<String, CameraLens> {
    let mut lenses = HashMap::with_capacity(4);
    lenses.insert(
        "Back Camera".to_string(),
        CameraLens {
            width: 4000,
            height: 3000,
            // About 9.8 mm across 4080 active columns in the binned wide mode.
            pixel_size: Some(2.4),
            focal_length: Some(6.3),
            lens_f_number: Some(1.7),
            has_auto_focus: Some(true),
            minimum_focus_distance_mm: Some(100),
        },
    );
    lenses.insert(
        "Back Ultra Wide Camera".to_string(),
        CameraLens {
            width: 4000,
            height: 3000,
            pixel_size: Some(1.4),
            focal_length: Some(2.2),
            lens_f_number: Some(2.2),
            has_auto_focus: Some(true),
            minimum_focus_distance_mm: Some(50),
        },
    );
    lenses.insert(
        "Back Telephoto Camera".to_string(),
        CameraLens {
            width: 4000,
            height: 3000,
            pixel_size: Some(1.12),
            focal_length: Some(7.9),
            lens_f_number: Some(2.4),
            has_auto_focus: Some(true),
            minimum_focus_distance_mm: Some(400),
        },
    );
    lenses.insert(
        "Front Camera".to_string(),
        CameraLens {
            width: 4000,
            height: 3000,
            pixel_size: Some(1.12),
            focal_length: Some(3.25),
            lens_f_number: Some(2.2),
            has_auto_focus: Some(true),
            minimum_focus_distance_mm: Some(200),
        },
    );
    lenses
}

/// Fallback session preset names if an iOS 27 device plist delegates all presets to `deviceInfoBase`
/// and no sibling device carries presets.
const FALLBACK_SESSION_PRESETS: &[&str] = &[
    "Common",
    "AVCaptureSessionPresetPhoto",
    "AVCaptureSessionPresetHigh",
    "AVCaptureSessionPreset1920x1080",
    "AVCaptureSessionPresetMedium",
    "AVCaptureSessionPresetLow",
    "AVCaptureSessionPreset1280x720",
    "AVCaptureSessionPreset640x480",
    "AVCaptureSessionPreset352x288",
    "AVCaptureSessionPresetInputPriority",
];

fn strip_model_suffix(raw: &str) -> &str {
    raw.strip_suffix("AP").or_else(|| raw.strip_suffix("DEV")).unwrap_or(raw)
}

fn disable_ane_isp_keys(d: &mut Dictionary) {
    for &k in DISABLED_BOOL_SETTINGS {
        if d.contains_key(k) {
            d.insert(k.into(), b(false));
        }
    }
    for &k in ZEROED_VERSION_SETTINGS {
        if d.contains_key(k) {
            d.insert(k.into(), int(0));
        }
    }
    for (k, v) in d.iter_mut() {
        if k == "iDroidLensProperties" {
            continue;
        }
        if let Some(sub) = v.as_dictionary_mut() {
            disable_ane_isp_keys(sub);
        }
    }
}

/// Resolves `CMCapture.framework/<TARGET>/AVCaptureSession.plist` from `System/Library/Caches/idroid/identity`
/// (`target_type=V54` or `board=V54AP` on iPhone18,2 -> `V54/AVCaptureSession.plist`), falling back to `V54`, `V68`, `D27`,
/// or any `<dir>/AVCaptureSession.plist` present under `CMCapture.framework`.
pub fn camera_profile_path(root: &Path) -> PathBuf {
    let cm_root = root.join(CMCAPTURE_REL);
    let candidate_for = |target: &str| -> Option<PathBuf> {
        if target.is_empty() || !target.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        let cand = cm_root.join(target).join("AVCaptureSession.plist");
        cand.exists().then_some(cand)
    };

    let id_path = root.join(REGISTRY_DIR).join(crate::identity::IDENTITY_FILE);
    if let Ok(raw) = read_file(&id_path) {
        let text = String::from_utf8_lossy(&raw);
        let mut candidates = Vec::new();
        for prefix in ["target_type=", "board="] {
            for line in text.lines() {
                if let Some(val) = line.strip_prefix(prefix).map(str::trim) {
                    if !val.is_empty() {
                        let val = val.to_ascii_uppercase();
                        candidates.push(val.clone());
                        let stripped = strip_model_suffix(&val);
                        if stripped != val && !stripped.is_empty() {
                            candidates.push(stripped.to_string());
                        }
                    }
                }
            }
        }
        for target in candidates {
            if let Some(cand) = candidate_for(&target) {
                return cand;
            }
        }
    }

    // Keep this order aligned with oneios_load_camera_profile in the native guest provider.
    for fallback in ["V54", "V68", "D27"] {
        if let Some(cand) = candidate_for(fallback) {
            return cand;
        }
    }

    if let Ok(entries) = std::fs::read_dir(&cm_root) {
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        dirs.sort();
        for dir in dirs {
            let cand = dir.join("AVCaptureSession.plist");
            if cand.exists() {
                return cand;
            }
        }
    }

    root.join(DEFAULT_CAMERA_PROFILE)
}

fn parse_lenses(inventory: &[u8]) -> Result<HashMap<String, CameraLens>> {
    let val: JsonValue = serde_json::from_slice(inventory).map_err(|e| errorf!("{e}"))?;
    if val.is_null() {
        return Ok(HashMap::new());
    }
    let Some(map) = val.as_object() else {
        return Err(errorf!("json: cannot unmarshal into camera lens map"));
    };
    let mut lenses = HashMap::with_capacity(map.len());
    for (name, entry) in map {
        let Some(obj) = entry.as_object() else {
            return Err(errorf!("json: cannot unmarshal lens {name}"));
        };
        let mut lens = CameraLens::default();
        for (k, v) in obj {
            if v.is_null() {
                continue;
            }
            if k.eq_ignore_ascii_case("width") {
                lens.width = v.as_i64().ok_or_else(|| errorf!("json: invalid width for {name}"))?;
            } else if k.eq_ignore_ascii_case("height") {
                lens.height = v.as_i64().ok_or_else(|| errorf!("json: invalid height for {name}"))?;
            } else if k.eq_ignore_ascii_case("pixelsize") {
                lens.pixel_size = Some(v.as_f64().ok_or_else(|| errorf!("json: invalid pixelSize for {name}"))?);
            } else if k.eq_ignore_ascii_case("focallength") {
                lens.focal_length = Some(v.as_f64().ok_or_else(|| errorf!("json: invalid focalLength for {name}"))?);
            } else if k.eq_ignore_ascii_case("lensfnumber") {
                lens.lens_f_number = Some(v.as_f64().ok_or_else(|| errorf!("json: invalid lensFNumber for {name}"))?);
            } else if k.eq_ignore_ascii_case("hasautofocus") {
                lens.has_auto_focus =
                    Some(v.as_bool().ok_or_else(|| errorf!("json: invalid hasAutoFocus for {name}"))?);
            }
        }
        lenses.insert(name.clone(), lens);
    }
    Ok(lenses)
}

pub fn camera_cmd(args: &[String]) -> Result<()> {
    if args.len() != 3 {
        return Err(errorf!("camera needs ROOT PROVIDER CAPABILITIES.json"));
    }
    let inventory = read_file(&args[2])?;
    let lenses = parse_lenses(&inventory)?;
    for (name, lens) in &lenses {
        if !supported_lens_name(name)
            || lens.width <= 0
            || lens.height <= 0
            || lens.width > 4096
            || lens.height > 4096
            || lens.width * lens.height > 4096 * 3072
            || (lens.width | lens.height) & 1 != 0
        {
            return Err(errorf!("unsupported camera {} geometry {}x{}", quote(name), lens.width, lens.height));
        }
    }
    let root = Path::new(&args[0]);
    let path = camera_profile_path(root);
    let original = PathBuf::from(format!("{}.idroid-original", path.display()));
    let source = match read_file(&original) {
        Ok(raw) => raw,
        Err(err) if err.is_not_exist() => {
            let raw = read_file(&path)?;
            write_file_atomic(&original, &raw)?;
            raw
        }
        Err(err) => return Err(err),
    };
    let profile = configure_camera_profile(&source, &lenses)?;
    let module = read_file(&args[1])?;
    if module.is_empty() {
        return Err(errorf!("empty camera provider"));
    }
    let target = root.join("System/Library/MediaCapture/ISP.mediacapture");
    mkdir_all(target.parent().unwrap_or(Path::new("")), 0o755)?;
    write_camera_file(&target, &module)?;
    write_camera_file(&path, &profile)?;
    default_camera_encoding(root)?;
    publish_camera_services(&root.join(REGISTRY_DIR).join(REGISTRY_FILE))
}

pub fn configure_camera_profile(source: &[u8], lenses: &HashMap<String, CameraLens>) -> Result<Vec<u8>> {
    let mut profile =
        unmarshal(source)?.into_dictionary().ok_or_else(|| errorf!("camera profile is not a dictionary"))?;
    let devices = profile.get("AVCaptureDevices").and_then(PlistValue::as_array).cloned().unwrap_or_default();
    let has_explicit_front = devices.iter().any(|entry| {
        entry.as_dictionary().and_then(|d| d.get("uniqueName")).and_then(PlistValue::as_string) == Some("Front Camera")
    });
    let has_front_ultra_wide = devices.iter().any(|entry| {
        entry.as_dictionary().and_then(|d| d.get("uniqueName")).and_then(PlistValue::as_string)
            == Some("Front Ultra Wide Camera")
    });
    // V54 (iPhone18,2) delegates Front Ultra Wide Camera presets to a sidecar deviceInfoBase plist;
    // keep Back Camera's preset keys as fallback when normalizing it into "Front Camera".
    let fallback_presets = devices
        .iter()
        .filter_map(|entry| {
            let d = entry.as_dictionary()?;
            let presets = d.get("MultiStream")?.as_dictionary()?.get("AVCaptureSessionPresets")?.as_dictionary()?;
            if presets.is_empty() {
                None
            } else {
                Some(presets.clone())
            }
        })
        .next()
        .unwrap_or_default();

    let build_multistream =
        |existing_presets: Option<&Dictionary>, lens: &CameraLens, max_zoom: f64, auto_focus: bool| -> PlistValue {
            let mut presets = existing_presets.cloned().unwrap_or_default();
            if presets.is_empty() {
                presets = fallback_presets.clone();
            }
            if presets.is_empty() {
                for &preset in FALLBACK_SESSION_PRESETS {
                    presets.insert(preset.into(), dict([]));
                }
            }
            if lens.width >= 1920 && lens.height >= 1080 && !presets.contains_key("AVCaptureSessionPreset1920x1080") {
                presets.insert("AVCaptureSessionPreset1920x1080".into(), dict([]));
            }
            let format = format!("{}x{}", lens.width, lens.height);
            let has_1080p = lens.width >= 1920 && lens.height >= 1080;
            let has_720p = lens.width >= 1280 && lens.height >= 720;
            let high_video = if has_1080p {
                "1080p30".to_string()
            } else if has_720p {
                "720p30".to_string()
            } else {
                format.clone()
            };
            let low_video = if has_720p { "720p30".to_string() } else { format.clone() };
            let af_system = if auto_focus { 2 } else { 0 };
            let make_format_dict = |w: i64, h: i64| -> PlistValue {
                let mut d = Dictionary::new();
                d.insert("Width".into(), int(w));
                d.insert("Height".into(), int(h));
                d.insert("CaptureStreamFormat".into(), s(&format));
                d.insert("MaxFrameRateOverride".into(), int(30));
                d.insert("AutoFocusSystem".into(), int(af_system));
                d.insert("VideoMaxZoomFactor".into(), PlistValue::Real(max_zoom));
                d.insert("HDR10BitVideoSupported".into(), b(false));
                d.insert("DolbyVisionSupported".into(), b(false));
                d.insert("AppleLogSupported".into(), b(false));
                d.insert("StereoVideoCaptureSupported".into(), b(false));
                d.insert("SpatialOverCaptureSupported".into(), b(false));
                d.insert("CinematicVideoSupported".into(), b(false));
                if lens.width >= 1920 && lens.height >= 1080 {
                    d.insert(
                        "HighResStillImageDimensions".into(),
                        PlistValue::Array(vec![dict([("Width", int(lens.width)), ("Height", int(lens.height))])]),
                    );
                }
                PlistValue::Dictionary(d)
            };
            let mut formats = Dictionary::new();
            formats.insert("Common".into(), dict([]));
            formats.insert(format.clone(), make_format_dict(lens.width, lens.height));
            if has_1080p {
                formats.insert("1080p30".into(), make_format_dict(1920, 1080));
            }
            if has_720p {
                formats.insert("720p30".into(), make_format_dict(1280, 720));
            }
            for (p, val) in presets.iter_mut() {
                if p == "Common" {
                    continue;
                }
                let f = if p.contains("Photo") {
                    &format
                } else if p.contains("1280x720")
                    || p.contains("720")
                    || p.contains("Medium")
                    || p.contains("Low")
                    || p.contains("640")
                    || p.contains("352")
                {
                    &low_video
                } else {
                    &high_video
                };
                *val = dict([("DeviceFormat", s(f)), ("MinFrameRate", int(15)), ("MaxFrameRate", int(30))]);
            }
            let mut ms = Dictionary::new();
            ms.insert("AVCaptureSessionPresets".into(), PlistValue::Dictionary(presets));
            ms.insert("AVCaptureDeviceFormats".into(), PlistValue::Dictionary(formats));
            // V54 also carries FigCaptureStreamFormats on the synchronized devices. Each
            // CaptureStreamFormat above must resolve to the same named mode as the wide stream.
            let stream =
                dict([("SensorWidth", int(lens.width)), ("SensorHeight", int(lens.height)), ("MaxFrameRate", int(30))]);
            ms.insert("FigCaptureStreamFormats".into(), dict([(format.as_str(), stream)]));
            PlistValue::Dictionary(ms)
        };

    let mut active = Vec::new();
    let mut matched = std::collections::HashSet::new();
    let mut matched_virtual = std::collections::HashSet::new();
    for entry in devices {
        let Some(mut device) = entry.into_dictionary() else {
            continue;
        };
        let raw_name = device.get("uniqueName").and_then(PlistValue::as_string).unwrap_or_default().to_string();
        if let Some(required) = virtual_camera_requirements(&raw_name) {
            if !required.iter().all(|req| lenses.contains_key(*req)) || !matched_virtual.insert(raw_name.clone()) {
                continue;
            }
            let Some(base_lens) = lenses.get("Back Camera") else {
                continue;
            };
            // Strip sidecar/depth/ANE keys on virtual multi-camera devices so Camera.app exposes the
            // 0.5x / 1x / 3x / 5x lens switcher cleanly without Depth/Portrait/SmartStyle/HDR10 failures.
            device.remove("deviceInfoBase");
            device.remove("stillImageDepthDataType");
            device.remove("PortraitEffectsMatteMainImageDownscalingFactor");
            device.remove("constituentPhotoCalibrationDataSupported");
            // V54 calibrates its 4032-pixel readout and GDC corrections against iPhone optics.
            // The passthrough uses explicit zoom factors and the Android camera's own correction.
            device.remove("synchronizedStreamsBaseZoomFactorCalibrations");
            device.insert("mediaType".into(), s("vide"));
            device.insert("baseCaptureDeviceUniqueName".into(), s("Back Camera"));
            device.insert("stillImageNoiseReductionAndFusionScheme".into(), int(0));
            let has_af = base_lens.has_auto_focus.unwrap_or(true);
            if let Some(mm) = required.iter().filter_map(|name| lenses[*name].minimum_focus_distance_mm).min() {
                device.insert("minimumFocusDistance".into(), int(mm));
            }
            device.insert("hasAutoFocus".into(), b(has_af));
            device.insert("smoothAutoFocusSupported".into(), b(has_af));
            device.insert("manualFocusSupported".into(), b(has_af));
            device.insert("manualExposureSupported".into(), b(true));
            let (client_zooms, base_overrides, max_zoom) = match raw_name.as_str() {
                "Back Dual Wide Camera" => (
                    dict([("PortTypeBackSuperWide", PlistValue::Real(1.0)), ("PortTypeBack", PlistValue::Real(2.0))]),
                    dict([("PortTypeBackSuperWide", PlistValue::Real(1.0)), ("PortTypeBack", PlistValue::Real(2.0))]),
                    10.0,
                ),
                "Back Dual Camera" => (
                    dict([("PortTypeBack", PlistValue::Real(1.0)), ("PortTypeBackTelephoto", PlistValue::Real(3.0))]),
                    dict([("PortTypeBack", PlistValue::Real(1.0)), ("PortTypeBackTelephoto", PlistValue::Real(3.0))]),
                    15.0,
                ),
                _ => (
                    // Back Triple Camera: client zoom 1.0 = 0.5x UW, 2.0 = 1x Wide, 6.0 = 3x Tele (and >=10.0 = 5x Tele5).
                    dict([
                        ("PortTypeBackSuperWide", PlistValue::Real(1.0)),
                        ("PortTypeBack", PlistValue::Real(2.0)),
                        ("PortTypeBackTelephoto", PlistValue::Real(6.0)),
                    ]),
                    dict([
                        ("PortTypeBackSuperWide", PlistValue::Real(1.0)),
                        ("PortTypeBack", PlistValue::Real(2.0)),
                        ("PortTypeBackTelephoto", PlistValue::Real(6.0)),
                    ]),
                    20.0,
                ),
            };
            device.insert("synchronizedStreamsClientBaseZoomFactorsByPortType".into(), client_zooms);
            device.insert("synchronizedStreamsBaseZoomFactorOverrides".into(), base_overrides);
            disable_ane_isp_keys(&mut device);
            let existing_presets = device
                .get("MultiStream")
                .and_then(PlistValue::as_dictionary)
                .and_then(|m| m.get("AVCaptureSessionPresets"))
                .and_then(PlistValue::as_dictionary)
                .cloned();
            device.insert(
                "MultiStream".into(),
                build_multistream(existing_presets.as_ref(), base_lens, max_zoom, has_af),
            );
            active.push(PlistValue::Dictionary(device));
            continue;
        }
        let normalized_v54_front = !has_explicit_front
            && lenses.contains_key("Front Camera")
            && (raw_name == "Front Ultra Wide Camera" || (!has_front_ultra_wide && raw_name == "Front Virtual Camera"));
        let name = if normalized_v54_front { "Front Camera".to_string() } else { raw_name };
        let Some(lens) = lenses.get(&name) else {
            continue;
        };
        if !matched.insert(name.clone()) {
            continue;
        }
        // Strip sidecar deviceInfoBase on ALL kept lenses (both Back and Front): on V54 (iOS 27)
        // sidecar plists otherwise re-inject dozens of unconfigured stream formats, SensorRaw, and ANE features.
        device.remove("deviceInfoBase");
        if !device.contains_key("mediaType") {
            device.insert("mediaType".into(), s("vide"));
        }
        if normalized_v54_front {
            device.insert("uniqueName".into(), s("Front Camera"));
            for port_key in ["PortType", "portType"] {
                if device.get(port_key).and_then(PlistValue::as_string) == Some("PortTypeFrontSuperWide") {
                    device.insert(port_key.into(), s("PortTypeFront"));
                }
            }
            for type_key in ["deviceType", "DeviceType", "AVCaptureDeviceType", "captureDeviceType"] {
                if let Some(val) = device.get(type_key).and_then(PlistValue::as_string).map(str::to_owned) {
                    if val.contains("UltraWide") {
                        device.insert(type_key.into(), s(&val.replace("UltraWide", "WideAngle")));
                    }
                }
            }
        }
        let (port_type, role_id) = lens_port_and_role(&name);
        device.insert("iDroidPortType".into(), s(port_type));
        device.insert("iDroidCameraRole".into(), int(role_id));
        let existing_presets = device
            .get("MultiStream")
            .and_then(PlistValue::as_dictionary)
            .and_then(|m| m.get("AVCaptureSessionPresets"))
            .and_then(PlistValue::as_dictionary)
            .cloned();
        device.insert("stillImageNoiseReductionAndFusionScheme".into(), int(0));
        disable_ane_isp_keys(&mut device);
        let has_af = lens.has_auto_focus.unwrap_or(true);
        device.insert("MultiStream".into(), build_multistream(existing_presets.as_ref(), lens, 10.0, has_af));
        if let Some(mm) = lens.minimum_focus_distance_mm {
            device.insert("minimumFocusDistance".into(), int(mm));
        }
        device.insert("hasAutoFocus".into(), b(has_af));
        device.insert("smoothAutoFocusSupported".into(), b(has_af));
        device.insert("manualFocusSupported".into(), b(has_af));
        device.insert("manualExposureSupported".into(), b(true));
        let mut props = Dictionary::new();
        for (key, value) in
            [("PixelSize", lens.pixel_size), ("FocalLength", lens.focal_length), ("LensFNumber", lens.lens_f_number)]
        {
            if let Some(v) = value {
                props.insert(key.into(), PlistValue::Real(v));
            }
        }
        device.insert("iDroidLensProperties".into(), PlistValue::Dictionary(props));
        active.push(PlistValue::Dictionary(device));
    }
    if active.is_empty() || matched.len() != lenses.len() {
        return Err(errorf!("no matching camera profile for the available lenses"));
    }
    profile.insert("AVCaptureDevices".into(), PlistValue::Array(active));
    // Trim the firmware's large initial camera memory pools and turn off Apple-ISP/Neural/Prewarm
    // effects (Portrait blur/lighting, SmartStyle/TextureStyle, SemanticRendering, SoftISP, DeepFusion,
    // Demosaic, DeferredProcessing, boot shader prewarming) so cameracaptured stays idle at boot and fits
    // under iOS's daemon jetsam ceiling on Android without ANE/shader failures.
    if !profile.contains_key("AVCaptureDeviceCommonSettings") {
        profile.insert("AVCaptureDeviceCommonSettings".into(), dict([]));
    }
    if let Some(common) = profile.get_mut("AVCaptureDeviceCommonSettings").and_then(PlistValue::as_dictionary_mut) {
        common.insert(
            "initialMemoryPoolSizeDistributionsMB".into(),
            dict([("Default", int(8)), ("RealTime", int(24)), ("WriteCombine", int(4))]),
        );
        disable_ane_isp_keys(common);
        for &k in FORCED_COMMON_DISABLED_BOOLS {
            common.insert(k.into(), b(false));
        }
        for &k in FORCED_COMMON_ZEROED_VERSIONS {
            common.insert(k.into(), int(0));
        }
    }
    marshal_binary(&PlistValue::Dictionary(profile))
}

fn write_camera_file(path: &Path, data: &[u8]) -> Result<()> {
    match read_file(path) {
        Ok(old) if old == data => Ok(()),
        Ok(_) => write_file_atomic(path, data),
        Err(err) if err.is_not_exist() => write_file_atomic(path, data),
        Err(err) => Err(err),
    }
}

// The software capture path can encode JPEG. Only seed the default when
// the guest user has not already selected a capture format.
pub fn default_camera_encoding(root: &Path) -> Result<()> {
    let path = root.join("private/var/mobile/Library/Preferences/com.apple.camera.plist");
    let mut prefs = match read_file(&path) {
        Ok(raw) => {
            unmarshal(&raw)?.into_dictionary().ok_or_else(|| errorf!("camera preferences are not a dictionary"))?
        }
        Err(err) if err.is_not_exist() => Dictionary::new(),
        Err(err) => return Err(err),
    };
    if prefs.contains_key("CAMUserPreferenceCaptureEncodingBehavior") {
        return Ok(());
    }
    prefs.insert("CAMUserPreferenceCaptureEncodingBehavior".into(), int(1));
    // CameraUI otherwise migrates Most Compatible back to High Efficiency
    // on first launch, requesting a file type the software encoder lacks.
    let migration = "CAMUserPreferenceDidPerformSpatialOverCaptureHighEfficiencyUpgrade";
    if !prefs.contains_key(migration) {
        prefs.insert(migration.into(), b(true));
    }
    let out = marshal_binary(&PlistValue::Dictionary(prefs))?;
    mkdir_all(path.parent().unwrap_or(Path::new("")), 0o755)?;
    write_file_atomic(&path, &out)
}

/// Refresh only the camera services of an existing native registry.
pub fn publish_camera_services(path: &Path) -> Result<()> {
    let mut tree = read_registry(path)?;
    let next_id = max_registry_id(&tree) + 1;
    let RegValue::Dict(root_dict) = &mut tree else {
        return Err(errorf!("camera registry has no AppleARMPE"));
    };
    let Some(RegValue::Array(children)) = root_dict.get_mut("children") else {
        return Err(errorf!("camera registry has no AppleARMPE"));
    };
    for child in children.iter_mut() {
        let RegValue::Dict(platform) = child else {
            continue;
        };
        if platform.get("class") != Some(&v_str("AppleARMPE")) {
            continue;
        }
        let mut ids = Ids { next: next_id };
        let mut services = match platform.get("children") {
            Some(RegValue::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        for mut svc in camera_services(&mut ids) {
            let mut idx = None;
            for (i, entry) in services.iter().enumerate() {
                if let RegValue::Dict(node) = entry {
                    if node.get("class") == Some(&v_str(&svc.class)) {
                        match node.get("id") {
                            Some(RegValue::Num(v)) => {
                                svc.id = *v;
                                idx = Some(i);
                                break;
                            }
                            _ => return Err(errorf!("invalid {} service ID", svc.class)),
                        }
                    }
                }
            }
            let val = node_value(&svc);
            match idx {
                Some(i) => services[i] = val,
                None => services.push(val),
            }
        }
        platform.set("children", RegValue::Array(services));
        return write_camera_file(path, &serialize_registry(&tree));
    }
    Err(errorf!("camera registry has no AppleARMPE"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plistx::write_plist;
    use crate::registry::{install_registry, u32 as dt_u32, REGISTRY_TREE};
    use crate::util::testutil::TempDir;
    use std::fs;

    fn tiny_tree() -> Vec<u8> {
        let mut out = dt_u32(1);
        out.extend_from_slice(&dt_u32(0));
        let mut name = [0u8; 32];
        name[..4].copy_from_slice(b"name");
        out.extend_from_slice(&name);
        out.extend_from_slice(&dt_u32(12));
        out.extend_from_slice(b"device-tree\0");
        out
    }

    #[test]
    fn test_camera_install_and_upgrade() {
        let root_dir = TempDir::new();
        let root = root_dir.path();
        let profile_path = root.join(DEFAULT_CAMERA_PROFILE);
        fs::create_dir_all(profile_path.parent().unwrap()).unwrap();
        let devices: Vec<PlistValue> = ["Back Camera", "Front Camera"]
            .into_iter()
            .map(|name| {
                dict([
                    ("uniqueName", s(name)),
                    (
                        "MultiStream",
                        dict([(
                            "AVCaptureSessionPresets",
                            dict([("Common", dict([])), ("Photo", dict([])), ("Video", dict([]))]),
                        )]),
                    ),
                ])
            })
            .collect();
        write_plist(
            &profile_path,
            &dict([
                ("AVCaptureDevices", PlistValue::Array(devices)),
                (
                    "AVCaptureDeviceCommonSettings",
                    dict([
                        (
                            "initialMemoryPoolSizeDistributionsMB",
                            dict([("Default", int(100)), ("RealTime", int(200)), ("WriteCombine", int(50))]),
                        ),
                        ("BackgroundBlurSupported", b(true)),
                        ("SemanticRenderingVersion", int(3)),
                        ("softISPSupported", b(true)),
                    ]),
                ),
            ]),
        )
        .unwrap();

        let tree_dir = TempDir::new();
        let tree = tree_dir.join("DeviceTree");
        fs::write(&tree, tiny_tree()).unwrap();
        install_registry(root, &tree).unwrap();
        // Older local IPSW installs retain only the generated registry.
        fs::remove_file(root.join(REGISTRY_DIR).join(REGISTRY_TREE)).unwrap();

        let tmp = TempDir::new();
        let module = tmp.join("provider");
        let caps = tmp.join("caps.json");
        let run = |payload: &str, inventory: &str| {
            fs::write(&module, payload).unwrap();
            fs::write(&caps, inventory).unwrap();
            camera_cmd(&[
                root.to_string_lossy().into_owned(),
                module.to_string_lossy().into_owned(),
                caps.to_string_lossy().into_owned(),
            ])
            .unwrap();
        };

        let original = fs::read(&profile_path).unwrap();
        let rear = r#"{"Back Camera":{"width":4096,"height":3072}}"#;
        let both = r#"{"Back Camera":{"width":4096,"height":3072},"Front Camera":{"width":3264,"height":2448}}"#;
        run("first", rear);
        let registry = root.join(REGISTRY_DIR).join(REGISTRY_FILE);
        let first = fs::read(&registry).unwrap();
        run("first", rear);
        assert_eq!(first, fs::read(&registry).unwrap(), "second boot changed service IDs or duplicated services");

        let pref = root.join("private/var/mobile/Library/Preferences/com.apple.camera.plist");
        let defaults = unmarshal(&fs::read(&pref).unwrap()).unwrap();
        let defaults_dict = defaults.as_dictionary().unwrap();
        assert_eq!(
            defaults_dict.get("CAMUserPreferenceCaptureEncodingBehavior").and_then(PlistValue::as_signed_integer),
            Some(1)
        );
        assert_eq!(
            defaults_dict
                .get("CAMUserPreferenceDidPerformSpatialOverCaptureHighEfficiencyUpgrade")
                .and_then(PlistValue::as_boolean),
            Some(true)
        );

        write_plist(&pref, &dict([("CAMUserPreferenceCaptureEncodingBehavior", int(2)), ("other", b(true))])).unwrap();
        let chosen = fs::read(&pref).unwrap();
        run("updated", both);
        assert_eq!(chosen, fs::read(&pref).unwrap(), "upgrade replaced user preferences");
        assert_eq!(
            original,
            fs::read(format!("{}.idroid-original", profile_path.display())).unwrap(),
            "upgrade replaced source profile"
        );
        assert_eq!(fs::read(root.join("System/Library/MediaCapture/ISP.mediacapture")).unwrap(), b"updated");

        let got = unmarshal(&fs::read(&profile_path).unwrap()).unwrap();
        let got_dict = got.as_dictionary().unwrap();
        assert_eq!(got_dict.get("AVCaptureDevices").and_then(PlistValue::as_array).unwrap().len(), 2);
        let common = got_dict.get("AVCaptureDeviceCommonSettings").and_then(PlistValue::as_dictionary).unwrap();
        let pools = common.get("initialMemoryPoolSizeDistributionsMB").and_then(PlistValue::as_dictionary).unwrap();
        assert_eq!(pools.get("RealTime").and_then(PlistValue::as_unsigned_integer), Some(24));
        assert_eq!(common.get("BackgroundBlurSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(common.get("SemanticRenderingVersion").and_then(PlistValue::as_unsigned_integer), Some(0));

        for class in [b"AppleCamera".as_slice(), b"AppleM2ScalerCSCDriver".as_slice()] {
            assert!(
                first.windows(class.len()).any(|w| w == class),
                "missing registry class {}",
                String::from_utf8_lossy(class)
            );
        }
    }

    #[test]
    fn camera_encoding_seed_preserves_lens_and_migration_preferences_and_rejects_non_dicts() {
        let root = TempDir::new();
        let pref = root.join("private/var/mobile/Library/Preferences/com.apple.camera.plist");
        fs::create_dir_all(pref.parent().unwrap()).unwrap();
        let migration = "CAMUserPreferenceDidPerformSpatialOverCaptureHighEfficiencyUpgrade";
        let lens = "LastSelectedLens";
        write_plist(&pref, &dict([(lens, s("Front Camera")), (migration, b(false))])).unwrap();
        default_camera_encoding(root.path()).unwrap();
        let bytes = fs::read(&pref).unwrap();
        let saved = unmarshal(&bytes).unwrap();
        let prefs = saved.as_dictionary().unwrap();
        assert_eq!(prefs[lens], s("Front Camera"));
        assert_eq!(prefs[migration], b(false));
        assert_eq!(prefs["CAMUserPreferenceCaptureEncodingBehavior"], int(1));
        default_camera_encoding(root.path()).unwrap();
        assert_eq!(fs::read(&pref).unwrap(), bytes);
        write_plist(&pref, &PlistValue::Array(vec![])).unwrap();
        let malformed = fs::read(&pref).unwrap();
        assert!(default_camera_encoding(root.path()).is_err());
        assert_eq!(fs::read(&pref).unwrap(), malformed);
    }

    #[test]
    fn test_camera_profile_path_prefers_v68_for_iphone19_4() {
        let dir = TempDir::new();
        let root = dir.path();
        let id = root.join(REGISTRY_DIR);
        fs::create_dir_all(&id).unwrap();
        fs::write(id.join(crate::identity::IDENTITY_FILE), b"machine=iPhone19,4\ntarget_type=v68\n").unwrap();
        for target in ["D27", "V54", "V68"] {
            let path = root.join(CMCAPTURE_REL).join(target);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("AVCaptureSession.plist"), b"test").unwrap();
        }
        assert_eq!(camera_profile_path(root), root.join(CMCAPTURE_REL).join("V68/AVCaptureSession.plist"));
        fs::write(id.join(crate::identity::IDENTITY_FILE), b"board=v68ap\n").unwrap();
        assert_eq!(camera_profile_path(root), root.join(CMCAPTURE_REL).join("V68/AVCaptureSession.plist"));
        fs::remove_file(id.join(crate::identity::IDENTITY_FILE)).unwrap();
        assert_eq!(camera_profile_path(root), root.join(CMCAPTURE_REL).join("V54/AVCaptureSession.plist"));
    }

    #[test]
    fn test_camera_profile_path_prefers_v54_for_iphone18_2() {
        let root_dir = TempDir::new();
        let root = root_dir.path();
        let id_dir = root.join(REGISTRY_DIR);
        let v54_plist = root.join("System/Library/PrivateFrameworks/CMCapture.framework/V54/AVCaptureSession.plist");
        fs::create_dir_all(&id_dir).unwrap();
        fs::create_dir_all(v54_plist.parent().unwrap()).unwrap();
        fs::write(id_dir.join(crate::identity::IDENTITY_FILE), b"machine=iPhone18,2\ntarget_type=V54\n").unwrap();
        fs::write(&v54_plist, b"v54").unwrap();
        assert_eq!(camera_profile_path(root), v54_plist);
    }

    #[test]
    fn test_configure_camera_profile_supports_v54_front_ultra_wide() {
        let v54 = marshal_binary(&dict([(
            "AVCaptureDevices",
            PlistValue::Array(vec![
                dict([
                    ("uniqueName", s("Back Camera")),
                    (
                        "MultiStream",
                        dict([(
                            "AVCaptureSessionPresets",
                            dict([("AVCaptureSessionPresetPhoto", dict([])), ("AVCaptureSessionPresetHigh", dict([]))]),
                        )]),
                    ),
                ]),
                dict([
                    ("uniqueName", s("Front Ultra Wide Camera")),
                    ("deviceInfoBase", s("Charleston-v1-Camera.plist")),
                    ("MultiStream", dict([("AVCaptureDeviceFormats", dict([]))])),
                ]),
            ]),
        )]))
        .unwrap();

        let mut lenses = HashMap::new();
        lenses.insert("Back Camera".into(), CameraLens { width: 1280, height: 720, ..Default::default() });
        lenses.insert("Front Camera".into(), CameraLens { width: 1280, height: 720, ..Default::default() });

        let out = configure_camera_profile(&v54, &lenses).unwrap();
        let parsed = unmarshal(&out).unwrap();
        let devices = parsed.as_dictionary().unwrap().get("AVCaptureDevices").and_then(PlistValue::as_array).unwrap();
        assert_eq!(devices.len(), 2);
        let front = devices[1].as_dictionary().unwrap();
        assert_eq!(front.get("uniqueName").and_then(PlistValue::as_string), Some("Front Camera"));
        assert!(!front.contains_key("deviceInfoBase"));
        assert_eq!(front.get("mediaType").and_then(PlistValue::as_string), Some("vide"));
        let presets = front
            .get("MultiStream")
            .and_then(PlistValue::as_dictionary)
            .and_then(|m| m.get("AVCaptureSessionPresets"))
            .and_then(PlistValue::as_dictionary)
            .unwrap();
        assert!(presets.contains_key("AVCaptureSessionPresetPhoto"));
        assert!(presets.contains_key("AVCaptureSessionPresetHigh"));
    }

    #[test]
    fn test_camera_profile_path_strips_ap_and_scans_fallback() {
        let root_dir = TempDir::new();
        let root = root_dir.path();
        let id_dir = root.join(REGISTRY_DIR);
        let v54_plist = root.join("System/Library/PrivateFrameworks/CMCapture.framework/V54/AVCaptureSession.plist");
        fs::create_dir_all(&id_dir).unwrap();
        fs::create_dir_all(v54_plist.parent().unwrap()).unwrap();
        fs::write(&v54_plist, b"v54").unwrap();

        // board=V54AP without target_type still strips AP -> V54.
        fs::write(id_dir.join(crate::identity::IDENTITY_FILE), b"machine=iPhone18,2\nboard=V54AP\n").unwrap();
        assert_eq!(camera_profile_path(root), v54_plist);

        // target_type=V54AP strips AP -> V54.
        fs::write(id_dir.join(crate::identity::IDENTITY_FILE), b"target_type=V54AP\n").unwrap();
        assert_eq!(camera_profile_path(root), v54_plist);

        // Missing identity still discovers V54 when D27 is absent.
        fs::remove_file(id_dir.join(crate::identity::IDENTITY_FILE)).unwrap();
        assert_eq!(camera_profile_path(root), v54_plist);

        // Unknown future target (e.g. V99) discovered by directory scan when neither D27 nor V54 exists.
        fs::remove_dir_all(v54_plist.parent().unwrap()).unwrap();
        let v99_plist = root.join("System/Library/PrivateFrameworks/CMCapture.framework/V99/AVCaptureSession.plist");
        fs::create_dir_all(v99_plist.parent().unwrap()).unwrap();
        fs::write(&v99_plist, b"v99").unwrap();
        assert_eq!(camera_profile_path(root), v99_plist);
    }

    #[test]
    fn test_configure_camera_profile_disables_v54_ane_smartstyle_and_normalizes_ports() {
        let v54 = marshal_binary(&dict([
            (
                "AVCaptureDevices",
                PlistValue::Array(vec![
                    dict([
                        ("uniqueName", s("Back Camera")),
                        ("deviceInfoBase", s("BackCamera-DeviceInfoBase.plist")),
                        ("SmartStyleRenderingSupported", b(true)),
                        ("TextureStyleSupported", b(true)),
                        ("sensorRawStillImageOutputEnabled", b(true)),
                        ("DeepFusionSupported", b(true)),
                        (
                            "MultiStream",
                            dict([(
                                "AVCaptureSessionPresets",
                                dict([
                                    ("AVCaptureSessionPresetPhoto", dict([])),
                                    ("AVCaptureSessionPresetHigh", dict([])),
                                ]),
                            )]),
                        ),
                    ]),
                    dict([
                        ("uniqueName", s("Front Ultra Wide Camera")),
                        ("deviceInfoBase", s("FrontUltraWideCamera-DeviceInfoBase.plist")),
                        ("PortType", s("PortTypeFrontSuperWide")),
                        ("deviceType", s("AVCaptureDeviceTypeBuiltInUltraWideCamera")),
                        ("SmartStyleRenderingSupported", b(true)),
                        ("MultiStream", dict([("AVCaptureDeviceFormats", dict([]))])),
                    ]),
                ]),
            ),
            (
                "AVCaptureDeviceCommonSettings",
                dict([
                    ("SmartStyleRenderingVersion", int(1)),
                    ("SmartStyleRenderingSupported", b(true)),
                    ("TextureStyleRenderingVersion", int(1)),
                    ("TextureStyleSupported", b(true)),
                    ("SemanticRenderingVersion", int(3)),
                    ("DeepFusionSupported", b(true)),
                    ("SoftISPSupported", b(true)),
                ]),
            ),
        ]))
        .unwrap();

        let mut lenses = HashMap::new();
        lenses.insert("Back Camera".into(), CameraLens { width: 1280, height: 720, ..Default::default() });
        lenses.insert("Front Camera".into(), CameraLens { width: 1280, height: 720, ..Default::default() });

        let out = configure_camera_profile(&v54, &lenses).unwrap();
        let parsed = unmarshal(&out).unwrap();
        let root = parsed.as_dictionary().unwrap();
        let devices = root.get("AVCaptureDevices").and_then(PlistValue::as_array).unwrap();
        assert_eq!(devices.len(), 2);

        let back = devices[0].as_dictionary().unwrap();
        assert!(!back.contains_key("deviceInfoBase"));
        assert_eq!(back.get("iDroidPortType").and_then(PlistValue::as_string), Some("PortTypeBack"));
        assert_eq!(back.get("SmartStyleRenderingSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(back.get("TextureStyleSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(back.get("sensorRawStillImageOutputEnabled").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(back.get("DeepFusionSupported").and_then(PlistValue::as_boolean), Some(false));

        let front = devices[1].as_dictionary().unwrap();
        assert_eq!(front.get("uniqueName").and_then(PlistValue::as_string), Some("Front Camera"));
        assert!(!front.contains_key("deviceInfoBase"));
        assert_eq!(front.get("PortType").and_then(PlistValue::as_string), Some("PortTypeFront"));
        assert_eq!(front.get("iDroidPortType").and_then(PlistValue::as_string), Some("PortTypeFront"));
        assert_eq!(
            front.get("deviceType").and_then(PlistValue::as_string),
            Some("AVCaptureDeviceTypeBuiltInWideAngleCamera")
        );
        assert_eq!(front.get("SmartStyleRenderingSupported").and_then(PlistValue::as_boolean), Some(false));

        let common = root.get("AVCaptureDeviceCommonSettings").and_then(PlistValue::as_dictionary).unwrap();
        assert_eq!(common.get("SmartStyleRenderingVersion").and_then(PlistValue::as_unsigned_integer), Some(0));
        assert_eq!(common.get("SmartStyleRenderingSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(common.get("TextureStyleRenderingVersion").and_then(PlistValue::as_unsigned_integer), Some(0));
        assert_eq!(common.get("TextureStyleSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(common.get("SemanticRenderingVersion").and_then(PlistValue::as_unsigned_integer), Some(0));
        assert_eq!(common.get("DeepFusionSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(common.get("SoftISPSupported").and_then(PlistValue::as_boolean), Some(false));
    }

    #[test]
    fn test_configure_camera_profile_forces_common_prewarm_off_and_recursive_disable() {
        // Source plist omits AVCaptureDeviceCommonSettings and nests prewarm/StyleEngine/Demosaic keys inside dicts.
        let src = marshal_binary(&dict([(
            "AVCaptureDevices",
            PlistValue::Array(vec![dict([
                ("uniqueName", s("Back Camera")),
                ("ShaderPrecompilationEnabled", b(true)),
                ("PhotographicStylesSupported", b(true)),
                (
                    "NestedCaptureSettings",
                    dict([
                        ("DemosaicSupported", b(true)),
                        ("DeferredPhotoProcessingSupported", b(true)),
                        ("PrewarmingEnabled", b(true)),
                        ("SmartStyleRenderingVersion", int(2)),
                    ]),
                ),
                ("MultiStream", dict([("AVCaptureSessionPresets", dict([("AVCaptureSessionPresetPhoto", dict([]))]))])),
            ])]),
        )]))
        .unwrap();

        let mut lenses = HashMap::new();
        lenses.insert("Back Camera".into(), CameraLens { width: 1280, height: 720, ..Default::default() });

        let out = configure_camera_profile(&src, &lenses).unwrap();
        let parsed = unmarshal(&out).unwrap();
        let root = parsed.as_dictionary().unwrap();
        let devices = root.get("AVCaptureDevices").and_then(PlistValue::as_array).unwrap();
        let back = devices[0].as_dictionary().unwrap();
        assert_eq!(back.get("ShaderPrecompilationEnabled").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(back.get("PhotographicStylesSupported").and_then(PlistValue::as_boolean), Some(false));
        let nested = back.get("NestedCaptureSettings").and_then(PlistValue::as_dictionary).unwrap();
        assert_eq!(nested.get("DemosaicSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(nested.get("DeferredPhotoProcessingSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(nested.get("PrewarmingEnabled").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(nested.get("SmartStyleRenderingVersion").and_then(PlistValue::as_unsigned_integer), Some(0));

        // AVCaptureDeviceCommonSettings must be created and populated with forced prewarm/video/pool clamps.
        let common = root.get("AVCaptureDeviceCommonSettings").and_then(PlistValue::as_dictionary).unwrap();
        assert_eq!(common.get("HDR10BitVideoSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(common.get("DolbyVisionSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(common.get("AppleLogSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(common.get("StereoVideoCaptureSupported").and_then(PlistValue::as_boolean), Some(false));
        let pools = common.get("initialMemoryPoolSizeDistributionsMB").and_then(PlistValue::as_dictionary).unwrap();
        assert_eq!(pools.get("Default").and_then(PlistValue::as_unsigned_integer), Some(8));
        assert_eq!(pools.get("RealTime").and_then(PlistValue::as_unsigned_integer), Some(24));
        assert_eq!(pools.get("WriteCombine").and_then(PlistValue::as_unsigned_integer), Some(4));
        for &k in FORCED_COMMON_DISABLED_BOOLS {
            assert_eq!(common.get(k).and_then(PlistValue::as_boolean), Some(false), "expected {k}=false");
        }
        for &k in FORCED_COMMON_ZEROED_VERSIONS {
            assert_eq!(common.get(k).and_then(PlistValue::as_unsigned_integer), Some(0), "expected {k}=0");
        }
    }

    #[test]
    fn test_configure_camera_profile_multi_lens_ultrawide_and_telephoto() {
        let mk_dev = |name: &str| {
            dict([
                ("uniqueName", s(name)),
                ("MultiStream", dict([("AVCaptureSessionPresets", dict([("AVCaptureSessionPresetPhoto", dict([]))]))])),
            ])
        };
        let src = marshal_binary(&dict([(
            "AVCaptureDevices",
            PlistValue::Array(vec![
                mk_dev("Back Camera"),
                mk_dev("Front Camera"),
                mk_dev("Back Ultra Wide Camera"),
                mk_dev("Back Telephoto Camera"),
            ]),
        )]))
        .unwrap();

        let mut lenses = HashMap::new();
        for name in ["Back Camera", "Front Camera", "Back Ultra Wide Camera", "Back Telephoto Camera"] {
            lenses.insert(name.into(), CameraLens { width: 1280, height: 720, ..Default::default() });
        }

        let out = configure_camera_profile(&src, &lenses).unwrap();
        let parsed = unmarshal(&out).unwrap();
        let devices = parsed.as_dictionary().unwrap().get("AVCaptureDevices").and_then(PlistValue::as_array).unwrap();
        assert_eq!(devices.len(), 4);
        let expected = [
            ("Back Camera", "PortTypeBack", 1u64),
            ("Front Camera", "PortTypeFront", 2u64),
            ("Back Ultra Wide Camera", "PortTypeBackSuperWide", 3u64),
            ("Back Telephoto Camera", "PortTypeBackTelephoto", 4u64),
        ];
        for (idx, (name, port, role)) in expected.into_iter().enumerate() {
            let d = devices[idx].as_dictionary().unwrap();
            assert_eq!(d.get("uniqueName").and_then(PlistValue::as_string), Some(name));
            assert_eq!(d.get("iDroidPortType").and_then(PlistValue::as_string), Some(port));
            assert_eq!(d.get("iDroidCameraRole").and_then(PlistValue::as_unsigned_integer), Some(role));
        }
    }

    #[test]
    fn test_configure_camera_profile_s24u_1080p_12mp_af_ae_and_virtual_triple_camera() {
        let mk_dev = |name: &str| {
            if virtual_camera_requirements(name).is_some() {
                // Real V54 virtual devices inherit presets and have partial stream overrides.
                return dict([
                    ("uniqueName", s(name)),
                    ("baseCaptureDeviceUniqueName", s("Back Camera")),
                    ("stillImageDepthDataType", int(8)),
                    (
                        "synchronizedStreamsBaseZoomFactorCalibrations",
                        dict([("PortTypeBack", dict([("referenceSensorReadoutWidth", int(4032))]))]),
                    ),
                    ("MultiStream", dict([("FigCaptureStreamFormats", dict([("Photo", dict([]))]))])),
                ]);
            }
            dict([
                ("uniqueName", s(name)),
                ("minimumFocusDistance", int(1160)),
                ("manualFocusSupported", b(false)),
                ("manualExposureSupported", b(false)),
                ("stillImageDepthDataType", int(8)),
                (
                    "MultiStream",
                    dict([(
                        "AVCaptureSessionPresets",
                        dict([
                            ("Common", dict([])),
                            ("AVCaptureSessionPresetPhoto", dict([])),
                            ("AVCaptureSessionPresetHigh", dict([])),
                            ("AVCaptureSessionPreset1280x720", dict([])),
                        ]),
                    )]),
                ),
            ])
        };
        let src = marshal_binary(&dict([(
            "AVCaptureDevices",
            PlistValue::Array(vec![
                mk_dev("Back Camera"),
                mk_dev("Back Ultra Wide Camera"),
                mk_dev("Back Telephoto Camera"),
                mk_dev("Back Dual Camera"),
                mk_dev("Back Dual Wide Camera"),
                mk_dev("Back Triple Camera"),
                mk_dev("Front Ultra Wide Camera"),
            ]),
        )]))
        .unwrap();

        let lenses = s24_ultra_default_lenses();
        let out = configure_camera_profile(&src, &lenses).unwrap();
        assert_eq!(configure_camera_profile(&out, &lenses).unwrap(), out);
        let parsed = unmarshal(&out).unwrap();
        let devices = parsed.as_dictionary().unwrap().get("AVCaptureDevices").and_then(PlistValue::as_array).unwrap();
        // 4 physical lenses + 3 virtual multi-camera devices (Dual, Dual Wide, Triple).
        assert_eq!(devices.len(), 7);

        let by_name = |want: &str| {
            devices
                .iter()
                .find_map(|v| {
                    let d = v.as_dictionary()?;
                    (d.get("uniqueName").and_then(PlistValue::as_string) == Some(want)).then_some(d)
                })
                .unwrap_or_else(|| panic!("missing device {want}"))
        };

        let back = by_name("Back Camera");
        // The HAL rounds to whole mm and wide uses 4080x3060 before the common 12 MP crop.
        // Reconstruct equivalent focal length from the serialized Fig properties to catch
        // both millimetres leaking into PixelSize and the wrong sensor's pitch.
        for (name, equiv_mm) in [
            ("Back Camera", 22.0),
            ("Back Ultra Wide Camera", 14.0),
            ("Back Telephoto Camera", 61.0),
            ("Front Camera", 25.0),
        ] {
            let props = by_name(name)["iDroidLensProperties"].as_dictionary().unwrap();
            let pitch_um = props["PixelSize"].as_real().unwrap();
            let focal_mm = props["FocalLength"].as_real().unwrap();
            let diagonal_mm = 4000.0_f64.hypot(3000.0) * pitch_um / 1000.0;
            let projected = focal_mm * 43.27 / diagonal_mm;
            assert!((projected - equiv_mm).abs() < 1.0, "{name} projects to {projected} mm");
        }
        assert_eq!(back.get("hasAutoFocus").and_then(PlistValue::as_boolean), Some(true));
        assert_eq!(back.get("manualFocusSupported").and_then(PlistValue::as_boolean), Some(true));
        assert_eq!(back.get("manualExposureSupported").and_then(PlistValue::as_boolean), Some(true));
        let back_ms = back.get("MultiStream").and_then(PlistValue::as_dictionary).unwrap();
        for (name, mm) in [
            ("Back Camera", 100),
            ("Back Ultra Wide Camera", 50),
            ("Back Telephoto Camera", 400),
            ("Front Camera", 200),
            ("Back Dual Camera", 100),
            ("Back Dual Wide Camera", 50),
            ("Back Triple Camera", 50),
        ] {
            let device = by_name(name);
            assert_eq!(device["minimumFocusDistance"], int(mm), "{name}");
            let ms = device["MultiStream"].as_dictionary().unwrap();
            assert_eq!(ms["FigCaptureStreamFormats"], back_ms["FigCaptureStreamFormats"], "{name}");
            if virtual_camera_requirements(name).is_some() {
                assert!(!device.contains_key("synchronizedStreamsBaseZoomFactorCalibrations"));
                assert!(!device.contains_key("iDroidCameraRole"));
                assert_eq!(device["baseCaptureDeviceUniqueName"], s("Back Camera"));
            }
            let presets = ms["AVCaptureSessionPresets"].as_dictionary().unwrap();
            for preset in
                ["AVCaptureSessionPresetPhoto", "AVCaptureSessionPresetHigh", "AVCaptureSessionPreset1280x720"]
            {
                let mode = presets[preset].as_dictionary().unwrap()["DeviceFormat"].as_string().unwrap();
                let fmt = ms["AVCaptureDeviceFormats"].as_dictionary().unwrap()[mode].as_dictionary().unwrap();
                let stream = fmt["CaptureStreamFormat"].as_string().unwrap();
                let fig = ms["FigCaptureStreamFormats"].as_dictionary().unwrap()[stream].as_dictionary().unwrap();
                assert_eq!(fig["SensorWidth"], int(4000), "{name} {preset}");
                assert_eq!(fig["SensorHeight"], int(3000), "{name} {preset}");
            }
        }
        let back_fmts = back_ms.get("AVCaptureDeviceFormats").and_then(PlistValue::as_dictionary).unwrap();
        assert!(back_fmts.contains_key("4000x3000"));
        assert!(back_fmts.contains_key("1080p30"));
        assert!(back_fmts.contains_key("720p30"));
        let fmt_1080 = back_fmts.get("1080p30").and_then(PlistValue::as_dictionary).unwrap();
        assert_eq!(fmt_1080.get("Width").and_then(PlistValue::as_signed_integer), Some(1920));
        assert_eq!(fmt_1080.get("Height").and_then(PlistValue::as_signed_integer), Some(1080));
        assert_eq!(fmt_1080.get("HDR10BitVideoSupported").and_then(PlistValue::as_boolean), Some(false));
        assert_eq!(fmt_1080.get("StereoVideoCaptureSupported").and_then(PlistValue::as_boolean), Some(false));
        assert!(fmt_1080.contains_key("HighResStillImageDimensions"));

        let back_presets = back_ms.get("AVCaptureSessionPresets").and_then(PlistValue::as_dictionary).unwrap();
        assert_eq!(
            back_presets
                .get("AVCaptureSessionPresetPhoto")
                .and_then(PlistValue::as_dictionary)
                .and_then(|d| d.get("DeviceFormat"))
                .and_then(PlistValue::as_string),
            Some("4000x3000")
        );
        assert_eq!(
            back_presets
                .get("AVCaptureSessionPresetHigh")
                .and_then(PlistValue::as_dictionary)
                .and_then(|d| d.get("DeviceFormat"))
                .and_then(PlistValue::as_string),
            Some("1080p30")
        );
        assert_eq!(
            back_presets
                .get("AVCaptureSessionPreset1280x720")
                .and_then(PlistValue::as_dictionary)
                .and_then(|d| d.get("DeviceFormat"))
                .and_then(PlistValue::as_string),
            Some("720p30")
        );

        let triple = by_name("Back Triple Camera");
        assert!(!triple.contains_key("stillImageDepthDataType"));
        assert_eq!(triple.get("manualFocusSupported").and_then(PlistValue::as_boolean), Some(true));
        assert_eq!(triple.get("manualExposureSupported").and_then(PlistValue::as_boolean), Some(true));
        let zooms = triple
            .get("synchronizedStreamsClientBaseZoomFactorsByPortType")
            .and_then(PlistValue::as_dictionary)
            .unwrap();
        assert_eq!(zooms.get("PortTypeBackSuperWide").and_then(PlistValue::as_real), Some(1.0));
        assert_eq!(zooms.get("PortTypeBack").and_then(PlistValue::as_real), Some(2.0));
        assert_eq!(zooms.get("PortTypeBackTelephoto").and_then(PlistValue::as_real), Some(6.0));

        // Front Ultra Wide normalized to Front Camera at 4000x3000 + 1080p30.
        let front = by_name("Front Camera");
        assert_eq!(front.get("iDroidPortType").and_then(PlistValue::as_string), Some("PortTypeFront"));
    }
}
