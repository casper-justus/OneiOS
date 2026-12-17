// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from fwprep's aea/decrypt.go and aea/aea_string.go (pkg/aea of github.com/blacktop/ipsw v3.1.758, MIT).

use crate::aea::read_err;
use crate::readat::ReadAt;
use crate::util::{errorf, hex, num_cpu, path_err, Error, Result};
use aes::cipher::{KeyIvInit, StreamCipher};
use hkdf::Hkdf;
use hmac::{Hmac as HmacImpl, Mac};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{self, Cursor, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

type HmacSha256 = HmacImpl<Sha256>;
type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;

pub const MAGIC: &[u8; 4] = b"AEA1";
pub const MAIN_KEY_INFO: &[u8] = b"AEA_AMK";
pub const ROOT_HEADER_ENCRYPTED_KEY_INFO: &[u8] = b"AEA_RHEK";
pub const CLUSTER_KEY_INFO: &[u8] = b"AEA_CK";
pub const CLUSTER_KEY_MATERIAL_INFO: &[u8] = b"AEA_CHEK";
pub const SEGMENT_KEY_INFO: &[u8] = b"AEA_SK";
pub const SIGNATURE_ENCRYPTION_DERIVATION_KEY_INFO: &[u8] = b"AEA_SEK";
pub const SIGNATURE_ENCRYPTION_KEY_INFO: &[u8] = b"AEA_SEK2";
pub const PADDING_KEY_INFO: &[u8] = b"AEA_PAK";

pub const PROFILE_SIGNED: u32 = 0;
pub const PROFILE_SYMMETRIC_ENCRYPTION: u32 = 1;
pub const PROFILE_SYMMETRIC_ENCRYPTION_SIGNED: u32 = 2;
pub const PROFILE_ASYMMETRIC_ENCRYPTION: u32 = 3;
pub const PROFILE_ASYMMETRIC_ENCRYPTION_SIGNED: u32 = 4;
pub const PROFILE_PASSWORD_ENCRYPTION: u32 = 5;

pub const CHECKSUM_NONE: u8 = 0;
pub const CHECKSUM_MURMUR: u8 = 1;
pub const CHECKSUM_SHA256: u8 = 2;

pub(crate) fn checksum_size(kind: u8) -> Option<u32> {
    match kind {
        CHECKSUM_NONE => Some(0),
        CHECKSUM_MURMUR => Some(8),
        CHECKSUM_SHA256 => Some(32),
        _ => None,
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Compression(pub u8);

impl Compression {
    pub const NONE: Compression = Compression(b'-');
    pub const LZ4: Compression = Compression(b'4');
    pub const LZBITMAP: Compression = Compression(b'b');
    pub const LZFSE: Compression = Compression(b'e');
    pub const LZVN: Compression = Compression(b'f');
    pub const LZMA: Compression = Compression(b'x');
    pub const ZLIB: Compression = Compression(b'z');
}

impl fmt::Display for Compression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::NONE => f.write_str("NONE"),
            Self::LZ4 => f.write_str("LZ4"),
            Self::LZBITMAP => f.write_str("LZBITMAP"),
            Self::LZFSE => f.write_str("LZFSE"),
            Self::LZVN => f.write_str("LZVN"),
            Self::LZMA => f.write_str("LZMA"),
            Self::ZLIB => f.write_str("ZLIB"),
            Compression(other) => write!(f, "compressionType({other})"),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub magic: [u8; 4],
    pub profile_and_scrypt_strength: u32,
    pub auth_data_length: u32,
}

impl Header {
    pub fn from_bytes(b: &[u8; 12]) -> Self {
        Self {
            magic: b[0..4].try_into().unwrap(),
            profile_and_scrypt_strength: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            auth_data_length: u32::from_le_bytes(b[8..12].try_into().unwrap()),
        }
    }

    pub fn profile_id(&self) -> u32 {
        self.profile_and_scrypt_strength & 0x00ff_ffff
    }

    pub fn scrypt_strength(&self) -> u8 {
        (self.profile_and_scrypt_strength >> 24) as u8
    }
}

impl fmt::Display for Header {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "magic: {} profile: {} scrypt_strength: {} length: {:#x}",
            String::from_utf8_lossy(&self.magic),
            self.profile_id(),
            self.scrypt_strength(),
            self.auth_data_length
        )
    }
}

pub type Hmac = [u8; 32];

struct EncRootHeader {
    hmac: Hmac,
    data: [u8; 48],
    cluster_hmac: Hmac,
}

