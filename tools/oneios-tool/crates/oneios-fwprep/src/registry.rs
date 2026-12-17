// SPDX-License-Identifier: GPL-3.0-or-later

//! The IOKit registry and flattened DeviceTree reader from iDroid's registry.go.

use crate::flags::FlagSet;
use crate::util::{errorf, mkdir_all, quote, read_file, write_file, write_file_atomic, Error, Result};
use std::path::Path;

// OSSerializeBinary values are ordered and retain their original number widths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Str(Vec<u8>),
    Data(Vec<u8>),
    Num(u64),
    U32(u64),
    Bool(bool),
    Array(VArray),
    Dict(VDict),
}

pub type VArray = Vec<Value>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kv {
    pub k: Vec<u8>,
    pub v: Value,
}

pub fn kv(k: impl AsRef<[u8]>, v: Value) -> Kv {
    Kv { k: k.as_ref().to_vec(), v }
}

pub fn v_str(s: impl AsRef<[u8]>) -> Value {
    Value::Str(s.as_ref().to_vec())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VDict(pub Vec<Kv>);

impl VDict {
    pub fn get(&self, k: impl AsRef<[u8]>) -> Option<&Value> {
        self.0.iter().find(|e| e.k == k.as_ref()).map(|e| &e.v)
    }

    pub fn get_mut(&mut self, k: impl AsRef<[u8]>) -> Option<&mut Value> {
        self.0.iter_mut().find(|e| e.k == k.as_ref()).map(|e| &mut e.v)
    }

    pub fn set(&mut self, k: impl AsRef<[u8]>, v: Value) {
        if let Some(entry) = self.get_mut(&k) {
            *entry = v;
        } else {
            self.0.push(kv(k, v));
        }
    }

    pub fn del(&mut self, k: impl AsRef<[u8]>) {
        if let Some(i) = self.0.iter().position(|e| e.k == k.as_ref()) {
            self.0.remove(i);
        }
    }
}

#[derive(Clone, Debug)]
pub struct DtProp {
    pub name: String,
    pub value: Vec<u8>,
    pub placeholder: bool,
}

#[derive(Clone, Debug, Default)]
pub struct DtNode {
    pub props: Vec<DtProp>,
    pub children: Vec<DtNode>,
}

impl DtNode {
    pub fn prop(&self, name: &str) -> Option<&[u8]> {
        self.props.iter().find(|p| p.name == name).map(|p| p.value.as_slice())
    }
}

#[derive(Clone, Debug)]
pub struct RegNode {
    pub name: String,
    pub class: String,
    pub chain: Vec<String>,
    pub planes: u64,
    pub props: VDict,
    pub id: u64,
    pub children: Vec<RegNode>,
}

#[derive(Default)]
pub struct Ids {
    pub next: u64,
}

impl Ids {
    pub fn take(&mut self) -> u64 {
        let id = self.next;
        self.next = self.next.wrapping_add(1);
        id
    }
}

pub const BASE: &[&str] = &["IOService", "IORegistryEntry", "OSObject"];
pub const REMOVED: &[&str] = &["xART"];

pub fn cat(a: &[&str], b: &[&str]) -> Vec<String> {
    b.iter().chain(a).map(|s| (*s).into()).collect()
}

pub fn strs(s: &[impl AsRef<[u8]>]) -> Value {
    Value::Array(s.iter().map(v_str).collect())
}

pub fn u32(v: u32) -> Vec<u8> {
    v.to_le_bytes().to_vec()
}

pub fn u64(v: u64) -> Vec<u8> {
    v.to_le_bytes().to_vec()
}

pub use crate::util::cstr;

pub fn service(name: &str, cls: &str, chain: &[&str], props: VDict, id: &mut Ids) -> RegNode {
    let mut p = VDict(vec![
        kv("IOClass", v_str(cls)),
        kv("IOProviderClass", v_str("IOResources")),
        kv("IOMatchCategory", v_str(cls)),
        kv("IOUserClientClass", v_str(format!("{cls}UserClient"))),
    ]);
    for e in props.0 {
        p.set(e.k, e.v);
    }
    RegNode {
        name: name.into(),
        class: cls.into(),
        chain: cat(chain, &[cls]),
        planes: 1,
        props: p,
        id: id.take(),
        children: Vec::new(),
    }
}

pub fn node_value(n: &RegNode) -> Value {
    Value::Dict(VDict(vec![
        kv("name", v_str(&n.name)),
        kv("class", v_str(&n.class)),
        kv("chain", strs(&n.chain)),
        kv("id", Value::Num(n.id)),
        kv("planes", Value::Num(n.planes)),
        kv("props", Value::Dict(n.props.clone())),
        kv("children", Value::Array(n.children.iter().map(node_value).collect())),
    ]))
}

pub fn hid_service(id: &mut Ids, name: &str, product: &str, page: u64, usage: u64, extra: VDict) -> RegNode {
    use Value::{Array, Bool, Dict, Num};

    let mut props = VDict(vec![
        kv("IOClass", v_str("IOHIDEventDriver")),
        kv("IOProviderClass", v_str("IOHIDInterface")),
        kv("IOUserClientClass", v_str("IOHIDEventServiceUserClient")),
        kv("HIDServiceSupport", Bool(true)),
        kv("Built-In", Bool(true)),
        kv("Transport", v_str("SPI")),
        kv("Product", v_str(product)),
        kv("Manufacturer", v_str("Apple Inc.")),
        kv("VendorID", Num(0x05ac)),
        kv("ProductID", Num(0)),
        kv("LocationID", Num(0)),
        kv("PrimaryUsagePage", Num(page)),
        kv("PrimaryUsage", Num(usage)),
        kv(
            "DeviceUsagePairs",
            Array(vec![Dict(VDict(vec![kv("DeviceUsagePage", Num(page)), kv("DeviceUsage", Num(usage))]))]),
        ),
        kv("ReportInterval", Num(8333)),
    ]);
    for e in extra.0 {
        props.set(e.k, e.v);
    }
    RegNode {
        name: name.into(),
        class: "IOHIDEventDriver".into(),
        chain: cat(BASE, &["IOHIDEventDriver", "IOHIDEventService"]),
        planes: 1,
        props,
        id: id.take(),
        children: Vec::new(),
    }
}

pub fn parse_dt(b: &[u8]) -> Result<DtNode> {
    fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
        let (value, rest) = b.split_at_checked(n).ok_or_else(|| errorf!("short device tree"))?;
        *b = rest;
        Ok(value)
    }

    fn node(b: &mut &[u8], depth: usize) -> Result<DtNode> {
        if depth > 256 {
            return Err(errorf!("device tree is nested too deeply"));
        }
        let header = take(b, 8)?;
        let nprops = u32::from_le_bytes(header[..4].try_into().unwrap());
        let nchildren = u32::from_le_bytes(header[4..].try_into().unwrap());
        let mut n = DtNode::default();
        for _ in 0..nprops {
            let entry = take(b, 36)?;
            let name = cstr(&entry[..32]);
            let raw_length = u32::from_le_bytes(entry[32..].try_into().unwrap());
            let length = (raw_length & 0x7fffffff) as usize;
            let value = take(b, length)?.to_vec();
            let placeholder = raw_length & 0x80000000 != 0;
            n.props.push(DtProp { name, value, placeholder });
            // The reference only requires the padding if another field follows.
            *b = &b[((4 - length % 4) % 4).min(b.len())..];
        }
        for _ in 0..nchildren {
            n.children.push(node(b, depth + 1)?);
        }
        Ok(n)
    }

    node(&mut &b[..], 0)
}

pub fn im4p_payload(b: &[u8]) -> Result<Vec<u8>> {
    fn header(b: &[u8], pos: usize) -> Result<(u8, usize, usize)> {
        let [tag, first] = *b.get(pos..pos + 2).ok_or_else(|| errorf!("short IM4P"))?.first_chunk().unwrap();
        let mut start = pos + 2;
        let length = if first & 0x80 == 0 {
            usize::from(first)
        } else {
            let n = usize::from(first & 0x7f);
            if n > 4 || start + n > b.len() {
                return Err(errorf!("bad IM4P length"));
            }
            let length = b[start..start + n].iter().fold(0, |length, &byte| (length << 8) | usize::from(byte));
            start += n;
            length
        };
        let end = start.checked_add(length).filter(|&end| end <= b.len()).ok_or_else(|| errorf!("short IM4P"))?;
        Ok((tag, start, end))
    }

    let Ok((0x30, mut pos, end)) = header(b, 0) else {
        return Err(errorf!("not an IM4P"));
    };
    let mut fields = Vec::new();
    while pos < end {
        let (tag, start, field_end) = header(b, pos)?;
        fields.push((tag, &b[start..field_end]));
        pos = field_end;
    }
    if fields.len() < 4 || fields[0].1 != b"IM4P" || fields[3].0 != 0x04 {
        return Err(errorf!("not an IM4P"));
    }
    let payload = fields[3].1;
    if payload.starts_with(b"bvx") {
        let mut out = Vec::new();
        if lzfse_rust::decode_bytes(payload, &mut out).is_err() || out.is_empty() {
            return Err(errorf!("cannot decompress the IM4P payload"));
        }
        return Ok(out);
    }
    Ok(payload.to_vec())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceKind {
    Phone,
    PhoneV54,
    PhoneV68,
    Watch,
    Pad,
}

impl DeviceKind {
    fn is_ios27_oled_phone(self) -> bool {
        matches!(self, Self::PhoneV54 | Self::PhoneV68)
    }
}

/// Optional per-device identity overrides parsed from `xnuhost.conf` (`identity-serial`, `identity-mlb`,
/// `identity-imei`, `identity-model`, `identity-ecid`, `identity-udid-version`, `identity-region`,
/// `identity-regulatory-model`) plus host baseband firmware version, matching hosted `runtime/loader/src/machine.rs`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdentityProfile {
    pub serial: Option<String>,
    pub mlb: Option<String>,
    pub imei: Option<String>,
    pub model_number: Option<String>,
    pub region_info: Option<String>,
    pub regulatory_model_number: Option<String>,
    pub ecid: Option<u64>,
    pub udid_version: Option<u32>,
    pub baseband_version: Option<String>,
}

fn padded32(text: &str) -> Option<Vec<u8>> {
    let s = text.as_bytes();
    if s.is_empty() || s.len() >= 32 || !s.iter().all(|b| b.is_ascii() && *b != 0) {
        return None;
    }
    let mut p = vec![0u8; 32];
    p[..s.len()].copy_from_slice(s);
    Some(p)
}

fn upper_alnum_field(text: &str, min: usize) -> Option<Vec<u8>> {
    let s = text.as_bytes();
    if !(min..=20).contains(&s.len()) || !s.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
        return None;
    }
    padded32(text)
}

fn serial_number_property(serial: &str) -> Option<Vec<u8>> {
    upper_alnum_field(serial, 8)
}

fn mlb_property(mlb: &str) -> Option<Vec<u8>> {
    upper_alnum_field(mlb, 12)
}

fn imei_property(imei: &str) -> Option<Vec<u8>> {
    let s = imei.as_bytes();
    if s.len() != 15 || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    padded32(imei)
}

fn model_number_property(model: &str) -> Option<Vec<u8>> {
    let s = model.as_bytes();
    if !(6..=15).contains(&s.len())
        || !model.starts_with('M')
        || !model.ends_with("/A")
        || !s.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'/')
        || s.iter().filter(|c| **c == b'/').count() != 1
    {
        return None;
    }
    padded32(model)
}

fn region_info_property(region: &str) -> Option<Vec<u8>> {
    let s = region.as_bytes();
    if !(3..=15).contains(&s.len())
        || !s.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'/')
        || s.iter().filter(|c| **c == b'/').count() != 1
        || s[0] == b'/'
        || *s.last().unwrap() == b'/'
    {
        return None;
    }
    padded32(region)
}

fn regulatory_model_property(reg: &str) -> Option<Vec<u8>> {
    let s = reg.as_bytes();
    if !(4..=12).contains(&s.len())
        || !reg.starts_with('A')
        || !s.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return None;
    }
    padded32(reg)
}

/// Extracts Apple's region suffix (e.g. `HN/A`, `LL/A`, `J/A`) from a part number like `MXYZ3HN/A`.
fn derive_region_from_model(model: &str) -> Option<String> {
    let slash = model.find('/')?;
    let before = &model[..slash];
    let after_digit = before.rfind(|c: char| c.is_ascii_digit()).map(|i| i + 1)?;
    let region = &model[after_digit..];
    region_info_property(region).map(|_| region.to_string())
}

