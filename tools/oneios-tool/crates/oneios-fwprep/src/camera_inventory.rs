// SPDX-License-Identifier: GPL-3.0-or-later
//! Convert a single native camctl enumeration into the physical lenses understood by V54.
//! Keep device IDs local to validation. Only role names and lens properties enter the profile.

use std::collections::HashMap;

use crate::camera::CameraLens;
use crate::util::{errorf, Result};

const FIELDS: [&str; 13] = [
    "role",
    "id_hex",
    "parent_hex",
    "facing",
    "logical",
    "orientation",
    "still_w",
    "still_h",
    "min_focus_d",
    "equiv35_mm",
    "pixel_um",
    "focal_mm",
    "aperture",
];

struct Record<'a> {
    role: &'a str,
    id: &'a str,
    parent: &'a str,
    logical: bool,
    lens: CameraLens,
}

// CamInfo carries at most 31 UTF-8 bytes. Require canonical hex so a second encoding
// of the same ID cannot evade duplicate or parent checks.
fn valid_id(hex: &str) -> bool {
    if !(2..=62).contains(&hex.len()) || !hex.len().is_multiple_of(2) || !hex.is_ascii() {
        return false;
    }
    let mut id = [0u8; 31];
    for (i, byte) in id[..hex.len() / 2].iter_mut().enumerate() {
        let pair = &hex[i * 2..i * 2 + 2];
        let Ok(value) = u8::from_str_radix(pair, 16) else { return false };
        if value == 0 || !pair.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')) {
            return false;
        }
        *byte = value;
    }
    std::str::from_utf8(&id[..hex.len() / 2]).is_ok()
}

fn parse_record(line: &str) -> Result<Record<'_>> {
    let mut words = line.split_ascii_whitespace();
    if words.next() != Some("oneios-camera-v1") {
        return Err(errorf!("expected a oneios-camera-v1 record"));
    }
    let mut fields = HashMap::with_capacity(FIELDS.len());
    for word in words {
        let (key, value) = word.split_once('=').ok_or_else(|| errorf!("invalid camera field"))?;
        if !FIELDS.contains(&key) || value.is_empty() || fields.insert(key, value).is_some() {
            return Err(errorf!("unknown, empty or repeated camera field"));
        }
    }
    if fields.len() != FIELDS.len() {
        return Err(errorf!("incomplete camera record"));
    }

    let (role, id, parent) = (fields["role"], fields["id_hex"], fields["parent_hex"]);
    match (role, fields["facing"]) {
        ("wide" | "ultrawide" | "tele3" | "tele5", "back") | ("front", "front") => {}
        _ => return Err(errorf!("invalid camera role or facing")),
    }
    let logical = match fields["logical"] {
        "0" => false,
        "1" => true,
        _ => return Err(errorf!("invalid logical camera flag")),
    };
    if !valid_id(id) || (parent != "-" && (!valid_id(parent) || parent == id || logical)) {
        return Err(errorf!("invalid camera ID or physical route"));
    }
    if !matches!(fields["orientation"], "-" | "0" | "90" | "180" | "270") {
        return Err(errorf!("invalid camera mount"));
    }

    let dimension = |key: &str, limit: i64| {
        fields[key]
            .parse::<i64>()
            .ok()
            .filter(|&v| (2..=limit).contains(&v) && v & 1 == 0)
            .ok_or_else(|| errorf!("invalid {key} for the native still lane"))
    };
    let optical = |key: &str| -> Result<Option<f64>> {
        if fields[key] == "-" {
            return Ok(None);
        }
        let value = fields[key]
            .parse::<f64>()
            .ok()
            .filter(|&v| v.is_finite() && (v > 0.0 || (key == "min_focus_d" && v == 0.0)))
            .ok_or_else(|| errorf!("invalid {key}"))?;
        Ok(Some(value))
    };
    // Only real focal length belongs in Fig. The equivalent value is for role assignment.
    optical("equiv35_mm")?;
    let diopters = optical("min_focus_d")?;
    let minimum_focus_distance_mm = match diopters {
        None | Some(0.0) => None,
        Some(d) => {
            let mm = (1000.0 / d).round();
            if !(1.0..i64::MAX as f64).contains(&mm) {
                return Err(errorf!("invalid minimum focus distance"));
            }
            Some(mm as i64)
        }
    };
    let lens = CameraLens {
        width: dimension("still_w", 4096)?,
        height: dimension("still_h", 3072)?,
        // v1 uses the HAL's default-mode pixel array. A smaller YUV stream may be
        // cropped or scaled, so its dimensions alone cannot establish extra binning.
        pixel_size: optical("pixel_um")?,
        focal_length: optical("focal_mm")?,
        lens_f_number: optical("aperture")?,
        has_auto_focus: diopters.map(|d| d > 0.0),
        minimum_focus_distance_mm,
    };
    Ok(Record { role, id, parent, logical, lens })
}