impl EncRootHeader {
    const SIZE: usize = 32 + 48 + 32;

    fn from_bytes(b: &[u8; Self::SIZE]) -> Self {
        Self {
            hmac: b[0..32].try_into().unwrap(),
            data: b[32..80].try_into().unwrap(),
            cluster_hmac: b[80..112].try_into().unwrap(),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RootHeader {
    pub file_size: u64,
    pub encrypted_size: u64,
    pub segment_size: u32,
    pub segments_per_cluster: u32,
    pub compression: Compression,
    pub checksum: u8,
}

impl RootHeader {
    fn from_bytes(b: &[u8; 48]) -> Self {
        Self {
            file_size: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            encrypted_size: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            segment_size: u32::from_le_bytes(b[16..20].try_into().unwrap()),
            segments_per_cluster: u32::from_le_bytes(b[20..24].try_into().unwrap()),
            compression: Compression(b[24]),
            checksum: b[25],
        }
    }
}

#[derive(Copy, Clone, Default)]
pub(crate) struct HeaderKey {
    pub mac: Hmac,
    pub key: [u8; 32],
    pub iv: [u8; 16],
}

impl HeaderKey {
    pub(crate) fn from_bytes(b: &[u8; 80]) -> Self {
        Self {
            mac: b[0..32].try_into().unwrap(),
            key: b[32..64].try_into().unwrap(),
            iv: b[64..80].try_into().unwrap(),
        }
    }
}

#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct SegmentHeader {
    pub decompressed_size: u32,
    pub compressed_size: u32,
    pub checksum: [u8; 32],
}

pub(crate) fn crypt_ctr(data: &[u8], key: &[u8], iv: &[u8]) -> Result<Vec<u8>> {
    let mut out = data.to_vec();
    decrypt_ctr_in_place(&mut out, key, iv)?;
    Ok(out)
}

pub(crate) fn decrypt_ctr_in_place(data: &mut [u8], key: &[u8], iv: &[u8]) -> Result<()> {
    let mut cipher =
        Aes256Ctr::new_from_slices(key, iv).map_err(|e| errorf!("failed to create new AES cipher: {e}"))?;
    cipher.apply_keystream(data);
    Ok(())
}

pub(crate) fn derive_key(in_key: &[u8], salt: &[u8], info: &[u8]) -> Result<Vec<u8>> {
    let hk = Hkdf::<Sha256>::new(if salt.is_empty() { None } else { Some(salt) }, in_key);
    let mut key = vec![0u8; in_key.len()];
    hk.expand(info, &mut key).map_err(|e| errorf!("failed to derive key: {e}"))?;
    Ok(key)
}

pub(crate) fn expand_header_key(hk: &Hkdf<Sha256>, info: &[u8]) -> Result<HeaderKey> {
    let mut buf = [0u8; 80];
    hk.expand(info, &mut buf).map_err(|e| errorf!("failed to derive key: {e}"))?;
    Ok(HeaderKey::from_bytes(&buf))
}

pub(crate) fn get_hmac(key: &[u8], data: &[u8], salt: &[u8]) -> Hmac {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    if !salt.is_empty() {
        mac.update(salt);
    }
    mac.update(data);
    mac.update(&(salt.len() as u64).to_le_bytes());
    mac.finalize().into_bytes().into()
}

fn hmac_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn get_root_header_hmac(
    key: &[u8],
    data: &[u8],
    cluster_mac: &Hmac,
    source: &dyn ReadAt,
    auth_offset: u64,
    auth_size: u32,
) -> Result<Hmac> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(cluster_mac);
    let mut rem = auth_size as u64;
    let mut pos = auth_offset;
    let mut buf = [0u8; 32 << 10];
    while rem > 0 {
        let take = (rem as usize).min(buf.len());
        source
            .read_exact_at(&mut buf[..take], pos)
            .map_err(|e| errorf!("failed to read auth data: {}", read_err(&e)))?;
        mac.update(&buf[..take]);
        pos += take as u64;
        rem -= take as u64;
    }
    mac.update(data);
    let salt_len = (cluster_mac.len() as u64) + (auth_size as u64);
    mac.update(&salt_len.to_le_bytes());
    Ok(mac.finalize().into_bytes().into())
}

/// AEA uses MurmurHash2's 64-bit variant, not MurmurHash3.
pub(crate) fn murmur64(mut data: &[u8]) -> u64 {
    const MULTIPLIER: u64 = 0xc6a4_a793_5bd1_e995;
    let mut h = 0xE223_6FDC_26A5_F6D2u64 ^ (data.len() as u64).wrapping_mul(MULTIPLIER);
    while data.len() >= 8 {
        let mut k = u64::from_le_bytes(data[..8].try_into().unwrap());
        k = k.wrapping_mul(MULTIPLIER);
        k ^= k >> 47;
        k = k.wrapping_mul(MULTIPLIER);
        h = (h ^ k).wrapping_mul(MULTIPLIER);
        data = &data[8..];
    }
    for (i, &b) in data.iter().enumerate() {
        h ^= (b as u64) << (8 * i);
    }
    if !data.is_empty() {
        h = h.wrapping_mul(MULTIPLIER);
    }
    h ^= h >> 47;
    h = h.wrapping_mul(MULTIPLIER);
    h ^ (h >> 47)
}

/// Validate LZBITMAP chunk headers before decoding.
pub(crate) fn validate_lz_bitmap_size(mut data: &[u8], mut remaining: usize) -> Result<()> {
    if data.len() < 4 || u32::from_le_bytes(data[..4].try_into().unwrap()) != 0x094d_425a {
        return Err(Error::msg("invalid LZBITMAP magic"));
    }
    data = &data[4..];
    while data.len() >= 6 {
        let compressed = (data[0] as usize) | ((data[1] as usize) << 8) | ((data[2] as usize) << 16);
        let decoded = (data[3] as usize) | ((data[4] as usize) << 8) | ((data[5] as usize) << 16);
        if compressed < 6 || compressed > data.len() || decoded > 0x8000 || decoded > remaining {
            return Err(Error::msg("invalid LZBITMAP chunk size"));
        }
        remaining -= decoded;
        data = &data[compressed..];
        if decoded == 0 {
            if remaining != 0 {
                return Err(errorf!("short LZBITMAP output: missing {remaining} bytes"));
            }
            return Ok(());
        }
    }
    Err(Error::msg("missing LZBITMAP terminator"))
}

// Limits exposed by Apple's AEAContext setters.
pub(crate) const MAX_AEA_SEGMENT_SIZE: u32 = 256 << 20;
pub(crate) const MAX_AEA_SEGMENTS_PER_CLUSTER: u32 = 256 << 10;
pub(crate) const DECRYPT_MEMORY_BUDGET: usize = 32 << 20;
const MAX_DECRYPT_WORKERS: usize = 8;
// Rough upper bound matching lzfse's scratch buffer size for worker budget sizing.
const LZFSE_SCRATCH_ESTIMATE: u64 = 512 << 10;

#[derive(Clone)]
pub(crate) struct DecryptSegment {
    pub cluster: u32,
    pub index: u32,
    pub header: SegmentHeader,
    pub mac: Hmac,
    pub cluster_prk: Arc<[u8; 32]>,
    pub input: u64,
    pub output: u64,
}

#[derive(Default)]
pub(crate) struct SegmentDecoder {
    data: Vec<u8>,
    decoded: Vec<u8>,
    scratch: Vec<u8>,
    lzfse: lzfse_rust::LzfseRingDecoder,
}

struct LimitedWriter<'a> {
    out: &'a mut Vec<u8>,
    limit: usize,
    overflowed: bool,
}

