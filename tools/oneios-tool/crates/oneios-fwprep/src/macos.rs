// SPDX-License-Identifier: GPL-3.0-or-later

//! macOS firmware registry and offline Data preparation (macos.go).

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use hmac::{Hmac, Mac};
use image::{codecs::jpeg::JpegEncoder, ImageFormat, ImageReader, RgbImage};
use plist::{Dictionary, Value};
use sha2::{Digest, Sha256, Sha512};

use crate::plistx::{b, dict, int, marshal_binary, marshal_xml, s, strs, unmarshal, write_plist, write_xml_plist};
use crate::registry::{
    cat, cstr, hid_service, kv, service, strs as reg_strs, u32 as le_u32, u64 as le_u64, v_str, DtNode, Ids, RegNode,
    VDict, Value as RegValue, BASE, REMOVED,
};
use crate::util::{
    chmod, copy_file, errorf, exists, lexists, mkdir_all, path_err, read_file, remove, remove_all, rename, stat,
    symlink, write_file, write_file_atomic, Result, UmaskGuard,
};

pub const MAC_DEVICE: &str = "MacBookAir10,1";

pub fn is_mac_tree(dt: &DtNode) -> bool {
    dt.prop("model").is_some_and(|m| cstr(m).starts_with("Mac"))
}

fn mac_volume_uuid(bsd: &str) -> String {
    let hash = b"macos-"
        .iter()
        .chain(bsd.as_bytes())
        .fold(0x811c9dc5u32, |hash, byte| (hash ^ u32::from(*byte)).wrapping_mul(0x01000193));
    format!("DAC0{:08X}-0000-4000-8000-000000000001", hash % 0xffff_ffff)
}

fn mac_fill(name: &str) -> Option<Vec<u8>> {
    Some(match name {
        "serial-number" => b"C02MAC00IDRD\0".to_vec(),
        "mlb-serial-number" => b"C02MAC000000000AB\0".to_vec(),
        "region-info" => b"LL/A\0".to_vec(),
        "model-number" => b"MGN63\0".to_vec(),
        "regulatory-model-number" => b"A2337\0".to_vec(),
        "config-number" => vec![0u8; 16],
        "unique-chip-id" => le_u64(0x001A2B3C4D5E7001),
        "chip-id" => le_u32(0x8103),
        "board-id" => le_u32(0x22),
        "mac-address-wifi0" | "local-mac-address" => vec![0x02, 0xda, 0x7c, 0x00, 0x00, 0x01],
        "mac-address-bluetooth0" => vec![0x02, 0xda, 0x7c, 0x00, 0x00, 0x02],
        "mac-address-ethernet0" => vec![0x02, 0xda, 0x7c, 0x00, 0x00, 0x03],
        _ => return None,
    })
}

fn dt_walk(n: &DtNode, id: &mut Ids) -> RegNode {
    let mut props = VDict::default();
    for p in &n.props {
        if p.placeholder {
            if let Some(fill) = mac_fill(&p.name) {
                props.set(&p.name, RegValue::Data(fill));
            }
            continue;
        }
        props.set(&p.name, RegValue::Data(p.value.clone()));
    }
    let name = n.prop("name").map(cstr).filter(|name| !name.is_empty()).unwrap_or_else(|| "device-tree".into());
    match name.as_str() {
        "sep" => props.set("sepfw-loaded", RegValue::Data(le_u32(1))),
        // Report an H10 SoC generation in IODeviceTree:/arm-io so MobileGestalt marks
        // buffer-compression unsupported and QuartzCore composites into 8-bit BGRA instead of
        // 2-plane 10-bit 'b3a8'.
        "arm-io" => props.set("soc-generation", RegValue::Data(b"H10\0".to_vec())),
        "chosen" => props.set("display-scale", RegValue::Data(le_u32(2))),
        _ => {}
    }
    let node_id = id.take();
    let mut children = Vec::new();
    for c in &n.children {
        let child_name = c.prop("name").map(cstr).unwrap_or_default();
        if REMOVED.contains(&child_name.as_str()) {
            continue;
        }
        children.push(dt_walk(c, id));
    }
    RegNode { name, class: "IOService".into(), chain: cat(BASE, &[]), planes: 2, props, id: node_id, children }
}

fn find_node_mut<'a>(n: &'a mut RegNode, name: &str) -> Option<&'a mut RegNode> {
    if n.name == name {
        return Some(n);
    }
    for c in &mut n.children {
        if let Some(found) = find_node_mut(c, name) {
            return Some(found);
        }
    }
    None
}

fn drop_nodes(n: &mut RegNode, name: &str) {
    n.children.retain(|c| c.name != name);
    for c in &mut n.children {
        drop_nodes(c, name);
    }
}