impl IdentityProfile {
    /// Parses `identity-*` settings from a `xnuhost.conf` file (ignoring comments, blanks, `off`, and invalid entries).
    pub fn from_xnuhost_conf(text: &str) -> Self {
        let mut p = Self::default();
        for raw in text.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            if v.is_empty() || v.eq_ignore_ascii_case("off") {
                continue;
            }
            match k {
                "identity-serial" if serial_number_property(v).is_some() => p.serial = Some(v.to_string()),
                "identity-mlb" if mlb_property(v).is_some() => p.mlb = Some(v.to_string()),
                "identity-imei" if imei_property(v).is_some() => p.imei = Some(v.to_string()),
                "identity-model" if model_number_property(v).is_some() => p.model_number = Some(v.to_string()),
                "identity-region" if region_info_property(v).is_some() => p.region_info = Some(v.to_string()),
                "identity-regulatory-model" if regulatory_model_property(v).is_some() => {
                    p.regulatory_model_number = Some(v.to_string());
                }
                "identity-ecid" => {
                    let hex = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")).unwrap_or(v);
                    if let Ok(n) = u64::from_str_radix(hex, 16) {
                        if n != 0 {
                            p.ecid = Some(n);
                        }
                    }
                }
                "identity-udid-version" => {
                    if let Ok(n) = v.parse::<u32>() {
                        if n > 0 {
                            p.udid_version = Some(n);
                        }
                    }
                }
                _ => {}
            }
        }
        if p.region_info.is_none() {
            if let Some(ref model) = p.model_number {
                p.region_info = derive_region_from_model(model);
            }
        }
        p
    }

    /// Appends populated identity fields to `System/Library/Caches/idroid/identity` text (unknown keys are ignored
    /// safely by `ikernel`'s `identity.rs` parser while keeping full device identity inspectable on disk).
    pub fn append_identity_lines(&self, chip_id: u32, out: &mut String) {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if let Some(ref s) = self.serial {
            out.push_str(&format!("serial={s}\n"));
        }
        if let Some(ref m) = self.mlb {
            out.push_str(&format!("mlb={m}\n"));
        }
        if let Some(ref i) = self.imei {
            out.push_str(&format!("imei={i}\n"));
        }
        if let Some(ref m) = self.model_number {
            out.push_str(&format!("model_number={m}\n"));
        }
        if let Some(ref r) = self.region_info {
            out.push_str(&format!("region_info={r}\n"));
        }
        if let Some(ref r) = self.regulatory_model_number {
            out.push_str(&format!("regulatory_model_number={r}\n"));
        }
        if let Some(ecid) = self.ecid {
            out.push_str(&format!("ecid=0x{ecid:016X}\n"));
        }
        if let Some(v) = self.udid_version {
            out.push_str(&format!("udid_version={v}\n"));
        }
        if self.udid_version == Some(2) {
            let ecid = self.ecid.unwrap_or(0x001a_2b3c_4d5e_6f70);
            out.push_str(&format!("udid={chip_id:08X}-{ecid:016X}\n"));
        }
        if let Some(ref bb) = self.baseband_version {
            if !bb.is_empty() {
                out.push_str(&format!("baseband_version={bb}\n"));
            }
        }
    }
}

// Values iBoot would fill in from syscfg; anything else left as a placeholder is dropped.
fn default_fill(name: &str) -> Option<Vec<u8>> {
    match name {
        "serial-number" => Some(b"F2LXJ0NN0D27\0".to_vec()),
        "mlb-serial-number" => Some(b"C07D27000000000AB\0".to_vec()),
        "region-info" => Some(b"CH/A\0".to_vec()),
        "model-number" => Some(b"MPUX3\0".to_vec()),
        "regulatory-model-number" => Some(b"A2649\0".to_vec()),
        "config-number" => Some(vec![0u8; 16]),
        "unique-chip-id" => Some(u64(0x001a_2b3c_4d5e_6f70)),
        "chip-id" => Some(u32(0x8110)),
        "board-id" => Some(u32(0x0e)),
        "mac-address-wifi0" => Some(vec![0x02, 0xd2, 0x7a, 0x00, 0x00, 0x01]),
        "mac-address-bluetooth0" => Some(vec![0x02, 0xd2, 0x7a, 0x00, 0x00, 0x02]),
        "mac-address-ethernet0" => Some(vec![0x02, 0xd2, 0x7a, 0x00, 0x00, 0x03]),
        "local-mac-address" => Some(vec![0x02, 0xd2, 0x7a, 0x00, 0x00, 0x01]),
        _ => None,
    }
}

fn device_fill(kind: DeviceKind, name: &str) -> Option<Vec<u8>> {
    match kind {
        DeviceKind::Phone => None,
        DeviceKind::PhoneV54 => match name {
            // Hosted OneiOS userland/config/device-iphone18,2.toml + runtime/loader/src/machine.rs parity
            // for iPhone18,2 (V54AP, T8150): keeps IOPlatformUUID stable for existing private/xarts/*.gl.
            "chip-id" => Some(u32(0x8150)),
            "board-id" => Some(u32(0x0e)),
            "region-info" => Some(b"LL/A\0".to_vec()),
            "regulatory-model-number" => Some(b"A3257\0".to_vec()),
            _ => None,
        },
        DeviceKind::PhoneV68 => match name {
            // Experimental iPhone Duo (iPhone19,4, V68AP, T8160) syscfg placeholders for book-style foldables.
            "chip-id" => Some(u32(0x8160)),
            "board-id" => Some(u32(0x0e)),
            "region-info" => Some(b"LL/A\0".to_vec()),
            _ => None,
        },
        DeviceKind::Watch => match name {
            "chip-id" => Some(u32(0x8310)),
            "board-id" => Some(u32(0x08)),
            "regulatory-model-number" => Some(b"A2978\0".to_vec()),
            _ => None,
        },
        DeviceKind::Pad => match name {
            "serial-number" => Some(b"F2LXJ0NN0J31\0".to_vec()),
            "mlb-serial-number" => Some(b"C07J31000000000AB\0".to_vec()),
            "region-info" => Some(b"LL/A\0".to_vec()),
            "model-number" => Some(b"MK7M3\0".to_vec()),
            "regulatory-model-number" => Some(b"A2567\0".to_vec()),
            "board-id" => Some(u32(0x04)),
            _ => None,
        },
    }
}

// Properties XNU adds to device tree nodes at boot.
fn base_added(name: &str) -> Vec<Kv> {
    match name {
        "sep" => vec![kv("sepfw-loaded", Value::Data(u32(1)))],
        // iBoot writes the panel's UI scale here (3: @3x, 390 x 844 points on this panel);
        // MobileGestalt's main-screen-scale and with it every UIKit size come from it.
        "chosen" => vec![kv("display-scale", Value::Data(u32(3)))],
        _ => Vec::new(),
    }
}

fn phone_chosen_added() -> Vec<Kv> {
    vec![
        // The fuse state iBoot reports. The template has zeros; this is a production-fused
        // device that has been demoted (certificate production/secure, effective AP
        // production status 0). It is the closest real state to this environment, where
        // nothing enforces the secure boot chain, and it is the one in which the firmware
        // itself skips activation (mobileactivationd "hactivates"): there is no SEP identity
        // or baseband to activate, and without it SpringBoard treats the device as bricked
        // and stays in Setup.
        kv("certificate-production-status", Value::Data(u32(1))),
        kv("certificate-security-mode", Value::Data(u32(1))),
        kv("effective-production-status-ap", Value::Data(u32(0))),
        kv("effective-production-status-sep", Value::Data(u32(1))),
        kv("effective-security-mode-ap", Value::Data(u32(1))),
        kv("effective-security-mode-sep", Value::Data(u32(1))),
    ]
}

fn device_added(kind: DeviceKind, name: &str) -> Vec<Kv> {
    if name == "product" && kind == DeviceKind::PhoneV54 {
        // Hosted OneiOS machine.rs + device-iphone18,2.toml parity: our scanout surface is 8-bit sRGB
        // (matching OneiOSDisplay.cpp) and CoreUI/MobileGestalt need the Pro Max @3x phone artwork traits.
        return vec![
            kv("artwork-device-idiom", Value::Data(b"phone\0".to_vec())),
            kv("artwork-scale-factor", Value::Data(u32(3))),
            kv("artwork-device-subtype", Value::Data(u32(2868))),
            kv("artwork-display-gamut", Value::Data(b"sRGB\0".to_vec())),
            kv("island-notch-location", Value::Data(u32(144))),
        ];
    }
    if name == "product" && kind == DeviceKind::PhoneV68 {
        // Experimental iPhone Duo (V68AP): keep real DeviceTree subtype/notch traits when present, set sRGB @3x phone traits.
        return vec![
            kv("artwork-device-idiom", Value::Data(b"phone\0".to_vec())),
            kv("artwork-scale-factor", Value::Data(u32(3))),
            kv("artwork-display-gamut", Value::Data(b"sRGB\0".to_vec())),
        ];
    }
    if name != "chosen" {
        return Vec::new();
    }
    match kind {
        DeviceKind::Phone => phone_chosen_added(),
        DeviceKind::PhoneV54 | DeviceKind::PhoneV68 => {
            let mut chosen = phone_chosen_added();
            chosen.push(kv("display-scale", Value::Data(u32(3))));
            chosen.push(kv("display-rotation", Value::Data(u32(0))));
            chosen.push(kv("amfi-only-platform-code", Value::Data(u32(1))));
            chosen.push(kv("osenvironment", Value::Data(b"main\0".to_vec())));
            chosen.push(kv("crypto-hash-method", Value::Data(b"sha2-384\0".to_vec())));
            chosen
        }
        DeviceKind::Watch => vec![kv("display-scale", Value::Data(u32(2)))],
        DeviceKind::Pad => {
            let mut chosen = phone_chosen_added();
            chosen.push(kv("display-scale", Value::Data(u32(2))));
            chosen
        }
    }
}

fn dt_to_nodes(n: &DtNode, id: &mut Ids, kind: DeviceKind) -> RegNode {
    let mut props = VDict::default();
    for p in &n.props {
        if p.placeholder {
            if let Some(f) = device_fill(kind, &p.name).or_else(|| default_fill(&p.name)) {
                props.set(&p.name, Value::Data(f));
            }
            continue;
        }
        props.set(&p.name, Value::Data(p.value.clone()));
    }
    let name = match n.prop("name").map(cstr) {
        Some(s) if !s.is_empty() => s,
        _ => "device-tree".to_string(),
    };
    for e in base_added(&name) {
        props.set(e.k, e.v);
    }
    for e in device_added(kind, &name) {
        props.set(e.k, e.v);
    }
    if kind.is_ios27_oled_phone() {
        match name.as_str() {
            "product" => {
                // Hosted OneiOS machine.rs:498: strip Apple SoC exclaves flags absent on Android hosts.
                props.del("exclaves-enabled");
                props.del("has-exclaves");
                // Strip aod-default-disable so MobileGestalt's DeviceDisablesAODByDefault returns false.
                props.del("aod-default-disable");
                // V54AP sets front-cam-rotation-isp = 270 for its portrait-mounted square Charleston front
                // sensor; our camera bridge and V54/AVCaptureSession.plist deliver landscape front frames
                // (matching D27AP where this key is absent and FrontCameraRotationForISP defaults to 0).
                props.del("front-cam-rotation-isp");
                // MobileGestalt's HWModelDescriptionForCamera reads /product unique-model to resolve
                // CMCapture.framework/<TARGET>/AVCaptureSession.plist (stripping trailing "AP").
                // Real V54AP/V68AP DeviceTrees already include unique-model; guarantee it on stripped trees.
                if props.get("unique-model").is_none() {
                    let unique =
                        if kind == DeviceKind::PhoneV68 { b"V68AP\0".as_slice() } else { b"V54AP\0".as_slice() };
                    props.set("unique-model", Value::Data(unique.to_vec()));
                }
                // Guarantee OLED / Always-On Display and UDID-v2 capabilities (real trees already carry them).
                for (prop, val) in [
                    ("oled-display", 1u32),
                    ("supports-burnin-mitigation", 1u32),
                    ("always-on-time", 1u32),
                    ("udid-version", 2u32),
                ] {
                    if props.get(prop).is_none() {
                        props.set(prop, Value::Data(u32(val)));
                    }
                }
            }
            "disp0" => {
                // MobileGestalt 24B156 reads IODeviceTree:/arm-io/disp0 for DeviceSupportsAlwaysOnTime
                // (`always-on-time`), with DeviceSupportsAlwaysOnDisplay (`always-on-device`) and
                // DeviceSupportsAlwaysOnDisplayFlipbook (`always-on-device-flipbook`) fallbacks.
                // Real V54AP DeviceTree carries always-on-time=1; guarantee all three on stripped trees.
                for prop in ["always-on-time", "always-on-device", "always-on-device-flipbook"] {
                    if props.get(prop).is_none() {
                        props.set(prop, Value::Data(u32(1)));
                    }
                }
            }
            "defaults" => {
                // MobileGestalt AlwaysOnDisplayMaxMemory reads IODeviceTree:/defaults `aod-max-mem`
                // (real 24B156 V54AP DeviceTree value: 300).
                if props.get("aod-max-mem").is_none() {
                    props.set("aod-max-mem", Value::Data(u32(300)));
                }
            }
            "iopm" => {
                // MobileGestalt `aot-mode` reads IODeviceTree:/product/iopm (real 24B156 V54AP values:
                // aot-mode=13, aot-linger-time-ms=0).
                if props.get("aot-mode").is_none() {
                    props.set("aot-mode", Value::Data(u32(13)));
                }
                if props.get("aot-linger-time-ms").is_none() {
                    props.set("aot-linger-time-ms", Value::Data(u32(0)));
                }
            }
            _ => {}
        }
    }
    let mut r = RegNode {
        name,
        class: "IOService".into(),
        chain: BASE.iter().map(|s| (*s).into()).collect(),
        planes: 2,
        props,
        id: id.take(),
        children: Vec::new(),
    };
    for c in &n.children {
        let child_name = c.prop("name").map(cstr).unwrap_or_default();
        if REMOVED.contains(&child_name.as_str()) {
            continue;
        }
        r.children.push(dt_to_nodes(c, id, kind));
    }
    if kind.is_ios27_oled_phone() && r.name == "product" && !r.children.iter().any(|c| c.name == "iopm") {
        r.children.push(RegNode {
            name: "iopm".into(),
            class: "IOService".into(),
            chain: BASE.iter().map(|s| (*s).into()).collect(),
            planes: 2,
            props: VDict(vec![
                kv("name", Value::Data(b"iopm\0".to_vec())),
                kv("aot-mode", Value::Data(u32(13))),
                kv("aot-linger-time-ms", Value::Data(u32(0))),
            ]),
            id: id.take(),
            children: Vec::new(),
        });
    }
    r
}