impl Write for LimitedWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.out.len().saturating_add(buf.len()) > self.limit {
            self.overflowed = true;
            return Err(io::Error::other("decompressed output exceeds limit"));
        }
        self.out.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl SegmentDecoder {
    pub(crate) fn decrypt(
        &mut self,
        source: &dyn ReadAt,
        job: &DecryptSegment,
        compression: Compression,
        checksum: u8,
    ) -> Result<&[u8]> {
        let compressed_size = job.header.compressed_size as usize;
        self.data.resize(compressed_size, 0);
        source
            .read_exact_at(&mut self.data, job.input)
            .map_err(|e| errorf!("failed to read segment data: {}", read_err(&e)))?;

        let mut key_info = [0u8; SEGMENT_KEY_INFO.len() + 4];
        key_info[..SEGMENT_KEY_INFO.len()].copy_from_slice(SEGMENT_KEY_INFO);
        key_info[SEGMENT_KEY_INFO.len()..].copy_from_slice(&job.index.to_le_bytes());

        let prk =
            Hkdf::<Sha256>::from_prk(&job.cluster_prk[..]).map_err(|e| errorf!("failed to derive segment key: {e}"))?;
        let key = expand_header_key(&prk, &key_info).map_err(|e| errorf!("failed to derive segment key: {e}"))?;

        let mac = get_hmac(&key.mac, &self.data, &[]);
        if !hmac_equal(&job.mac, &mac) {
            return Err(errorf!("invalid segment #{} HMAC: {}; expected {}", job.index, hex(&job.mac), hex(&mac)));
        }
        decrypt_ctr_in_place(&mut self.data, &key.key, &key.iv)
            .map_err(|e| errorf!("failed to decrypt segment data: {e}"))?;

        let plain: &[u8] = if job.header.compressed_size != job.header.decompressed_size {
            let size = job.header.decompressed_size as usize;
            self.decoded.clear();
            self.decoded.reserve(size);
            match compression {
                Compression::LZBITMAP => {
                    validate_lz_bitmap_size(&self.data, size)?;
                    zbitmap::decompress(&self.data, &mut self.decoded, size)
                        .map_err(|e| errorf!("failed to decompress LZBITMAP segment {}: {e}", job.index))?;
                    if self.decoded.len() != size {
                        return Err(errorf!(
                            "invalid LZBITMAP segment {} size: got {}; expected {size}",
                            job.index,
                            self.decoded.len()
                        ));
                    }
                }
                Compression::LZFSE => {
                    let mut input = self.data.as_slice();
                    let mut writer = LimitedWriter { out: &mut self.decoded, limit: size, overflowed: false };
                    let res = self.lzfse.decode(&mut input, &mut writer);
                    if res.is_err() || writer.overflowed || self.decoded.len() != size {
                        return Err(errorf!(
                            "invalid LZFSE segment {} size: got {}; expected {size}",
                            job.index,
                            self.decoded.len()
                        ));
                    }
                }
                Compression::LZVN => {
                    // Wrap bare LZVN bytes in a single bvxn block + bvx$ end-of-stream marker.
                    self.scratch.clear();
                    self.scratch.extend_from_slice(b"bvxn");
                    self.scratch.extend_from_slice(&(size as u32).to_le_bytes());
                    self.scratch.extend_from_slice(&(self.data.len() as u32).to_le_bytes());
                    self.scratch.extend_from_slice(&self.data);
                    self.scratch.extend_from_slice(b"bvx$");
                    let res = lzfse_rust::decode_bytes(&self.scratch, &mut self.decoded);
                    if res.is_err() || self.decoded.len() != size {
                        return Err(errorf!(
                            "invalid LZVN segment {} size: got {}; expected {size}",
                            job.index,
                            self.decoded.len()
                        ));
                    }
                }
                Compression::LZMA => {
                    let mut cursor = Cursor::new(self.data.as_slice());
                    let mut writer = LimitedWriter { out: &mut self.decoded, limit: size, overflowed: false };
                    if let Err(e) = lzma_rs::xz_decompress(&mut cursor, &mut writer) {
                        if writer.overflowed {
                            return Err(errorf!("invalid LZMA segment {} size or checksum", job.index));
                        }
                        return Err(errorf!("failed to read LZMA segment {}: {e}", job.index));
                    }
                    if self.decoded.len() != size {
                        return Err(errorf!("invalid LZMA segment {} size or checksum", job.index));
                    }
                }
                Compression::ZLIB => {
                    let mut zr = flate2::read::ZlibDecoder::new(self.data.as_slice());
                    self.decoded.resize(size, 0);
                    zr.read_exact(&mut self.decoded)
                        .map_err(|e| errorf!("failed to read zlib decompressed data: {}", read_err(&e)))?;
                    let mut extra = [0u8; 1];
                    match zr.read(&mut extra) {
                        Ok(0) => {}
                        _ => return Err(errorf!("invalid zlib segment {} size or checksum", job.index)),
                    }
                }
                other => {
                    return Err(errorf!("unsupported compression type: {other}"));
                }
            }
            &self.decoded[..size]
        } else {
            &self.data[..compressed_size]
        };

        match checksum {
            CHECKSUM_NONE => {}
            CHECKSUM_SHA256 => {
                let computed: [u8; 32] = Sha256::digest(plain).into();
                if computed != job.header.checksum {
                    return Err(errorf!(
                        "invalid SHA256 checksum for segment {} (cluster {}): expected {}; got {}",
                        job.index,
                        job.cluster,
                        hex(&job.header.checksum),
                        hex(&computed)
                    ));
                }
            }
            CHECKSUM_MURMUR => {
                let expected = u64::from_le_bytes(job.header.checksum[..8].try_into().unwrap());
                let computed = murmur64(plain);
                if computed != expected {
                    return Err(errorf!(
                        "invalid MURMUR checksum for segment {} (cluster {}): expected {expected:x}; got {computed:x}",
                        job.index,
                        job.cluster
                    ));
                }
            }
            other => {
                return Err(errorf!("unsupported checksum type: {other}"));
            }
        }
        Ok(plain)
    }

    /// Hand the decoder's plaintext buffer to a caller and take back a spare buffer for reuse.
    /// Stored segments (`compressed_size == decompressed_size`) were decrypted in `self.data`;
    /// compressed segments were decompressed into `self.decoded`.
    pub(crate) fn swap_output(&mut self, stored: bool, spare: Vec<u8>) -> Vec<u8> {
        if stored {
            std::mem::replace(&mut self.data, spare)
        } else {
            std::mem::replace(&mut self.decoded, spare)
        }
    }
}

