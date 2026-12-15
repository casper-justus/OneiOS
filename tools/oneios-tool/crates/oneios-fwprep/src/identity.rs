// SPDX-License-Identifier: GPL-3.0-or-later

//! Port of iDroid's `identity.go`: the device ikernel answers as (`kernel/identity.h`) when
//! the root's firmware is not the phone's.

use crate::plistx::{str_field, unmarshal};
use crate::registry::DtNode;
use crate::util::{cstr, remove, write_file_atomic, Result};
use std::path::Path;

/// The identity file written beside the registry in `System/Library/Caches/idroid`.
pub const IDENTITY_FILE: &str = "identity";

/// The default phone model; roots for this model have no identity file.
pub const PHONE_MODEL: &str = "iPhone14,7";

/// Relative path of iOS's persistent MobileGestalt cache inside a guest rootfs.
pub const MOBILEGESTALT_CACHE_REL: &str =
    "private/var/containers/Shared/SystemGroup/systemgroup.com.apple.mobilegestaltcache/Library/Caches/com.apple.MobileGestalt.plist";

/// Standard 3GPP TS 23.003 / GSMA non-allocated test TAC (`004999`) used strictly for
/// deterministic placeholder IMEIs when no real modem IMEI is authorized. Never represents a
/// personal device identifier.
pub const TEST_TAC: &str = "004999";

/// Stock `V54AP` (`iPhone18,2`) baseband capability metadata written to
/// `System/Library/Caches/idroid/identity` so `ikernel` and MobileGestalt expose consistent
/// `BasebandClass`, `BasebandChipID`, `baseband-chipset`, `CellularTelephonyCapability`, and
/// `SupportsEmbeddedSIM` properties.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellularIdentity {
    /// `BasebandClass` (`3` = Qualcomm PCIe baseband).
    pub baseband_class: u32,
    /// Stock `/product baseband-chipset` (e.g. `"mav25"` for `iPhone18,2` / `V54AP`).
    pub baseband_chipset: String,
    /// `BasebandChipID` / `BasebandChipId` (Qualcomm JTAG vendor `0xe1`, e.g. `0x0026_20e1`).
    pub baseband_chip_id: u32,
    /// Stock `/baseband compatible` (e.g. `"baseband,n41"`).
    pub baseband_compatible: String,
    /// Stock `/baseband imeisv` (e.g. `14`).
    pub baseband_imeisv: u32,
    /// `CellularTelephonyCapability`.
    pub cellular_telephony: bool,
    /// `SupportsEmbeddedSIM`.
    pub supports_esim: bool,
}

fn dt_child<'a>(dt: &'a DtNode, name: &str) -> Option<&'a DtNode> {
    dt.children.iter().find(|child| child.prop("name").map(cstr).as_deref() == Some(name))
}

fn dt_u32(node: Option<&DtNode>, prop: &str) -> Option<u32> {
    let raw = node?.prop(prop)?;
    if raw.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

/// Extracts cellular baseband & eSIM capability metadata from a stock DeviceTree and model name.
/// Returns `None` for non-cellular roots (e.g. Wi-Fi-only Watch/Mac/iPad DeviceTrees with no
/// `/baseband` node).
pub fn cellular_identity_for_dt(model: &str, dt: &DtNode) -> Option<CellularIdentity> {
    let bb = dt_child(dt, "baseband");
    let prod = dt_child(dt, "product");
    let dt_chipset = prod.and_then(|p| p.prop("baseband-chipset")).map(cstr).filter(|s| !s.is_empty());
    let is_cellular = bb.is_some() || dt_chipset.is_some() || model.starts_with("iPhone");
    if !is_cellular {
        return None;
    }
    let baseband_class = dt_u32(bb, "class").unwrap_or(3);
    let baseband_chipset = dt_chipset.unwrap_or_else(|| "mav25".to_string());
    let baseband_chip_id = dt_u32(bb, "BasebandChipID").or_else(|| dt_u32(bb, "chip-id")).unwrap_or(0x0026_20e1);
    let baseband_compatible = bb
        .and_then(|n| n.prop("compatible"))
        .map(cstr)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "baseband,n41".to_string());
    let baseband_imeisv = dt_u32(bb, "imeisv").unwrap_or(14);
    Some(CellularIdentity {
        baseband_class,
        baseband_chipset,
        baseband_chip_id,
        baseband_compatible,
        baseband_imeisv,
        cellular_telephony: true,
        supports_esim: true,
    })
}

