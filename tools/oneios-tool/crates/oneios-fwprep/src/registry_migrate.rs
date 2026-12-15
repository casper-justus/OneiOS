// SPDX-License-Identifier: GPL-3.0-or-later

//! OSSerializeBinary reader and in-place legacy registry migration from iDroid's registry_migrate.go.

use std::collections::HashSet;
use std::path::Path;

use crate::registry::{
    battery_service, motion_services, node_value, ringer_service, v_str, write_registry_and_stamp, Ids, Kv, VArray,
    VDict, Value, REGISTRY_FILE, REGISTRY_VERSION, S_ARRAY, S_BOOL, S_DATA, S_DICT, S_END, S_NUMBER, S_STRING,
    S_SYMBOL,
};
use crate::util::{errorf, read_file, Result};

/// Reads the subset of OSSerializeBinary emitted by `Ser::value`. Keeping the ordered
/// values and number widths preserves the original device-tree entries on rewrite.
pub struct RegistryReader<'a> {
    data: &'a [u8],
}

impl<'a> RegistryReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    pub fn remaining(&self) -> usize {
        self.data.len()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (b, rest) = self.data.split_at_checked(n).ok_or_else(|| errorf!("truncated registry"))?;
        self.data = rest;
        Ok(b)
    }

    pub fn value(&mut self, depth: usize) -> Result<Value> {
        if depth > 128 {
            return Err(errorf!("registry is nested too deeply"));
        }
        let b = self.take(4)?;
        let tag = u32::from_le_bytes(b.try_into().unwrap()) & !S_END;
        let kind = tag & 0x7f00_0000;
        let mut n = (tag & 0x00ff_ffff) as usize;
        match kind {
            S_STRING | S_SYMBOL | S_DATA => {
                let padded = (n + 3) & !3;
                let b = self.take(padded)?;
                if kind == S_DATA {
                    return Ok(Value::Data(b[..n].to_vec()));
                }
                if kind == S_SYMBOL {
                    if n == 0 || b[n - 1] != 0 {
                        return Err(errorf!("invalid registry symbol"));
                    }
                    n -= 1;
                }
                Ok(Value::Str(b[..n].to_vec()))
            }
            S_NUMBER => {
                let b = self.take(8)?;
                let val = u64::from_le_bytes(b.try_into().unwrap());
                match n {
                    32 => Ok(Value::U32(val)),
                    64 => Ok(Value::Num(val)),
                    _ => Err(errorf!("unsupported registry tag {tag:#x}")),
                }
            }
            S_BOOL => {
                if n <= 1 {
                    Ok(Value::Bool(n == 1))
                } else {
                    Err(errorf!("unsupported registry tag {tag:#x}"))
                }
            }
            S_DICT | S_ARRAY => {
                let count = if kind == S_DICT { n * 2 } else { n };
                if count > self.data.len() / 4 {
                    return Err(errorf!("truncated registry collection"));
                }
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    items.push(self.value(depth + 1)?);
                }
                if kind == S_ARRAY {
                    return Ok(Value::Array(items));
                }
                let mut iter = items.into_iter();
                let mut dict = Vec::with_capacity(n);
                for _ in 0..n {
                    let key = match iter.next() {
                        Some(Value::Str(k)) => k,
                        _ => return Err(errorf!("invalid registry dictionary key")),
                    };
                    let val = iter.next().ok_or_else(|| errorf!("truncated registry collection"))?;
                    dict.push(Kv { k: key, v: val });
                }
                Ok(Value::Dict(VDict(dict)))
            }
            _ => Err(errorf!("unsupported registry tag {tag:#x}")),
        }
    }
}

pub fn registry_nodes(v: &Value) -> Option<(&VDict, &VArray)> {
    let Value::Dict(node) = v else {
        return None;
    };
    let Some(Value::Array(nodes)) = node.get("children") else {
        return None;
    };
    Some((node, nodes))
}

pub fn max_registry_id(v: &Value) -> u64 {
    let Value::Dict(node) = v else {
        return 0;
    };
    let mut max_id = match node.get("id") {
        Some(Value::Num(id)) => *id,
        _ => 0,
    };
    if let Some(Value::Array(children)) = node.get("children") {
        for child in children {
            max_id = max_id.max(max_registry_id(child));
        }
    }
    max_id
}

/// Legacy local IPSW installs only have the generated registry. Replace or add the
/// battery service and add the motion sensors' and the ringer's services under AppleARMPE
/// while preserving every other registry entry.
pub fn migrate_registry(dir: &Path) -> Result<()> {
    let path = dir.join(REGISTRY_FILE);
    let mut v = read_registry(&path)?;
    let max_id = max_registry_id(&v);
    let mut found = false;
    if let Value::Dict(root_dict) = &mut v {
        if let Some(Value::Array(children)) = root_dict.get_mut("children") {
            for child in children.iter_mut() {
                let Value::Dict(platform) = child else {
                    continue;
                };
                if platform.get("class") != Some(&v_str("AppleARMPE")) {
                    continue;
                }
                let Some(Value::Array(services)) = platform.get_mut("children") else {
                    continue;
                };
                let mut next = Ids { next: max_id + 1 };
                let mut battery = false;
                let mut names: HashSet<Vec<u8>> = HashSet::new();
                for svc in services.iter_mut() {
                    let Value::Dict(node) = svc else {
                        continue;
                    };
                    if let Some(Value::Str(name)) = node.get("name") {
                        names.insert(name.clone());
                    }
                    if node.get("class") == Some(&v_str("AppleSmartBattery")) {
                        let Some(Value::Num(id)) = node.get("id") else {
                            return Err(errorf!("invalid battery registry ID"));
                        };
                        let id = *id;
                        *svc = node_value(&battery_service(&mut Ids { next: id }));
                        battery = true;
                    }
                }
                if !battery {
                    services.push(node_value(&battery_service(&mut next)));
                }
                for mut n in motion_services(&mut Ids::default())
                    .into_iter()
                    .chain(std::iter::once(ringer_service(&mut Ids::default())))
                {
                    if !names.contains(n.name.as_bytes()) {
                        n.id = next.take();
                        services.push(node_value(&n));
                    }
                }
                found = true;
                break;
            }
        }
    }
    if found {
        return write_registry_and_stamp(dir, &v, REGISTRY_VERSION);
    }
    Err(errorf!("registry has no AppleARMPE node"))
}

pub fn read_registry(path: &Path) -> Result<Value> {
    let b = read_file(path)?;
    if b.len() < 4 || u32::from_le_bytes(b[..4].try_into().unwrap()) != 0xd3 {
        return Err(errorf!("invalid registry signature"));
    }
    let mut r = RegistryReader::new(&b[4..]);
    let v = r.value(0)?;
    if registry_nodes(&v).is_none() || r.remaining() != 0 {
        return Err(errorf!("invalid registry root"));
    }
    Ok(v)
}