pub(crate) fn verify_padding(
    cancel: Option<&AtomicBool>,
    source: &dyn ReadAt,
    mut offset: u64,
    mut size: u64,
    main_key: &[u8],
    expected: &Hmac,
) -> Result<()> {
    if size == 0 {
        return Ok(());
    }
    let hk = Hkdf::<Sha256>::new(None, main_key);
    let key = expand_header_key(&hk, PADDING_KEY_INFO).map_err(|e| errorf!("failed to derive padding key: {e}"))?;
    let mut mac = HmacSha256::new_from_slice(&key.mac).expect("HMAC accepts any key size");
    let mut buf = [0u8; 32 << 10];
    while size > 0 {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(Error::msg("context canceled"));
        }
        let n = (size as usize).min(buf.len());
        source
            .read_exact_at(&mut buf[..n], offset)
            .map_err(|e| errorf!("failed to read padding data: {}", read_err(&e)))?;
        mac.update(&buf[..n]);
        offset += n as u64;
        size -= n as u64;
    }
    let actual: Hmac = mac.finalize().into_bytes().into();
    if !hmac_equal(expected, &actual) {
        return Err(errorf!("invalid padding HMAC: {}; expected {}", hex(&actual), hex(expected)));
    }
    Ok(())
}

/// Authenticate the cluster header chain starting at `offset` and pass every
/// segment to `emit` in order, without reading segment payloads. Returns the
/// offset and expected HMAC of the trailing padding.
#[allow(clippy::too_many_arguments)]
pub(crate) fn walk_segments<F>(
    cancel: Option<&AtomicBool>,
    source: &dyn ReadAt,
    mut offset: u64,
    archive_size: u64,
    main_key: &[u8],
    mut cluster_mac: Hmac,
    root: RootHeader,
    checksum_bytes: u32,
    mut emit: F,
) -> Result<(u64, Hmac)>
where
    F: FnMut(DecryptSegment) -> Result<()>,
{
    let entry_size = checksum_bytes as usize + 8;
    let spc = root.segments_per_cluster as usize;
    let headers_size = entry_size * spc;
    let cluster_header_len = headers_size + 32 + 32 * spc;
    let mut cluster_header = vec![0u8; cluster_header_len];
    let mut output = 0u64;
    let mut cluster = 0u32;
    while output < root.file_size {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(Error::msg("context canceled"));
        }
        let (cluster_key, material) = cluster_key_material(main_key, cluster)?;
        if offset.checked_add(cluster_header_len as u64).is_none_or(|end| end > archive_size) {
            return Err(errorf!("failed to read cluster {cluster} header: unexpected EOF"));
        }
        source
            .read_exact_at(&mut cluster_header, offset)
            .map_err(|e| errorf!("failed to read cluster {cluster} header: {}", read_err(&e)))?;
        let (headers, macs) = cluster_header.split_at_mut(headers_size);
        let mac = get_hmac(&material.mac, headers, macs);
        if !hmac_equal(&cluster_mac, &mac) {
            return Err(errorf!("invalid cluster #{cluster} HMAC: {}; expected {}", hex(&cluster_mac), hex(&mac)));
        }
        cluster_mac.copy_from_slice(&macs[..32]);
        decrypt_ctr_in_place(headers, &material.key, &material.iv)
            .map_err(|e| errorf!("failed to decrypt segment headers: {e}"))?;
        offset += cluster_header_len as u64;

        let (prk_ga, _) = Hkdf::<Sha256>::extract(None, &cluster_key);
        let prk_arr: [u8; 32] = prk_ga.into();
        let cluster_prk = Arc::new(prk_arr);

        for index in 0..root.segments_per_cluster {
            let idx = index as usize;
            let entry = &headers[idx * entry_size..(idx + 1) * entry_size];
            let decompressed_size = u32::from_le_bytes(entry[0..4].try_into().unwrap());
            let compressed_size = u32::from_le_bytes(entry[4..8].try_into().unwrap());
            let mut checksum = [0u8; 32];
            checksum[..checksum_bytes as usize].copy_from_slice(&entry[8..8 + checksum_bytes as usize]);
            let mut seg_mac = [0u8; 32];
            seg_mac.copy_from_slice(&macs[32 + 32 * idx..32 + 32 * (idx + 1)]);

            let expected = (root.segment_size as u64).min(root.file_size - output);
            if decompressed_size as u64 != expected {
                return Err(errorf!(
                    "invalid segment {index} (cluster {cluster}) size: {decompressed_size}; expected {expected}"
                ));
            }
            let compressed = compressed_size as u64;
            if expected == 0 {
                if compressed != 0 {
                    return Err(errorf!("nonempty unused segment {index} (cluster {cluster})"));
                }
                continue;
            }
            if compressed == 0 || compressed > root.segment_size as u64 || compressed > archive_size - offset {
                return Err(errorf!("invalid compressed size for segment {index} (cluster {cluster}): {compressed}"));
            }
            let job = DecryptSegment {
                cluster,
                index,
                header: SegmentHeader { decompressed_size, compressed_size, checksum },
                mac: seg_mac,
                cluster_prk: Arc::clone(&cluster_prk),
                input: offset,
                output,
            };
            emit(job)?;
            offset += compressed;
            output += expected;
        }
        cluster = cluster.wrapping_add(1);
    }
    Ok((offset, cluster_mac))
}