/// Build the IOKit registry for an Apple Silicon Mac firmware.
/// Display TimingElements and IOFBTransform are written with default geometry and synced at
/// boot by ikernel (`kernel/iokit.cpp:sync_display_timing`) to match `--panel` and `--refresh`.
#[allow(clippy::too_many_lines)]
pub fn build_mac_registry(dt: &DtNode) -> RegNode {
    use RegValue::{Array, Bool, Data, Dict, Num, U32};

    let mut id = Ids { next: 0x100000100 };

    let model_str = dt.prop("model").map(cstr).filter(|m| !m.is_empty()).unwrap_or_else(|| MAC_DEVICE.into());
    let compat_bytes = dt
        .prop("compatible")
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| b"J313AP\0MacBookAir10,1\0AppleARM\0".to_vec());
    let plat_name = {
        let s = cstr(&compat_bytes);
        if s.is_empty() {
            "J313AP".into()
        } else {
            s
        }
    };

    let mut tree = dt_walk(dt, &mut id);

    let mut io_resources = service(
        "IOResources",
        "IOResources",
        BASE,
        VDict(vec![kv("IOKit", Bool(true)), kv("IOBSD", Bool(true)), kv("IOConsoleUsers", Bool(true))]),
        &mut id,
    );
    let click_space = [le_u32(5), le_u32(5)].concat();
    let aks = service("AppleKeyStore", "AppleKeyStore", BASE, VDict::default(), &mut id);
    let hid_system = RegNode {
        name: "IOHIDSystem".into(),
        class: "IOHIDSystem".into(),
        chain: cat(BASE, &["IOHIDSystem"]),
        planes: 1,
        id: id.take(),
        props: VDict(vec![
            kv("IOClass", v_str("IOHIDSystem")),
            kv("IOProviderClass", v_str("IOResources")),
            kv("IOUserClientClass", v_str("IOHIDParamUserClient")),
            kv("HIDIdleTime", Num(0)),
            kv("HIDClickTime", Num(500_000_000)),
            kv("HIDKeyRepeat", Num(83_333_333)),
            kv("HIDInitialKeyRepeat", Num(500_000_000)),
            kv("HIDClickSpace", Data(click_space.clone())),
            kv(
                "HIDParameters",
                Dict(VDict(vec![
                    kv("HIDClickTime", Num(500_000_000)),
                    kv("HIDKeyRepeat", Num(83_333_333)),
                    kv("HIDInitialKeyRepeat", Num(500_000_000)),
                    kv("HIDPointerAcceleration", Num(0x10000)),
                    kv("HIDScrollAcceleration", Num(0x10000)),
                    kv("HIDTrackpadAcceleration", Num(0x10000)),
                    kv("HIDClickSpace", Data(click_space)),
                ])),
            ),
        ]),
        children: Vec::new(),
    };
    io_resources.children = vec![aks, hid_system];

    let mut services = vec![
        service("AppleMobileFileIntegrity", "AppleMobileFileIntegrity", BASE, VDict::default(), &mut id),
        service(
            "IOPMrootDomain",
            "IOPMrootDomain",
            BASE,
            VDict(vec![kv("SleepSupported", Bool(false)), kv("System Capabilities", Num(0x1f))]),
            &mut id,
        ),
        service("IOSurfaceRoot", "IOSurfaceRoot", BASE, VDict::default(), &mut id),
        service("AppleSEPManager", "AppleSEPManager", BASE, VDict::default(), &mut id),
        service("IOKitDiagnostics", "IOKitDiagnostics", BASE, VDict::default(), &mut id),
        service("IOUserServer", "IOUserServer", BASE, VDict::default(), &mut id),
    ];

    // APFS storage hierarchy for macOS (System sealed + Data RW + Preboot + VM + iSC).
    const MEDIA: &[&str] = &["IOMedia", "IOStorage", "IOService", "IORegistryEntry", "OSObject"];
    const APFS_CONTENT: &str = "41504653-0000-11AA-AA11-00306543ECAC";
    let role_value = |role: &str| -> u64 {
        match role {
            "System" => 0x1,
            "User" => 0x2,
            "Recovery" => 0x4,
            "VM" => 0x8,
            "Preboot" => 0x10,
            "Installer" => 0x20,
            "Data" => 0x40,
            "Update" => 0xC0,
            "xART" => 0x100,
            "Hardware" => 0x140,
            _ => 0,
        }
    };
    let volume = |id: &mut Ids, bsd: &str, role: &str, name: &str, writable: bool, sealed: bool, snapshot: &str| {
        let minor = bsd.rsplit('s').next().and_then(|part| part.parse::<i64>().ok()).unwrap_or(0);
        let sealed_str = if sealed { "Yes" } else { "No" };
        let props = VDict(vec![
            kv("BSD Name", v_str(bsd)),
            kv("RoleValue", Num(role_value(role))),
            kv("BSD Major", Num(1)),
            kv("BSD Minor", Num((minor + 3) as u64)),
            kv("Role", reg_strs(&[role])),
            kv("FullName", v_str(name)),
            kv("UUID", v_str(mac_volume_uuid(bsd))),
            kv("Content", v_str(APFS_CONTENT)),
            kv("Writable", Bool(writable)),
            kv("Sealed", v_str(sealed_str)),
            kv("Whole", Bool(false)),
            kv("Leaf", Bool(true)),
            kv("Removable", Bool(false)),
            kv("Ejectable", Bool(false)),
            kv("Encrypted", Bool(false)),
            kv("Size", Num(64u64 << 30)),
            kv("Preferred Block Size", Num(4096)),
            kv("Open", Bool(true)),
            kv("Status", v_str("Online")),
        ]);
        let mut kids = Vec::new();
        if !snapshot.is_empty() {
            kids.push(RegNode {
                name: snapshot.into(),
                class: "AppleAPFSSnapshot".into(),
                chain: cat(MEDIA, &["AppleAPFSSnapshot"]),
                planes: 1,
                id: id.take(),
                props: VDict(vec![
                    kv("BSD Name", v_str(format!("{bsd}s1"))),
                    kv("Role", reg_strs(&[role])),
                    kv("Content", v_str(APFS_CONTENT)),
                    kv("Writable", Bool(false)),
                ]),
                children: Vec::new(),
            });
        }
        RegNode {
            name: name.into(),
            class: "AppleAPFSVolume".into(),
            chain: cat(MEDIA, &["AppleAPFSVolume"]),
            planes: 1,
            id: id.take(),
            props,
            children: kids,
        }
    };

    let container_chain: Vec<String> = ["AppleAPFSContainer", "IOStorage", "IOService", "IORegistryEntry", "OSObject"]
        .into_iter()
        .map(Into::into)
        .collect();
    let container_id = id.take();
    let container = RegNode {
        name: "AppleAPFSContainer".into(),
        class: "AppleAPFSContainer".into(),
        chain: container_chain.clone(),
        planes: 1,
        id: container_id,
        props: VDict(vec![
            kv("BSD Name", v_str("disk0s1")),
            kv("Content", v_str("EF57347C-0000-11AA-AA11-00306543ECAC")),
            kv("UUID", v_str("DAC00000-0000-4000-8000-0000000000C0")),
        ]),
        children: vec![
            volume(&mut id, "disk0s1s1", "System", "Macintosh HD", false, true, "com.apple.os.update-0000000000000000"),
            volume(&mut id, "disk0s1s2", "Data", "Data", true, false, ""),
            volume(&mut id, "disk0s1s3", "Preboot", "Preboot", true, false, ""),
            volume(&mut id, "disk0s1s4", "VM", "VM", true, false, ""),
            volume(&mut id, "disk0s1s5", "Recovery", "Recovery", true, false, ""),
            volume(&mut id, "disk0s1s6", "Update", "Update", true, false, ""),
        ],
    };

    const ISC_GUID: &str = "69646961-6700-11AA-AA11-00306543ECAC";
    let isc_container_id = id.take();
    let isc_container = RegNode {
        name: "AppleAPFSContainer".into(),
        class: "AppleAPFSContainer".into(),
        chain: container_chain,
        planes: 1,
        id: isc_container_id,
        props: VDict(vec![
            kv("BSD Name", v_str("disk0s2")),
            kv("Content", v_str("EF57347C-0000-11AA-AA11-00306543ECAC")),
            kv("UUID", v_str("DAC00000-0000-4000-8000-0000000000C1")),
        ]),
        children: vec![
            volume(&mut id, "disk0s2s1", "Preboot", "iSCPreboot", true, false, ""),
            volume(&mut id, "disk0s2s2", "xART", "xART", true, false, ""),
            volume(&mut id, "disk0s2s3", "Hardware", "Hardware", true, false, ""),
        ],
    };

    let media_chain = cat(MEDIA, &[]);
    let apfs_container_guid = APFS_CONTENT.replacen("41504653", "7C3457EF", 1);
    let physical_id = id.take();
    let container_media_id = id.take();
    let isc_media_id = id.take();
    let physical = RegNode {
        name: "APPLE SSD".into(),
        class: "IOMedia".into(),
        chain: media_chain.clone(),
        planes: 1,
        id: physical_id,
        props: VDict(vec![
            kv("BSD Name", v_str("disk0")),
            kv("Whole", Bool(true)),
            kv("Size", Num(128u64 << 30)),
            kv("BSD Major", Num(1)),
            kv("BSD Minor", Num(0)),
            kv("Preferred Block Size", Num(4096)),
            kv("Content", v_str("GUID_partition_scheme")),
        ]),
        children: vec![
            RegNode {
                name: "Container".into(),
                class: "IOMedia".into(),
                chain: media_chain.clone(),
                planes: 1,
                id: container_media_id,
                props: VDict(vec![
                    kv("BSD Name", v_str("disk0s1")),
                    kv("Content", v_str(&apfs_container_guid)),
                    kv("Content Hint", v_str(&apfs_container_guid)),
                    kv("BSD Major", Num(1)),
                    kv("BSD Minor", Num(1)),
                    kv("Preferred Block Size", Num(4096)),
                    kv("Whole", Bool(false)),
                    kv("Size", Num(128u64 << 30)),
                ]),
                children: vec![container],
            },
            RegNode {
                name: "iSCContainer".into(),
                class: "IOMedia".into(),
                chain: media_chain,
                planes: 1,
                id: isc_media_id,
                props: VDict(vec![
                    kv("BSD Name", v_str("disk0s2")),
                    kv("Content", v_str(ISC_GUID)),
                    kv("Content Hint", v_str(ISC_GUID)),
                    kv("BSD Major", Num(1)),
                    kv("BSD Minor", Num(2)),
                    kv("Preferred Block Size", Num(4096)),
                    kv("Whole", Bool(false)),
                    kv("Size", Num(512u64 << 20)),
                ]),
                children: vec![isc_container],
            },
        ],
    };
    services.push(physical);

    // HID services: desktop keyboard (0x01/0x06), trackpad pointer (0x01/0x02), consumer buttons (0x0C/0x01).
    services.push(hid_service(&mut id, "keyboard", "Apple Internal Keyboard", 0x01, 0x06, VDict::default()));
    services.push(hid_service(&mut id, "pointer", "Apple Internal Trackpad", 0x01, 0x02, VDict::default()));
    services.push(hid_service(&mut id, "buttons", "Buttons", 0x0C, 0x01, VDict::default()));

    drop_nodes(&mut tree, "wlan");
    drop_nodes(&mut tree, "baseband");
    drop_nodes(&mut tree, "dispext0");
    drop_nodes(&mut tree, "dart-dispext0");

    if let Some(disp_node) = find_node_mut(&mut tree, "disp0") {
        disp_node.children.push(RegNode {
            name: "disp0".into(),
            class: "IOMobileFramebufferShim".into(),
            chain: cat(
                BASE,
                &["IOMobileFramebufferShim", "AppleCLCD2", "AppleCLCD", "IOMobileFramebufferAP", "IOMobileFramebuffer"],
            ),
            planes: 1,
            id: id.take(),
            props: VDict(vec![
                kv("IOClass", v_str("IOMobileFramebufferShim")),
                kv("IOProviderClass", v_str("AppleARMIODevice")),
                kv("IOUserClientClass", v_str("IOMobileFramebufferUserClient")),
                kv("IOMFBDisplayExternal", Bool(false)),
                kv("IOMFBSupportsRotation", Bool(true)),
                kv(
                    "IOMFBNumLayers",
                    Dict(VDict(vec![kv("MaxNumLayers", U32(1)), kv("FullFrameRequired", Bool(true))])),
                ),
                kv("IOFBTransform", U32(0)),
                kv("IOMFBUUID", v_str("00000000-0000-0000-0000-000000000001")),
                kv("DisplayContainerID", v_str("00000000-0000-0000-0000-000000000001")),
                kv("IOMFBDisplayRefresh", U32(60)),
                kv(
                    "Transport",
                    Dict(VDict(vec![kv("Downstream", v_str("DisplayPort")), kv("Upstream", v_str("DisplayPort"))])),
                ),
                kv(
                    "DisplayAttributes",
                    Dict(VDict(vec![
                        kv(
                            "ProductAttributes",
                            Dict(VDict(vec![
                                kv("ManufacturerID", v_str("APP")),
                                kv("LegacyManufacturerID", U32(0x0610)),
                                kv("ProductID", U32(0xA050)),
                                kv("ProductName", v_str("Color LCD")),
                                kv("SerialNumber", U32(0)),
                                kv("YearOfManufacture", U32(2025)),
                                kv("WeekOfManufacture", U32(1)),
                                kv("MaxHorizontalImageSize", U32(13)),
                                kv("MaxVerticalImageSize", U32(6)),
                            ])),
                        ),
                        kv("DefaultColorSpaceIsSRGB", Bool(true)),
                        kv(
                            "Chromaticity",
                            Dict(VDict(vec![
                                kv("Red", Dict(VDict(vec![kv("X", U32(41943)), kv("Y", U32(21627))]))),
                                kv("Green", Dict(VDict(vec![kv("X", U32(19661)), kv("Y", U32(39322))]))),
                                kv("Blue", Dict(VDict(vec![kv("X", U32(9830)), kv("Y", U32(3932))]))),
                            ])),
                        ),
                        kv("DefaultWhitePoint", Dict(VDict(vec![kv("X", U32(20493)), kv("Y", U32(21561))]))),
                    ])),
                ),
                kv(
                    "ColorElements",
                    Array(vec![Dict(VDict(vec![
                        kv("ID", U32(1)),
                        kv("PixelEncoding", U32(0)),
                        kv("Depth", U32(8)),
                        kv("Colorimetry", U32(1)),
                        kv("EOTF", U32(0)),
                        kv("DynamicRange", U32(0)),
                        kv("Range", U32(0)),
                        kv("Score", U32(1)),
                    ]))]),
                ),
                kv(
                    "TimingElements",
                    Array(vec![Dict(VDict(vec![
                        kv("ID", U32(1)),
                        kv("IsPreferred", Bool(true)),
                        kv("IsVirtual", Bool(false)),
                        kv("Score", U32(1)),
                        kv(
                            "HorizontalAttributes",
                            Dict(VDict(vec![
                                kv("Active", U32(2340)),
                                kv("Total", U32(2420)),
                                kv("PreciseSyncRate", U32(60 << 16)),
                                kv("SyncRate", U32(60 << 16)),
                            ])),
                        ),
                        kv(
                            "VerticalAttributes",
                            Dict(VDict(vec![
                                kv("Active", U32(1080)),
                                kv("Total", U32(1140)),
                                kv("PreciseSyncRate", U32(60 << 16)),
                                kv("SyncRate", U32(60 << 16)),
                            ])),
                        ),
                        kv("ColorModes", Array(vec![U32(1)])),
                    ]))]),
                ),
            ]),
            children: Vec::new(),
        });
    }

    let platform = RegNode {
        name: plat_name,
        class: "AppleARMPE".into(),
        chain: ["AppleARMPE", "IOPlatformExpertDevice", "IOPlatformExpert", "IOService", "IORegistryEntry", "OSObject"]
            .into_iter()
            .map(Into::into)
            .collect(),
        planes: 1,
        id: id.take(),
        props: VDict(vec![
            kv("IOPlatformSerialNumber", v_str("C02MAC00IDRD")),
            kv("IOPlatformUUID", v_str("6B0E3C9A-DAC0-4F2A-9C11-DAC000000001")),
            kv("model", Data(format!("{model_str}\0").into_bytes())),
            kv("compatible", Data(compat_bytes)),
            kv("IOPolledInterface", v_str("")),
        ]),
        children: services,
    };

    RegNode {
        name: "Root".into(),
        class: "IORegistryEntry".into(),
        chain: ["IORegistryEntry", "OSObject"].into_iter().map(Into::into).collect(),
        planes: 3,
        id: 0x100000100 - 1,
        props: VDict(vec![
            kv("IOKitBuildVersion", v_str("Darwin Kernel Version 27.2.0")),
            kv("OSKernelCPUType", U32(0x0100000C)),
            kv("OSKernelCPUSubtype", U32(2)),
            kv(
                "IORegistryPlanes",
                Dict(VDict(vec![kv("IOService", v_str("IOService")), kv("IODeviceTree", v_str("IODeviceTree"))])),
            ),
        ]),
        children: vec![io_resources, platform, tree],
    }
}