// volumeUUID stands for a volume's UUID: made from the BSD name, the same every time.
fn volume_uuid(bsd: &str) -> String {
    let hash =
        bsd.as_bytes().iter().fold(0x811c9dc5u32, |hash, byte| (hash ^ u32::from(*byte)).wrapping_mul(0x01000193));
    format!("D27A{:08X}-0000-4000-8000-000000000001", hash % 0xffff_ffff)
}

pub fn camera_services(id: &mut Ids) -> Vec<RegNode> {
    use Value::{Bool, Dict, Num};
    vec![
        service(
            "iDroidPreviewScaler",
            "AppleM2ScalerCSCDriver",
            BASE,
            VDict(vec![kv(
                "IOSurfaceAcceleratorCapabilitiesDict",
                Dict(VDict(vec![
                    kv("IOSurfaceAcceleratorFilterHorizontalTapsCount", Num(2)),
                    kv("IOSurfaceAcceleratorFilterVerticalTapsCount", Num(2)),
                    kv("IOSurfaceAcceleratorFilterHorizontalPhasesCount", Num(256)),
                    kv("IOSurfaceAcceleratorFilterVerticalPhasesCount", Num(256)),
                    kv("IOSurfaceAcceleratorFilterCoefficientsPrePointBits", Num(2)),
                    kv("IOSurfaceAcceleratorFilterCoefficientsPostPointBits", Num(8)),
                    kv("IOSurfaceAcceleratorCapabilitiesSymmetricScaling", Bool(false)),
                    kv("IOSurfaceAcceleratorCapabilitiesMaxHUpscale", Num(4)),
                    kv("IOSurfaceAcceleratorCapabilitiesMaxVUpscale", Num(4)),
                    kv("IOSurfaceAcceleratorCapabilitiesMaxHDownscale", Num(4)),
                    kv("IOSurfaceAcceleratorCapabilitiesMaxVDownscale", Num(4)),
                    kv("IOSurfaceAcceleratorCapabilitiesMinSourceWidth", Num(2)),
                    kv("IOSurfaceAcceleratorCapabilitiesMinSourceHeight", Num(2)),
                    kv("IOSurfaceAcceleratorCapabilitiesMinDestWidth", Num(2)),
                    kv("IOSurfaceAcceleratorCapabilitiesMinDestHeight", Num(2)),
                ])),
            )]),
            id,
        ),
        service("iDroidCamera", "AppleCamera", BASE, VDict(vec![kv("FirmwareLoaded", Bool(true))]), id),
    ]
}

fn find_mut<'a>(n: &'a mut RegNode, name: &str) -> Option<&'a mut RegNode> {
    if n.name == name {
        return Some(n);
    }
    for c in &mut n.children {
        if let Some(found) = find_mut(c, name) {
            return Some(found);
        }
    }
    None
}

fn drop_named(n: &mut RegNode, name: &str) {
    n.children.retain(|c| c.name != name);
    for c in &mut n.children {
        drop_named(c, name);
    }
}

fn is_ext_display_subsystem(n: &RegNode) -> bool {
    let raw = match n.props.get("device_type") {
        Some(Value::Data(b)) | Some(Value::Str(b)) => b.as_slice(),
        _ => return false,
    };
    let trimmed = raw.strip_suffix(b"\0").unwrap_or(raw);
    trimmed == b"ext-display-subsystem"
}

fn drop_ext_display_subsystems(n: &mut RegNode) {
    n.children.retain(|c| !is_ext_display_subsystem(c));
    for c in &mut n.children {
        drop_ext_display_subsystems(c);
    }
}

pub fn build_registry(dt: &DtNode, camera: bool) -> RegNode {
    build_registry_with_identity(dt, camera, &IdentityProfile::default())
}