/// Bound an authenticated root header against the archive size.
pub(crate) fn validate_root(root: RootHeader, archive_size: u64) -> Result<u32> {
    let Some(checksum_bytes) = checksum_size(root.checksum) else {
        return Err(errorf!("unsupported checksum type: {}", root.checksum));
    };
    if root.file_size > i64::MAX as u64
        || root.segment_size == 0
        || root.segment_size > MAX_AEA_SEGMENT_SIZE
        || root.segments_per_cluster == 0
        || root.segments_per_cluster > MAX_AEA_SEGMENTS_PER_CLUSTER
    {
        return Err(Error::msg("invalid AEA root dimensions"));
    }
    let cluster_size = (root.segment_size as u64) * (root.segments_per_cluster as u64);
    if root.file_size > 0 && (root.file_size - 1) / cluster_size >= (1u64 << 32) {
        return Err(Error::msg("too many AEA clusters"));
    }
    if root.encrypted_size != archive_size {
        return Err(errorf!("invalid encrypted file size: {archive_size}; expected {}", root.encrypted_size));
    }
    Ok(checksum_bytes)
}

#[allow(clippy::too_many_arguments)]
fn decrypt_clusters(
    source: &dyn ReadAt,
    archive_size: u64,
    offset: u64,
    outfile: &mut File,
    main_key: &[u8],
    cluster_mac: Hmac,
    root: RootHeader,
) -> Result<()> {
    let checksum_bytes = validate_root(root, archive_size)?;
    if root.file_size == 0 {
        return verify_padding(None, source, offset, archive_size - offset, main_key, &cluster_mac);
    }

    let worker_bytes = 2 * (root.segment_size as u64) + 1 + LZFSE_SCRATCH_ESTIMATE;
    let budget_workers = (DECRYPT_MEMORY_BUDGET as u64 / worker_bytes).max(1) as usize;
    let total_segments = (root.file_size - 1) / (root.segment_size as u64) + 1;
    let workers = num_cpu().min(MAX_DECRYPT_WORKERS).min(budget_workers).min(total_segments as usize).max(1);

    let cancel = AtomicBool::new(false);
    let first_err: Mutex<Option<Error>> = Mutex::new(None);
    let record_err = |err: Error| {
        cancel.store(true, Ordering::Release);
        let mut slot = first_err.lock().unwrap();
        if slot.is_none() {
            *slot = Some(err);
        }
    };

    let (job_tx, job_rx) = mpsc::sync_channel::<DecryptSegment>(workers);
    let job_rx = Mutex::new(job_rx);
    let (res_tx, res_rx) = mpsc::sync_channel::<(u64, Vec<u8>)>(workers);

    std::thread::scope(|scope| {
        // Worker threads: read, verify, decrypt, and decompress segments in parallel.
        for _ in 0..workers {
            let job_rx = &job_rx;
            let res_tx = res_tx.clone();
            let cancel = &cancel;
            let record_err = &record_err;
            scope.spawn(move || {
                let mut decoder = SegmentDecoder::default();
                loop {
                    if cancel.load(Ordering::Acquire) {
                        return;
                    }
                    let job = {
                        let rx = job_rx.lock().unwrap();
                        rx.recv()
                    };
                    let Ok(job) = job else { return };
                    if cancel.load(Ordering::Acquire) {
                        return;
                    }
                    match decoder.decrypt(source, &job, root.compression, root.checksum) {
                        Ok(plain) => {
                            let buf = plain.to_vec();
                            if res_tx.send((job.output, buf)).is_err() {
                                return;
                            }
                        }
                        Err(err) => {
                            record_err(errorf!("failed to decrypt cluster #{}: {err}", job.cluster));
                            return;
                        }
                    }
                }
            });
        }
        drop(res_tx);

        // Walker thread: authenticate cluster header chain, enqueue segments, verify trailing padding.
        {
            let cancel = &cancel;
            let record_err = &record_err;
            scope.spawn(move || {
                let res = walk_segments(
                    Some(cancel),
                    source,
                    offset,
                    archive_size,
                    main_key,
                    cluster_mac,
                    root,
                    checksum_bytes,
                    |job| {
                        if cancel.load(Ordering::Acquire) {
                            return Err(Error::msg("context canceled"));
                        }
                        job_tx.send(job).map_err(|_| Error::msg("context canceled"))
                    },
                );
                drop(job_tx);
                match res {
                    Ok((padding, padding_mac)) => {
                        if let Err(err) = verify_padding(
                            Some(cancel),
                            source,
                            padding,
                            archive_size - padding,
                            main_key,
                            &padding_mac,
                        ) {
                            record_err(err);
                        }
                    }
                    Err(err) => record_err(err),
                }
            });
        }

        // Writer loop on current thread: write plaintext segments in offset order.
        let mut pending: HashMap<u64, Vec<u8>> = HashMap::with_capacity(workers);
        let mut next = 0u64;
        while next < root.file_size {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let Ok((off, data)) = res_rx.recv() else {
                break;
            };
            pending.insert(off, data);
            while let Some(data) = pending.remove(&next) {
                if let Err(err) = outfile.write_all(&data) {
                    record_err(errorf!("failed to write decompressed decrypted data to file: {}", read_err(&err)));
                    break;
                }
                next += data.len() as u64;
            }
        }
        drop(res_rx);
    });

    if let Some(err) = first_err.into_inner().unwrap() {
        return Err(err);
    }
    Ok(())
}