fn pbkdf2_sha512(password: &[u8], salt: &[u8], iter: usize, key_len: usize) -> Vec<u8> {
    const H_LEN: usize = 64;
    let blocks = key_len.div_ceil(H_LEN);
    let mut out = Vec::with_capacity(blocks * H_LEN);
    let initial = Hmac::<Sha512>::new_from_slice(password).expect("HMAC accepts any key length");
    for block in 1..=blocks {
        let mut mac = initial.clone();
        mac.update(salt);
        mac.update(&(block as u32).to_be_bytes());
        let mut u = mac.finalize().into_bytes();
        let mut t = u;
        for _ in 1..iter {
            let mut mac = initial.clone();
            mac.update(&u);
            u = mac.finalize().into_bytes();
            for (byte, u_byte) in t.iter_mut().zip(u) {
                *byte ^= u_byte;
            }
        }
        out.extend_from_slice(&t);
    }
    out.truncate(key_len);
    out
}

fn copy_tree_if_missing(src: &Path, dst: &Path) -> Result<()> {
    let info = fs::symlink_metadata(src).map_err(path_err("lstat", src))?;
    if info.is_dir() {
        let mode = (info.permissions().mode() & 0o777) | 0o700;
        mkdir_all(dst, mode)?;
        chmod(dst, mode)?;
        let mut entries = fs::read_dir(src)
            .map_err(path_err("open", src))?
            .collect::<io::Result<Vec<_>>>()
            .map_err(path_err("readdirent", src))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            copy_tree_if_missing(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else if !lexists(dst) {
        let parent = dst.parent().unwrap_or_else(|| Path::new("."));
        if info.is_symlink() {
            let target = fs::read_link(src).map_err(path_err("readlink", src))?;
            let _ = mkdir_all(parent, 0o755);
            symlink(target, dst)?;
        } else {
            mkdir_all(parent, 0o755)?;
            copy_file(src, dst)?;
        }
    }
    Ok(())
}

fn write_plist_if_missing(path: &Path, value: &Value) -> Result<()> {
    if exists(path) {
        return Ok(());
    }
    write_plist(path, value)
}

// Aspect-fill the wallpaper once during image preparation.
fn prescale_wallpaper(src: &Path, dst: &Path, tw: u32, th: u32) -> Result<()> {
    let file = File::open(src).map_err(path_err("open", src))?;
    let image =
        ImageReader::with_format(BufReader::new(file), ImageFormat::Jpeg).decode().map_err(|err| errorf!("{err}"))?;
    let input = image.into_rgb8();
    let (sw, sh) = input.dimensions();
    if sw == 0 || sh == 0 {
        return Err(errorf!("empty wallpaper"));
    }
    let scale = (f64::from(tw) / f64::from(sw)).max(f64::from(th) / f64::from(sh));
    let crop_w = f64::from(tw) / scale;
    let crop_h = f64::from(th) / scale;
    let ox = (f64::from(sw) - crop_w) / 2.0;
    let oy = (f64::from(sh) - crop_h) / 2.0;
    let mut output = RgbImage::new(tw, th);
    for y in 0..th {
        let sy = oy + (f64::from(y) + 0.5) / scale - 0.5;
        let y0_raw = sy.floor() as i64;
        let fy = sy - y0_raw as f64;
        let y0 = y0_raw.clamp(0, i64::from(sh) - 1) as u32;
        let y1 = (y0_raw + 1).clamp(0, i64::from(sh) - 1) as u32;
        for x in 0..tw {
            let sx = ox + (f64::from(x) + 0.5) / scale - 0.5;
            let x0_raw = sx.floor() as i64;
            let fx = sx - x0_raw as f64;
            let x0 = x0_raw.clamp(0, i64::from(sw) - 1) as u32;
            let x1 = (x0_raw + 1).clamp(0, i64::from(sw) - 1) as u32;
            let p00 = input.get_pixel(x0, y0);
            let p10 = input.get_pixel(x1, y0);
            let p01 = input.get_pixel(x0, y1);
            let p11 = input.get_pixel(x1, y1);
            let pixel = output.get_pixel_mut(x, y);
            for channel in 0..3 {
                let top = f64::from(p00[channel]) * (1.0 - fx) + f64::from(p10[channel]) * fx;
                let bot = f64::from(p01[channel]) * (1.0 - fx) + f64::from(p11[channel]) * fx;
                let v = (top * (1.0 - fy) + bot * fy).clamp(0.0, 255.0);
                pixel[channel] = (v + 0.5) as u8;
            }
        }
    }
    let mut file = BufWriter::new(File::create(dst).map_err(path_err("open", dst))?);
    JpegEncoder::new_with_quality(&mut file, 90).encode_image(&output).map_err(|err| errorf!("{err}"))?;
    file.flush().map_err(path_err("write", dst))
}

const MAC_DESKTOP_INIT_RUBY: &str = r###"#!/usr/bin/ruby
# SPDX-License-Identifier: GPL-3.0-or-later

require "fiddle"
$stdout.sync = true
$stderr.sync = true

cg = Fiddle.dlopen("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
sl = Fiddle.dlopen("/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight")
main_id_fn = Fiddle::Function.new(cg["CGMainDisplayID"], [], Fiddle::TYPE_INT)
rot_fn = Fiddle::Function.new(sl["SLSSetDisplayRotation"], [Fiddle::TYPE_INT, Fiddle::TYPE_INT], Fiddle::TYPE_INT)
w_fn = Fiddle::Function.new(cg["CGDisplayPixelsWide"], [Fiddle::TYPE_INT], Fiddle::TYPE_SIZE_T)
h_fn = Fiddle::Function.new(cg["CGDisplayPixelsHigh"], [Fiddle::TYPE_INT], Fiddle::TYPE_SIZE_T)

# Rotate to 270 deg CCW landscape only when the panel is portrait (no-op on native landscape panels).
15.times do
  did = main_id_fn.call
  if did != 0
    break if w_fn.call(did) > h_fn.call(did)
    r = rot_fn.call(did, 270)
    break if r == 0
  end
  sleep 0.5
end

# Host Desktop backdrop in the Aqua user session.
if File.exist?("/tmp/idroid-backdrop.pid")
  old = File.read("/tmp/idroid-backdrop.pid").to_i
  exit 0 if old > 1 && old != Process.pid && (Process.kill(0, old) rescue false)
end
File.write("/tmp/idroid-backdrop.pid", Process.pid.to_s) rescue nil

objc = Fiddle.dlopen("/usr/lib/libobjc.A.dylib")
Fiddle.dlopen("/System/Library/Frameworks/Foundation.framework/Foundation")
Fiddle.dlopen("/System/Library/Frameworks/AppKit.framework/AppKit")

get_cls = Fiddle::Function.new(objc["objc_getClass"], [Fiddle::TYPE_VOIDP], Fiddle::TYPE_VOIDP)
sel_reg = Fiddle::Function.new(objc["sel_registerName"], [Fiddle::TYPE_VOIDP], Fiddle::TYPE_VOIDP)
msg0 = Fiddle::Function.new(objc["objc_msgSend"], [Fiddle::TYPE_VOIDP, Fiddle::TYPE_VOIDP], Fiddle::TYPE_VOIDP)
msg1 = Fiddle::Function.new(objc["objc_msgSend"], [Fiddle::TYPE_VOIDP, Fiddle::TYPE_VOIDP, Fiddle::TYPE_VOIDP], Fiddle::TYPE_VOIDP)
msg1_i = Fiddle::Function.new(objc["objc_msgSend"], [Fiddle::TYPE_VOIDP, Fiddle::TYPE_VOIDP, Fiddle::TYPE_LONG], Fiddle::TYPE_VOIDP)
msg_rect_init = Fiddle::Function.new(
  objc["objc_msgSend"],
  [Fiddle::TYPE_VOIDP, Fiddle::TYPE_VOIDP,
   Fiddle::TYPE_DOUBLE, Fiddle::TYPE_DOUBLE, Fiddle::TYPE_DOUBLE, Fiddle::TYPE_DOUBLE,
   Fiddle::TYPE_LONG, Fiddle::TYPE_LONG, Fiddle::TYPE_CHAR],
  Fiddle::TYPE_VOIDP
)
msg_rect_only = Fiddle::Function.new(
  objc["objc_msgSend"],
  [Fiddle::TYPE_VOIDP, Fiddle::TYPE_VOIDP,
   Fiddle::TYPE_DOUBLE, Fiddle::TYPE_DOUBLE, Fiddle::TYPE_DOUBLE, Fiddle::TYPE_DOUBLE],
  Fiddle::TYPE_VOIDP
)

nsstr = ->(s) { msg1.call(get_cls.call("NSString"), sel_reg.call("stringWithUTF8String:"), s) }
app = msg0.call(get_cls.call("NSApplication"), sel_reg.call("sharedApplication"))
msg1_i.call(app, sel_reg.call("setActivationPolicy:"), 2)

did = main_id_fn.call
pw = w_fn.call(did).to_f
ph = h_fn.call(did).to_f
pw = 1170.0 if pw < 100.0
ph = 540.0 if ph < 100.0

win = msg_rect_init.call(
  msg0.call(get_cls.call("NSWindow"), sel_reg.call("alloc")),
  sel_reg.call("initWithContentRect:styleMask:backing:defer:"),
  0.0, 0.0, pw, ph, 0, 2, 0
)
msg1_i.call(win, sel_reg.call("setLevel:"), -2147483610)
msg1_i.call(win, sel_reg.call("setIgnoresMouseEvents:"), 1)
msg1_i.call(win, sel_reg.call("setCollectionBehavior:"), 81)
msg1_i.call(win, sel_reg.call("setHasShadow:"), 0)

img_path = File.exist?("/Library/Application Support/iDroid/wallpaper.jpg") ? "/Library/Application Support/iDroid/wallpaper.jpg" : "/System/Library/Wallpapers/.default/DefaultAerial.jpg"
img = msg1.call(
  msg0.call(get_cls.call("NSImage"), sel_reg.call("alloc")),
  sel_reg.call("initWithContentsOfFile:"),
  nsstr.call(img_path)
)
# Aspect-fill any display aspect ratio (phones and tablets alike).
src_w = img_path.end_with?("wallpaper.jpg") ? 2340.0 : 16.0
src_h = img_path.end_with?("wallpaper.jpg") ? 1080.0 : 9.0
sc = [pw / src_w, ph / src_h].max
iw = src_w * sc
ih = src_h * sc
ix = (pw - iw) / 2.0
iy = (ph - ih) / 2.0

root_v = msg_rect_only.call(
  msg0.call(get_cls.call("NSView"), sel_reg.call("alloc")),
  sel_reg.call("initWithFrame:"),
  0.0, 0.0, pw, ph
)
iv = msg_rect_only.call(
  msg0.call(get_cls.call("NSImageView"), sel_reg.call("alloc")),
  sel_reg.call("initWithFrame:"),
  ix, iy, iw, ih
)
msg1_i.call(iv, sel_reg.call("setImageScaling:"), 1)
msg1.call(iv, sel_reg.call("setImage:"), img)
msg1.call(root_v, sel_reg.call("addSubview:"), iv)
msg1.call(win, sel_reg.call("setContentView:"), root_v)
msg1.call(win, sel_reg.call("orderFrontRegardless"), nil)
msg0.call(app, sel_reg.call("run"))
"###;

const MAC_CORE_DAEMONS: &[&str] = &[
    "com.apple.logd",
    "com.apple.notifyd",
    "com.apple.cfprefsd.xpc.daemon",
    "com.apple.distnoted.xpc.daemon",
    "com.apple.opendirectoryd",
    "com.apple.syslogd",
    "com.apple.configd",
    "com.apple.diskarbitrationd",
    "com.apple.securityd",
    "com.apple.trustd",
    "com.apple.runningboardd",
    "com.apple.usermanagerd",
    "com.apple.WindowServer",
    "com.apple.hidd",
    "com.apple.logind",
    "com.apple.loginwindow",
    "com.apple.audio.coreaudiod",
    "com.apple.UserEventAgent-System",
    "com.apple.lsd",
    "com.apple.iconservices.iconservicesagent",
    "com.apple.iconservices.iconservicesd",
];

const MAC_DISABLED_DAEMONS: &[&str] = &[
    "com.apple.DumpPanic",
    "com.apple.DumpPanicRecoveryOS",
    "com.apple.watchdogd",
    "com.apple.fairplayd",
    "com.apple.AppleQEMUGuestAgent",
    "com.apple.analyticsd",
    "com.apple.osanalytics.osanalyticshelper",
    "com.apple.systemstats.daily",
    "com.apple.systemstats.analysis",
    "com.apple.softwareupdated",
    "com.apple.mobileassetd",
    "com.apple.wifid",
    "com.apple.wifiFirmwareLoader",
    "com.apple.bluetoothd",
    "com.apple.CommCenter",
    "com.apple.locationd",
    "com.apple.cloudd",
    "com.apple.apsd",
    "com.apple.backupd",
    "com.apple.homed",
    "com.apple.spotlightknowledged",
    "com.apple.mds",
    "com.apple.mds_stores",
    "com.apple.mds_spindump",
    "com.apple.scsid",
    "com.apple.IOMFB_bics_daemon",
    "com.apple.thermalmonitord",
    "com.apple.peakpowermanagerd",
    "com.apple.corebrightnessd",
    "com.apple.corerepaird",
    "com.apple.remoted",
    "com.apple.CSCSupportd",
    "com.apple.clocksyncd",
    "com.apple.powerd",
    "com.apple.AppSSODaemon",
    "com.apple.AppSSOAgent.login",
    "com.apple.timed",
    "com.apple.colorsyncd",
    "com.apple.AMPDeviceDiscoveryAgent",
    "com.apple.Siri.agent",
    "com.apple.sirittsd",
    "com.apple.SiriTTSTrainingAgent",
    "com.apple.sysextd",
    "com.apple.mdmclient.daemon",
    "com.apple.mdmclient.daemon.runatboot",
    "com.apple.systemkeychain",
    "com.apple.metadata.mds",
    "com.apple.metadata.mds.index",
    "com.apple.metadata.mds.scan",
    "com.apple.metadata.mds.spindump",
    "com.apple.postfix.master",
    "com.apple.postfix.newaliases",
    "com.apple.findmymacd",
    "com.apple.airportd",
    "com.apple.biometrickitd",
    "com.apple.fairplaydeviceidentityd",
    "com.apple.usbmuxd",
    "com.apple.AirPlayXPCHelper",
    "com.apple.GameController.gamecontrollerd",
    "com.apple.gamepolicyd",
    "com.apple.cmio.VDCAssistant",
    "com.apple.cmio.iOSScreenCaptureAssistant",
    "com.apple.cmio.registerassistantservice",
    "com.apple.cmio.uvcassistantextension",
    "com.apple.cmio.videodriverkithostextension",
    "com.apple.CryptoTokenKit.ahp",
    "com.apple.ctkd",
    "com.apple.PerfPowerServices",
    "com.apple.PerfPowerServicesExtended",
    "com.apple.powerexperienced",
    "com.apple.PowerUIAgent",
    "com.apple.symptomsd",
    "com.apple.symptomsd-diag",
    "com.apple.spindump",
    "com.apple.SubmitDiagInfo",
    "com.apple.suhelperd",
    "com.apple.dasd",
    "com.apple.coreduetd",
    "com.apple.contextstored",
    "com.apple.biomed",
    "com.apple.ospredictiond",
];

// Core user-session LaunchAgents that keep RunAtLoad/KeepAlive verbatim for LoginWindow
// and Aqua Desktop. Every other non-disabled LaunchAgent has RunAtLoad/KeepAlive/LaunchEvents
// stripped so it only spawns on demand via MachServices instead of launching ~180 idle cloud
// and AI agents at login.
const MAC_CORE_AGENTS: &[&str] = &[
    "com.apple.Dock",
    "com.apple.Dock.agent",
    "com.apple.Finder",
    "com.apple.WindowManager",
    "com.apple.WindowManager.agent",
    "com.apple.SystemUIServer",
    "com.apple.SystemUIServer.agent",
    "com.apple.controlcenter",
    "com.apple.controlcenter.PreloginSystemBannerRenderer",
    "com.apple.notificationcenterui",
    "com.apple.notificationcenterui.agent",
    "com.apple.UserEventAgent-Aqua",
    "com.apple.UserEventAgent-LoginWindow",
    "com.apple.cfprefsd.xpc.agent",
    "com.apple.distnoted.xpc.agent",
    "com.apple.pboard",
    "com.apple.fontd",
    "com.apple.fontd.useragent",
    "com.apple.iconservices.iconservicesagent",
    "com.apple.imklaunchagent",
    "com.apple.TextInputMenuAgent",
    "com.apple.TextInputSwitcher",
    "com.apple.talagent",
    "com.apple.coreservices.uiagent",
    "com.apple.coreservices.sharedfilelistd",
    "com.apple.lsd",
    "com.apple.tccd",
    "com.apple.trustd.agent",
    "com.apple.secinitd",
    "com.apple.CoreAuthentication.agent",
    "com.apple.wallpaper",
    "com.apple.wallpaper.agent",
    "dev.idroid.macos.desktop",
];

// Cloud, Siri/AI, and hardware-only agents that consume gigabytes of RAM or
// crash-loop in the guest even when poked on demand.
const MAC_DISABLED_AGENTS: &[&str] = &[
    "com.apple.Siri",
    "com.apple.Siri.agent",
    "com.apple.siriknowledged",
    "com.apple.sirittsd",
    "com.apple.SiriTTSTrainingAgent",
    "com.apple.assistantd",
    "com.apple.assistant_service",
    "com.apple.siriactionsd",
    "com.apple.intelligenceflowd",
    "com.apple.intelligencecontextd",
    "com.apple.intelligenceplatformd",
    "com.apple.intelligencetasksd",
    "com.apple.visualintelligenced",
    "com.apple.callintelligenced",
    "com.apple.GenerativeFunctions.agentstored",
    "com.apple.campo",
    "com.apple.generativeexperiencesd",
    "com.apple.SoftwareUpdateNotificationManager",
    "com.apple.softwareupdate_notify_agent",
    "com.apple.sharingd",
    "com.apple.cloudd",
    "com.apple.bird",
    "com.apple.itunescloudd",
    "com.apple.findmydevice-user-agent",
    "com.apple.findmylocateagent",
    "com.apple.icloud.findmydeviced.findmydevice-user-agent",
    "com.apple.icloud.searchpartyuseragent",
    "com.apple.searchpartyd",
    "com.apple.identityservicesd",
    "com.apple.imagent",
    "com.apple.callservicesd",
    "com.apple.telephonyutilities.callservicesd",
    "com.apple.CommCenter-osx",
    "com.apple.remindd",
    "com.apple.suggestd",
    "com.apple.AppSSOAgent",
    "com.apple.CoreLocationAgent",
    "com.apple.AirPlayUIAgent",
    "com.apple.chronod",
    "com.apple.rapportd",
    "com.apple.audioaccessoryd",
    "com.apple.routined",
    "com.apple.amsaccountsd",
    "com.apple.amsengagementd",
    "com.apple.appleaccountd",
    "com.apple.parsecd",
    "com.apple.linkd",
    "com.apple.transparencyd",
    "com.apple.ScreenTimeAgent",
    "com.apple.knowledge-agent",
    "com.apple.photoanalysisd",
    "com.apple.mediaanalysisd",
    "com.apple.photolibraryd",
    "com.apple.askpermissiond",
    "com.apple.AskPermissionUI",
    "com.apple.assistant_cdmd",
    "com.apple.siriappintentsd",
    "com.apple.siriinferenced",
    "com.apple.BiomeAgent",
    "com.apple.biomesyncd",
    "com.apple.corespotlightd",
    "com.apple.corespotlightservice",
    "com.apple.managedcorespotlightd",
    "com.apple.spotlightknowledged.importer",
    "com.apple.spotlightknowledged.updater",
    "com.apple.findmy.findmylocateagent",
    "com.apple.findmymacmessenger",
    "com.apple.ScreenTimeSettingsAgent",
    "com.apple.UsageTrackingAgent",
    "com.apple.commerce",
    "com.apple.synapse.contentlinkingd",
    "com.apple.ap.promotedcontentd",
    "com.apple.appleseed.seedusaged",
    "com.apple.appleseed.seedusaged.postinstall",
    "com.apple.StatusKitAgent",
    "com.apple.PowerUIAgent",
    "com.apple.replayd",
    "com.apple.syncdefaultsd",
    "com.apple.sociallayerd",
    "com.apple.SecureBackupDaemon",
    "com.apple.coreservices.useractivityd",
    "com.apple.coreservices.UASharedPasteboardProgressUI",
    "com.apple.dmd",
    "com.apple.ManagedSettingsAgent",
    "com.apple.cmio.ContinuityCaptureAgent",
    "com.apple.CryptoTokenKit.ahp.agent",
    "com.apple.ctkd",
    "com.apple.GameController.gamecontrolleragentd",
    "com.apple.spindump_agent",
    "com.apple.symptomsd-diag.agent",
    "com.apple.ContextStoreAgent",
    "com.apple.accessibility.axassetsd",
];

fn mac_job_program(job: &Dictionary) -> &str {
    job.get("Program")
        .and_then(Value::as_string)
        .filter(|program| !program.is_empty())
        .or_else(|| job.get("ProgramArguments")?.as_array()?.first()?.as_string())
        .unwrap_or("")
}

pub(crate) const MAC_LAUNCHD_PRUNE_VERSION: &str = "mac-2\n";

/// Prune System launchd jobs, reinstall the Aqua desktop agent when present, and write
/// the prune version stamp only once all writes succeed.
fn apply_mac_launchd_pruning(root: &Path) -> Result<()> {
    let _umask = UmaskGuard::set(0);

    prune_mac_launchd(root)?;
    if exists(root.join("Library/Application Support/iDroid/desktop-init.rb")) {
        install_mac_desktop_agent(root)?;
    }
    let stamp_path = root.join("System/Library/xpc/.launchd.pruned");
    write_file_atomic(&stamp_path, MAC_LAUNCHD_PRUNE_VERSION.as_bytes())?;
    chmod(&stamp_path, 0o444)
}

/// Re-run macOS launchd pruning on an existing root when the offline pruning rules change,
/// without re-scanning the dyld shared cache.
pub fn refresh_mac_launchd(root: &Path) -> Result<()> {
    let cache_path = root.join("System/Library/xpc/launchd.plist");
    match stat(&cache_path) {
        Ok(_) => {}
        Err(err) if err.is_not_exist() => return Ok(()),
        Err(err) => return Err(err),
    }
    let stamp_path = root.join("System/Library/xpc/.launchd.pruned");
    if read_file(&stamp_path).is_ok_and(|b| b == MAC_LAUNCHD_PRUNE_VERSION.as_bytes()) {
        return Ok(());
    }
    apply_mac_launchd_pruning(root)
}

/// Trim hardware and cloud jobs from the offline cache and job directories.
pub fn prune_mac_launchd(root: &Path) -> Result<()> {
    let cache_path = root.join("System/Library/xpc/launchd.plist");
    let orig_path = cache_path.with_extension("plist.orig");
    if stat(&orig_path).is_err_and(|err| err.is_not_exist()) {
        write_file(&orig_path, &read_file(&cache_path)?, 0o644)?;
    }
    let mut doc = unmarshal(&read_file(&orig_path)?)?;
    let doc_dict = doc.as_dictionary_mut().ok_or_else(|| errorf!("plist: expected dictionary"))?;
    if let Some(jobs) = doc_dict.get_mut("LaunchDaemons").and_then(Value::as_dictionary_mut) {
        jobs.retain(|key, raw_job| {
            let Some(job) = raw_job.as_dictionary_mut() else { return true };
            let label = job.get("Label").and_then(Value::as_string).unwrap_or("").to_owned();
            let base = Path::new(key).file_name().and_then(|s| s.to_str()).unwrap_or("");
            let base_label = base.strip_suffix(".plist").unwrap_or(base);
            let is_agent = key.starts_with("/System/Library/LaunchAgents/");
            // Preserve the firmware's activation daemon definition verbatim.
            if label == "com.apple.mobileactivationd" {
                return true;
            }
            let program = mac_job_program(job);
            if is_agent {
                if MAC_DISABLED_AGENTS.contains(&label.as_str()) || MAC_DISABLED_AGENTS.contains(&base_label) {
                    return false;
                }
            } else if MAC_DISABLED_DAEMONS.contains(&label.as_str()) {
                return false;
            }
            if !program.is_empty() && !exists(root.join(program.trim_start_matches('/'))) {
                return false;
            }
            if label == "com.apple.WindowServer" {
                if !job.get("EnvironmentVariables").is_some_and(|v| matches!(v, Value::Dictionary(_))) {
                    job.insert("EnvironmentVariables".into(), dict([]));
                }
                if let Some(env) = job.get_mut("EnvironmentVariables").and_then(Value::as_dictionary_mut) {
                    env.insert("CA_DISABLE_SCL_CURSOR".into(), s("1"));
                }
            }
            if is_agent {
                if MAC_CORE_AGENTS.contains(&label.as_str()) || MAC_CORE_AGENTS.contains(&base_label) {
                    return true;
                }
                for k in ["RunAtLoad", "KeepAlive", "LaunchEvents", "StartInterval", "StartCalendarInterval"] {
                    job.remove(k);
                }
                return true;
            }
            if MAC_CORE_DAEMONS.contains(&label.as_str()) {
                if label == "com.apple.syslogd" {
                    if !job.get("LaunchEvents").is_some_and(|v| matches!(v, Value::Dictionary(_))) {
                        job.insert("LaunchEvents".into(), dict([]));
                    }
                    if let Some(events) = job.get_mut("LaunchEvents").and_then(Value::as_dictionary_mut) {
                        if !events.contains_key("com.apple.notifyd.matching") {
                            events.insert(
                                "com.apple.notifyd.matching".into(),
                                dict([(
                                    "dev.idroid.notifyd.keep",
                                    dict([("Notification", s("dev.idroid.notifyd.keep"))]),
                                )]),
                            );
                        }
                    }
                }
            } else {
                for key in ["RunAtLoad", "KeepAlive", "LaunchEvents"] {
                    job.remove(key);
                }
            }
            true
        });
        // Register the Aqua desktop backdrop helper in launchd.plist with KeepAlive=true (same as
        // UserEventAgent-Aqua) so launchd starts it immediately at Aqua session bootstrap instead
        // of deferring it behind loginwindow's 60-second RunAtLoad / Login Items barrier.
        if exists(root.join("Library/Application Support/iDroid/desktop-init.rb")) {
            jobs.insert("/System/Library/LaunchAgents/dev.idroid.macos.desktop.plist".into(), mac_desktop_agent_spec());
        }
    }
    write_file_atomic(&cache_path, &marshal_binary(&doc)?)?;
    let _ = chmod(&cache_path, 0o444);

    let ld_dir = root.join("System/Library/LaunchDaemons");
    let ld_orig = ld_dir.with_extension("orig");
    if stat(&ld_orig).is_err_and(|err| err.is_not_exist()) && stat(&ld_dir).is_ok_and(|info| info.is_dir()) {
        rename(&ld_dir, &ld_orig)?;
    }
    remove_all(&ld_dir)?;
    mkdir_all(&ld_dir, 0o755)?;
    if let Some(jobs) = doc.as_dictionary().and_then(|doc| doc.get("LaunchDaemons")).and_then(Value::as_dictionary) {
        for (key, raw_job) in jobs {
            if !key.starts_with("/System/Library/LaunchDaemons/") {
                continue;
            }
            let Some(base) = Path::new(key).file_name() else { continue };
            if base == "com.apple.mobileactivationd.plist" {
                if let Ok(orig) = read_file(ld_orig.join(base)) {
                    write_file(ld_dir.join(base), &orig, 0o444)?;
                    continue;
                }
            }
            if let Ok(bytes) = marshal_xml(raw_job) {
                write_file(ld_dir.join(base), &bytes, 0o444)?;
            }
        }
    }

    let la_dir = root.join("System/Library/LaunchAgents");
    let la_orig = la_dir.with_extension("orig");
    if stat(&la_orig).is_err_and(|err| err.is_not_exist()) && stat(&la_dir).is_ok_and(|info| info.is_dir()) {
        // Re-absorb any plists moved to LaunchAgents.disabled by an earlier build.
        let la_dis = la_dir.with_extension("disabled");
        if let Ok(dis_entries) = fs::read_dir(&la_dis) {
            for e in dis_entries.flatten() {
                let _ = rename(la_dis.join(e.file_name()), la_dir.join(e.file_name()));
            }
            let _ = remove_all(&la_dis);
        }
        rename(&la_dir, &la_orig)?;
    }
    if let Ok(orig_entries) = fs::read_dir(&la_orig) {
        remove_all(&la_dir)?;
        mkdir_all(&la_dir, 0o755)?;
        for e in orig_entries.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name_os = e.file_name();
            let Some(name) = name_os.to_str() else { continue };
            let Some(base_label) = name.strip_suffix(".plist") else { continue };
            let src_path = la_orig.join(name);
            let Ok(raw_agent) = read_file(&src_path) else { continue };
            if MAC_DISABLED_DAEMONS.contains(&base_label) || MAC_DISABLED_AGENTS.contains(&base_label) {
                continue;
            }
            let Ok(mut val) = unmarshal(&raw_agent) else { continue };
            let Some(job) = val.as_dictionary_mut() else { continue };
            let label = job.get("Label").and_then(Value::as_string).unwrap_or("").to_owned();
            if MAC_DISABLED_DAEMONS.contains(&label.as_str()) || MAC_DISABLED_AGENTS.contains(&label.as_str()) {
                continue;
            }
            let prog = mac_job_program(job);
            if !prog.is_empty() && !exists(root.join(prog.trim_start_matches('/'))) {
                continue;
            }
            let dst_path = la_dir.join(name);
            if MAC_CORE_AGENTS.contains(&label.as_str()) || MAC_CORE_AGENTS.contains(&base_label) {
                write_file(&dst_path, &raw_agent, 0o444)?;
                continue;
            }
            for k in ["RunAtLoad", "KeepAlive", "LaunchEvents", "StartInterval", "StartCalendarInterval"] {
                job.remove(k);
            }
            let Ok(out_agent) = marshal_xml(&val) else { continue };
            write_file(&dst_path, &out_agent, 0o444)?;
        }
    }
    Ok(())
}

fn mac_desktop_agent_spec() -> Value {
    dict([
        ("Label", s("dev.idroid.macos.desktop")),
        ("LimitLoadToSessionType", s("Aqua")),
        ("ProcessType", s("Interactive")),
        ("ProgramArguments", strs(&["/usr/bin/ruby", "/Library/Application Support/iDroid/desktop-init.rb"])),
        ("KeepAlive", b(true)),
        ("StandardOutPath", s("/dev/null")),
        ("StandardErrorPath", s("/dev/null")),
    ])
}

fn install_mac_desktop_agent(root: &Path) -> Result<()> {
    let _ = remove(root.join("Library/LaunchAgents/dev.idroid.macos.desktop.plist"));
    let sys_agent_path = root.join("System/Library/LaunchAgents/dev.idroid.macos.desktop.plist");
    if let Some(parent) = sys_agent_path.parent() {
        mkdir_all(parent, 0o755)?;
    }
    let bytes = marshal_xml(&mac_desktop_agent_spec())?;
    write_file_atomic(&sys_agent_path, &bytes)?;
    chmod(&sys_agent_path, 0o444)
}

/// Set software cursor + 8-bit BGRA framebuffer keys without discarding unrelated preferences
/// already present in each dictionary.
pub(crate) fn ensure_mac_framebuffer_prefs(root: &Path) -> Result<()> {
    for p in [
        "Library/Preferences/.GlobalPreferences.plist",
        "private/var/empty/Library/Preferences/.GlobalPreferences.plist",
        "Library/Preferences/com.apple.windowserver.plist",
    ] {
        let dst = root.join(p);
        if let Some(parent) = dst.parent() {
            mkdir_all(parent, 0o755)?;
        }
        let mut d = Dictionary::new();
        match read_file(&dst) {
            Ok(raw) => {
                let existing = unmarshal(&raw).map_err(|err| err.wrap(format!("decode {p}")))?;
                let existing_dict =
                    existing.into_dictionary().ok_or_else(|| errorf!("decode {p}: expected dictionary"))?;
                d = existing_dict;
            }
            Err(err) if err.is_not_exist() => {}
            Err(err) => return Err(err.wrap(format!("read {p}"))),
        }
        d.insert("CAUseSWCursor".into(), b(true));
        d.insert("CAEnableDeepFramebuffer".into(), b(false));
        d.insert("CADeviceUseCIF10".into(), b(false));
        let bytes = marshal_binary(&Value::Dictionary(d))?;
        write_file_atomic(&dst, &bytes)?;
        let _ = chmod(&dst, 0o644);
    }
    Ok(())
}

/// Make regular System files read-only while keeping the Data tree writable.
pub fn seal_mac_system_files(root: &Path) -> Result<()> {
    fn seal(path: &Path, data: &Path) {
        if path == data {
            return;
        }
        let Ok(info) = fs::symlink_metadata(path) else { return };
        if info.is_dir() {
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    seal(&entry.path(), data);
                }
            }
        } else if info.is_file() {
            let mode = info.permissions().mode() & 0o777;
            if mode & 0o222 != 0 {
                let _ = chmod(path, mode & !0o222);
            }
        }
    }

    let data = root.join("System/Volumes/Data");
    for top in ["System", "usr", "bin", "sbin"] {
        seal(&root.join(top), &data);
    }
    Ok(())
}

