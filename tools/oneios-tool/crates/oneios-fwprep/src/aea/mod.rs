// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from fwprep's aea package, which is pkg/aea of github.com/blacktop/ipsw v3.1.758 (MIT, LICENSE-MIT here),
// cut to what fwprep uses.

//! aea.go: the archive key from Apple's key server, the archive's metadata. decrypt.go is `decrypt`, reader.go is
//! `reader`.
//!
//! The HPKE open of the archive key is oneios-image's (`aea_decrypt::unwrap_key`: base mode, DHKEM(P-256,
//! HKDF-SHA256), HKDF-SHA256, AES-256-GCM, the P-256 key in PKCS#8 PEM), the same job as Go's `DecryptFCS`.

pub mod decrypt;
pub mod reader;

pub use decrypt::{decrypt, decrypt as decrypt_file, Compression};
pub use reader::Reader;

use crate::readat::ReadAt;
use crate::util::{errorf, Error, Result};
use std::collections::BTreeMap;
use std::io::Read;
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Duration;

/// `Metadata`: the archive's auth data, key and value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metadata(pub BTreeMap<String, Vec<u8>>);

const KEY_URL: &str = "com.apple.wkms.fcs-key-url";
const FCS_RESPONSE: &str = "com.apple.wkms.fcs-response";

/// Go's `io.ErrUnexpectedEOF` and errno texts for a read.
pub(crate) fn read_err(e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::UnexpectedEof {
        "unexpected EOF".into()
    } else {
        crate::util::errno_text(e)
    }
}

/// `ReadMetadata`: the auth data's fields, without reading the encrypted payload.
pub fn read_metadata(source: &dyn ReadAt, size: u64) -> Result<Metadata> {
    const MAX_METADATA_SIZE: u32 = 16 << 20;
    let mut hdr = [0u8; 12];
    if size < 12 {
        // binary.Read of a short header: io.EOF for nothing, io.ErrUnexpectedEOF for a part
        return Err(Error::msg(if size == 0 { "EOF" } else { "unexpected EOF" }));
    }
    source.read_exact_at(&mut hdr, 0).map_err(|e| Error::Msg(read_err(&e)))?;
    if &hdr[..4] != b"AEA1" {
        return Err(errorf!("invalid AEA header: found '{}' expected 'AEA1'", String::from_utf8_lossy(&hdr[..4])));
    }
    let auth_len = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
    if auth_len > MAX_METADATA_SIZE {
        return Err(errorf!("AEA metadata exceeds {MAX_METADATA_SIZE} bytes"));
    }
    if auth_len as u64 > size - 12 {
        return Err(Error::msg("truncated AEA metadata: unexpected EOF"));
    }
    let mut auth = vec![0u8; auth_len as usize];
    source.read_exact_at(&mut auth, 12).map_err(|e| Error::Msg(read_err(&e)))?;
    let mut md = Metadata::default();
    let mut rest = &auth[..];
    while !rest.is_empty() {
        if rest.len() < 4 {
            return Err(Error::msg("truncated AEA metadata length: unexpected EOF"));
        }
        let length = u32::from_le_bytes(rest[..4].try_into().unwrap());
        rest = &rest[4..];
        if length < 5 || (length - 4) as usize > rest.len() {
            return Err(errorf!("invalid AEA metadata entry length {length}"));
        }
        let keyval = &rest[..(length - 4) as usize];
        rest = &rest[(length - 4) as usize..];
        let Some(sep) = keyval.iter().position(|b| *b == 0) else {
            return Err(Error::msg("invalid AEA metadata entry: missing key separator"));
        };
        md.0.insert(String::from_utf8_lossy(&keyval[..sep]).into_owned(), keyval[sep + 1..].to_vec());
    }
    Ok(md)
}

/// `Info(path)`.
pub fn info(path: &str) -> Result<Metadata> {
    let f = std::fs::File::open(path).map_err(crate::util::path_err("open", path))?;
    let size = f.metadata().map_err(crate::util::path_err("stat", path))?.len();
    read_metadata(&f, size)
}

/// How the key service is asked: the resolver of each try (`fcsDialContext` in Go: "tcp", "tcp4", "tcp") and the
/// wait before the last try (`fcsRetryDelay`). Tests replace both.
pub struct FcsDial<'a> {
    pub resolve: &'a (dyn Fn(&str, &str, u16) -> std::io::Result<Vec<SocketAddr>> + Sync),
    pub retry_delay: Duration,
}

/// The default resolver: every address for "tcp", the IPv4 ones for "tcp4".
pub fn system_resolve(network: &str, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    let all: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
    Ok(if network == "tcp4" { all.into_iter().filter(|a| a.is_ipv4()).collect() } else { all })
}

pub const DEFAULT_DIAL: FcsDial<'static> =
    FcsDial { resolve: &system_resolve, retry_delay: Duration::from_millis(500) };

struct Resolver<'a> {
    network: &'static str,
    resolve: &'a (dyn Fn(&str, &str, u16) -> std::io::Result<Vec<SocketAddr>> + Sync),
}