/// Authenticate the root header of a symmetric archive. Returns the main key,
/// the root header, the first cluster's expected HMAC, and the byte offset of
/// the first cluster header.
pub(crate) fn read_prologue(
    source: &dyn ReadAt,
    size: u64,
    symmetric_key: &[u8],
) -> Result<(Vec<u8>, RootHeader, Hmac, u64)> {
    if size < 12 {
        let msg = if size == 0 { "EOF" } else { "unexpected EOF" };
        return Err(errorf!("failed to read AEA header: {msg}"));
    }
    let mut hdr_bytes = [0u8; 12];
    source.read_exact_at(&mut hdr_bytes, 0).map_err(|e| errorf!("failed to read AEA header: {}", read_err(&e)))?;
    let hdr = Header::from_bytes(&hdr_bytes);

    if &hdr.magic != MAGIC {
        return Err(errorf!(
            "invalid AEA header: found '{}' expected '{}'",
            String::from_utf8_lossy(&hdr.magic),
            String::from_utf8_lossy(MAGIC)
        ));
    }

    if hdr.profile_id() != PROFILE_SYMMETRIC_ENCRYPTION {
        return Err(errorf!("invalid profile: {}; expected {}", hdr.profile_id(), PROFILE_SYMMETRIC_ENCRYPTION));
    }

    let auth_offset = 12u64;
    let auth_size = hdr.auth_data_length as u64;
    let prologue_end = auth_offset.checked_add(auth_size).and_then(|v| v.checked_add(32 + EncRootHeader::SIZE as u64));
    if prologue_end.is_none_or(|end| size < end) {
        return Err(Error::msg("truncated AEA prologue: unexpected EOF"));
    }

    let salt_offset = auth_offset + auth_size;
    let mut main_salt = [0u8; 32];
    source
        .read_exact_at(&mut main_salt, salt_offset)
        .map_err(|e| errorf!("failed to read main salt: {}", read_err(&e)))?;

    let mut main_info = Vec::with_capacity(MAIN_KEY_INFO.len() + 4);
    main_info.extend_from_slice(MAIN_KEY_INFO);
    main_info.extend_from_slice(&hdr.profile_and_scrypt_strength.to_le_bytes());
    let main_key =
        derive_key(symmetric_key, &main_salt, &main_info).map_err(|e| errorf!("failed to derive main key: {e}"))?;

    let mut enc_root_bytes = [0u8; EncRootHeader::SIZE];
    source
        .read_exact_at(&mut enc_root_bytes, salt_offset + 32)
        .map_err(|e| errorf!("failed to read encrypted root header: {}", read_err(&e)))?;
    let enc_root = EncRootHeader::from_bytes(&enc_root_bytes);

    let root_hk = Hkdf::<Sha256>::new(None, &main_key);
    let root_hdr_key = expand_header_key(&root_hk, ROOT_HEADER_ENCRYPTED_KEY_INFO)
        .map_err(|e| errorf!("failed to derive root header key: {e}"))?;

    let rhmac = get_root_header_hmac(
        &root_hdr_key.mac,
        &enc_root.data,
        &enc_root.cluster_hmac,
        source,
        auth_offset,
        hdr.auth_data_length,
    )
    .map_err(|e| errorf!("failed to get encrypted root header HMAC: {e}"))?;

    if !hmac_equal(&enc_root.hmac, &rhmac) {
        return Err(errorf!("invalid root header HMAC: {}; expected {}", hex(&enc_root.hmac), hex(&rhmac)));
    }

    let root_hdr_data = crypt_ctr(&enc_root.data, &root_hdr_key.key, &root_hdr_key.iv)
        .map_err(|e| errorf!("failed to decrypt root header: {e}"))?;
    let root_arr: [u8; 48] = root_hdr_data.try_into().unwrap();
    let root = RootHeader::from_bytes(&root_arr);
    let offset = salt_offset + 32 + EncRootHeader::SIZE as u64;
    Ok((main_key, root, enc_root.cluster_hmac, offset))
}