/// Initialize the extracted macOS Data layout and local Aqua account.
#[allow(clippy::too_many_lines)]
pub fn prepare_macos_data(root: &Path) -> Result<()> {
    // Android app processes inherit umask 0077 from Zygote; clear it while creating guest
    // directories and files so non-root macOS daemons and user "darwin" can traverse them.
    let _umask = UmaskGuard::set(0);

    let tmpl = root.join("System/Library/Templates/Data");
    for sub in ["private", "Library", "Users"] {
        let src = tmpl.join(sub);
        if stat(&src).is_ok_and(|info| info.is_dir()) {
            copy_tree_if_missing(&src, &root.join(sub)).map_err(|err| err.wrap(format!("seed template {sub}")))?;
        }
    }

    for dir in [
        ".resolve",
        "System/Volumes/Data",
        "System/Volumes/Preboot/Cryptexes/OS",
        "System/Volumes/VM",
        "System/Library/Caches/idroid",
        "System/Library/LaunchAgents",
        "private/tmp",
        "private/var/tmp",
        "private/var/run",
        "private/var/log",
        "private/var/folders",
        "private/var/db/timezone",
        "private/var/db/com.apple.xpc.launchd",
        "private/var/db/dslocal/nodes/Default/users",
        "private/var/root/Library/Preferences",
        "private/var/root/Library/Caches",
        "private/var/empty/Library/Preferences",
        "Users/darwin/Desktop",
        "Users/darwin/Documents",
        "Users/darwin/Downloads",
        "Users/darwin/Library/Preferences",
        "Users/darwin/Library/Caches",
        "Users/Shared",
        "Library/Keychains",
        "Library/LaunchAgents",
        "Library/LaunchDaemons",
        "Library/Preferences/FeatureFlags/Domain",
        "Library/Application Support/iDroid",
        "Volumes",
    ] {
        mkdir_all(root.join(dir), 0o755)?;
    }
    // launchd refuses plists whose parent hierarchy is group- or world-writable when SIP is engaged.
    for dir in [
        "",
        ".resolve",
        "System",
        "System/Library",
        "System/Library/xpc",
        "Library",
        "private",
        "private/var",
        "private/var/db",
        "Users",
    ] {
        let _ = chmod(root.join(dir), 0o755);
    }
    for dir in ["private/tmp", "private/var/tmp"] {
        let _ = chmod(root.join(dir), 0o1777);
    }
    // APFS Data-volume resolver symlink checked by SetupAssistantFramework when probing
    // /.resolve/33/private/var/db/.AppleSetupDone; without it loginwindow loops SetupAssistant.
    let resolve33 = root.join(".resolve/33");
    let _ = remove(&resolve33);
    symlink("..", &resolve33)?;
    let setup_done = root.join("private/var/db/.AppleSetupDone");
    write_file(&setup_done, b"", 0o644)?;
    let _ = chmod(&setup_done, 0o644);
    let tz_dir = root.join("private/var/db/timezone");
    let tz_zoneinfo = tz_dir.join("zoneinfo");
    let _ = remove(&tz_zoneinfo);
    let _ = symlink("/usr/share/zoneinfo.default", &tz_zoneinfo);
    let tz = tz_dir.join("localtime");
    let _ = remove(&tz);
    let _ = symlink("/usr/share/zoneinfo/UTC", tz);

    for name in ["Users", "Applications", "Library", "private", "opt"] {
        let dst = root.join("System/Volumes/Data").join(name);
        if fs::symlink_metadata(&dst).is_err_and(|err| err.kind() == io::ErrorKind::NotFound) {
            symlink(format!("/{name}"), dst)?;
        }
    }

    let passwd_path = root.join("private/etc/passwd");
    let mut passwd_bytes = read_file(&passwd_path).unwrap_or_default();
    if !passwd_bytes.split(|byte| *byte == b'\n').any(|line| line.starts_with(b"darwin:")) {
        if !passwd_bytes.is_empty() && !passwd_bytes.ends_with(b"\n") {
            passwd_bytes.push(b'\n');
        }
        passwd_bytes.extend_from_slice(b"darwin:*:501:20:Darwin:/Users/darwin:/bin/zsh\n");
        write_file(passwd_path, &passwd_bytes, 0o644)?;
    }

    let sys_keychain = root.join("Library/Keychains/System.keychain");
    if stat(&sys_keychain).is_err_and(|err| err.is_not_exist()) {
        let root_certs = root.join("System/Library/Keychains/SystemRootCertificates.keychain");
        if exists(&root_certs) {
            let _ = copy_file(root_certs, &sys_keychain);
            let _ = chmod(&sys_keychain, 0o644);
        }
    }

    let salt = Sha256::digest(b"idroid-macos-darwin-501");
    const ITERATIONS: usize = 40000;
    let entropy = pbkdf2_sha512(b"darwin", &salt, ITERATIONS, 128);
    let shadow_bytes = marshal_binary(&dict([(
        "SALTED-SHA512-PBKDF2",
        dict([
            ("entropy", Value::Data(entropy)),
            ("iterations", int(ITERATIONS as i64)),
            ("salt", Value::Data(salt.to_vec())),
        ]),
    )]))?;
    let account_policy = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
        "<plist version=\"1.0\">\n<dict>\n",
        "\t<key>failedLoginCount</key>\n\t<integer>0</integer>\n",
        "\t<key>failedLoginTimestamp</key>\n\t<integer>0</integer>\n",
        "</dict>\n</plist>\n",
    );
    let user_rec = dict([
        ("name", strs(&["darwin"])),
        ("realname", strs(&["Darwin"])),
        ("uid", strs(&["501"])),
        ("gid", strs(&["20"])),
        ("home", strs(&["/Users/darwin"])),
        ("shell", strs(&["/bin/zsh"])),
        ("passwd", strs(&["********"])),
        ("generateduid", strs(&["DAC00501-0000-4000-8000-000000000501"])),
        ("record_daemon_version", strs(&["10070000"])),
        (
            "authentication_authority",
            strs(&[";ShadowHash;HASHLIST:<SALTED-SHA512-PBKDF2,SRP-RFC5054-4096-SHA512-PBKDF2>"]),
        ),
        ("ShadowHashData", Value::Array(vec![Value::Data(shadow_bytes)])),
        ("accountPolicyData", Value::Array(vec![Value::Data(account_policy.as_bytes().to_vec())])),
    ]);
    let darwin_plist = root.join("private/var/db/dslocal/nodes/Default/users/darwin.plist");
    write_plist_if_missing(&darwin_plist, &user_rec)?;
    let _ = chmod(&darwin_plist, 0o600);

    let prefs_dir = root.join("Users/darwin/Library/Preferences");
    let lw = dict([
        ("SystemVersionStampAsNumber", int(453116160)),
        ("BuildVersionStampAsNumber", int(54595680)),
        ("SystemVersionStampAsString", s("27.2.1")),
        ("BuildVersionStampAsString", s("26B131")),
        ("MiniBuddyLaunchedForBuild", s("26B131")),
    ]);
    write_plist_if_missing(&prefs_dir.join("loginwindow.plist"), &lw)?;
    write_plist_if_missing(&prefs_dir.join("com.apple.loginwindow.plist"), &lw)?;
    let sa = dict([
        ("DidSeeAccessibility", b(true)),
        ("DidSeeAppearanceSetup", b(true)),
        ("DidSeeApplePaySetup", b(true)),
        ("DidSeeCloudSetup", b(true)),
        ("DidSeeIntelligence", b(true)),
        ("DidSeePrivacy", b(true)),
        ("DidSeeScreenTime", b(true)),
        ("DidSeeSiriSetup", b(true)),
        ("DidSeeTouchIDSetup", b(true)),
        ("LastSeenBuddyBuildVersion", s("26B131")),
        ("LastSeenCloudProductVersion", s("27.2.1")),
        ("RunNonInteractive", b(true)),
    ]);
    write_plist_if_missing(&prefs_dir.join("com.apple.SetupAssistant.plist"), &sa)?;

    let dock_apps = [
        ("Terminal", "file:///System/Applications/Utilities/Terminal.app"),
        ("TextEdit", "file:///System/Applications/TextEdit.app"),
        ("Calculator", "file:///System/Applications/Calculator.app"),
        ("Activity Monitor", "file:///System/Applications/Utilities/Activity%20Monitor.app"),
        ("System Settings", "file:///System/Applications/System%20Settings.app"),
    ];
    let tiles = dock_apps.iter().enumerate().map(|(i, (label, url))| {
        dict([
            ("GUID", int(1000 + i as i64)),
            ("tile-type", s("file-tile")),
            (
                "tile-data",
                dict([
                    ("file-label", s(label)),
                    ("file-type", int(41)),
                    ("file-data", dict([("_CFURLString", s(url)), ("_CFURLStringType", int(15))])),
                ]),
            ),
        ])
    });
    let dock = dict([
        ("version", int(1)),
        ("mod-count", int(2)),
        ("loc", s("en_US:US")),
        ("region", s("US")),
        ("tilesize", int(64)),
        ("show-recents", b(false)),
        ("persistent-apps", Value::Array(tiles.collect())),
        ("persistent-others", Value::Array(Vec::new())),
    ]);
    let dock_plist = prefs_dir.join("com.apple.dock.plist");
    write_plist_if_missing(&dock_plist, &dock)?;
    let _ = chmod(&dock_plist, 0o600);

    let ff_dir = root.join("Library/Preferences/FeatureFlags/Domain");
    let disabled = || dict([("Enabled", b(false))]);
    write_xml_plist(ff_dir.join("MenuBar.plist"), &dict([("MenuBarQFA", disabled())]))?;
    write_xml_plist(
        ff_dir.join("IconServices.plist"),
        &dict([
            ("EnhancedGlass", disabled()),
            ("debug_placeholder_icons", disabled()),
            ("interior_debug_content", disabled()),
        ]),
    )?;
    write_xml_plist(ff_dir.join("NeptuneWallpaper.plist"), &dict([("one", disabled())]))?;

    // Software cursor + 8-bit BGRA framebuffer: without CAEnableDeepFramebuffer=false and
    // CADeviceUseCIF10=false, macOS WindowServer composites into 2-plane 10-bit 'b3a8',
    // which ikernel's single-plane framebuffer presenter rejects.
    ensure_mac_framebuffer_prefs(root)?;

    let icns_src = root.join("System/Library/Extensions/IOStorageFamily.kext/Contents/Resources/Internal.icns");
    if exists(&icns_src) {
        for dst in ["System/Volumes/Data/.VolumeIcon.icns", ".VolumeIcon.icns"] {
            let _ = copy_file(&icns_src, root.join(dst));
            let _ = chmod(root.join(dst), 0o644);
        }
    }

    let wp_src = root.join("System/Library/Wallpapers/.default/DefaultAerial.jpg");
    let wp_dst = root.join("Library/Application Support/iDroid/wallpaper.jpg");
    if exists(&wp_src) && prescale_wallpaper(&wp_src, &wp_dst, 2340, 1080).is_ok() {
        let _ = chmod(&wp_dst, 0o644);
    }

    let desktop_script = root.join("Library/Application Support/iDroid/desktop-init.rb");
    write_file(&desktop_script, MAC_DESKTOP_INIT_RUBY.as_bytes(), 0o755)?;
    let _ = chmod(&desktop_script, 0o755);

    // Remove postfixsetup shell script job from the Data volume template (not needed in guest).
    let _ = remove(root.join("Library/LaunchDaemons/com.apple.postfixsetup.plist"));

    // 6. Prune unavailable hardware/cloud Apple daemons and user LaunchAgents offline,
    // install the desktop backdrop agent atomically, and seal System backing files.
    apply_mac_launchd_pruning(root)?;
    seal_mac_system_files(root)
}