/// Accept one complete `camctl inventory` stdout block. A logged helper block must
/// be isolated by session and stripped of log prefixes by the caller first.
pub fn parse_inventory(input: &str) -> Result<HashMap<String, CameraLens>> {
    let mut records: HashMap<&str, Record<'_>> = HashMap::new();
    for (index, line) in input.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record = parse_record(line).map_err(|err| err.wrap(format!("camera inventory line {}", index + 1)))?;
        if records.values().any(|r| r.id == record.id) || records.insert(record.role, record).is_some() {
            return Err(errorf!("duplicate camera ID or role"));
        }
    }
    for child in records.values().filter(|r| r.parent != "-") {
        // A logical group can lose its role to a separately listed physical camera.
        // That parent will be absent from a role-only inventory.
        if let Some(parent) = records.values().find(|r| r.id == child.parent) {
            if !parent.logical || (parent.role == "front") != (child.role == "front") {
                return Err(errorf!("inconsistent logical camera parent"));
            }
        }
    }
    let mut lenses = HashMap::with_capacity(4);
    for (role, name) in [("wide", "Back Camera"), ("front", "Front Camera")] {
        let record = records.remove(role).ok_or_else(|| errorf!("camera inventory lacks {role}"))?;
        lenses.insert(name.to_owned(), record.lens);
    }
    if let Some(ultra) = records.remove("ultrawide") {
        lenses.insert("Back Ultra Wide Camera".to_owned(), ultra.lens);
    }
    // V54 exposes one telephoto port. Preserve the 3x base when both physical routes exist.
    if let Some(tele) = records.remove("tele3").or_else(|| records.remove("tele5")) {
        lenses.insert("Back Telephoto Camera".to_owned(), tele.lens);
    }
    Ok(lenses)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDE: &str = "oneios-camera-v1 role=wide id_hex=30 parent_hex=- facing=back logical=1 orientation=90 still_w=4080 still_h=3060 min_focus_d=10 equiv35_mm=22 pixel_um=2.4 focal_mm=6.3 aperture=1.7";
    const FRONT: &str = "oneios-camera-v1 role=front id_hex=31 parent_hex=- facing=front logical=0 orientation=270 still_w=4000 still_h=3000 min_focus_d=5 equiv35_mm=25 pixel_um=1.12 focal_mm=3.25 aperture=2.2";
    const ULTRA: &str = "oneios-camera-v1 role=ultrawide id_hex=32 parent_hex=- facing=back logical=0 orientation=90 still_w=4000 still_h=3000 min_focus_d=20 equiv35_mm=14 pixel_um=1.4 focal_mm=2.2 aperture=2.2";
    const TELE3: &str = "oneios-camera-v1 role=tele3 id_hex=36 parent_hex=30 facing=back logical=0 orientation=90 still_w=4000 still_h=3000 min_focus_d=2.5 equiv35_mm=61 pixel_um=1.12 focal_mm=7.9 aperture=2.4";
    const TELE5: &str = "oneios-camera-v1 role=tele5 id_hex=37 parent_hex=30 facing=back logical=0 orientation=90 still_w=4080 still_h=3060 min_focus_d=1.25 equiv35_mm=113 pixel_um=1.4 focal_mm=18.6 aperture=3.4";

    #[test]
    fn samsung_roles_and_shared_telephoto_are_order_independent() {
        let lenses = parse_inventory(&[TELE5, WIDE, ULTRA, FRONT, TELE3].join("\r\n")).unwrap();
        assert_eq!(lenses.len(), 4);
        let back = &lenses["Back Camera"];
        assert_eq!((back.width, back.height), (4080, 3060));
        assert_eq!((back.pixel_size, back.focal_length, back.lens_f_number), (Some(2.4), Some(6.3), Some(1.7)));
        assert_eq!(back.minimum_focus_distance_mm, Some(100));
        assert_eq!(lenses["Front Camera"].minimum_focus_distance_mm, Some(200));
        assert_eq!(lenses["Back Ultra Wide Camera"].minimum_focus_distance_mm, Some(50));
        let tele = &lenses["Back Telephoto Camera"];
        assert_eq!(
            (tele.width, tele.height, tele.focal_length, tele.minimum_focus_distance_mm),
            (4000, 3000, Some(7.9), Some(400))
        );
    }

    #[test]
    fn subset_missing_optics_and_fixed_focus_are_preserved() {
        let wide = WIDE.replace("pixel_um=2.4", "pixel_um=0.6").replace("min_focus_d=10", "min_focus_d=-");
        let front = FRONT.replace("min_focus_d=5", "min_focus_d=0").replace("aperture=2.2", "aperture=-");
        let pair = format!("{wide}\n{front}");
        let lenses = parse_inventory(&pair).unwrap();
        assert_eq!(lenses.len(), 2);
        assert_eq!(lenses["Back Camera"].pixel_size, Some(0.6));
        assert_eq!(lenses["Back Camera"].has_auto_focus, None);
        assert_eq!(lenses["Front Camera"].has_auto_focus, Some(false));
        assert_eq!(lenses["Front Camera"].minimum_focus_distance_mm, None);
        assert_eq!(lenses["Front Camera"].lens_f_number, None);
        let tele = TELE5.replace("parent_hex=30", "parent_hex=3939");
        let lenses = parse_inventory(&format!("{pair}\n{tele}")).unwrap();
        assert_eq!(lenses.len(), 3);
        assert_eq!(lenses["Back Telephoto Camera"].minimum_focus_distance_mm, Some(800));
    }

    #[test]
    fn rejects_incomplete_mixed_or_impossible_inventory() {
        let pair = format!("{WIDE}\n{FRONT}");
        for input in ["", WIDE, FRONT, "oneios-camera: ", "oneios-camera-v2"] {
            assert!(parse_inventory(input).is_err());
        }
        for (a, b) in [
            ("role=wide", "role=other"),
            ("role=front", "role=wide"),
            ("facing=back", "facing=front"),
            ("id_hex=30", "id_hex=31"),
            ("id_hex=30", "id_hex=00"),
            ("id_hex=30", "id_hex=f"),
            ("id_hex=30", "id_hex=ff"),
            ("id_hex=30", "id_hex=-"),
            ("id_hex=30", "id_hex=+1"),
            ("logical=1", "logical=2"),
            ("orientation=90", "orientation=45"),
            ("still_w=4080", "still_w=-"),
            ("still_w=4080", "still_w=4081"),
            ("still_h=3060", "still_h=3074"),
            ("still_w=4080", "still_w=4098"),
            ("still_h=3060", "still_h=0"),
            ("min_focus_d=10", "min_focus_d=-1"),
            ("min_focus_d=10", "min_focus_d=1e-30"),
            ("equiv35_mm=22", "equiv35_mm=NaN"),
            ("pixel_um=2.4", "pixel_um=0"),
            ("focal_mm=6.3", "focal_mm=inf"),
            ("aperture=1.7", "aperture=-2"),
            ("aperture=1.7", "aperture=1.7 aperture=2"),
            ("aperture=1.7", ""),
        ] {
            assert!(parse_inventory(&pair.replace(a, b)).is_err(), "accepted {b}");
        }
        for extra in [
            WIDE,
            "diagnostic",
            "oneios-camera: broken",
            &TELE3.replace("parent_hex=30", "parent_hex=36"),
            &TELE3.replace("parent_hex=30", "parent_hex=31"),
        ] {
            assert!(parse_inventory(&format!("{pair}\n{extra}")).is_err());
        }
        assert!(parse_inventory(&format!("{}\n{TELE3}", pair.replace("logical=1", "logical=0"))).is_err());
    }
}