impl ureq::Resolver for Resolver<'static> {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
        let (host, port) = match netloc.rsplit_once(':') {
            Some((h, p)) => (h.trim_start_matches('[').trim_end_matches(']'), p.parse().unwrap_or(443)),
            None => (netloc, 443),
        };
        (self.resolve)(self.network, host, port)
    }
}

/// `fetchFCSKey`: the system's dual stack first, then IPv4 alone (a broken IPv6 path that resets the connection
/// after it is made, which Go's Happy Eyeballs does not fall back from), then the dual stack again for an IPv6-only
/// network, after a short wait.
pub fn fetch_fcs_key(key_url: &str, dial: &FcsDial<'static>) -> Result<Vec<u8>> {
    let networks = ["tcp", "tcp4", "tcp"];
    let mut last = Error::msg("failed to connect to fcs-key URL");
    for (i, network) in networks.iter().enumerate() {
        if i == networks.len() - 1 && !dial.retry_delay.is_zero() {
            std::thread::sleep(dial.retry_delay);
        }
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .resolver(Resolver { network, resolve: dial.resolve })
            .build();
        let resp = match agent.get(key_url).call() {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                last = errorf!("failed to connect to fcs-key URL: {code} {}", r.status_text());
                if code >= 500 || code == 429 {
                    continue;
                }
                return Err(last);
            }
            Err(e) => {
                last = errorf!("failed to connect to fcs-key URL: {e}");
                continue;
            }
        };
        let code = resp.status();
        let status_text = resp.status_text().to_string();
        let mut body = Vec::new();
        let read = resp.into_reader().take(1 << 20).read_to_end(&mut body);
        if code != 200 {
            last = errorf!("failed to connect to fcs-key URL: {code} {status_text}");
            if code >= 500 || code == 429 {
                continue;
            }
            return Err(last);
        }
        if let Err(e) = read {
            last = errorf!("failed to read fcs-key URL: {e}");
            continue;
        }
        return Ok(body);
    }
    Err(last)
}

impl Metadata {
    pub fn get(&self, key: &str) -> Option<&Vec<u8>> {
        self.0.get(key)
    }

    /// `GetPrivateKey`: the archive's private key from the URL its metadata names (Apple's key server), or `data`
    /// (a PEM key) when given. (url, PEM).
    pub fn get_private_key(&self, data: Option<&[u8]>, dial: &FcsDial<'static>) -> Result<Vec<(String, Vec<u8>)>> {
        if let Some(d) = data.filter(|d| !d.is_empty()) {
            return Ok(vec![(KEY_URL.to_string(), d.to_vec())]);
        }
        let Some(url) = self.0.get(KEY_URL) else {
            return Err(Error::msg("fcs-key-url key NOT found"));
        };
        let url = String::from_utf8_lossy(url).into_owned();
        let key = fetch_fcs_key(&url, dial)?;
        Ok(vec![(url, key)])
    }

    /// `DecryptFCS`: the archive key, sealed by HPKE in the fcs-response, opened with the key server's key.
    pub fn decrypt_fcs(&self, pem: Option<&[u8]>, dial: &FcsDial<'static>) -> Result<Vec<u8>> {
        let Some(response) = self.0.get(FCS_RESPONSE) else {
            return Err(Error::msg("no 'com.apple.wkms.fcs-response' found in AEA metadata"));
        };
        // Go parses the response before it fetches the key: a broken response asks no one.
        let parsed: serde_json::Value = serde_json::from_slice(response).map_err(|e| Error::Msg(e.to_string()))?;
        let _ = parsed;
        let keys = self.get_private_key(pem, dial)?;
        let mut out = Err(Error::msg("no private key"));
        for (_, pem) in keys {
            let pem = String::from_utf8_lossy(&pem).into_owned();
            out = oneios_image::aea_decrypt::unwrap_key(&pem, response).map(|k| k.to_vec()).map_err(Error::Msg);
        }
        out
    }

    /// `SymmetricKey`: an embedded key (`encryption_key`, hex) if there is one, else the HPKE-wrapped key.
    pub fn symmetric_key(&self, pem: Option<&[u8]>, dial: &FcsDial<'static>) -> Result<Vec<u8>> {
        if let Some(hex) = self.0.get("encryption_key") {
            return decode_hex(hex).map_err(|e| errorf!("failed to decode hex sym key: {e}"));
        }
        self.decrypt_fcs(pem, dial).map_err(|e| e.wrap("failed to HPKE decrypt fcs-key"))
    }
}

/// `hex.DecodeString`, with its errors.
fn decode_hex(s: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let val = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = Vec::with_capacity(s.len() / 2);
    for (i, pair) in s.chunks(2).enumerate() {
        let hi = val(pair[0]).ok_or_else(|| format!("encoding/hex: invalid byte: U+{:04X}", pair[0]))?;
        if pair.len() < 2 {
            return Err("encoding/hex: odd length hex string".into());
        }
        let lo = val(pair[1]).ok_or_else(|| format!("encoding/hex: invalid byte: U+{:04X}", pair[1]))?;
        let _ = i;
        out.push(hi << 4 | lo);
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