/// Computes the GSM/3GPP Luhn check digit for a 14-digit IMEI prefix.
pub fn luhn_check_digit(digits_14: &str) -> Option<char> {
    if digits_14.len() != 14 || !digits_14.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut sum = 0u32;
    for (idx, b) in digits_14.bytes().enumerate() {
        let mut d = u32::from(b - b'0');
        if idx % 2 == 1 {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
    }
    let check = (10 - (sum % 10)) % 10;
    Some(char::from(b'0' + check as u8))
}

/// Returns `true` iff `imei` is 15 ASCII digits with a valid Luhn check digit.
pub fn imei_is_valid(imei: &str) -> bool {
    imei.len() == 15
        && imei.bytes().all(|b| b.is_ascii_digit())
        && luhn_check_digit(&imei[..14]).is_some_and(|c| imei.as_bytes()[14] == c as u8)
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Derives a deterministic, Luhn-valid 15-digit placeholder IMEI using the standard 3GPP
/// TS 23.003 test TAC (`004999`). Never produces or stores a personal hardware IMEI.
pub fn derive_placeholder_imei(seed: &[u8]) -> String {
    let snr = fnv1a64(seed) % 100_000_000;
    let body = format!("{TEST_TAC}{snr:08}");
    let check = luhn_check_digit(&body).expect("14 ASCII digits");
    format!("{body}{check}")
}

/// Returns the 14-digit `MobileEquipmentIdentifier` (MEID) prefix for a valid 15-digit IMEI.
pub fn meid_from_imei(imei: &str) -> Option<String> {
    if !imei_is_valid(imei) {
        return None;
    }
    Some(imei[..14].to_string())
}

/// Derives a deterministic non-zero 4-byte `BasebandBoardSnum` value from `seed`.
pub fn derive_baseband_board_snum(seed: &[u8]) -> [u8; 4] {
    let v = (fnv1a64(seed) as u32) | 1;
    v.to_le_bytes()
}

/// Removes stale `com.apple.MobileGestalt.plist` caches inside a guest rootfs (both the fixed
/// `systemgroup.com.apple.mobilegestaltcache` container and any UUID-named `Shared/SystemGroup`
/// container) so `libMobileGestalt` re-queries `IODeviceTree:/baseband` on the next boot.
pub fn invalidate_mobilegestalt_cache(root: impl AsRef<Path>) -> Result<bool> {
    let root = root.as_ref();
    let mut removed = false;
    let fixed = root.join(MOBILEGESTALT_CACHE_REL);
    if fixed.exists() {
        remove(&fixed)?;
        removed = true;
    }
    let sg_root = root.join("private/var/containers/Shared/SystemGroup");
    if let Ok(entries) = std::fs::read_dir(&sg_root) {
        for entry in entries.flatten() {
            let candidate = entry.path().join("Library/Caches/com.apple.MobileGestalt.plist");
            if candidate.exists() {
                remove(&candidate)?;
                removed = true;
            }
        }
    }
    Ok(removed)
}

/// The built-in panels, in pixels and pixels per inch, by model (Apple's published sizes).
pub fn panel_for_model(model: &str) -> Option<[i32; 3]> {
    match model {
        "iPhone18,2" => Some([1320, 2868, 460]), // iPhone 17 Pro Max (V54AP, @3x 120 Hz ProMotion)
        "Watch7,1" | "Watch7,3" => Some([352, 430, 326]), // Series 9, 41 mm
        "Watch7,2" | "Watch7,4" => Some([396, 484, 326]), // Series 9, 45 mm
        "Watch7,5" => Some([410, 502, 338]),     // Ultra 2
        "MacBookAir10,1" => Some([2560, 1600, 227]), // MacBook Air 13" M1
        "iPad14,1" | "iPad14,2" => Some([1488, 2266, 326]), // iPad mini (6th generation)
        _ => None,
    }
}

/// Write or remove the identity file beside the registry in `dir`
/// (`System/Library/Caches/idroid` of a root, or a standalone directory).
pub fn write_identity(dir: impl AsRef<Path>, dt: &DtNode) -> Result<()> {
    let dir = dir.as_ref();
    let path = dir.join(IDENTITY_FILE);
    let model = dt.prop("model").map(cstr).unwrap_or_default();
    if model.is_empty() || model == PHONE_MODEL {
        match remove(&path) {
            Err(err) if !err.is_not_exist() => return Err(err),
            _ => return Ok(()),
        }
    }
    let compat = dt.prop("compatible").map(cstr).unwrap_or_default();
    let target_type = dt.prop("target-type").map(cstr).unwrap_or_default();
    let mut lines = vec![format!("machine={model}"), format!("board={compat}"), format!("target_type={target_type}")];
    if model.starts_with("Watch") {
        lines.push("hostname=Apple-Watch".to_string());
    } else if model.starts_with("Mac") {
        lines.push("hostname=Mac".to_string());
    }
    if model.starts_with("iPad") {
        lines.push("hostname=iPad".to_string());
    }
    let root = dir.join("../../../..");
    if let Ok(bytes) = std::fs::read(root.join("System/Library/CoreServices/SystemVersion.plist")) {
        if let Ok(sv) = unmarshal(&bytes) {
            lines.push(format!("os_version={}", str_field(&sv, "ProductVersion")));
            lines.push(format!("os_build={}", str_field(&sv, "ProductBuildVersion")));
        }
    }
    if let Some([w, h, ppi]) = panel_for_model(&model) {
        lines.push(format!("panel_width={w}"));
        lines.push(format!("panel_height={h}"));
        lines.push(format!("panel_ppi={ppi}"));
    }
    if let Some(cell) = cellular_identity_for_dt(&model, dt) {
        lines.push(format!("baseband_class={}", cell.baseband_class));
        lines.push(format!("baseband_chipset={}", cell.baseband_chipset));
        lines.push(format!("baseband_chip_id={:#010x}", cell.baseband_chip_id));
        lines.push(format!("baseband_compatible={}", cell.baseband_compatible));
        lines.push(format!("baseband_imeisv={}", cell.baseband_imeisv));
        lines.push(format!("cellular_telephony={}", u8::from(cell.cellular_telephony)));
        lines.push(format!("supports_esim={}", u8::from(cell.supports_esim)));
    }
    let mut body = lines.join("\n");
    body.push('\n');
    write_file_atomic(&path, body.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plistx::{dict, marshal_xml, s};
    use crate::registry::DtProp;
    use crate::util::testutil::TempDir;

    fn dt_with(props: &[(&str, &[u8])]) -> DtNode {
        DtNode {
            props: props
                .iter()
                .map(|(name, value)| DtProp { name: (*name).to_string(), value: value.to_vec(), placeholder: false })
                .collect(),
            children: Vec::new(),
        }
    }

    #[test]
    fn phone_model_removes_identity_file() {
        let dir = TempDir::new();
        let id_path = dir.join(IDENTITY_FILE);
        std::fs::write(&id_path, b"stale").unwrap();
        let dt = dt_with(&[("model", b"iPhone14,7\0")]);
        write_identity(dir.path(), &dt).unwrap();
        assert!(!id_path.exists());
        // Missing file is also Ok.
        write_identity(dir.path(), &dt).unwrap();
    }

    #[test]
    fn watch_mac_and_ipad_write_identity_with_system_version() {
        let tmp = TempDir::new();
        let id_dir = tmp.join("System/Library/Caches/idroid");
        let cs_dir = tmp.join("System/Library/CoreServices");
        std::fs::create_dir_all(&id_dir).unwrap();
        std::fs::create_dir_all(&cs_dir).unwrap();
        let sv = dict([("ProductVersion", s("11.4")), ("ProductBuildVersion", s("22T251"))]);
        std::fs::write(cs_dir.join("SystemVersion.plist"), marshal_xml(&sv).unwrap()).unwrap();

        let watch_dt =
            dt_with(&[("model", b"Watch7,1\0"), ("compatible", b"N207sAP\0Watch7,1\0"), ("target-type", b"N207s\0")]);
        write_identity(&id_dir, &watch_dt).unwrap();
        let text = std::fs::read_to_string(id_dir.join(IDENTITY_FILE)).unwrap();
        assert_eq!(
            text,
            "machine=Watch7,1\nboard=N207sAP\ntarget_type=N207s\nhostname=Apple-Watch\nos_version=11.4\nos_build=22T251\npanel_width=352\npanel_height=430\npanel_ppi=326\n"
        );

        let mac_dt =
            dt_with(&[("model", b"MacBookAir10,1\0"), ("compatible", b"J313AP\0"), ("target-type", b"J313\0")]);
        write_identity(&id_dir, &mac_dt).unwrap();
        let text = std::fs::read_to_string(id_dir.join(IDENTITY_FILE)).unwrap();
        assert!(text.contains("hostname=Mac\n"));
        assert!(text.contains("panel_width=2560\npanel_height=1600\npanel_ppi=227\n"));

        let ipad_dt = dt_with(&[("model", b"iPad14,1\0"), ("compatible", b"J310AP\0"), ("target-type", b"J310\0")]);
        write_identity(&id_dir, &ipad_dt).unwrap();
        let text = std::fs::read_to_string(id_dir.join(IDENTITY_FILE)).unwrap();
        assert!(text.contains("hostname=iPad\n"));
        assert!(text.contains("panel_width=1488\npanel_height=2266\npanel_ppi=326\n"));
        assert!(!text.contains("baseband_class="));
    }

    #[test]
    fn iphone18_2_writes_v54ap_cellular_and_esim_capabilities() {
        let tmp = TempDir::new();
        let id_dir = tmp.join("System/Library/Caches/idroid");
        std::fs::create_dir_all(&id_dir).unwrap();

        let mut dt = dt_with(&[
            ("model", b"iPhone18,2\0"),
            ("compatible", b"V54AP\0iPhone18,2\0AppleARM\0"),
            ("target-type", b"V54\0"),
        ]);
        dt.children.push(dt_with(&[
            ("name", b"baseband\0"),
            ("compatible", b"baseband,n41\0"),
            ("class", &3u32.to_le_bytes()),
            ("imeisv", &14u32.to_le_bytes()),
        ]));
        dt.children.push(dt_with(&[("name", b"product\0"), ("baseband-chipset", b"mav25\0")]));

        write_identity(&id_dir, &dt).unwrap();
        let text = std::fs::read_to_string(id_dir.join(IDENTITY_FILE)).unwrap();
        assert!(text.contains("machine=iPhone18,2\n"));
        assert!(text.contains("panel_width=1320\npanel_height=2868\npanel_ppi=460\n"));
        assert!(text.contains("baseband_class=3\n"));
        assert!(text.contains("baseband_chipset=mav25\n"));
        assert!(text.contains("baseband_chip_id=0x002620e1\n"));
        assert!(text.contains("baseband_compatible=baseband,n41\n"));
        assert!(text.contains("baseband_imeisv=14\n"));
        assert!(text.contains("cellular_telephony=1\n"));
        assert!(text.contains("supports_esim=1\n"));
        // Never write a personal IMEI or subscriber ID into static identity files.
        assert!(!text.contains("imei="));
    }

    #[test]
    fn placeholder_imei_meid_board_snum_and_mobilegestalt_invalidation() {
        let imei = derive_placeholder_imei(b"v54ap-test-seed");
        assert!(imei.starts_with(TEST_TAC));
        assert!(imei_is_valid(&imei));
        assert_eq!(imei, derive_placeholder_imei(b"v54ap-test-seed"));
        assert_eq!(meid_from_imei(&imei).as_deref(), Some(&imei[..14]));
        assert!(!imei_is_valid("004999010640001")); // bad Luhn check digit
        assert_eq!(meid_from_imei("004999010640001"), None);

        let snum = derive_baseband_board_snum(b"v54ap-test-seed");
        assert_ne!(snum, [0, 0, 0, 0]);
        assert_eq!(snum, derive_baseband_board_snum(b"v54ap-test-seed"));

        let tmp = TempDir::new();
        let fixed = tmp.join(MOBILEGESTALT_CACHE_REL);
        let uuid = tmp.join(
            "private/var/containers/Shared/SystemGroup/AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE/Library/Caches/com.apple.MobileGestalt.plist",
        );
        std::fs::create_dir_all(fixed.parent().unwrap()).unwrap();
        std::fs::create_dir_all(uuid.parent().unwrap()).unwrap();
        std::fs::write(&fixed, b"stale").unwrap();
        std::fs::write(&uuid, b"stale-uuid").unwrap();

        assert!(invalidate_mobilegestalt_cache(tmp.path()).unwrap());
        assert!(!fixed.exists());
        assert!(!uuid.exists());
        assert!(!invalidate_mobilegestalt_cache(tmp.path()).unwrap());
    }
}
