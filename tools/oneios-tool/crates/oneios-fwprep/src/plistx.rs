// SPDX-License-Identifier: GPL-3.0-or-later

//! Go's github.com/blacktop/go-plist as fwprep uses it: `plist.Unmarshal` into `map[string]any` (here a
//! `plist::Value`), `plist.Marshal` in the binary and XML formats and `plist.MarshalIndent` with a tab. Go's
//! encoder writes a map's keys in sorted order; so does this one (`sorted`).

use crate::util::{errorf, write_file, Result};
use plist::{Dictionary, Value};
use std::path::Path;

/// A dictionary of `(key, value)` pairs: Go's `map[string]any{...}` literal.
pub fn dict<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    let mut d = Dictionary::new();
    for (k, v) in pairs {
        d.insert(k.to_string(), v);
    }
    Value::Dictionary(d)
}

pub fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

pub fn int(v: i64) -> Value {
    Value::Integer(v.into())
}

pub fn b(v: bool) -> Value {
    Value::Boolean(v)
}

pub fn strs(v: &[&str]) -> Value {
    Value::Array(v.iter().map(|x| s(x)).collect())
}

/// The value with every dictionary's keys in sorted order, as Go's encoder writes a map.
pub fn sorted(v: &Value) -> Value {
    match v {
        Value::Dictionary(d) => {
            let mut keys: Vec<&String> = d.keys().collect();
            keys.sort();
            let mut out = Dictionary::new();
            for k in keys {
                out.insert(k.clone(), sorted(&d[k]));
            }
            Value::Dictionary(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// `plist.Marshal(v, plist.BinaryFormat)`.
pub fn marshal_binary(v: &Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    sorted(v).to_writer_binary(&mut out).map_err(|e| errorf!("plist: {e}"))?;
    Ok(out)
}

/// `plist.Marshal(v, plist.XMLFormat)`.
pub fn marshal_xml(v: &Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    sorted(v).to_writer_xml(&mut out).map_err(|e| errorf!("plist: {e}"))?;
    Ok(out)
}

/// `plist.MarshalIndent(v, plist.XMLFormat, "\t")`.
pub fn marshal_xml_indent(v: &Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let opts = plist::XmlWriteOptions::default().indent(b'\t', 1);
    sorted(v).to_writer_xml_with_options(&mut out, &opts).map_err(|e| errorf!("plist: {e}"))?;
    out.push(b'\n');
    Ok(out)
}

/// `plist.Unmarshal(b, &v)`: any of the formats.
pub fn unmarshal(b: &[u8]) -> Result<Value> {
    Value::from_reader(std::io::Cursor::new(b)).map_err(|e| errorf!("plist: {e}"))
}

/// writePlist (install.go): binary, mode 0644.
pub fn write_plist(path: impl AsRef<Path>, v: &Value) -> Result<()> {
    write_file(path, &marshal_binary(v)?, 0o644)
}

/// writeXMLPlist (macos.go).
pub fn write_xml_plist(path: impl AsRef<Path>, v: &Value) -> Result<()> {
    write_file(path, &marshal_xml(v)?, 0o644)
}

/// A string field of a dictionary (`sv.ProductName` of `var sv struct{ ProductName string }`): "" where it is
/// missing or not a string.
pub fn str_field(v: &Value, key: &str) -> String {
    v.as_dictionary().and_then(|d| d.get(key)).and_then(|x| x.as_string()).unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_sorted_and_round_trip() {
        let v = dict([("b", int(1)), ("a", dict([("z", b(true)), ("y", s("x"))]))]);
        let bin = marshal_binary(&v).unwrap();
        let back = unmarshal(&bin).unwrap();
        let keys: Vec<&String> = back.as_dictionary().unwrap().keys().collect();
        assert_eq!(keys, ["a", "b"]);
        assert_eq!(back, v);
        let xml = marshal_xml_indent(&v).unwrap();
        assert!(String::from_utf8(xml.clone()).unwrap().contains("\t<key>a</key>"));
        assert_eq!(unmarshal(&xml).unwrap(), v);
    }
}