/// Upgrade an existing macOS root prepared by an older fwprep in place (restoring Data
/// directory permissions clobbered by Android's umask 0077, ensuring `/.resolve/33`,
/// writing shallow-framebuffer preferences, and pruning LaunchAgents).
pub fn repair_macos_data(root: &Path) -> Result<()> {
    let _umask = UmaskGuard::set(0);

    fn restore_template_dir_modes(src: &Path, dst_base: &Path, root_src: &Path) {
        let Ok(entries) = fs::read_dir(src) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(root_src) {
                let dst = dst_base.join(rel);
                if stat(&dst).is_ok_and(|st| st.is_dir()) {
                    if let Ok(tinfo) = fs::symlink_metadata(&path) {
                        let _ = chmod(&dst, (tinfo.permissions().mode() & 0o777) | 0o700);
                    }
                }
            }
            restore_template_dir_modes(&path, dst_base, root_src);
        }
    }

    let tmpl = root.join("System/Library/Templates/Data");
    for sub in ["private", "Library", "Users"] {
        let src = tmpl.join(sub);
        if stat(&src).is_ok_and(|info| info.is_dir()) {
            let dst = root.join(sub);
            if stat(&dst).is_ok_and(|st| st.is_dir()) {
                if let Ok(tinfo) = fs::symlink_metadata(&src) {
                    let _ = chmod(&dst, (tinfo.permissions().mode() & 0o777) | 0o700);
                }
            }
            restore_template_dir_modes(&src, &dst, &src);
        }
    }

    for d in [
        ".resolve",
        "private",
        "private/etc",
        "private/var",
        "private/var/db",
        "private/var/db/timezone",
        "private/var/run",
        "private/var/folders",
        "private/var/empty",
        "private/var/empty/Library",
        "private/var/empty/Library/Preferences",
        "private/var/log",
        "private/var/db/com.apple.xpc.launchd",
        "Library",
        "Library/Keychains",
        "Library/LaunchAgents",
        "Library/LaunchDaemons",
        "Library/Preferences",
        "Library/Preferences/FeatureFlags",
        "Library/Preferences/FeatureFlags/Domain",
        "Library/Application Support",
        "Library/Application Support/iDroid",
        "Users",
        "Users/Shared",
        "Users/darwin",
        "Users/darwin/Desktop",
        "Users/darwin/Documents",
        "Users/darwin/Downloads",
        "Users/darwin/Library",
        "Users/darwin/Library/Preferences",
        "Users/darwin/Library/Caches",
    ] {
        let p = root.join(d);
        if mkdir_all(&p, 0o755).is_ok() {
            let _ = chmod(&p, 0o755);
        }
    }
    for d in ["private/tmp", "private/var/tmp"] {
        let _ = chmod(root.join(d), 0o1777);
    }
    let resolve33 = root.join(".resolve/33");
    let _ = remove(&resolve33);
    symlink("..", &resolve33)?;
    let tz_zoneinfo = root.join("private/var/db/timezone/zoneinfo");
    if !lexists(&tz_zoneinfo) {
        let _ = symlink("/usr/share/zoneinfo.default", &tz_zoneinfo);
    }
    let setup_done = root.join("private/var/db/.AppleSetupDone");
    if !exists(&setup_done) {
        let _ = write_file(&setup_done, b"", 0o644);
    }
    let _ = chmod(&setup_done, 0o644);

    ensure_mac_framebuffer_prefs(root)?;
    for p in [
        "Library/Preferences/FeatureFlags/Domain/MenuBar.plist",
        "Library/Preferences/FeatureFlags/Domain/IconServices.plist",
        "Library/Preferences/FeatureFlags/Domain/NeptuneWallpaper.plist",
        "Library/Application Support/iDroid/wallpaper.jpg",
        "Users/darwin/Library/Preferences/loginwindow.plist",
        "Users/darwin/Library/Preferences/com.apple.loginwindow.plist",
        "Users/darwin/Library/Preferences/com.apple.SetupAssistant.plist",
    ] {
        let _ = chmod(root.join(p), 0o644);
    }
    let _ = chmod(root.join("Library/Application Support/iDroid/desktop-init.rb"), 0o755);
    let _ = chmod(root.join("private/var/db/dslocal/nodes/Default/users/darwin.plist"), 0o600);
    let _ = chmod(root.join("Users/darwin/Library/Preferences/com.apple.dock.plist"), 0o600);

    let _ = remove(root.join("Library/LaunchDaemons/com.apple.postfixsetup.plist"));

    if exists(root.join("System/Library/xpc/launchd.plist")) {
        apply_mac_launchd_pruning(root)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{node_value, serialize_registry, DtProp};
    use crate::util::testutil::TempDir;

    fn dt_prop(name: &str, value: &[u8], placeholder: bool) -> DtProp {
        DtProp { name: name.into(), value: value.to_vec(), placeholder }
    }

    fn dt_node(name: &str, extra: Vec<DtProp>, children: Vec<DtNode>) -> DtNode {
        let mut props = vec![dt_prop("name", format!("{name}\0").as_bytes(), false)];
        props.extend(extra);
        DtNode { props, children }
    }

    #[test]
    fn is_mac_tree_detects_mac_models() {
        let mac = DtNode { props: vec![dt_prop("model", b"MacBookAir10,1\0", false)], children: vec![] };
        let phone = DtNode { props: vec![dt_prop("model", b"iPhone14,7\0", false)], children: vec![] };
        let empty = DtNode::default();
        assert!(is_mac_tree(&mac));
        assert!(!is_mac_tree(&phone));
        assert!(!is_mac_tree(&empty));
    }

    #[test]
    fn mac_volume_uuid_matches_fnv32a() {
        assert_eq!(mac_volume_uuid("disk0s1s1"), "DAC03225DA74-0000-4000-8000-000000000001");
        assert_eq!(mac_volume_uuid("disk0s1s2"), "DAC03525DF2D-0000-4000-8000-000000000001");
    }

    #[test]
    fn build_mac_registry_fills_nodes_drops_unwanted_and_attaches_display() {
        let dt = DtNode {
            props: vec![
                dt_prop("name", b"device-tree\0", false),
                dt_prop("model", b"MacBookAir10,1\0", false),
                dt_prop("compatible", b"J313AP\0MacBookAir10,1\0AppleARM\0", false),
                dt_prop("serial-number", &[], true),
                dt_prop("chip-id", &[], true),
            ],
            children: vec![
                dt_node("chosen", vec![], vec![]),
                dt_node("xART", vec![], vec![]),
                dt_node(
                    "arm-io",
                    vec![],
                    vec![
                        dt_node("sep", vec![], vec![]),
                        dt_node("wlan", vec![], vec![]),
                        dt_node("baseband", vec![], vec![]),
                        dt_node("dispext0", vec![], vec![]),
                        dt_node("dart-dispext0", vec![], vec![]),
                        dt_node("disp0", vec![], vec![]),
                    ],
                ),
            ],
        };

        let root = build_mac_registry(&dt);
        assert_eq!(root.name, "Root");
        assert_eq!(root.id, 0x1000000ff);
        assert_eq!(root.children.len(), 3);
        assert_eq!(root.children[0].name, "IOResources");
        assert_eq!(root.children[1].name, "J313AP");
        assert_eq!(root.children[2].name, "device-tree");

        let tree = &root.children[2];
        assert_eq!(tree.props.get("serial-number"), Some(&RegValue::Data(b"C02MAC00IDRD\0".to_vec())));
        assert_eq!(tree.props.get("chip-id"), Some(&RegValue::Data(le_u32(0x8103))));
        assert!(tree.children.iter().all(|c| c.name != "xART"));

        let chosen = tree.children.iter().find(|c| c.name == "chosen").unwrap();
        assert_eq!(chosen.props.get("display-scale"), Some(&RegValue::Data(le_u32(2))));

        let arm_io = tree.children.iter().find(|c| c.name == "arm-io").unwrap();
        assert_eq!(arm_io.props.get("soc-generation"), Some(&RegValue::Data(b"H10\0".to_vec())));
        let names: Vec<&str> = arm_io.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["sep", "disp0"]);

        let sep = &arm_io.children[0];
        assert_eq!(sep.props.get("sepfw-loaded"), Some(&RegValue::Data(le_u32(1))));

        let disp0 = &arm_io.children[1];
        assert_eq!(disp0.children.len(), 1);
        assert_eq!(disp0.children[0].class, "IOMobileFramebufferShim");
        assert_eq!(disp0.children[0].props.get("IOMFBDisplayRefresh"), Some(&RegValue::U32(60)));

        // Ensure OSSerializeBinary round-trip works without panicking.
        let bytes = serialize_registry(&node_value(&root));
        assert!(bytes.starts_with(&[0xd3, 0, 0, 0]));
        assert!(bytes.len() > 256);
    }

    #[test]
    fn pbkdf2_sha512_matches_test_vector() {
        // RFC 6070 / NIST style check: password="password", salt="salt", iter=1, dkLen=64 == HMAC-SHA512("password", "salt\0\0\0\x01").
        let got = pbkdf2_sha512(b"password", b"salt", 1, 64);
        let mut mac = Hmac::<Sha512>::new_from_slice(b"password").unwrap();
        mac.update(b"salt\x00\x00\x00\x01");
        assert_eq!(got, mac.finalize().into_bytes().as_slice());

        // Multi-block check against Go reference pbkdf2SHA512.
        let salt = Sha256::digest(b"idroid-macos-darwin-501");
        let dk = pbkdf2_sha512(b"darwin", &salt, 2, 128);
        assert_eq!(dk.len(), 128);
        assert_eq!(crate::util::hex(&dk[..16]), "f8d942767b61c8eaa899483e1423a85f");
    }

    #[test]
    fn prescale_wallpaper_clamps_and_resizes() {
        let tmp = TempDir::new();
        let src = tmp.join("src.jpg");
        let dst = tmp.join("dst.jpg");
        let mut img = RgbImage::new(8, 12);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgb([(x * 30) as u8, (y * 20) as u8, 128]);
        }
        {
            let mut w = BufWriter::new(File::create(&src).unwrap());
            JpegEncoder::new_with_quality(&mut w, 95).encode_image(&img).unwrap();
        }
        prescale_wallpaper(&src, &dst, 20, 10).unwrap();
        let decoded = ImageReader::with_format(BufReader::new(File::open(&dst).unwrap()), ImageFormat::Jpeg)
            .decode()
            .unwrap()
            .into_rgb8();
        assert_eq!(decoded.dimensions(), (20, 10));
    }

    #[test]
    fn prepare_macos_data_seeds_prunes_and_seals_idempotently() {
        let _umask_lock = crate::util::testutil::lock_umask();
        let tmp = TempDir::new();
        let root = tmp.path();

        // Seed minimal macOS System tree.
        mkdir_all(root.join("System/Library/Templates/Data/private/etc"), 0o755).unwrap();
        write_file(
            root.join("System/Library/Templates/Data/private/etc/passwd"),
            b"root:*:0:0:Root:/var/root:/bin/sh\n",
            0o644,
        )
        .unwrap();
        mkdir_all(root.join("System/Library/xpc"), 0o755).unwrap();
        mkdir_all(root.join("System/Library/LaunchDaemons"), 0o755).unwrap();
        mkdir_all(root.join("System/Library/LaunchAgents"), 0o755).unwrap();
        mkdir_all(root.join("usr/sbin"), 0o755).unwrap();
        write_file(root.join("usr/sbin/syslogd"), b"bin", 0o755).unwrap();
        write_file(root.join("usr/sbin/windowserver"), b"bin", 0o755).unwrap();
        write_file(root.join("usr/sbin/otherd"), b"bin", 0o755).unwrap();
        write_file(root.join("usr/sbin/wifid"), b"bin", 0o755).unwrap();
        write_file(
            root.join("System/Library/LaunchDaemons/com.apple.mobileactivationd.plist"),
            b"<raw-activationd-plist/>",
            0o644,
        )
        .unwrap();
        write_file(root.join("System/Library/LaunchAgents/com.apple.wifid.plist"), b"agent", 0o644).unwrap();

        let launchd_cache = dict([(
            "LaunchDaemons",
            dict([
                (
                    "/System/Library/LaunchDaemons/com.apple.mobileactivationd.plist",
                    dict([
                        ("Label", s("com.apple.mobileactivationd")),
                        ("Program", s("/usr/libexec/mobileactivationd")),
                    ]),
                ),
                (
                    "/System/Library/LaunchDaemons/com.apple.wifid.plist",
                    dict([("Label", s("com.apple.wifid")), ("Program", s("/usr/sbin/wifid"))]),
                ),
                (
                    "/System/Library/LaunchDaemons/com.apple.missing.plist",
                    dict([("Label", s("com.apple.missing")), ("Program", s("/usr/sbin/does-not-exist"))]),
                ),
                (
                    "/System/Library/LaunchDaemons/com.apple.WindowServer.plist",
                    dict([("Label", s("com.apple.WindowServer")), ("Program", s("/usr/sbin/windowserver"))]),
                ),
                (
                    "/System/Library/LaunchDaemons/com.apple.syslogd.plist",
                    dict([("Label", s("com.apple.syslogd")), ("Program", s("/usr/sbin/syslogd"))]),
                ),
                (
                    "/System/Library/LaunchDaemons/com.apple.otherd.plist",
                    dict([
                        ("Label", s("com.apple.otherd")),
                        ("Program", s("/usr/sbin/otherd")),
                        ("RunAtLoad", b(true)),
                        ("KeepAlive", b(true)),
                        ("LaunchEvents", dict([])),
                    ]),
                ),
            ]),
        )]);
        write_plist(root.join("System/Library/xpc/launchd.plist"), &launchd_cache).unwrap();

        prepare_macos_data(root).unwrap();

        // User darwin provisioned.
        let passwd = String::from_utf8(read_file(root.join("private/etc/passwd")).unwrap()).unwrap();
        assert!(passwd.contains("darwin:*:501:20:Darwin:/Users/darwin:/bin/zsh\n"));
        assert!(exists(root.join("private/var/db/dslocal/nodes/Default/users/darwin.plist")));
        assert!(exists(root.join("private/var/db/.AppleSetupDone")));
        assert!(exists(root.join("Library/Application Support/iDroid/desktop-init.rb")));
        assert!(exists(root.join("System/Library/LaunchAgents/dev.idroid.macos.desktop.plist")));
        assert!(!exists(root.join("Library/LaunchAgents/dev.idroid.macos.desktop.plist")));

        // Pruned launchd cache & directories.
        let pruned = unmarshal(&read_file(root.join("System/Library/xpc/launchd.plist")).unwrap()).unwrap();
        let lds = pruned.as_dictionary().unwrap().get("LaunchDaemons").unwrap().as_dictionary().unwrap();
        assert!(lds.contains_key("/System/Library/LaunchDaemons/com.apple.mobileactivationd.plist"));
        assert!(!lds.contains_key("/System/Library/LaunchDaemons/com.apple.wifid.plist"));
        assert!(!lds.contains_key("/System/Library/LaunchDaemons/com.apple.missing.plist"));

        let ws =
            lds.get("/System/Library/LaunchDaemons/com.apple.WindowServer.plist").unwrap().as_dictionary().unwrap();
        assert_eq!(
            ws.get("EnvironmentVariables").unwrap().as_dictionary().unwrap().get("CA_DISABLE_SCL_CURSOR"),
            Some(&s("1"))
        );
        let syslogd =
            lds.get("/System/Library/LaunchDaemons/com.apple.syslogd.plist").unwrap().as_dictionary().unwrap();
        assert!(syslogd
            .get("LaunchEvents")
            .unwrap()
            .as_dictionary()
            .unwrap()
            .contains_key("com.apple.notifyd.matching"));
        let otherd = lds.get("/System/Library/LaunchDaemons/com.apple.otherd.plist").unwrap().as_dictionary().unwrap();
        assert!(!otherd.contains_key("RunAtLoad"));
        assert!(!otherd.contains_key("KeepAlive"));
        assert!(!otherd.contains_key("LaunchEvents"));

        // Activation daemon plist copied verbatim from .orig.
        assert_eq!(
            read_file(root.join("System/Library/LaunchDaemons/com.apple.mobileactivationd.plist")).unwrap(),
            b"<raw-activationd-plist/>"
        );
        // Disabled agent omitted from rebuilt LaunchAgents (original preserved in LaunchAgents.orig).
        assert!(!exists(root.join("System/Library/LaunchAgents/com.apple.wifid.plist")));
        assert!(exists(root.join("System/Library/LaunchAgents.orig/com.apple.wifid.plist")));

        // Sealed System file has write bits stripped; Data/Library remains writable.
        let sys_mode = fs::metadata(root.join("usr/sbin/syslogd")).unwrap().permissions().mode() & 0o777;
        assert_eq!(sys_mode & 0o222, 0);
        let lib_mode =
            fs::metadata(root.join("Library/Application Support/iDroid/desktop-init.rb")).unwrap().permissions().mode()
                & 0o777;
        assert_eq!(lib_mode, 0o755);

        // Idempotent second run preserves existing darwin.plist.
        let custom_user = dict([("custom", s("kept"))]);
        write_plist(root.join("private/var/db/dslocal/nodes/Default/users/darwin.plist"), &custom_user).unwrap();
        prepare_macos_data(root).unwrap();
        let after =
            unmarshal(&read_file(root.join("private/var/db/dslocal/nodes/Default/users/darwin.plist")).unwrap())
                .unwrap();
        assert_eq!(after, custom_user);
    }
}