/// Write the plain contents of the archive `in_path` to `out_path`.
/// `key` is the symmetric key (`Metadata::symmetric_key`).
pub fn decrypt(in_path: &str, out_path: &str, key: &[u8]) -> Result<()> {
    let f = File::open(in_path)
        .map_err(|e| errorf!("decrypt: failed to open AEA file: {}", path_err("open", in_path)(e)))?;
    let finfo = f.metadata().map_err(|e| errorf!("failed to get input file info: {}", path_err("stat", in_path)(e)))?;
    let size = finfo.len();
    let (main_key, root_hdr, cluster_mac, offset) = read_prologue(&f, size, key)?;

    let mut of = File::create(out_path)
        .map_err(|e| errorf!("failed to create output file: {}", path_err("open", out_path)(e)))?;

    decrypt_clusters(&f, size, offset, &mut of, &main_key, cluster_mac, root_hdr)
        .map_err(|e| errorf!("failed to decrypt clusters: {e}"))?;

    let out_info =
        of.metadata().map_err(|e| errorf!("failed to get output file info: {}", path_err("stat", out_path)(e)))?;
    if out_info.len() != root_hdr.file_size {
        return Err(errorf!("invalid file size: {}; expected {}", out_info.len(), root_hdr.file_size));
    }
    Ok(())
}

pub(crate) fn cluster_key_material(main_key: &[u8], index: u32) -> Result<(Vec<u8>, HeaderKey)> {
    let mut info = [0u8; CLUSTER_KEY_INFO.len() + 4];
    info[..CLUSTER_KEY_INFO.len()].copy_from_slice(CLUSTER_KEY_INFO);
    info[CLUSTER_KEY_INFO.len()..].copy_from_slice(&index.to_le_bytes());
    let key = derive_key(main_key, &[], &info).map_err(|e| errorf!("failed to derive cluster key: {e}"))?;
    let hk = Hkdf::<Sha256>::new(None, &key);
    let material = expand_header_key(&hk, CLUSTER_KEY_MATERIAL_INFO)
        .map_err(|e| errorf!("failed to derive cluster header key: {e}"))?;
    Ok((key, material))
}