pub fn build_registry_with_identity(dt: &DtNode, camera: bool, profile: &IdentityProfile) -> RegNode {
    use Value::{Bool, Data, Dict, Num, U32};

    let mut id = Ids { next: 0x100000100 };
    let model_str = dt.prop("model").map(cstr).unwrap_or_default();
    let watch = model_str.starts_with("Watch");
    let kind = if watch {
        DeviceKind::Watch
    } else if model_str.starts_with("iPad") {
        DeviceKind::Pad
    } else if model_str == "iPhone18,2" {
        DeviceKind::PhoneV54
    } else if model_str == "iPhone19,4" {
        DeviceKind::PhoneV68
    } else {
        DeviceKind::Phone
    };
    let mut tree = dt_to_nodes(dt, &mut id, kind);

    // Apply per-device identity profile (serial, MLB, model-number, region, regulatory-model, ECID, UDID version).
    if let Some(p) = profile.serial.as_deref().and_then(serial_number_property) {
        tree.props.set("serial-number", Data(p));
    }
    if let Some(p) = profile.mlb.as_deref().and_then(mlb_property) {
        tree.props.set("mlb-serial-number", Data(p));
    }
    if let Some(p) = profile.model_number.as_deref().and_then(model_number_property) {
        tree.props.set("model-number", Data(p));
    }
    if let Some(p) = profile.region_info.as_deref().and_then(region_info_property) {
        tree.props.set("region-info", Data(p));
    }
    if let Some(p) = profile.regulatory_model_number.as_deref().and_then(regulatory_model_property) {
        tree.props.set("regulatory-model-number", Data(p));
    }
    if let Some(ecid) = profile.ecid {
        if let Some(chosen) = find_mut(&mut tree, "chosen") {
            chosen.props.set("unique-chip-id", Data(u64(ecid)));
        }
    }
    if let Some(udid_ver) = profile.udid_version {
        if let Some(product) = find_mut(&mut tree, "product") {
            product.props.set("udid-version", Data(u32(udid_ver)));
        }
    }

    // Only services the kernel implements (or that are harmless when present) are published:
    // a published service sends its clients down the hardware path.
    let mut services = vec![
        service(
            "IOResources",
            "IOResources",
            BASE,
            VDict(vec![kv("IOKit", Bool(true)), kv("IOBSD", Bool(true)), kv("IOConsoleUsers", Bool(true))]),
            &mut id,
        ),
        service("AppleMobileFileIntegrity", "AppleMobileFileIntegrity", BASE, VDict::default(), &mut id),
        service(
            "IOPMrootDomain",
            "IOPMrootDomain",
            BASE,
            VDict(vec![kv("SleepSupported", Bool(false)), kv("System Capabilities", Num(0x1f))]),
            &mut id,
        ),
        // IOSurface matches it by this name
        service("IOCoreSurfaceRoot", "IOSurfaceRoot", BASE, VDict::default(), &mut id),
        service("AppleSEPManager", "AppleSEPManager", BASE, VDict::default(), &mut id),
        service("AppleKeyStore", "AppleKeyStore", BASE, VDict::default(), &mut id),
    ];
    if camera {
        services.extend(camera_services(&mut id));
    }
    if kind.is_ios27_oled_phone() {
        // Hosted OneiOS drivers/haptics/OneiOSButtonHaptics.cpp parity: ButtonResolver (BRInterfaceAOP) and
        // Haptics.framework (HAButtonHapticsLoader) match AppleSPUHapticsAudioDriver for Power/Side button readiness.
        services.push(service(
            "AppleSPUHapticsAudioDriver",
            "AppleSPUHapticsAudioDriver",
            BASE,
            VDict(vec![kv("Button Haptics Asset Interface", Num(1))]),
            &mut id,
        ));
    }
    services.push(service("IOKitDiagnostics", "IOKitDiagnostics", BASE, VDict::default(), &mut id));
    services.push(service("IOUserServer", "IOUserServer", BASE, VDict::default(), &mut id));

    // Storage: the NVMe-backed APFS container and its volumes, as the boot sees them.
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
            "Baseband" => 0x80,
            "Update" => 0xc0,
            "xART" => 0x100,
            "Hardware" => 0x140,
            _ => 0,
        }
    };
    let volume =
        |id: &mut Ids, bsd: &str, role: &str, name: &str, writable: bool, sealed: bool, snapshot: &str| -> RegNode {
            let minor: u64 = bsd.rsplit('s').next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let sealed_str = if sealed { "Yes" } else { "No" };
            let props = VDict(vec![
                kv("BSD Name", v_str(bsd)),
                kv("RoleValue", Num(role_value(role))),
                kv("BSD Major", Num(1)),
                kv("BSD Minor", Num(minor + 3)),
                kv("Role", strs(&[role])),
                kv("FullName", v_str(name)),
                kv("UUID", v_str(volume_uuid(bsd))),
                kv("Content", v_str(APFS_CONTENT)),
                kv("Writable", Bool(writable)),
                kv("Sealed", v_str(sealed_str)),
                kv("Whole", Bool(false)),
                kv("Leaf", Bool(true)),
                kv("Removable", Bool(false)),
                kv("Ejectable", Bool(false)),
                kv("Encrypted", Bool(!sealed)),
                kv("Size", Num(4 << 30)),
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
                        kv("Role", strs(&[role])),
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

    let mut container = RegNode {
        name: "AppleAPFSContainer".into(),
        class: "AppleAPFSContainer".into(),
        chain: vec!["AppleAPFSContainer", "IOStorage", "IOService", "IORegistryEntry", "OSObject"]
            .into_iter()
            .map(Into::into)
            .collect(),
        planes: 1,
        id: id.take(),
        props: VDict(vec![
            kv("BSD Name", v_str("disk0s1")),
            kv("Content", v_str("EF57347C-0000-11AA-AA11-00306543ECAC")),
            kv("UUID", v_str("D27A0000-0000-4000-8000-0000000000C0")),
        ]),
        children: Vec::new(),
    };
    container.children = vec![
        volume(&mut id, "disk0s1s1", "System", "System", false, true, "com.apple.os.update-0000000000000000"),
        volume(&mut id, "disk0s1s2", "Data", "Data", true, false, ""),
        volume(&mut id, "disk0s1s3", "Preboot", "Preboot", true, false, ""),
        volume(&mut id, "disk0s1s4", "VM", "VM", true, false, ""),
        volume(&mut id, "disk0s1s5", "Update", "Update", true, false, ""),
        volume(&mut id, "disk0s1s6", "xART", "xART", true, false, ""),
        volume(&mut id, "disk0s1s7", "Hardware", "Hardware", true, false, ""),
    ];
    let physical = RegNode {
        name: "APPLE SSD".into(),
        class: "IOMedia".into(),
        chain: MEDIA.iter().map(|s| (*s).into()).collect(),
        planes: 1,
        id: id.take(),
        props: VDict(vec![
            kv("BSD Name", v_str("disk0")),
            kv("Whole", Bool(true)),
            kv("Size", Num(128 << 30)),
            kv("BSD Major", Num(1)),
            kv("BSD Minor", Num(0)),
            kv("Preferred Block Size", Num(4096)),
            kv("Content", v_str("GUID_partition_scheme")),
        ]),
        children: vec![RegNode {
            name: "Container".into(),
            class: "IOMedia".into(),
            chain: MEDIA.iter().map(|s| (*s).into()).collect(),
            planes: 1,
            id: id.take(),
            props: VDict(vec![
                kv("BSD Name", v_str("disk0s1")),
                kv("Content", v_str(APFS_CONTENT.replacen("41504653", "7C3457EF", 1))),
                kv("BSD Major", Num(1)),
                kv("BSD Minor", Num(1)),
                kv("Preferred Block Size", Num(4096)),
                kv("Whole", Bool(false)),
                kv("Size", Num(128 << 30)),
            ]),
            children: vec![container],
        }],
    };
    services.push(physical);

    // Input: touchscreen, buttons, motion sensors (non-watch), ringer (non-watch).
    services.push(hid_service(
        &mut id,
        "touchscreen",
        "Touchscreen",
        0x0d,
        0x04,
        VDict(vec![kv("DisplayIntegrated", Bool(true))]),
    ));
    services.push(hid_service(&mut id, "buttons", "Buttons", 0x0c, 0x01, VDict::default()));
    if !watch {
        services.extend(motion_services(&mut id));
        services.push(ringer_service(&mut id));
    }

    services.push(battery_service(&mut id));

    // One Data volume holds everything here: without the separate User volume (and the
    // sessions restore binds to it) the tree must not announce the split layout, or
    // usermanagerd refuses to boot with no user sessions.
    if let Some(fs) = find_mut(&mut tree, "filesystems") {
        fs.props.del("e-apfs");
    }
    // No Wi-Fi chip or physical baseband PCIe hardware is emulated: drop raw wlan and baseband nodes.
    drop_named(&mut tree, "wlan");
    drop_named(&mut tree, "baseband");
    // No external display pipeline is emulated: drop dispext* and its DART nodes (matching macos.rs) so
    // IOMobileFramebuffer.framework (_iomfb_populate_all_display_infos) does not count an unbacked
    // "ext-display-subsystem" under IODeviceTree:/arm-io and stall backboardd for 30 s.
    drop_named(&mut tree, "dispext0");
    drop_named(&mut tree, "dispext1");
    drop_named(&mut tree, "dart-dispext0");
    drop_named(&mut tree, "dart-dispext1");
    drop_ext_display_subsystems(&mut tree);
    // Re-add a clean minimal /baseband identity node (no `compatible`, matching hosted machine.rs:893-917 so no
    // missing hardware driver matches it) whenever IMEI or baseband firmware version is configured.
    if profile.imei.is_some() || profile.baseband_version.is_some() {
        let mut bb_props = VDict(vec![kv("name", Data(b"baseband\0".to_vec())), kv("imeisv", Data(u32(14)))]);
        if let Some(imei_bytes) = profile.imei.as_deref().and_then(imei_property) {
            bb_props.set("device-imei", Data(imei_bytes));
        }
        if let Some(ref ver) = profile.baseband_version {
            if !ver.is_empty() {
                let mut z = ver.as_bytes().to_vec();
                z.push(0);
                bb_props.set("baseband-firmware-version", Data(z.clone()));
                bb_props.set("firmware-version", Data(z));
            }
        }
        tree.children.push(RegNode {
            name: "baseband".into(),
            class: "IOService".into(),
            chain: BASE.iter().map(|s| (*s).into()).collect(),
            planes: 2,
            props: bb_props,
            id: id.take(),
            children: Vec::new(),
        });
    }
    if kind.is_ios27_oled_phone() && find_mut(&mut tree, "defaults").is_none() {
        // Ensure /defaults exists with aod-max-mem (300, matching 24B156 V54AP) even on stripped test trees.
        tree.children.push(RegNode {
            name: "defaults".into(),
            class: "IOService".into(),
            chain: BASE.iter().map(|s| (*s).into()).collect(),
            planes: 2,
            props: VDict(vec![kv("name", Data(b"defaults\0".to_vec())), kv("aod-max-mem", Data(u32(300)))]),
            id: id.take(),
            children: Vec::new(),
        });
    }
    // Display: the framebuffer service sits on the DeviceTree's display pipe (disp0).
    if let Some(disp0) = find_mut(&mut tree, "disp0") {
        let mut fb_props = VDict(vec![
            kv("IOClass", v_str("IOMobileFramebufferShim")),
            kv("IOProviderClass", v_str("AppleARMIODevice")),
            kv("IOUserClientClass", v_str("IOMobileFramebufferUserClient")),
            kv("IOMFBDisplayExternal", Bool(false)),
            // Hosted OneiOSDisplay.cpp SDR/linear display-pipe parity: keeps QuartzCore off 10-bit
            // extended-range / compressed multi-plane framebuffers and aligns linear surfaces to
            // ikernel-gpuhost's 256-byte row alignment.
            kv("IOMFBSupportsICC", Bool(false)),
            kv("IOMFBNumLayers", Dict(VDict(vec![kv("MaxNumLayers", U32(1)), kv("FullFrameRequired", Bool(true))]))),
            kv("IOMFBCompressionSupport", U32(0)),
            kv(
                "DisplayPipeStrideRequirements",
                Dict(VDict(vec![kv("StrideLinearHorizontal", U32(256)), kv("StrideLinearVertical", U32(256))])),
            ),
            kv("DisplayPipePlaneBaseAlignment", Dict(VDict(vec![kv("PlaneBaseAlignmentLinear", U32(256))]))),
        ]);
        if kind.is_ios27_oled_phone() {
            // QuartzCore CA::WindowServer::AppleDisplay::AppleDisplay reads `SupportsAOTPowerSaving` via
            // IOMobileFramebufferCopyProperty for OLED Always-On Display.
            // Do NOT set `"primary"` on IOMobileFramebufferShim: in iOS 27 (24B156) IOMobileFramebuffer.framework,
            // `_isServicingInternalSecondary` reads IORegistry key `"primary"` with CFNumberGetValue (which coerces
            // kCFBooleanTrue to 1 via -[__NSCFBoolean _getValue:forType:]), renaming the display from `"primary"` to
            // `"primary-1"` (`is_internal_secondary = 1`) so IOMobileFramebufferGetMainDisplay returns kIOReturnNoDevice
            // and QuartzCore publishes zero displays (`SpringBoard: Invalid condition not satisfying: mainDisplay`).
            fb_props.set("SupportsAOTPowerSaving", Bool(true));
        }
        disp0.children.push(RegNode {
            name: "disp0".into(),
            class: "IOMobileFramebufferShim".into(),
            chain: cat(BASE, &["IOMobileFramebufferShim", "IOMobileFramebuffer"]),
            planes: 1,
            id: id.take(),
            props: fb_props,
            children: Vec::new(),
        });
    }
    if lcd(dt) {
        if let Some(node) = find_mut(&mut tree, "backlight") {
            let svc = backlight_service(node, &mut id, false);
            node.children.push(svc);
        }
    } else if kind.is_ios27_oled_phone() {
        // Hosted OneiOS drivers/brightness/OneiOSBacklight.cpp parity: publish AppleARMBacklight on V54AP/V68AP so
        // CoreBrightness (BCAppleBacklightBrtControl) and Settings -> Display & Brightness initialize cleanly.
        if let Some(node) = find_mut(&mut tree, "backlight") {
            let svc = backlight_service(node, &mut id, true);
            node.children.push(svc);
        } else {
            let empty = RegNode {
                name: "backlight".into(),
                class: "IOService".into(),
                chain: BASE.iter().map(|s| (*s).into()).collect(),
                planes: 2,
                props: VDict::default(),
                id: 0,
                children: Vec::new(),
            };
            services.push(backlight_service(&empty, &mut id, true));
        }
    }

    // The platform expert is named after the board and carries the device tree root's model
    // and compatible; a tree without them is taken for the phone's.
    let mut model = b"iPhone14,7\0".to_vec();
    let mut compatible = b"D27AP\0iPhone14,7\0AppleARM\0".to_vec();
    let mut board = "D27AP".to_string();
    if let Some(m) = dt.prop("model") {
        if m.len() > 1 {
            model = m.to_vec();
        }
    }
    if let Some(c) = dt.prop("compatible") {
        if c.len() > 1 {
            compatible = c.to_vec();
            board = cstr(c);
        }
    }
    let platform_serial = profile.serial.as_deref().unwrap_or("F2LXJ0NN0D27");
    let platform = RegNode {
        name: board,
        class: "AppleARMPE".into(),
        chain: vec!["AppleARMPE", "IOPlatformExpert", "IOService", "IORegistryEntry", "OSObject"]
            .into_iter()
            .map(Into::into)
            .collect(),
        planes: 1,
        id: id.take(),
        props: VDict(vec![
            kv("IOPlatformSerialNumber", v_str(platform_serial)),
            kv("IOPlatformUUID", v_str("6B0E3C9A-1D27-4F2A-9C11-D27A00000001")),
            kv("model", Data(model)),
            kv("compatible", Data(compatible)),
            kv("IOPolledInterface", v_str("")),
        ]),
        children: services,
    };
    RegNode {
        name: "Root".into(),
        class: "IORegistryEntry".into(),
        chain: vec!["IORegistryEntry".into(), "OSObject".into()],
        planes: 3,
        id: 0x100000100 - 1,
        props: VDict(vec![
            kv("IOKitBuildVersion", v_str("Darwin Kernel Version 27.2.0")),
            kv("OSKernelCPUType", U32(0x0100000c)),
            kv("OSKernelCPUSubtype", U32(2)),
            kv(
                "IORegistryPlanes",
                Dict(VDict(vec![kv("IOService", v_str("IOService")), kv("IODeviceTree", v_str("IODeviceTree"))])),
            ),
        ]),
        children: vec![platform, tree],
    }
}

// lcd says whether the tree's panel is lit from behind (an iPad mini's), not one whose
// pixels light themselves (the phone's, the watch's).
fn lcd(dt: &DtNode) -> bool {
    for c in &dt.children {
        if c.prop("name").map(cstr).as_deref() == Some("backlight") {
            return c.prop("milliAmps2DACTablePart1").is_some();
        }
    }
    false
}

fn backlight_marketing_table(least: u64, most: u64) -> Vec<u8> {
    // 17-point squared nits table matching hosted drivers/brightness/OneiOSBacklight.cpp (OBL_TABLE_POINTS = 17).
    let mut out = Vec::with_capacity(17 * 4);
    for i in 0..17u64 {
        let nits = ((most * i * i) / (16 * 16)).max(least);
        out.extend_from_slice(&(nits as u32).to_le_bytes());
    }
    out
}

fn backlight_service(node: &RegNode, id: &mut Ids, oled_defaults: bool) -> RegNode {
    use Value::{Bool, Data, Dict, Num};

    let fixed = |name: &str| -> u64 {
        match node.props.get(name) {
            Some(Data(d)) if d.len() == 4 => u64::from(u32::from_le_bytes(d.as_slice().try_into().unwrap())),
            _ => 0,
        }
    };
    let (mut most, mut mid, mut least) = (fixed("LmaxProduct"), fixed("LmidProduct"), fixed("LminProduct"));
    let (mut max_cur, mut mid_cur) = (fixed("calibratedMaxCurrent"), fixed("calibratedMidCurrent"));
    if oled_defaults {
        if most == 0 {
            most = 500 << 16;
        }
        if mid == 0 {
            mid = 140 << 16;
        }
        if least == 0 {
            least = 2 << 16;
        }
        if max_cur == 0 {
            max_cur = 20 << 16;
        }
        if mid_cur == 0 {
            mid_cur = 10 << 16;
        }
    }
    let level = |min: u64, max: u64, v: u64| -> Value {
        Dict(VDict(vec![kv("min", Num(min)), kv("max", Num(max)), kv("value", Num(v))]))
    };
    let milli = |f: u64| -> u64 { (f * 1000) >> 16 };
    let mut props = VDict(vec![
        kv("IOProviderClass", v_str("AppleARMIODevice")),
        kv("backlight-control", Bool(true)),
        kv(
            "IODisplayParameters",
            Dict(VDict(vec![
                kv("brightness", level(0, 0x10000, 0x8000)),
                kv("BrightnessMilliNits", level(milli(least), milli(most), milli(mid))),
                kv("BrightnessMicroAmps", level(0, milli(max_cur), milli(mid_cur))),
            ])),
        ),
        kv(
            "backlight-calibration-parameters",
            Dict(VDict(vec![
                kv("lMaxProduct", Num(most)),
                kv("lMidProduct", Num(mid)),
                kv("lMinProduct", Num(least)),
                kv("lMaxPanel", Num(most)),
                kv("lMidPanel", Num(mid)),
                kv("lMinPanel", Num(least)),
                kv("milliAmps2NitsScaleFactor", Num(1 << 16)),
            ])),
        ),
    ]);
    if oled_defaults {
        props.set("max-nits", Num(most));
        props.set("min-nits", Num(least));
        props.set("brightness-nits", Num(mid));
        props.set("LmaxProduct", Data(u32(most as u32)));
        props.set("LmidProduct", Num(mid >> 16));
        props.set("LminProduct", Num(least >> 16));
        props.set("backlight-marketing-table", Data(backlight_marketing_table(least, most)));
    }
    service("AppleARMBacklight", "AppleARMBacklight", BASE, props, id)
}

pub fn battery_service(id: &mut Ids) -> RegNode {
    use Value::{Bool, Dict, Num};
    let chain = ["IOPMPowerSource", "IOService", "IORegistryEntry", "OSObject"];
    service(
        "AppleSmartBattery",
        "AppleSmartBattery",
        &chain,
        VDict(vec![
            kv("IOUserClientClass", v_str("AppleSmartBatteryManagerUserClient")),
            kv("BatteryInstalled", Bool(false)),
            kv("ExternalConnected", Bool(false)),
            kv("AppleRawExternalConnected", Bool(false)),
            kv("ExternalChargeCapable", Bool(false)),
            kv("IsCharging", Bool(false)),
            kv("FullyCharged", Bool(false)),
            kv("AtCriticalLevel", Bool(false)),
            kv("CurrentCapacity", Num(0)),
            kv("MaxCapacity", Num(100)),
            kv("AppleRawCurrentCapacity", Num(0)),
            kv("AppleRawMaxCapacity", Num(3279)),
            kv("NominalChargeCapacity", Num(3279)),
            kv("DesignCapacity", Num(3279)),
            kv("Voltage", Num(0)),
            kv("Amperage", Num(0)),
            kv("InstantAmperage", Num(0)),
            kv("Temperature", Num(0)),
            kv("CycleCount", Num(0)),
            kv(
                "BatteryData",
                Dict(VDict(vec![
                    kv("DesignCapacity", Num(3279)),
                    kv("NominalChargeCapacity", Num(3279)),
                    kv("FullAvailableCapacity", Num(3279)),
                    kv("AppleRawMaxCapacity", Num(3279)),
                    kv("AppleRawCurrentCapacity", Num(0)),
                    kv("StateOfCharge", Num(0)),
                    kv("Voltage", Num(0)),
                    kv("CycleCount", Num(0)),
                ])),
            ),
            // Stable synthetic serial: Android's gauge does not report a battery serial.
            kv("Serial", v_str("IDROIDBATTERY001")),
        ]),
        id,
    )
}

// Motion: the AOP's sensors with the usage pairs the DeviceTree gives them, plus device motion
// and device orientation.
pub fn motion_services(id: &mut Ids) -> Vec<RegNode> {
    vec![
        hid_service(id, "accel", "Accelerometer", 0xff00, 0x03, VDict::default()),
        hid_service(id, "gyro", "Gyro", 0xff00, 0x09, VDict::default()),
        hid_service(id, "compass", "Compass", 0xff00, 0x0a, VDict::default()),
        hid_service(
            id,
            "devicemotion",
            "Device Motion",
            0xff0c,
            0x05,
            VDict(vec![kv(
                "IOCFPlugInTypes",
                Value::Dict(VDict(vec![kv(
                    "0B842ADD-C395-4352-95F6-6585EB515623",
                    v_str("IOHIDFamily.kext/PlugIns/IOHIDLib.plugin"),
                )])),
            )]),
        ),
        hid_service(id, "orientation", "Device Orientation", 0x20, 0x8a, VDict::default()),
    ]
}

// The ring/silent switch: a telephony device whose Ringer key (0x2E) is down at ring.
pub fn ringer_service(id: &mut Ids) -> RegNode {
    hid_service(id, "ringer", "Ringer", 0x0b, 0x01, VDict::default())
}

pub(crate) const S_DICT: u32 = 0x01000000;
pub(crate) const S_ARRAY: u32 = 0x02000000;
pub(crate) const S_NUMBER: u32 = 0x04000000;
pub(crate) const S_SYMBOL: u32 = 0x08000000;
pub(crate) const S_STRING: u32 = 0x09000000;
pub(crate) const S_DATA: u32 = 0x0a000000;
pub(crate) const S_BOOL: u32 = 0x0b000000;
pub(crate) const S_END: u32 = 0x80000000;

struct Ser {
    out: Vec<u8>,
}

impl Ser {
    fn word(&mut self, w: u32) {
        self.out.extend_from_slice(&w.to_le_bytes());
    }

    fn bytes(&mut self, b: &[u8]) {
        self.out.extend_from_slice(b);
        self.out.resize(self.out.len().next_multiple_of(4), 0);
    }

    fn value(&mut self, v: &Value, last: bool) {
        let end = if last { S_END } else { 0 };
        match v {
            Value::Str(bytes) => {
                self.word(S_STRING | end | bytes.len() as u32);
                self.bytes(bytes);
            }
            Value::Data(bytes) => {
                self.word(S_DATA | end | bytes.len() as u32);
                self.bytes(bytes);
            }
            Value::Num(n) | Value::U32(n) => {
                let width = if matches!(v, Value::Num(_)) { 64 } else { 32 };
                self.word(S_NUMBER | end | width);
                self.out.extend_from_slice(&n.to_le_bytes());
            }
            Value::Bool(b) => self.word(S_BOOL | end | u32::from(*b)),
            Value::Dict(d) => {
                self.word(S_DICT | end | d.0.len() as u32);
                for (i, entry) in d.0.iter().enumerate() {
                    let mut key = entry.k.clone();
                    key.push(0);
                    self.word(S_SYMBOL | key.len() as u32);
                    self.bytes(&key);
                    self.value(&entry.v, i + 1 == d.0.len());
                }
            }
            Value::Array(a) => {
                self.word(S_ARRAY | end | a.len() as u32);
                for (i, item) in a.iter().enumerate() {
                    self.value(item, i + 1 == a.len());
                }
            }
        }
    }
}

pub fn serialize_registry(root: &Value) -> Vec<u8> {
    let mut s = Ser { out: vec![0xd3, 0, 0, 0] };
    s.value(root, true);
    s.out
}

pub fn read_device_tree(path: &Path) -> Result<(DtNode, Vec<u8>)> {
    let raw = read_file(path)?;
    let dt = if raw.first() == Some(&0x30) { parse_dt(&im4p_payload(&raw)?)? } else { parse_dt(&raw)? };
    Ok((dt, raw))
}

// make_registry turns the device's DeviceTree (an IM4P, or its payload) into registry.bin.
pub fn make_registry(devicetree: &Path, out: &Path, camera: bool) -> Result<()> {
    let (dt, _) = read_device_tree(devicetree)?;
    let reg = if crate::macos::is_mac_tree(&dt) {
        crate::macos::build_mac_registry(&dt)
    } else {
        build_registry(&dt, camera)
    };
    write_file(out, &serialize_registry(&node_value(&reg)), 0o644)
}

pub const REGISTRY_VERSION: &str = "7\n";
pub const WATCH_REGISTRY_VERSION: &str = "3.1\n";
pub const MAC_REGISTRY_VERSION: &str = "mac-1\n";
pub const PAD_REGISTRY_VERSION: &str = "1\n";

fn stamp_for(dt: &DtNode) -> &'static str {
    let model = dt.prop("model").unwrap_or_default();
    if model.starts_with(b"Watch") {
        WATCH_REGISTRY_VERSION
    } else if model.starts_with(b"Mac") {
        MAC_REGISTRY_VERSION
    } else if model.starts_with(b"iPad") {
        PAD_REGISTRY_VERSION
    } else {
        REGISTRY_VERSION
    }
}

pub const REGISTRY_DIR: &str = "System/Library/Caches/idroid";
pub const REGISTRY_FILE: &str = "registry.bin";
pub const REGISTRY_STAMP: &str = "registry.version";
pub const REGISTRY_TREE: &str = "DeviceTree";

// refresh_registry makes the root's registry again when an older fwprep made it: from the
// kept device tree, from a downloaded tree, or by updating the battery service in place.
pub fn refresh_registry(root: &Path, tree: &Path) -> Result<bool> {
    let dir = root.join(REGISTRY_DIR);
    let stamp_res = read_file(dir.join(REGISTRY_STAMP));
    let (stamp, stamp_ok) = match stamp_res {
        Ok(b) => (b, true),
        Err(e) if e.is_not_exist() => (Vec::new(), false),
        Err(e) => return Err(e),
    };
    match read_device_tree(&dir.join(REGISTRY_TREE)) {
        Ok((dt, _)) => {
            if stamp == stamp_for(&dt).as_bytes() {
                return Ok(false);
            }
            write_registry(&dir, &dt, None)?;
            Ok(true)
        }
        Err(kept_err) => {
            if stamp_ok && stamp == REGISTRY_VERSION.as_bytes() {
                return Ok(false);
            }
            if !tree.as_os_str().is_empty() {
                install_registry(root, tree)?;
                return Ok(true);
            }
            if !kept_err.is_not_exist() {
                return Err(kept_err.wrap("read retained device tree"));
            }
            match stamp.as_slice() {
                b"" | b"1\n" | b"2\n" | b"3\n" | b"4\n" | b"5\n" => {
                    crate::registry_migrate::migrate_registry(&dir)?;
                    Ok(true)
                }
                _ => Err(errorf!(
                    "cannot migrate registry version {} without its device tree",
                    quote(&String::from_utf8_lossy(&stamp))
                )),
            }
        }
    }
}

// install_registry makes the root's registry from the device tree, and keeps the tree and
// the version beside it.
pub fn install_registry(root: &Path, tree: &Path) -> Result<()> {
    let (dt, raw) = read_device_tree(tree)?;
    let dir = root.join(REGISTRY_DIR);
    mkdir_all(&dir, 0o755)?;
    write_registry(&dir, &dt, Some(&raw))
}

pub fn write_registry(dir: &Path, dt: &DtNode, keep_tree: Option<&[u8]>) -> Result<()> {
    if let Some(raw) = keep_tree {
        write_file_atomic(dir.join(REGISTRY_TREE), raw)?;
    }
    crate::identity::write_identity(dir, dt)?;
    let reg =
        if crate::macos::is_mac_tree(dt) { crate::macos::build_mac_registry(dt) } else { build_registry(dt, false) };
    write_registry_and_stamp(dir, &node_value(&reg), stamp_for(dt))
}

pub fn write_registry_and_stamp(dir: &Path, v: &Value, stamp: &str) -> Result<()> {
    write_file_atomic(dir.join(REGISTRY_FILE), &serialize_registry(v))?;
    write_file_atomic(dir.join(REGISTRY_STAMP), stamp.as_bytes())
}

pub fn registry_cmd(args: &[String]) -> Result<()> {
    let mut fl = FlagSet::new("registry");
    fl.string("root", "", "the root whose registry to make again if an older fwprep made it");
    fl.bool("camera", false, "include the experimental D27 camera and preview scaler in an output registry");
    fl.parse(args)?;
    let root = fl.get_str("root");
    let camera = fl.get_bool("camera");
    if !root.is_empty() {
        if camera || fl.narg() > 1 {
            return Err(Error::Usage);
        }
        let tree = fl.arg(0);
        if refresh_registry(Path::new(&root), Path::new(&tree))? {
            println!("registry: made again");
        }
        return Ok(());
    }
    if fl.narg() != 2 {
        return Err(Error::Usage);
    }
    make_registry(Path::new(&fl.arg(0)), Path::new(&fl.arg(1)), camera)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry_migrate::{registry_nodes, RegistryReader};
    use crate::util::testutil::TempDir;
    use std::collections::HashMap;

    // A device tree of one node: its name.
    fn tiny_tree() -> Vec<u8> {
        let mut b = u32(1);
        b.extend_from_slice(&u32(0));
        let mut name = [0u8; 32];
        name[..4].copy_from_slice(b"name");
        b.extend_from_slice(&name);
        b.extend_from_slice(&u32(12));
        b.extend_from_slice(b"device-tree\0");
        b
    }

    #[test]
    fn test_refresh_registry() {
        let root_dir = TempDir::new();
        let root = root_dir.path();
        let dir = root.join(REGISTRY_DIR);
        let tree_dir = TempDir::new();
        let tree = tree_dir.join("DeviceTree.d27ap.im4p");
        write_file(&tree, &tiny_tree(), 0o644).unwrap();

        // A root without a device tree or an existing registry cannot be refreshed.
        assert!(refresh_registry(root, Path::new("")).is_err(), "refresh without a device tree succeeded");

        // A root made before the stamp: made again from the tree given, which it keeps.
        assert!(refresh_registry(root, &tree).unwrap(), "first refresh should make registry");
        for f in [REGISTRY_FILE, REGISTRY_STAMP, REGISTRY_TREE] {
            assert!(dir.join(f).exists(), "{f} missing");
        }

        // Up to date: nothing to do.
        assert!(!refresh_registry(root, Path::new("")).unwrap(), "second refresh should do nothing");

        // An older version's: made again from the kept tree.
        write_file(dir.join(REGISTRY_STAMP), b"0\n", 0o644).unwrap();
        assert!(refresh_registry(root, Path::new("")).unwrap(), "stale refresh should make registry");
        assert_eq!(read_file(dir.join(REGISTRY_STAMP)).unwrap(), REGISTRY_VERSION.as_bytes());
    }

    #[test]
    fn test_refresh_with_truncated_retained_tree() {
        let root_dir = TempDir::new();
        let root = root_dir.path();
        let dir = root.join(REGISTRY_DIR);
        let tree_dir = TempDir::new();
        let tree = tree_dir.join("DeviceTree.d27ap.im4p");
        let original = tiny_tree();
        write_file(&tree, &original, 0o644).unwrap();
        install_registry(root, &tree).unwrap();

        let stamp = dir.join(REGISTRY_STAMP);
        write_file(&stamp, b"2\n", 0o644).unwrap();
        let kept = dir.join(REGISTRY_TREE);
        write_file(&kept, &original[..10], 0o644).unwrap();

        assert!(refresh_registry(root, Path::new("")).is_err(), "refresh accepted a truncated retained tree");
        assert_eq!(read_file(&stamp).unwrap(), b"2\n", "failed refresh changed the stamp");

        assert!(refresh_registry(root, &tree).unwrap(), "fallback refresh should succeed");
        assert_eq!(read_file(&kept).unwrap(), original, "retained tree was not repaired");
        assert_eq!(read_file(&stamp).unwrap(), REGISTRY_VERSION.as_bytes());
    }

    #[test]
    fn test_migrate_legacy_battery_registry() {
        struct Case<'a> {
            name: &'a str,
            stamp: &'a str,
            has_battery: bool,
            motion: &'a [&'a str],
        }
        let cases = [
            Case { name: "local IPSW without a version", stamp: "", has_battery: false, motion: &[] },
            Case { name: "version 2 without a retained tree", stamp: "2\n", has_battery: true, motion: &[] },
            Case { name: "version 3 without a retained tree", stamp: "3\n", has_battery: true, motion: &[] },
            Case {
                name: "version 4 without a retained tree",
                stamp: "4\n",
                has_battery: true,
                motion: &["accel", "gyro", "compass"],
            },
        ];

        for tc in cases {
            let root_dir = TempDir::new();
            let root = root_dir.path();
            let dir = root.join(REGISTRY_DIR);
            mkdir_all(&dir, 0o755).unwrap();
            let dt = parse_dt(&tiny_tree()).unwrap();
            let mut legacy = build_registry(&dt, false);
            let motion_names: Vec<String> = motion_services(&mut Ids::default()).into_iter().map(|m| m.name).collect();
            let platform = &mut legacy.children[0];
            platform.children.retain(|svc| {
                let is_motion = motion_names.iter().any(|m| m == &svc.name);
                !is_motion || tc.motion.contains(&svc.name.as_str())
            });
            let mut battery_id = 0u64;
            if let Some(pos) = platform.children.iter().position(|s| s.class == "AppleSmartBattery") {
                if tc.has_battery {
                    battery_id = platform.children[pos].id;
                    platform.children[pos].props.set("Serial", v_str("legacy-serial"));
                } else {
                    platform.children.remove(pos);
                }
            }
            let path = dir.join(REGISTRY_FILE);
            write_file(&path, &serialize_registry(&node_value(&legacy)), 0o644).unwrap();
            if !tc.stamp.is_empty() {
                write_file(dir.join(REGISTRY_STAMP), tc.stamp.as_bytes(), 0o644).unwrap();
            }

            assert!(refresh_registry(root, Path::new("")).unwrap(), "{}: migration failed", tc.name);

            let b = read_file(&path).unwrap();
            let mut r = RegistryReader::new(&b[4..]);
            let migrated = r.value(0).unwrap();
            let (_, children) = registry_nodes(&migrated).unwrap();
            assert_eq!(
                serialize_registry(&children[1]),
                serialize_registry(&node_value(&legacy.children[1])),
                "{}: migration changed the device tree",
                tc.name
            );
            let (_, services) = registry_nodes(&children[0]).unwrap();
            let mut found = 0usize;
            let mut motion_counts: HashMap<Vec<u8>, usize> = HashMap::new();
            for svc in services {
                let (node, _) = registry_nodes(svc).unwrap();
                let class = node.get("class");
                if let Some(Value::Str(name)) = node.get("name") {
                    *motion_counts.entry(name.clone()).or_insert(0) += 1;
                }
                if class != Some(&v_str("AppleSmartBattery")) {
                    continue;
                }
                found += 1;
                let id = node.get("id");
                let props = match node.get("props") {
                    Some(Value::Dict(d)) => d,
                    other => panic!("{}: unexpected props {other:?}", tc.name),
                };
                let serial = props.get("Serial");
                assert_eq!(serial, Some(&v_str("IDROIDBATTERY001")), "{}: unexpected battery serial", tc.name);
                if tc.has_battery {
                    assert_eq!(id, Some(&Value::Num(battery_id)), "{}: battery id changed", tc.name);
                }
            }
            assert_eq!(found, 1, "{}: found {found} battery services", tc.name);
            for name in ["accel", "gyro", "compass", "devicemotion", "orientation"] {
                assert_eq!(
                    motion_counts.get(name.as_bytes()).copied().unwrap_or(0),
                    1,
                    "{}: wrong count for {name}",
                    tc.name
                );
            }
            assert!(!refresh_registry(root, Path::new("")).unwrap(), "{}: second refresh should do nothing", tc.name);
        }
    }

    #[test]
    fn test_fuse_state_is_the_phones_alone() {
        let tree = |model: &str| DtNode {
            props: vec![DtProp { name: "model".into(), value: format!("{model}\0").into_bytes(), placeholder: false }],
            children: vec![DtNode {
                props: vec![
                    DtProp { name: "name".into(), value: b"chosen\0".to_vec(), placeholder: false },
                    DtProp { name: "effective-production-status-ap".into(), value: u32(1), placeholder: false },
                ],
                children: Vec::new(),
            }],
        };
        fn find<'a>(n: &'a RegNode, name: &str) -> Option<&'a RegNode> {
            if n.name == name {
                return Some(n);
            }
            n.children.iter().find_map(|c| find(c, name))
        }
        let chosen = |model: &str| {
            let reg = build_registry(&tree(model), false);
            find(&reg, "chosen").unwrap_or_else(|| panic!("{model}: no chosen")).props.clone()
        };

        let phone = chosen("iPhone14,7");
        let watch = chosen("Watch7,1");
        assert_eq!(phone.get("effective-production-status-ap"), Some(&Value::Data(u32(0))));
        assert!(phone.get("certificate-production-status").is_some());
        assert_eq!(watch.get("effective-production-status-ap"), Some(&Value::Data(u32(1))));
        assert!(watch.get("certificate-production-status").is_none());
        assert_eq!(watch.get("display-scale"), Some(&Value::Data(u32(2))));

        // An iPad has the phone's fuse state (SpringBoard, and an activation to be past) at @2x.
        let pad = chosen("iPad14,1");
        assert_eq!(pad.get("effective-production-status-ap"), Some(&Value::Data(u32(0))));
        assert_eq!(pad.get("display-scale"), Some(&Value::Data(u32(2))));
        assert_eq!(chosen("iPhone14,7").get("display-scale"), Some(&Value::Data(u32(3))));
    }

    #[test]
    fn test_motion_services_are_the_phones_alone() {
        let tree = |model: &str| DtNode {
            props: vec![DtProp { name: "model".into(), value: format!("{model}\0").into_bytes(), placeholder: false }],
            children: Vec::new(),
        };
        let motion = motion_services(&mut Ids::default());
        fn count(n: &RegNode, motion: &[RegNode]) -> usize {
            let mut c = usize::from(motion.iter().any(|m| m.name == n.name && m.class == n.class));
            for child in &n.children {
                c += count(child, motion);
            }
            c
        }
        let want = motion.len();
        assert_eq!(count(&build_registry(&tree("iPhone14,7"), false), &motion), want);
        assert_eq!(count(&build_registry(&tree("Watch7,1"), false), &motion), 0);
        assert_eq!(count(&build_registry(&tree("iPad14,1"), false), &motion), want);
    }

    #[test]
    fn test_backlight_driver_is_the_lit_panels_alone() {
        let tree = |model: &str, lit: bool| {
            let mut light = DtNode {
                props: vec![
                    DtProp { name: "name".into(), value: b"backlight\0".to_vec(), placeholder: false },
                    DtProp { name: "LmaxProduct".into(), value: u32(500 << 16), placeholder: false },
                    DtProp { name: "LmidProduct".into(), value: u32(140 << 16), placeholder: false },
                    DtProp { name: "LminProduct".into(), value: u32(2 << 16), placeholder: false },
                ],
                children: Vec::new(),
            };
            if lit {
                light.props.push(DtProp {
                    name: "milliAmps2DACTablePart1".into(),
                    value: vec![0u8; 512],
                    placeholder: false,
                });
            }
            DtNode {
                props: vec![DtProp {
                    name: "model".into(),
                    value: format!("{model}\0").into_bytes(),
                    placeholder: false,
                }],
                children: vec![light],
            }
        };
        fn find_driver(n: &RegNode) -> Option<&RegNode> {
            for c in &n.children {
                if c.class == "AppleARMBacklight" {
                    assert_eq!(n.name, "backlight", "the driver is under {}, want backlight", n.name);
                    return Some(c);
                }
                if let Some(f) = find_driver(c) {
                    return Some(f);
                }
            }
            None
        }

        let phone_reg = build_registry(&tree("iPhone14,7", false), false);
        assert!(find_driver(&phone_reg).is_none(), "phone: unexpected backlight driver");

        let pad_reg = build_registry(&tree("iPad14,1", true), false);
        let d = find_driver(&pad_reg).expect("iPad: no backlight driver");
        assert_eq!(d.props.get("backlight-control"), Some(&Value::Bool(true)));
        let params = match d.props.get("IODisplayParameters") {
            Some(Value::Dict(dict)) => dict,
            other => panic!("IODisplayParameters = {other:?}"),
        };
        let nits = match params.get("BrightnessMilliNits") {
            Some(Value::Dict(dict)) => dict,
            other => panic!("BrightnessMilliNits = {other:?}"),
        };
        for (k, want) in [("min", 2000u64), ("max", 500000), ("value", 140000)] {
            assert_eq!(nits.get(k), Some(&Value::Num(want)), "BrightnessMilliNits {k}");
        }
        let cal = match d.props.get("backlight-calibration-parameters") {
            Some(Value::Dict(dict)) => dict,
            other => panic!("backlight-calibration-parameters = {other:?}"),
        };
        assert_eq!(cal.get("lMaxPanel"), Some(&Value::Num(500 << 16)));
    }

    #[test]
    fn test_disp0_framebuffer_shim_sdr_linear_props() {
        let dt = DtNode {
            props: vec![DtProp { name: "model".into(), value: b"iPhone18,2\0".to_vec(), placeholder: false }],
            children: vec![DtNode {
                props: vec![DtProp { name: "name".into(), value: b"disp0\0".to_vec(), placeholder: false }],
                children: Vec::new(),
            }],
        };
        let reg = build_registry(&dt, false);
        let raw = serialize_registry(&node_value(&reg));
        let mut reader = RegistryReader::new(&raw[4..]);
        let decoded = reader.value(0).unwrap();

        fn find_shim(v: &Value) -> Option<&VDict> {
            let (node, children) = registry_nodes(v)?;
            if node.get("class") == Some(&v_str("IOMobileFramebufferShim")) {
                if let Some(Value::Dict(props)) = node.get("props") {
                    return Some(props);
                }
            }
            children.iter().find_map(find_shim)
        }

        let props = find_shim(&decoded).expect("disp0/IOMobileFramebufferShim missing from serialized registry");
        assert_eq!(props.get("IOMFBSupportsICC"), Some(&Value::Bool(false)));
        let layers = match props.get("IOMFBNumLayers") {
            Some(Value::Dict(d)) => d,
            other => panic!("IOMFBNumLayers = {other:?}"),
        };
        assert_eq!(layers.get("MaxNumLayers"), Some(&Value::U32(1)));
        assert_eq!(layers.get("FullFrameRequired"), Some(&Value::Bool(true)));
        assert_eq!(props.get("IOMFBCompressionSupport"), Some(&Value::U32(0)));

        let stride = match props.get("DisplayPipeStrideRequirements") {
            Some(Value::Dict(d)) => d,
            other => panic!("DisplayPipeStrideRequirements = {other:?}"),
        };
        assert_eq!(stride.get("StrideLinearHorizontal"), Some(&Value::U32(256)));
        assert_eq!(stride.get("StrideLinearVertical"), Some(&Value::U32(256)));

        let align = match props.get("DisplayPipePlaneBaseAlignment") {
            Some(Value::Dict(d)) => d,
            other => panic!("DisplayPipePlaneBaseAlignment = {other:?}"),
        };
        assert_eq!(align.get("PlaneBaseAlignmentLinear"), Some(&Value::U32(256)));
    }

    #[test]
    fn test_v54ap_strips_exclaves_and_sets_hosted_product_and_chosen_props() {
        let dt = DtNode {
            props: vec![
                DtProp { name: "model".into(), value: b"iPhone18,2\0".to_vec(), placeholder: false },
                DtProp {
                    name: "compatible".into(),
                    value: b"V54AP\0iPhone18,2\0AppleARM\0".to_vec(),
                    placeholder: false,
                },
                DtProp { name: "regulatory-model-number".into(), value: Vec::new(), placeholder: true },
            ],
            children: vec![
                DtNode {
                    props: vec![
                        DtProp { name: "name".into(), value: b"chosen\0".to_vec(), placeholder: false },
                        DtProp { name: "chip-id".into(), value: Vec::new(), placeholder: true },
                    ],
                    children: Vec::new(),
                },
                DtNode {
                    props: vec![
                        DtProp { name: "name".into(), value: b"product\0".to_vec(), placeholder: false },
                        DtProp { name: "exclaves-enabled".into(), value: u32(1), placeholder: false },
                        DtProp { name: "has-exclaves".into(), value: u32(1), placeholder: false },
                        DtProp { name: "artwork-display-gamut".into(), value: b"P3\0".to_vec(), placeholder: false },
                    ],
                    children: Vec::new(),
                },
            ],
        };
        let reg = build_registry(&dt, false);
        let dt_root = &reg.children[1];
        assert_eq!(dt_root.props.get("regulatory-model-number"), Some(&Value::Data(b"A3257\0".to_vec())));
        let chosen = dt_root.children.iter().find(|c| c.name == "chosen").unwrap();
        assert_eq!(chosen.props.get("chip-id"), Some(&Value::Data(u32(0x8150))));
        assert_eq!(chosen.props.get("display-scale"), Some(&Value::Data(u32(3))));
        assert_eq!(chosen.props.get("display-rotation"), Some(&Value::Data(u32(0))));
        assert_eq!(chosen.props.get("amfi-only-platform-code"), Some(&Value::Data(u32(1))));
        let product = dt_root.children.iter().find(|c| c.name == "product").unwrap();
        assert!(product.props.get("exclaves-enabled").is_none());
        assert!(product.props.get("has-exclaves").is_none());
        assert_eq!(product.props.get("artwork-display-gamut"), Some(&Value::Data(b"sRGB\0".to_vec())));
        assert_eq!(product.props.get("artwork-device-subtype"), Some(&Value::Data(u32(2868))));
        assert_eq!(product.props.get("artwork-scale-factor"), Some(&Value::Data(u32(3))));
        assert_eq!(product.props.get("island-notch-location"), Some(&Value::Data(u32(144))));
        assert_eq!(product.props.get("unique-model"), Some(&Value::Data(b"V54AP\0".to_vec())));

        // With camera enabled, AppleCamera (FirmwareLoaded=true) and AppleM2ScalerCSCDriver are published.
        let reg_cam = build_registry(&dt, true);
        let platform = &reg_cam.children[0];
        let cam = platform.children.iter().find(|s| s.class == "AppleCamera").expect("AppleCamera missing");
        assert_eq!(cam.props.get("FirmwareLoaded"), Some(&Value::Bool(true)));
        assert!(
            platform.children.iter().any(|s| s.class == "AppleM2ScalerCSCDriver"),
            "AppleM2ScalerCSCDriver missing"
        );
    }

    #[test]
    fn test_identity_profile_from_xnuhost_conf_and_identity_lines() {
        let conf = "\
# comment
identity-serial=BCDFGH2345
identity-mlb=BCDFGHJKLMNPQRSTV
identity-imei=352099001761481
identity-model=MXYZ3HN/A
identity-ecid=0x1A2B3C4D5E6F
identity-udid-version=2
identity-regulatory-model=A3257
";
        let mut profile = IdentityProfile::from_xnuhost_conf(conf);
        profile.baseband_version = Some("S928BXXS6EZJ1".into());
        assert_eq!(profile.serial.as_deref(), Some("BCDFGH2345"));
        assert_eq!(profile.mlb.as_deref(), Some("BCDFGHJKLMNPQRSTV"));
        assert_eq!(profile.imei.as_deref(), Some("352099001761481"));
        assert_eq!(profile.model_number.as_deref(), Some("MXYZ3HN/A"));
        assert_eq!(profile.region_info.as_deref(), Some("HN/A"));
        assert_eq!(profile.regulatory_model_number.as_deref(), Some("A3257"));
        assert_eq!(profile.ecid, Some(0x1a2b_3c4d_5e6f));
        assert_eq!(profile.udid_version, Some(2));

        let mut text = "machine=iPhone18,2\n".to_string();
        profile.append_identity_lines(0x8150, &mut text);
        assert!(text.contains("serial=BCDFGH2345\n"));
        assert!(text.contains("mlb=BCDFGHJKLMNPQRSTV\n"));
        assert!(text.contains("imei=352099001761481\n"));
        assert!(text.contains("model_number=MXYZ3HN/A\n"));
        assert!(text.contains("region_info=HN/A\n"));
        assert!(text.contains("udid_version=2\n"));
        assert!(text.contains("udid=00008150-00001A2B3C4D5E6F\n"));
        assert!(text.contains("baseband_version=S928BXXS6EZJ1\n"));
    }

    #[test]
    fn test_v54ap_registry_identity_baseband_backlight_aod_and_button_haptics() {
        let dt = DtNode {
            props: vec![
                DtProp { name: "model".into(), value: b"iPhone18,2\0".to_vec(), placeholder: false },
                DtProp {
                    name: "compatible".into(),
                    value: b"V54AP\0iPhone18,2\0AppleARM\0".to_vec(),
                    placeholder: false,
                },
            ],
            children: vec![
                DtNode {
                    props: vec![DtProp { name: "name".into(), value: b"chosen\0".to_vec(), placeholder: false }],
                    children: Vec::new(),
                },
                DtNode {
                    props: vec![DtProp { name: "name".into(), value: b"product\0".to_vec(), placeholder: false }],
                    children: Vec::new(),
                },
                DtNode {
                    props: vec![DtProp { name: "name".into(), value: b"disp0\0".to_vec(), placeholder: false }],
                    children: Vec::new(),
                },
                DtNode {
                    props: vec![DtProp { name: "name".into(), value: b"backlight\0".to_vec(), placeholder: false }],
                    children: Vec::new(),
                },
                DtNode {
                    props: vec![
                        DtProp { name: "name".into(), value: b"baseband\0".to_vec(), placeholder: false },
                        DtProp { name: "compatible".into(), value: b"baseband,n41\0".to_vec(), placeholder: false },
                        DtProp { name: "firmware-version".into(), value: b"stale\0".to_vec(), placeholder: false },
                    ],
                    children: Vec::new(),
                },
            ],
        };
        let mut profile = IdentityProfile::from_xnuhost_conf(
            "identity-serial=BCDFGH2345\nidentity-mlb=BCDFGHJKLMNPQRSTV\nidentity-imei=352099001761481\n\
             identity-model=MXYZ3HN/A\nidentity-ecid=0x1A2B3C4D5E6F\nidentity-udid-version=2\n",
        );
        // A configured IMEI keeps the identity node, but cannot supply a firmware version.
        let without_fw = build_registry_with_identity(&dt, true, &profile);
        let bb = without_fw.children[1].children.iter().find(|c| c.name == "baseband").unwrap();
        assert!(bb.props.get("device-imei").is_some());
        assert!(bb.props.get("baseband-firmware-version").is_none());
        assert!(bb.props.get("firmware-version").is_none());

        profile.baseband_version = Some("S928BXXS6EZJ1".into());
        let reg = build_registry_with_identity(&dt, true, &profile);

        // Platform expert serial matches identity-serial.
        let platform = &reg.children[0];
        assert_eq!(platform.props.get("IOPlatformSerialNumber"), Some(&v_str("BCDFGH2345")));
        // Button haptics stand-in is published on V54AP for Power/Side button readiness.
        let haptics = platform
            .children
            .iter()
            .find(|s| s.class == "AppleSPUHapticsAudioDriver")
            .expect("AppleSPUHapticsAudioDriver missing");
        assert_eq!(haptics.props.get("Button Haptics Asset Interface"), Some(&Value::Num(1)));

        // Device tree root carries 32-byte NUL-padded serial, MLB, model-number, and region-info.
        let dt_root = &reg.children[1];
        assert_eq!(dt_root.props.get("serial-number"), Some(&Value::Data(padded32("BCDFGH2345").unwrap())));
        assert_eq!(dt_root.props.get("mlb-serial-number"), Some(&Value::Data(padded32("BCDFGHJKLMNPQRSTV").unwrap())));
        assert_eq!(dt_root.props.get("model-number"), Some(&Value::Data(padded32("MXYZ3HN/A").unwrap())));
        assert_eq!(dt_root.props.get("region-info"), Some(&Value::Data(padded32("HN/A").unwrap())));

        // Chosen ECID and product OLED/AOD/UDID properties.
        let chosen = dt_root.children.iter().find(|c| c.name == "chosen").unwrap();
        assert_eq!(chosen.props.get("unique-chip-id"), Some(&Value::Data(u64(0x1a2b_3c4d_5e6f))));
        let product = dt_root.children.iter().find(|c| c.name == "product").unwrap();
        assert_eq!(product.props.get("udid-version"), Some(&Value::Data(u32(2))));
        assert_eq!(product.props.get("oled-display"), Some(&Value::Data(u32(1))));
        assert_eq!(product.props.get("supports-burnin-mitigation"), Some(&Value::Data(u32(1))));
        assert_eq!(product.props.get("always-on-time"), Some(&Value::Data(u32(1))));

        // Clean /baseband node has IMEI + modem firmware version, and NO `compatible`.
        let bb = dt_root.children.iter().find(|c| c.name == "baseband").expect("/baseband missing");
        assert!(bb.props.get("compatible").is_none(), "/baseband must not carry hardware compatible");
        assert_eq!(bb.props.get("device-imei"), Some(&Value::Data(padded32("352099001761481").unwrap())));
        assert_eq!(bb.props.get("baseband-firmware-version"), Some(&Value::Data(b"S928BXXS6EZJ1\0".to_vec())));
        assert_eq!(bb.props.get("firmware-version"), bb.props.get("baseband-firmware-version"));

        // disp0 (DeviceTree node) carries MobileGestalt AOD keys; child IOMobileFramebufferShim carries
        // SupportsAOTPowerSaving and MUST NOT carry `primary` (IOMobileFramebuffer.framework's
        // `_isServicingInternalSecondary` treats non-zero `primary` as secondary).
        let disp0 = dt_root.children.iter().find(|c| c.name == "disp0").unwrap();
        assert_eq!(disp0.props.get("always-on-time"), Some(&Value::Data(u32(1))));
        assert_eq!(disp0.props.get("always-on-device"), Some(&Value::Data(u32(1))));
        assert_eq!(disp0.props.get("always-on-device-flipbook"), Some(&Value::Data(u32(1))));
        let defaults = dt_root.children.iter().find(|c| c.name == "defaults").expect("/defaults missing");
        assert_eq!(defaults.props.get("aod-max-mem"), Some(&Value::Data(u32(300))));
        let iopm = product.children.iter().find(|c| c.name == "iopm").expect("/product/iopm missing");
        assert_eq!(iopm.props.get("aot-mode"), Some(&Value::Data(u32(13))));
        assert_eq!(iopm.props.get("aot-linger-time-ms"), Some(&Value::Data(u32(0))));
        let shim = disp0.children.iter().find(|c| c.class == "IOMobileFramebufferShim").unwrap();
        assert!(
            shim.props.get("primary").is_none(),
            "IOMobileFramebufferShim must not set `primary` (triggers _isServicingInternalSecondary -> primary-1)"
        );
        assert_eq!(shim.props.get("SupportsAOTPowerSaving"), Some(&Value::Bool(true)));

        // backlight/AppleARMBacklight is published on V54AP with non-zero calibration & marketing table.
        let bl_node = dt_root.children.iter().find(|c| c.name == "backlight").unwrap();
        let bl = bl_node.children.iter().find(|c| c.class == "AppleARMBacklight").expect("AppleARMBacklight missing");
        assert_eq!(bl.props.get("backlight-control"), Some(&Value::Bool(true)));
        assert_eq!(bl.props.get("max-nits"), Some(&Value::Num(500 << 16)));
        assert!(matches!(bl.props.get("backlight-marketing-table"), Some(Value::Data(d)) if d.len() == 68));
    }

    #[test]
    fn test_v54ap_drops_unbacked_dispext_display_subsystems() {
        let dt = DtNode {
            props: vec![
                DtProp { name: "name".into(), value: b"device-tree\0".to_vec(), placeholder: false },
                DtProp { name: "model".into(), value: b"iPhone18,2\0".to_vec(), placeholder: false },
                DtProp { name: "compatible".into(), value: b"V54AP\0iPhone18,2\0".to_vec(), placeholder: false },
            ],
            children: vec![DtNode {
                props: vec![DtProp { name: "name".into(), value: b"arm-io\0".to_vec(), placeholder: false }],
                children: vec![
                    DtNode {
                        props: vec![
                            DtProp { name: "name".into(), value: b"disp0\0".to_vec(), placeholder: false },
                            DtProp {
                                name: "device_type".into(),
                                value: b"display-subsystem\0".to_vec(),
                                placeholder: false,
                            },
                        ],
                        children: Vec::new(),
                    },
                    DtNode {
                        props: vec![
                            DtProp { name: "name".into(), value: b"dispext0\0".to_vec(), placeholder: false },
                            DtProp {
                                name: "device_type".into(),
                                value: b"ext-display-subsystem\0".to_vec(),
                                placeholder: false,
                            },
                        ],
                        children: Vec::new(),
                    },
                    DtNode {
                        props: vec![DtProp {
                            name: "name".into(),
                            value: b"dart-dispext0\0".to_vec(),
                            placeholder: false,
                        }],
                        children: Vec::new(),
                    },
                    DtNode {
                        props: vec![
                            DtProp { name: "name".into(), value: b"dispext-custom\0".to_vec(), placeholder: false },
                            DtProp {
                                name: "device_type".into(),
                                value: b"ext-display-subsystem\0".to_vec(),
                                placeholder: false,
                            },
                        ],
                        children: Vec::new(),
                    },
                ],
            }],
        };

        let reg = build_registry(&dt, false);
        let dt_root = &reg.children[1];
        let arm_io = dt_root.children.iter().find(|c| c.name == "arm-io").expect("arm-io missing");
        let names: Vec<&str> = arm_io.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["disp0"], "all unbacked ext-display-subsystem / dispext nodes must be dropped");
        let shim = arm_io.children[0]
            .children
            .iter()
            .find(|c| c.class == "IOMobileFramebufferShim")
            .expect("IOMobileFramebufferShim missing under disp0");
        // Boot #19 regression: none of the IOMobileFramebuffer.framework `_iomfb_match_callback` secondary/external/DFR
        // properties may be set on the main internal display, or WindowServer creates zero displays.
        for forbidden in ["primary", "dfr", "AppleTV", "external"] {
            assert!(
                shim.props.get(forbidden).is_none(),
                "V54AP main IOMobileFramebufferShim must not carry `{forbidden}`"
            );
        }
        assert_eq!(shim.props.get("IOMFBDisplayExternal"), Some(&Value::Bool(false)));
        assert_eq!(shim.props.get("SupportsAOTPowerSaving"), Some(&Value::Bool(true)));
    }

    #[test]
    fn test_v68ap_iphone19_4_registry() {
        let dt = DtNode {
            props: vec![
                DtProp { name: "name".into(), value: b"device-tree\0".to_vec(), placeholder: false },
                DtProp { name: "model".into(), value: b"iPhone19,4\0".to_vec(), placeholder: false },
                DtProp { name: "chip-id".into(), value: vec![0; 4], placeholder: true },
                DtProp { name: "board-id".into(), value: vec![0; 4], placeholder: true },
            ],
            children: vec![
                DtNode {
                    props: vec![
                        DtProp { name: "name".into(), value: b"product\0".to_vec(), placeholder: false },
                        DtProp { name: "exclaves-enabled".into(), value: u32(1), placeholder: false },
                        DtProp { name: "has-exclaves".into(), value: u32(1), placeholder: false },
                    ],
                    children: Vec::new(),
                },
                DtNode {
                    props: vec![DtProp { name: "name".into(), value: b"arm-io\0".to_vec(), placeholder: false }],
                    children: vec![DtNode {
                        props: vec![DtProp { name: "name".into(), value: b"disp0\0".to_vec(), placeholder: false }],
                        children: Vec::new(),
                    }],
                },
            ],
        };

        let reg = build_registry(&dt, false);
        let dt_root = &reg.children[1];
        assert_eq!(dt_root.props.get("chip-id"), Some(&Value::Data(u32(0x8160))));
        assert_eq!(dt_root.props.get("board-id"), Some(&Value::Data(u32(0x0e))));
        let product = dt_root.children.iter().find(|c| c.name == "product").expect("product missing");
        assert!(product.props.get("exclaves-enabled").is_none());
        assert!(product.props.get("has-exclaves").is_none());
        assert_eq!(product.props.get("unique-model"), Some(&Value::Data(b"V68AP\0".to_vec())));

        let arm_io = dt_root.children.iter().find(|c| c.name == "arm-io").expect("arm-io missing");
        let shim = arm_io.children[0]
            .children
            .iter()
            .find(|c| c.class == "IOMobileFramebufferShim")
            .expect("IOMobileFramebufferShim missing");
        assert!(shim.props.get("primary").is_none(), "V68AP must never set forbidden `primary` key");
        assert_eq!(shim.props.get("SupportsAOTPowerSaving"), Some(&Value::Bool(true)));

        let svcs = &reg.children[0].children;
        assert!(svcs.iter().any(|c| c.class == "AppleSPUHapticsAudioDriver"));
        assert!(svcs.iter().any(|c| c.class == "AppleARMBacklight"));
        let disp0 = &arm_io.children[0];
        assert_eq!(disp0.props.get("always-on-time"), Some(&Value::Data(u32(1))));
        assert_eq!(disp0.props.get("always-on-device"), Some(&Value::Data(u32(1))));
        assert_eq!(disp0.props.get("always-on-device-flipbook"), Some(&Value::Data(u32(1))));
        let defaults = dt_root.children.iter().find(|c| c.name == "defaults").expect("/defaults missing");
        assert_eq!(defaults.props.get("aod-max-mem"), Some(&Value::Data(u32(300))));
        let iopm = product.children.iter().find(|c| c.name == "iopm").expect("/product/iopm missing");
        assert_eq!(iopm.props.get("aot-mode"), Some(&Value::Data(u32(13))));
    }

    #[test]
    fn test_aod_registry_strips_default_disable_on_oled_and_skips_lcd_ipad() {
        // V54AP OLED phone strips `aod-default-disable` and preserves explicit real DeviceTree values.
        let oled_dt = DtNode {
            props: vec![
                DtProp { name: "name".into(), value: b"device-tree\0".to_vec(), placeholder: false },
                DtProp { name: "model".into(), value: b"iPhone18,2\0".to_vec(), placeholder: false },
            ],
            children: vec![
                DtNode {
                    props: vec![
                        DtProp { name: "name".into(), value: b"product\0".to_vec(), placeholder: false },
                        DtProp { name: "aod-default-disable".into(), value: u32(1), placeholder: false },
                    ],
                    children: vec![DtNode {
                        props: vec![
                            DtProp { name: "name".into(), value: b"iopm\0".to_vec(), placeholder: false },
                            DtProp { name: "aot-mode".into(), value: u32(9), placeholder: false },
                        ],
                        children: Vec::new(),
                    }],
                },
                DtNode {
                    props: vec![
                        DtProp { name: "name".into(), value: b"defaults\0".to_vec(), placeholder: false },
                        DtProp { name: "aod-max-mem".into(), value: u32(512), placeholder: false },
                    ],
                    children: Vec::new(),
                },
                DtNode {
                    props: vec![DtProp { name: "name".into(), value: b"disp0\0".to_vec(), placeholder: false }],
                    children: Vec::new(),
                },
            ],
        };
        let reg = build_registry(&oled_dt, false);
        let dt_root = &reg.children[1];
        let product = dt_root.children.iter().find(|c| c.name == "product").unwrap();
        assert!(product.props.get("aod-default-disable").is_none(), "OLED phone must clear aod-default-disable");
        let iopm = product.children.iter().find(|c| c.name == "iopm").unwrap();
        assert_eq!(iopm.props.get("aot-mode"), Some(&Value::Data(u32(9))), "real DeviceTree aot-mode preserved");
        assert_eq!(iopm.props.get("aot-linger-time-ms"), Some(&Value::Data(u32(0))));
        let defaults = dt_root.children.iter().find(|c| c.name == "defaults").unwrap();
        assert_eq!(
            defaults.props.get("aod-max-mem"),
            Some(&Value::Data(u32(512))),
            "real DeviceTree aod-max-mem preserved"
        );
        let disp0 = dt_root.children.iter().find(|c| c.name == "disp0").unwrap();
        assert_eq!(disp0.props.get("always-on-time"), Some(&Value::Data(u32(1))));
        let shim = disp0.children.iter().find(|c| c.class == "IOMobileFramebufferShim").unwrap();
        for forbidden in ["primary", "dfr", "AppleTV", "external"] {
            assert!(shim.props.get(forbidden).is_none());
        }

        // Non-OLED LCD iPad must NOT receive OLED AOD flags on disp0, defaults, product, or IOMobileFramebufferShim.
        let lcd_ipad = DtNode {
            props: vec![
                DtProp { name: "name".into(), value: b"device-tree\0".to_vec(), placeholder: false },
                DtProp { name: "model".into(), value: b"iPad14,1\0".to_vec(), placeholder: false },
            ],
            children: vec![
                DtNode {
                    props: vec![DtProp { name: "name".into(), value: b"product\0".to_vec(), placeholder: false }],
                    children: Vec::new(),
                },
                DtNode {
                    props: vec![DtProp { name: "name".into(), value: b"disp0\0".to_vec(), placeholder: false }],
                    children: Vec::new(),
                },
            ],
        };
        let pad_reg = build_registry(&lcd_ipad, false);
        let pad_dt = &pad_reg.children[1];
        let pad_product = pad_dt.children.iter().find(|c| c.name == "product").unwrap();
        assert!(pad_product.props.get("oled-display").is_none());
        assert!(pad_product.props.get("always-on-time").is_none());
        let pad_disp0 = pad_dt.children.iter().find(|c| c.name == "disp0").unwrap();
        assert!(pad_disp0.props.get("always-on-time").is_none());
        let pad_shim = pad_disp0.children.iter().find(|c| c.class == "IOMobileFramebufferShim").unwrap();
        assert!(pad_shim.props.get("SupportsAOTPowerSaving").is_none());
        assert!(pad_shim.props.get("primary").is_none());
        assert!(pad_dt.children.iter().all(|c| c.name != "defaults"));
    }
}
