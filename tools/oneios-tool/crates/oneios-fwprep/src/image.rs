// SPDX-License-Identifier: GPL-3.0-or-later

//! APFS image reader over random-access `ReadAt` (plain, GPT-wrapped, AEA-encrypted, or ZIP section),
//! plus parallel tree extraction (`ls`, `extract`, `decrypt` from iDroid's `image.go`).

use std::collections::{HashMap, VecDeque};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use crate::aea::{read_metadata, Reader as AeaReader, DEFAULT_DIAL};
use crate::readat::ReadAt;
use crate::util::{
    chmod, copy_file, errno_text, errorf, mkdir_all, num_cpu, path_err, quote, read_file, remove, symlink, write_file,
    Error, Result, UmaskGuard,
};

// APFS constants (Apple File System Reference).
const OBJ_PHYSICAL: u32 = 0x4000_0000;
const BTNODE_ROOT: u16 = 0x0001;
const BTNODE_FIXED_KV_SIZE: u16 = 0x0004;
const BTREE_HASHED: u32 = 0x0080;
const APFS_INCOMPAT_SEALED_VOLUME: u64 = 0x20;

const TYPE_INODE: u64 = 3;
const TYPE_XATTR: u64 = 4;
const TYPE_FILE_EXTENT: u64 = 8;
const TYPE_DIR_REC: u64 = 9;
const ROOT_DIR: u64 = 2;

pub(crate) const DT_DIR: u16 = 4;
pub(crate) const DT_REG: u16 = 8;
pub(crate) const DT_LNK: u16 = 10;

const UF_COMPRESSED: u32 = 0x20;
const LENGTH_MASK: u64 = 0x00FF_FFFF_FFFF_FFFF;
const OID_MASK: u64 = (1 << 60) - 1;
const DECMPFS_CHUNK: usize = 0x10000;

/// Number of parallel file extraction workers: one per CPU core.
pub fn workers() -> usize {
    num_cpu().max(1)
}

/// An APFS image open for reading: plain, GPT-wrapped, or an AEA archive decrypted on demand.
/// Its source allows concurrent `ReadAt`; each worker constructs a lightweight `ApfsReader`.
pub struct Image {
    pub path: PathBuf,
    source: Arc<dyn ReadAt>,
    size: u64,
    volume: Option<ApfsVolumeMeta>,
}

#[derive(Clone)]
struct ApfsVolumeMeta {
    base: u64,
    block: usize,
    vol_omap: u64,
    physical: bool,
    root: u64,
    child_base: u64,
    fext_root: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub id: u64,
    pub kind: u16,
}

#[derive(Clone, Debug)]
pub struct ApfsFile {
    pub id: u64,
    pub private_id: u64,
    pub mode: u16,
    pub bsd_flags: u32,
    pub size: u64,
    decmpfs: Option<Vec<u8>>,
    resource_fork: Option<Vec<u8>>,
}

enum RawXattr {
    Inline(Vec<u8>),
    Stream(u64, u64),
}

/// Per-thread APFS reader with an LRU metadata block cache over a shared `Arc<dyn ReadAt>`.
pub struct ApfsReader {
    source: Arc<dyn ReadAt>,
    size: u64,
    meta: ApfsVolumeMeta,
    cache: HashMap<u64, (Arc<[u8]>, u64)>,
    cache_tick: u64,
}

const BLOCK_CACHE_CAP: usize = 512;

fn u16_le(d: &[u8], at: usize) -> Result<u16> {
    let bytes: [u8; 2] = d.get(at..at + 2).ok_or_else(|| errorf!("apfs: field outside block"))?.try_into().unwrap();
    Ok(u16::from_le_bytes(bytes))
}

fn u32_le(d: &[u8], at: usize) -> Result<u32> {
    let bytes: [u8; 4] = d.get(at..at + 4).ok_or_else(|| errorf!("apfs: field outside block"))?.try_into().unwrap();
    Ok(u32::from_le_bytes(bytes))
}

fn u64_le(d: &[u8], at: usize) -> Result<u64> {
    let bytes: [u8; 8] = d.get(at..at + 8).ok_or_else(|| errorf!("apfs: field outside block"))?.try_into().unwrap();
    Ok(u64::from_le_bytes(bytes))
}

fn u32_be(d: &[u8], at: usize) -> Option<usize> {
    let bytes: [u8; 4] = d.get(at..at + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes) as usize)
}

fn read_exact(source: &dyn ReadAt, buf: &mut [u8], off: u64) -> Result<()> {
    source.read_exact_at(buf, off).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            Error::msg("unexpected EOF")
        } else {
            Error::msg(errno_text(&e))
        }
    })
}

fn find_container(source: &dyn ReadAt, size: u64) -> Result<(u64, Vec<u8>)> {
    if size < 4096 {
        return Err(errorf!("image too small for APFS ({size} bytes)"));
    }
    let mut head = vec![0u8; 4096];
    read_exact(source, &mut head, 0)?;
    if &head[32..36] == b"NXSB" {
        return Ok((0, head));
    }
    for sector in [512u64, 4096u64] {
        if sector + 92 > size {
            continue;
        }
        let mut gpt = [0u8; 92];
        read_exact(source, &mut gpt, sector)?;
        if &gpt[..8] != b"EFI PART" {
            continue;
        }
        let entries_lba = u64_le(&gpt, 72)?;
        let count = u32_le(&gpt, 80)?.min(128) as u64;
        let entry_size = u32_le(&gpt, 84)? as usize;
        if !(48..=4096).contains(&entry_size) {
            continue;
        }
        let mut entry = vec![0u8; entry_size];
        let mut probe = [0u8; 36];
        for i in 0..count {
            let Some(off) =
                entries_lba.checked_mul(sector).and_then(|base| base.checked_add(i.saturating_mul(entry_size as u64)))
            else {
                break;
            };
            if off.checked_add(entry_size as u64).is_none_or(|end| end > size) {
                break;
            }
            read_exact(source, &mut entry, off)?;
            if entry[..16].iter().all(|b| *b == 0) {
                continue;
            }
            let first_lba = u64_le(&entry, 32)?;
            let Some(part_off) = first_lba.checked_mul(sector) else { continue };
            if part_off.checked_add(4096).is_none_or(|end| end > size) {
                continue;
            }
            read_exact(source, &mut probe, part_off)?;
            if &probe[32..36] == b"NXSB" {
                read_exact(source, &mut head, part_off)?;
                return Ok((part_off, head));
            }
        }
    }
    if size >= 512 {
        let mut koly = [0u8; 4];
        if source.read_exact_at(&mut koly, size - 512).is_ok() && &koly == b"koly" {
            return Err(errorf!("no APFS container found: UDIF disk image"));
        }
    }
    Err(errorf!("no APFS container found"))
}

fn fletcher64(block: &[u8]) -> u64 {
    let (mut a, mut b) = (0u64, 0u64);
    for (i, word) in block[8..].as_chunks::<4>().0.iter().enumerate() {
        a += u32::from_le_bytes(*word) as u64;
        b += a;
        if i % 1024 == 1023 {
            a %= 0xFFFF_FFFF;
            b %= 0xFFFF_FFFF;
        }
    }
    a %= 0xFFFF_FFFF;
    b %= 0xFFFF_FFFF;
    let low = 0xFFFF_FFFF - (a + b) % 0xFFFF_FFFF;
    let high = 0xFFFF_FFFF - (a + low) % 0xFFFF_FFFF;
    (high << 32) | low
}

fn open_volume_meta(source: &dyn ReadAt, size: u64) -> Result<ApfsVolumeMeta> {
    let (base, mut head) = find_container(source, size)?;
    let block = u32_le(&head, 36)? as usize;
    if block < 4096 || !block.is_power_of_two() || block > (1 << 20) {
        return Err(errorf!("invalid APFS block size {block}"));
    }
    if head.len() != block {
        head.resize(block, 0);
        read_exact(source, &mut head, base)?;
    }

    let read_block = |paddr: u64| -> Result<Vec<u8>> {
        let off = base
            .checked_add(paddr.checked_mul(block as u64).ok_or_else(|| errorf!("apfs block offset overflow"))?)
            .ok_or_else(|| errorf!("apfs block offset overflow"))?;
        if off.checked_add(block as u64).is_none_or(|end| end > size) {
            return Err(errorf!("apfs: block {paddr} out of range"));
        }
        let mut buf = vec![0u8; block];
        read_exact(source, &mut buf, off)?;
        Ok(buf)
    };

    // Scan checkpoint descriptor ring for the newest valid NXSB superblock (if contiguous).
    let xp_desc_blocks = u32_le(&head, 104)?;
    let xp_desc_base = u64_le(&head, 112)?;
    let mut best_sb = head;
    let mut best_xid = u64_le(&best_sb, 16)?;
    if xp_desc_blocks & 0x8000_0000 == 0 && xp_desc_blocks > 0 && xp_desc_blocks <= 1024 {
        for i in 0..u64::from(xp_desc_blocks) {
            if let Ok(cand) = read_block(xp_desc_base + i) {
                if cand.get(32..36) == Some(b"NXSB") {
                    let stored_sum = u64_le(&cand, 0).unwrap_or(0);
                    let cand_xid = u64_le(&cand, 16).unwrap_or(0);
                    if cand_xid > best_xid && fletcher64(&cand) == stored_sum {
                        best_xid = cand_xid;
                        best_sb = cand;
                    }
                }
            }
        }
    }

    let omap_oid = u64_le(&best_sb, 160)?;
    let max_fs = u32_le(&best_sb, 180)?.min(100) as usize;
    let mut first_fs_oid = 0u64;
    for i in 0..max_fs {
        let oid = u64_le(&best_sb, 184 + 8 * i)?;
        if oid != 0 {
            first_fs_oid = oid;
            break;
        }
    }
    if first_fs_oid == 0 {
        return Err(errorf!("apfs: container has no volumes"));
    }

    let container_omap = read_block(omap_oid)?;
    let container_omap_tree = u64_le(&container_omap, 48)?;

    let vol_sb_paddr = omap_lookup_raw(source, size, base, block, container_omap_tree, first_fs_oid)?;
    let vol_sb = read_block(vol_sb_paddr)?;
    if vol_sb.get(32..36) != Some(b"APSB") {
        return Err(errorf!("apfs: block {vol_sb_paddr} is not a volume superblock"));
    }
    if u64_le(&vol_sb, 0x108)? & 0x1 == 0 {
        return Err(errorf!("apfs: volume is encrypted"));
    }

    let vol_omap_oid = u64_le(&vol_sb, 0x80)?;
    let vol_omap_block = read_block(vol_omap_oid)?;
    let vol_omap = u64_le(&vol_omap_block, 48)?;
    let physical = u32_le(&vol_sb, 0x74)? & OBJ_PHYSICAL != 0;
    let root_oid = u64_le(&vol_sb, 0x88)?;
    let root = if physical { root_oid } else { omap_lookup_raw(source, size, base, block, vol_omap, root_oid)? };
    let root_data = read_block(root)?;
    let bt_flags = u32_le(&root_data, block - 40)?;
    let hashed = bt_flags & BTREE_HASHED != 0;
    let child_base = if hashed && !physical { root_oid } else { 0 };
    let incompat = u64_le(&vol_sb, 56)?;
    let fext_root = if incompat & APFS_INCOMPAT_SEALED_VOLUME != 0 { u64_le(&vol_sb, 1032)? } else { 0 };

    Ok(ApfsVolumeMeta { base, block, vol_omap, physical, root, child_base, fext_root })
}

fn omap_lookup_raw(source: &dyn ReadAt, size: u64, base: u64, block: usize, mut paddr: u64, oid: u64) -> Result<u64> {
    let mut data = vec![0u8; block];
    for _ in 0..64 {
        let off = base
            .checked_add(paddr.checked_mul(block as u64).ok_or_else(|| errorf!("apfs block offset overflow"))?)
            .ok_or_else(|| errorf!("apfs block offset overflow"))?;
        if off.checked_add(block as u64).is_none_or(|end| end > size) {
            return Err(errorf!("apfs: omap block {paddr} out of range"));
        }
        read_exact(source, &mut data, off)?;
        let (level, found) = omap_step(&data, block, oid)?;
        let Some(found) = found else {
            return Err(errorf!("apfs: object {oid} not in object map"));
        };
        if level == 0 {
            return Ok(found);
        }
        paddr = found;
    }
    Err(errorf!("apfs: object map deeper than 64 levels"))
}

fn omap_step(data: &[u8], block: usize, oid: u64) -> Result<(u16, Option<u64>)> {
    let flags = u16_le(data, 32)?;
    let level = u16_le(data, 34)?;
    let nkeys = u32_le(data, 36)? as usize;
    let toc = 56 + u16_le(data, 40)? as usize;
    let keys = toc + u16_le(data, 42)? as usize;
    let vals =
        block.checked_sub(if flags & BTNODE_ROOT != 0 { 40 } else { 0 }).ok_or_else(|| errorf!("apfs: bad node"))?;
    let fixed = flags & BTNODE_FIXED_KV_SIZE != 0;
    let kv_off = |i: usize| -> Result<(usize, usize)> {
        if fixed {
            Ok((u16_le(data, toc + 4 * i)? as usize, u16_le(data, toc + 4 * i + 2)? as usize))
        } else {
            Ok((u16_le(data, toc + 8 * i)? as usize, u16_le(data, toc + 8 * i + 4)? as usize))
        }
    };
    if level == 0 {
        let (mut lo, mut hi) = (0usize, nkeys);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (k, _) = kv_off(mid)?;
            let key_oid = u64_le(data, keys + k)?;
            if key_oid < oid {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut newest: Option<(u64, u64)> = None;
        for i in lo..nkeys {
            let (k, v) = kv_off(i)?;
            let key_oid = u64_le(data, keys + k)?;
            if key_oid != oid {
                break;
            }
            let key_xid = u64_le(data, keys + k + 8)?;
            if newest.is_none_or(|(xid, _)| key_xid > xid) {
                let value = vals.checked_sub(v).ok_or_else(|| errorf!("apfs: bad omap value offset"))?;
                let paddr = u64_le(data, value + 8)?;
                newest = Some((key_xid, paddr));
            }
        }
        Ok((0, newest.map(|(_, p)| p)))
    } else {
        let (mut lo, mut hi) = (0usize, nkeys);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (k, _) = kv_off(mid)?;
            let key_oid = u64_le(data, keys + k)?;
            if key_oid <= oid {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            Ok((level, None))
        } else {
            let (_, v) = kv_off(lo - 1)?;
            let value = vals.checked_sub(v).ok_or_else(|| errorf!("apfs: bad omap child offset"))?;
            Ok((level, Some(u64_le(data, value)?)))
        }
    }
}

impl ApfsReader {
    fn get_block(&mut self, paddr: u64) -> Result<Arc<[u8]>> {
        if let Some((cached, last)) = self.cache.get_mut(&paddr) {
            self.cache_tick = self.cache_tick.wrapping_add(1);
            *last = self.cache_tick;
            return Ok(Arc::clone(cached));
        }
        let off = self
            .meta
            .base
            .checked_add(
                paddr.checked_mul(self.meta.block as u64).ok_or_else(|| errorf!("apfs block offset overflow"))?,
            )
            .ok_or_else(|| errorf!("apfs block offset overflow"))?;
        if off.checked_add(self.meta.block as u64).is_none_or(|end| end > self.size) {
            return Err(errorf!("apfs: block {paddr} out of range"));
        }
        let mut buf = vec![0u8; self.meta.block];
        read_exact(self.source.as_ref(), &mut buf, off)?;
        let block: Arc<[u8]> = Arc::from(buf);
        if self.cache.len() >= BLOCK_CACHE_CAP {
            if let Some(&evict) = self.cache.iter().min_by_key(|(_, (_, last))| *last).map(|(k, _)| k) {
                self.cache.remove(&evict);
            }
        }
        self.cache_tick = self.cache_tick.wrapping_add(1);
        self.cache.insert(paddr, (Arc::clone(&block), self.cache_tick));
        Ok(block)
    }

    fn omap_lookup(&mut self, mut paddr: u64, oid: u64) -> Result<u64> {
        for _ in 0..64 {
            let data = self.get_block(paddr)?;
            let (level, found) = omap_step(&data, self.meta.block, oid)?;
            let Some(found) = found else {
                return Err(errorf!("apfs: object {oid} not in object map"));
            };
            if level == 0 {
                return Ok(found);
            }
            paddr = found;
        }
        Err(errorf!("apfs: object map deeper than 64 levels"))
    }

    fn fs_child(&mut self, child: u64) -> Result<u64> {
        if self.meta.physical {
            return Ok(child);
        }
        let oid = self.meta.child_base.wrapping_add(child);
        self.omap_lookup(self.meta.vol_omap, oid)
    }

    fn records<F>(&mut self, oid: u64, paddr: u64, depth: u32, each: &mut F) -> Result<()>
    where
        F: FnMut(u64, &[u8], &[u8]) -> Result<()>,
    {
        if depth > 64 {
            return Err(errorf!("apfs: file-system tree deeper than 64 levels"));
        }
        let data = self.get_block(paddr)?;
        let flags = u16_le(&data, 32)?;
        if flags & BTNODE_FIXED_KV_SIZE != 0 {
            return Err(errorf!("apfs: unexpected fixed-size file-system tree node"));
        }
        let level = u16_le(&data, 34)?;
        let nkeys = u32_le(&data, 36)? as usize;
        let toc = 56 + u16_le(&data, 40)? as usize;
        let keys = toc + u16_le(&data, 42)? as usize;
        let vals = self
            .meta
            .block
            .checked_sub(if flags & BTNODE_ROOT != 0 { 40 } else { 0 })
            .ok_or_else(|| errorf!("apfs: bad node"))?;

        let (mut lo, mut hi) = (0usize, nkeys);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let at = toc + 8 * mid;
            let k_off = u16_le(&data, at)? as usize;
            let k_len = u16_le(&data, at + 2)? as usize;
            let k_start = (keys + k_off).min(data.len());
            let key = &data[k_start..(k_start + k_len).min(data.len())];
            let key_oid = u64_le(key, 0)? & OID_MASK;
            if key_oid < oid {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if level == 0 {
            for i in lo..nkeys {
                let at = toc + 8 * i;
                let k_off = u16_le(&data, at)? as usize;
                let k_len = u16_le(&data, at + 2)? as usize;
                let k_start = (keys + k_off).min(data.len());
                let key = &data[k_start..(k_start + k_len).min(data.len())];
                let hdr = u64_le(key, 0)?;
                if hdr & OID_MASK != oid {
                    break;
                }
                let v_off = u16_le(&data, at + 4)? as usize;
                let v_len = u16_le(&data, at + 6)? as usize;
                let v_start = vals.checked_sub(v_off).ok_or_else(|| errorf!("apfs: bad value offset"))?;
                let val = &data[v_start..(v_start + v_len).min(data.len())];
                each(hdr >> 60, key, val)?;
            }
            return Ok(());
        }
        let start = lo.saturating_sub(1);
        for i in start..nkeys {
            let at = toc + 8 * i;
            let k_off = u16_le(&data, at)? as usize;
            let k_len = u16_le(&data, at + 2)? as usize;
            let k_start = (keys + k_off).min(data.len());
            let key = &data[k_start..(k_start + k_len).min(data.len())];
            let first = u64_le(key, 0)? & OID_MASK;
            if first > oid {
                break;
            }
            let v_off = u16_le(&data, at + 4)? as usize;
            let v_start = vals.checked_sub(v_off).ok_or_else(|| errorf!("apfs: bad child offset"))?;
            let child = u64_le(&data, v_start)?;
            let child_paddr = self.fs_child(child)?;
            self.records(oid, child_paddr, depth + 1, each)?;
        }
        Ok(())
    }

    fn fext(&mut self, id: u64, paddr: u64, depth: u32, out: &mut Vec<(u64, u64, u64)>) -> Result<()> {
        if depth > 64 {
            return Err(errorf!("apfs: extent tree deeper than 64 levels"));
        }
        let data = self.get_block(paddr)?;
        let flags = u16_le(&data, 32)?;
        let level = u16_le(&data, 34)?;
        let nkeys = u32_le(&data, 36)? as usize;
        let toc = 56 + u16_le(&data, 40)? as usize;
        let keys = toc + u16_le(&data, 42)? as usize;
        let vals = self
            .meta
            .block
            .checked_sub(if flags & BTNODE_ROOT != 0 { 40 } else { 0 })
            .ok_or_else(|| errorf!("apfs: bad node"))?;
        let fixed = flags & BTNODE_FIXED_KV_SIZE != 0;
        let toc_kv = |i: usize| -> Result<(usize, usize)> {
            if fixed {
                Ok((u16_le(&data, toc + 4 * i)? as usize, u16_le(&data, toc + 4 * i + 2)? as usize))
            } else {
                Ok((u16_le(&data, toc + 8 * i)? as usize, u16_le(&data, toc + 8 * i + 4)? as usize))
            }
        };
        let (mut lo, mut hi) = (0usize, nkeys);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (k, _) = toc_kv(mid)?;
            let stream = u64_le(&data, keys + k)?;
            if stream < id {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if level == 0 {
            for i in lo..nkeys {
                let (k, v) = toc_kv(i)?;
                let key = keys + k;
                if u64_le(&data, key)? != id {
                    break;
                }
                let offset = u64_le(&data, key + 8)?;
                let value = vals.checked_sub(v).ok_or_else(|| errorf!("apfs: bad extent value offset"))?;
                out.push((offset, u64_le(&data, value)? & LENGTH_MASK, u64_le(&data, value + 8)?));
            }
            return Ok(());
        }
        let start = lo.saturating_sub(1);
        for i in start..nkeys {
            let (k, v) = toc_kv(i)?;
            let first = u64_le(&data, keys + k)?;
            if first > id {
                break;
            }
            let value = vals.checked_sub(v).ok_or_else(|| errorf!("apfs: bad extent child offset"))?;
            let child = u64_le(&data, value)?;
            self.fext(id, child, depth + 1, out)?;
        }
        Ok(())
    }

    fn extents(&mut self, id: u64) -> Result<Vec<(u64, u64, u64)>> {
        let mut out = Vec::new();
        if self.meta.fext_root != 0 {
            self.fext(id, self.meta.fext_root, 0, &mut out)?;
            return Ok(out);
        }
        let root = self.meta.root;
        self.records(id, root, 0, &mut |kind, key, val| {
            if kind == TYPE_FILE_EXTENT {
                out.push((u64_le(key, 8)?, u64_le(val, 0)? & LENGTH_MASK, u64_le(val, 8)?));
            }
            Ok(())
        })?;
        Ok(out)
    }

    fn resolve_raw_xattr(&mut self, raw: RawXattr) -> Result<Vec<u8>> {
        match raw {
            RawXattr::Inline(v) => Ok(v),
            RawXattr::Stream(id, size) => self.read_stream(id, size),
        }
    }

    fn read_stream(&mut self, id: u64, size: u64) -> Result<Vec<u8>> {
        if size > self.size {
            return Err(errorf!("apfs: stream {id} size {size} exceeds image size {}", self.size));
        }
        let cap = usize::try_from(size).map_err(|_| errorf!("apfs: stream {id} too large"))?;
        if cap == 0 {
            return Ok(Vec::new());
        }
        let mut data = vec![0u8; cap];
        let block = self.meta.block as u64;
        for (offset, len, phys_block) in self.extents(id)? {
            if phys_block == 0 || offset >= size {
                continue;
            }
            let take = len.min(size - offset) as usize;
            let src_off = self
                .meta
                .base
                .checked_add(phys_block.checked_mul(block).ok_or_else(|| errorf!("apfs: extent offset overflow"))?)
                .ok_or_else(|| errorf!("apfs: extent offset overflow"))?;
            read_exact(self.source.as_ref(), &mut data[offset as usize..offset as usize + take], src_off)?;
        }
        Ok(data)
    }

    /// Look up a path (e.g. `""`, `"/"`, `"System/Library"`) relative to the volume root.
    pub fn lookup(&mut self, path: &str) -> Result<ApfsFile> {
        let mut oid = ROOT_DIR;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let entries = self.read_dir_id(oid)?;
            let Some(found) = entries.into_iter().rev().find(|e| e.name == part) else {
                return Err(errorf!("{path}: no such file or directory"));
            };
            oid = found.id;
        }
        self.open_file_id(oid)
    }

    /// List entries of directory `oid`.
    pub fn read_dir_id(&mut self, oid: u64) -> Result<Vec<DirEntry>> {
        let mut out = Vec::new();
        let root = self.meta.root;
        self.records(oid, root, 0, &mut |kind, key, val| {
            if kind == TYPE_DIR_REC {
                let raw_name = if (u32_le(key, 8)? & 0x3FF) as i64 == key.len() as i64 - 12 {
                    &key[12..]
                } else if u16_le(key, 8)? as i64 == key.len() as i64 - 10 {
                    &key[10..]
                } else {
                    return Err(errorf!("apfs: unknown directory record key layout for object {oid}"));
                };
                let end = raw_name.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
                let name = String::from_utf8(raw_name[..end].to_vec())
                    .map_err(|_| errorf!("apfs: non-UTF-8 directory entry name in object {oid}"))?;
                out.push(DirEntry { name, id: u64_le(val, 0)?, kind: u16_le(val, 16).unwrap_or(0) & 0xF });
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// Open inode metadata (and decmpfs metadata if compressed) for object `oid`.
    pub fn open_file_id(&mut self, oid: u64) -> Result<ApfsFile> {
        let mut found: Option<ApfsFile> = None;
        let mut raw_decmpfs: Option<RawXattr> = None;
        let mut raw_fork: Option<RawXattr> = None;
        let root = self.meta.root;
        self.records(oid, root, 0, &mut |kind, key, val| {
            if kind == TYPE_INODE {
                let mut size = 0u64;
                if let Ok(count) = u16_le(val, 92) {
                    let mut at = 96 + 4 * count as usize;
                    for i in 0..count as usize {
                        let field = *val.get(96 + 4 * i).ok_or_else(|| errorf!("apfs: truncated inode xfield"))?;
                        let len = u16_le(val, 96 + 4 * i + 2)? as usize;
                        if field == 8 {
                            size = u64_le(val, at)?;
                        }
                        at += (len + 7) & !7;
                    }
                }
                found = Some(ApfsFile {
                    id: oid,
                    private_id: u64_le(val, 8)?,
                    mode: u16_le(val, 80)?,
                    bsd_flags: u32_le(val, 68)?,
                    size,
                    decmpfs: None,
                    resource_fork: None,
                });
            } else if kind == TYPE_XATTR && found.as_ref().is_none_or(|f| f.bsd_flags & UF_COMPRESSED != 0) {
                match xattr_name(key)? {
                    "com.apple.decmpfs" if raw_decmpfs.is_none() => raw_decmpfs = parse_raw_xattr(val)?,
                    "com.apple.ResourceFork" if raw_fork.is_none() => raw_fork = parse_raw_xattr(val)?,
                    _ => {}
                }
            }
            Ok(())
        })?;
        let mut file = found.ok_or_else(|| errorf!("apfs: object {oid} has no inode record"))?;
        if file.bsd_flags & UF_COMPRESSED != 0 {
            if let Some(raw) = raw_decmpfs {
                let attr = self.resolve_raw_xattr(raw)?;
                if let Some((kind, plain_size)) = decmpfs_header(&attr) {
                    file.size = plain_size;
                    if decmpfs_in_resource_fork(kind) {
                        if let Some(fork_raw) = raw_fork {
                            file.resource_fork = Some(self.resolve_raw_xattr(fork_raw)?);
                        }
                    }
                }
                file.decmpfs = Some(attr);
            }
        }
        Ok(file)
    }

    /// Read the symbolic link target (`com.apple.fs.symlink` xattr) of `oid`.
    pub fn readlink(&mut self, oid: u64) -> Result<String> {
        let mut raw = None;
        let root = self.meta.root;
        self.records(oid, root, 0, &mut |kind, key, val| {
            if kind == TYPE_XATTR && raw.is_none() && xattr_name(key)? == "com.apple.fs.symlink" {
                raw = parse_raw_xattr(val)?;
            }
            Ok(())
        })?;
        let Some(raw) = raw else {
            return Err(errorf!("apfs: symlink {oid} has no target"));
        };
        let bytes = self.resolve_raw_xattr(raw)?;
        let end = bytes.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
        String::from_utf8(bytes[..end].to_vec()).map_err(|_| errorf!("apfs: non-UTF-8 symlink target for object {oid}"))
    }

    /// Stream the full contents of `file` into `out`, reusing `buf`, adding written byte counts to `counter`.
    pub fn write_file_contents(
        &mut self,
        file: &ApfsFile,
        buf: &mut [u8],
        out: &mut impl Write,
        counter: &AtomicI64,
    ) -> Result<()> {
        if file.bsd_flags & UF_COMPRESSED != 0 {
            let attr = file.decmpfs.as_deref().ok_or_else(|| errorf!("apfs: compressed file has no decmpfs xattr"))?;
            return decmpfs_stream(attr, file.resource_fork.as_deref(), out, counter);
        }
        if file.size == 0 {
            return Ok(());
        }
        let mut extents = self.extents(file.private_id)?;
        extents.sort_by_key(|e| e.0);
        let block = self.meta.block as u64;
        let mut cursor = 0u64;
        for (ext_off, ext_len, phys_block) in extents {
            if ext_off >= file.size {
                break;
            }
            // Zero-fill any hole before this extent.
            if ext_off > cursor {
                write_zeros(out, ext_off - cursor, buf, counter)?;
                cursor = ext_off;
            }
            let ext_end = ext_off.saturating_add(ext_len).min(file.size);
            if ext_end <= cursor {
                continue;
            }
            let skip = cursor - ext_off;
            let mut rem = ext_end - cursor;
            if phys_block == 0 {
                write_zeros(out, rem, buf, counter)?;
                cursor += rem;
                continue;
            }
            let mut src_off = self
                .meta
                .base
                .checked_add(phys_block.checked_mul(block).ok_or_else(|| errorf!("apfs: extent offset overflow"))?)
                .and_then(|o| o.checked_add(skip))
                .ok_or_else(|| errorf!("apfs: extent offset overflow"))?;
            while rem > 0 {
                let n = rem.min(buf.len() as u64) as usize;
                read_exact(self.source.as_ref(), &mut buf[..n], src_off)?;
                out.write_all(&buf[..n]).map_err(|e| Error::msg(errno_text(&e)))?;
                src_off += n as u64;
                cursor += n as u64;
                rem -= n as u64;
                counter.fetch_add(n as i64, Ordering::Relaxed);
            }
        }
        if cursor < file.size {
            write_zeros(out, file.size - cursor, buf, counter)?;
        }
        Ok(())
    }
}

fn write_zeros(out: &mut impl Write, mut rem: u64, buf: &mut [u8], counter: &AtomicI64) -> Result<()> {
    let chunk = rem.min(buf.len() as u64) as usize;
    buf[..chunk].fill(0);
    while rem > 0 {
        let n = rem.min(buf.len() as u64) as usize;
        out.write_all(&buf[..n]).map_err(|e| Error::msg(errno_text(&e)))?;
        rem -= n as u64;
        counter.fetch_add(n as i64, Ordering::Relaxed);
    }
    Ok(())
}

fn xattr_name(key: &[u8]) -> Result<&str> {
    let n = u16_le(key, 8)? as usize;
    let start = 10.min(key.len());
    let raw = &key[start..(10 + n).min(key.len()).max(start)];
    let end = raw.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
    std::str::from_utf8(&raw[..end]).map_err(|_| errorf!("apfs: non-UTF-8 xattr name"))
}

fn parse_raw_xattr(val: &[u8]) -> Result<Option<RawXattr>> {
    let flags = u16_le(val, 0)?;
    if flags & 2 != 0 {
        let len = u16_le(val, 2)? as usize;
        Ok(Some(RawXattr::Inline(val.get(4..4 + len).ok_or_else(|| errorf!("apfs: truncated inline xattr"))?.to_vec())))
    } else if flags & 1 != 0 {
        Ok(Some(RawXattr::Stream(u64_le(val, 4)?, u64_le(val, 12)?)))
    } else {
        Ok(None)
    }
}

// decmpfs decompression ----------------------------------------------------------------------

fn decmpfs_header(attr: &[u8]) -> Option<(u32, u64)> {
    if attr.get(..4)? != b"fpmc" {
        return None;
    }
    Some((u32_le(attr, 4).ok()?, u64_le(attr, 8).ok()?))
}

fn decmpfs_in_resource_fork(kind: u32) -> bool {
    matches!(kind, 4 | 8 | 10 | 12 | 14)
}

fn decmpfs_chunk_place(kind: u32, fork: &[u8], k: usize) -> Option<(usize, usize)> {
    if kind == 4 {
        let base = u32_be(fork, 0)? + 4;
        let count = u32_le(fork, base).ok()? as usize;
        if k >= count {
            return None;
        }
        let off = u32_le(fork, base + 4 + 8 * k).ok()? as usize;
        let len = u32_le(fork, base + 8 + 8 * k).ok()? as usize;
        Some((base + off, len))
    } else {
        let start = u32_le(fork, 4 * k).ok()? as usize;
        let end = u32_le(fork, 4 * k + 4).ok()? as usize;
        Some((start, end.checked_sub(start)?))
    }
}

fn inflate_zlib_exact(zlib: &mut Option<flate2::Decompress>, src: &[u8], want: usize, out: &mut Vec<u8>) -> Result<()> {
    let d = match zlib {
        Some(d) => {
            d.reset(true);
            d
        }
        None => zlib.insert(flate2::Decompress::new(true)),
    };
    let base = out.len();
    out.resize(base + want + 1, 0);
    let status = d
        .decompress(src, &mut out[base..], flate2::FlushDecompress::Finish)
        .map_err(|e| errorf!("decmpfs zlib: {e}"))?;
    let got = d.total_out() as usize;
    if status != flate2::Status::StreamEnd || got != want {
        return Err(errorf!("decmpfs: decoded {got} bytes, expected {want}"));
    }
    out.truncate(base + got);
    Ok(())
}

fn decmpfs_piece(
    kind: u32,
    src: &[u8],
    want: usize,
    out: &mut Vec<u8>,
    zlib: &mut Option<flate2::Decompress>,
    dec: &mut Option<lzfse_rust::LzfseDecoder>,
    lzvn_buf: &mut Vec<u8>,
) -> Result<()> {
    let first = *src.first().ok_or_else(|| errorf!("decmpfs: empty piece"))?;
    let base = out.len();
    match kind {
        3 | 4 if first == 0x78 => {
            inflate_zlib_exact(zlib, src, want, out)?;
        }
        3 if first == 0xff => out.extend_from_slice(&src[1..]),
        4 if first & 0x0f == 0x0f => out.extend_from_slice(&src[1..]),
        3 | 4 => return Err(errorf!("decmpfs: zlib data starts with {first:#04x}")),
        7 | 8 if first == 0x06 => out.extend_from_slice(&src[1..]),
        7 | 8 => {
            lzvn_buf.clear();
            lzvn_buf.reserve(src.len() + 16);
            lzvn_buf.extend_from_slice(b"bvxn");
            lzvn_buf.extend_from_slice(&(want as u32).to_le_bytes());
            lzvn_buf.extend_from_slice(&(src.len() as u32).to_le_bytes());
            lzvn_buf.extend_from_slice(src);
            lzvn_buf.extend_from_slice(b"bvx$");
            dec.get_or_insert_with(lzfse_rust::LzfseDecoder::default)
                .decode_bytes(lzvn_buf, out)
                .map_err(|e| errorf!("decmpfs LZVN: {e}"))?;
        }
        9 | 10 => out.extend_from_slice(&src[1..]),
        11 | 12 => {
            dec.get_or_insert_with(lzfse_rust::LzfseDecoder::default)
                .decode_bytes(src, out)
                .map_err(|e| errorf!("decmpfs LZFSE: {e}"))?;
        }
        13 | 14 if first == 0xff => out.extend_from_slice(&src[1..]),
        13 | 14 => {
            zbitmap::decompress(src, out, want).map_err(|e| errorf!("decmpfs LZBITMAP: {e}"))?;
        }
        _ => return Err(errorf!("decmpfs: unknown kind {kind}")),
    }
    let got = out.len() - base;
    if got != want {
        return Err(errorf!("decmpfs: decoded {got} bytes, expected {want}"));
    }
    Ok(())
}

fn decmpfs_stream(attr: &[u8], fork: Option<&[u8]>, out: &mut impl Write, counter: &AtomicI64) -> Result<()> {
    let (kind, size) = decmpfs_header(attr).ok_or_else(|| errorf!("decmpfs: missing fpmc header"))?;
    let size = usize::try_from(size).map_err(|_| errorf!("decmpfs: plain size overflow"))?;
    if size == 0 {
        return Ok(());
    }
    let mut zlib = None;
    let mut dec = None;
    let mut lzvn_buf = Vec::new();
    let mut scratch = Vec::with_capacity(size.min(DECMPFS_CHUNK) + 1);
    if !decmpfs_in_resource_fork(kind) {
        decmpfs_piece(kind, &attr[16..], size, &mut scratch, &mut zlib, &mut dec, &mut lzvn_buf)?;
        out.write_all(&scratch).map_err(|e| Error::msg(errno_text(&e)))?;
        counter.fetch_add(scratch.len() as i64, Ordering::Relaxed);
        return Ok(());
    }
    let fork = fork.ok_or_else(|| errorf!("decmpfs: kind {kind} missing resource fork"))?;
    let chunks = size.div_ceil(DECMPFS_CHUNK);
    for k in 0..chunks {
        let want = (size - k * DECMPFS_CHUNK).min(DECMPFS_CHUNK);
        let (start, len) =
            decmpfs_chunk_place(kind, fork, k).ok_or_else(|| errorf!("decmpfs: missing chunk {k} of {chunks}"))?;
        let src = fork.get(start..start + len).ok_or_else(|| errorf!("decmpfs: chunk {k} out of range"))?;
        scratch.clear();
        decmpfs_piece(kind, src, want, &mut scratch, &mut zlib, &mut dec, &mut lzvn_buf)?;
        out.write_all(&scratch).map_err(|e| Error::msg(errno_text(&e)))?;
        counter.fetch_add(scratch.len() as i64, Ordering::Relaxed);
    }
    Ok(())
}

// Image opening & AEA unwrapping -------------------------------------------------------------

pub fn open_image(path: impl AsRef<Path>) -> Result<Image> {
    let path = path.as_ref();
    let file = File::open(path).map_err(path_err("open", path))?;
    let size = file.metadata().map_err(path_err("stat", path))?.len();
    open_image_source(path, Arc::new(file), size)
}

pub fn open_image_source(path: impl AsRef<Path>, source: Arc<dyn ReadAt>, size: u64) -> Result<Image> {
    let path = path.as_ref();
    let mut img = Image { path: path.to_path_buf(), source: source.clone(), size, volume: None };
    let mut magic = [0u8; 4];
    if size >= 4 && source.read_exact_at(&mut magic, 0).is_ok() && &magic == b"AEA1" {
        let key_path = PathBuf::from(format!("{}.key", path.display()));
        let key = archive_key(source.as_ref(), size, &key_path)?;
        let cache_bytes = (workers() * 8 + 32) << 20;
        let reader = AeaReader::new(source, size, &key, cache_bytes).map_err(|e| errorf!("{}: {e}", path.display()))?;
        let plain_size = reader.size();
        img.source = Arc::new(ArchiveReader { inner: reader, path: path.display().to_string() });
        img.size = plain_size;
    }
    Ok(img)
}

/// Names the archive in the errors of its reads: a segment that fails its check is found
/// only when it is read, long after the archive opened, and the app takes the archive's path
/// from the error to replace a damaged download.
struct ArchiveReader {
    inner: AeaReader,
    path: String,
}

impl ReadAt for ArchiveReader {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
        self.inner.read_exact_at(buf, off).map_err(|err| {
            if err.kind() == std::io::ErrorKind::UnexpectedEof {
                err
            } else {
                std::io::Error::new(err.kind(), format!("{}: {err}", self.path))
            }
        })
    }
}

impl Image {
    /// Open a staged, decrypted APFS volume. Never probe for an AEA archive, look
    /// up its key or create a key file beside the owner's read-only input.
    pub(crate) fn open_plain(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(path_err("open", path))?;
        let meta = file.metadata().map_err(path_err("stat", path))?;
        if !meta.is_file() {
            return Err(errorf!("{}: expected a regular APFS image file", path.display()));
        }
        let mut image = Self { path: path.to_owned(), source: Arc::new(file), size: meta.len(), volume: None };
        image.volume = Some(image.with_cached_volume()?);
        Ok(image)
    }

    pub fn reader(&self) -> Result<ApfsReader> {
        let meta = match &self.volume {
            Some(m) => m.clone(),
            None => open_volume_meta(self.source.as_ref(), self.size)
                .map_err(|e| errorf!("{}: {e}", self.path.display()))?,
        };
        Ok(ApfsReader { source: self.source.clone(), size: self.size, meta, cache: HashMap::new(), cache_tick: 0 })
    }

    /// Parse and cache the volume header once so parallel worker readers skip re-probing.
    fn with_cached_volume(&self) -> Result<ApfsVolumeMeta> {
        match &self.volume {
            Some(m) => Ok(m.clone()),
            None => {
                open_volume_meta(self.source.as_ref(), self.size).map_err(|e| errorf!("{}: {e}", self.path.display()))
            }
        }
    }
}

/// Unwrap an AEA archive's symmetric key using Apple's public key server (cached in `key_file`).
pub fn archive_key(source: &dyn ReadAt, size: u64, key_file: &Path) -> Result<Vec<u8>> {
    let md = read_metadata(source, size)?;
    if let Ok(pem) = read_file(key_file) {
        if !pem.is_empty() {
            if let Ok(key) = md.symmetric_key(Some(&pem), &DEFAULT_DIAL) {
                return Ok(key);
            }
        }
    }
    let keys = md.get_private_key(None, &DEFAULT_DIAL)?;
    if let Some((_, pem)) = keys.into_iter().next() {
        let key = md.symmetric_key(Some(&pem), &DEFAULT_DIAL)?;
        let _ = write_file(key_file, &pem, 0o600);
        return Ok(key);
    }
    Err(errorf!("no private key for the archive"))
}

fn format_mode(mode: u16) -> String {
    let mut s = String::with_capacity(11);
    match mode & 0o170000 {
        0o040000 => s.push('d'),
        0o120000 => s.push('L'),
        0o060000 => s.push('D'),
        0o020000 => {
            s.push('D');
            s.push('c');
        }
        0o010000 => s.push('p'),
        0o140000 => s.push('S'),
        _ => s.push('-'),
    }
    if mode & 0o4000 != 0 {
        s.push('u');
    }
    if mode & 0o2000 != 0 {
        s.push('g');
    }
    if mode & 0o1000 != 0 {
        s.push('t');
    }
    const RWX: [char; 3] = ['r', 'w', 'x'];
    for shift in [6, 3, 0] {
        for (bit, ch) in [(4, RWX[0]), (2, RWX[1]), (1, RWX[2])] {
            s.push(if ((mode >> shift) & bit) != 0 { ch } else { '-' });
        }
    }
    s
}

pub fn ls(args: &[String]) -> Result<()> {
    if args.is_empty() {
        return Err(Error::Usage);
    }
    let img = open_image(&args[0])?;
    let mut r = img.reader()?;
    let path = args.get(1).map(String::as_str).unwrap_or("");
    let dir = r.lookup(path)?;
    let entries = r.read_dir_id(dir.id)?;
    for e in entries {
        match r.open_file_id(e.id) {
            Ok(f) => println!("{:<11} {:12} {}", format_mode(f.mode), f.size, e.name),
            Err(err) => println!("?          {:12} {} ({err})", "", e.name),
        }
    }
    Ok(())
}

// Extraction ---------------------------------------------------------------------------------

// The walker creates parent directories before handing their children to the workers.
// Empty directories (over 200,000 on the phone) can go straight to the workers too.

struct FileJob {
    id: u64,
    path: PathBuf,
    rel: String,
    first: Option<Arc<FileTarget>>, // None for an empty directory
}

/// All names of an inode share one write. Even if another worker gets there first,
/// the contents always go to the first path, whose parent the walker already made.
struct FileTarget {
    path: PathBuf,
    result: OnceLock<std::result::Result<(), String>>,
}

impl FileTarget {
    fn new(path: PathBuf) -> Self {
        Self { path, result: OnceLock::new() }
    }
}

pub type EntryFilter = Box<dyn Fn(&str, Vec<DirEntry>) -> Vec<DirEntry> + Send + Sync>;
pub type AfterWriteFn = dyn Fn(&Path) -> Result<()> + Send + Sync;
pub type AfterWrite = Box<AfterWriteFn>;

#[derive(Default)]
pub struct ExtractOptions {
    pub filter: Option<EntryFilter>,
    pub after_write: Option<AfterWrite>,
}

trait VolumeReader {
    fn read_dir_id(&mut self, id: u64) -> Result<Vec<DirEntry>>;
    fn open_file_id(&mut self, id: u64) -> Result<ApfsFile>;
    fn readlink(&mut self, id: u64) -> Result<String>;
    fn write_file_contents(
        &mut self,
        file: &ApfsFile,
        buf: &mut [u8],
        out: &mut File,
        counter: &AtomicI64,
    ) -> Result<()>;
}

impl VolumeReader for ApfsReader {
    fn read_dir_id(&mut self, id: u64) -> Result<Vec<DirEntry>> {
        ApfsReader::read_dir_id(self, id)
    }

    fn open_file_id(&mut self, id: u64) -> Result<ApfsFile> {
        ApfsReader::open_file_id(self, id)
    }

    fn readlink(&mut self, id: u64) -> Result<String> {
        ApfsReader::readlink(self, id)
    }

    fn write_file_contents(
        &mut self,
        file: &ApfsFile,
        buf: &mut [u8],
        out: &mut File,
        counter: &AtomicI64,
    ) -> Result<()> {
        ApfsReader::write_file_contents(self, file, buf, out, counter)
    }
}

struct DirMode {
    path: PathBuf,
    mode: u32,
}

struct JobQueue {
    inner: Mutex<QueueState>,
    not_empty: Condvar,
    not_full: Condvar,
    cap: usize,
}

struct QueueState {
    items: VecDeque<FileJob>,
    closed: bool,
}

impl JobQueue {
    fn new(cap: usize) -> Self {
        Self {
            inner: Mutex::new(QueueState { items: VecDeque::new(), closed: false }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            cap,
        }
    }

    fn push(&self, job: FileJob, stop: &AtomicBool) {
        let mut st = self.inner.lock().unwrap();
        while st.items.len() >= self.cap && !st.closed && !stop.load(Ordering::Relaxed) {
            st = self.not_full.wait(st).unwrap();
        }
        if st.closed || stop.load(Ordering::Relaxed) {
            return;
        }
        st.items.push_back(job);
        self.not_empty.notify_one();
    }

    fn pop(&self) -> Option<FileJob> {
        let mut st = self.inner.lock().unwrap();
        loop {
            if let Some(job) = st.items.pop_front() {
                self.not_full.notify_one();
                return Some(job);
            }
            if st.closed {
                return None;
            }
            st = self.not_empty.wait(st).unwrap();
        }
    }

    fn close(&self) {
        let mut st = self.inner.lock().unwrap();
        st.closed = true;
        self.not_empty.notify_all();
        self.not_full.notify_all();
    }
}

struct Extractor<'a> {
    opts: &'a ExtractOptions,
    jobs: &'a JobQueue,
    first: HashMap<u64, Arc<FileTarget>>,
    dirs: Vec<DirMode>, // in walk order: set backwards, children before parents
    #[cfg(test)]
    files: AtomicI64,
    #[cfg(test)]
    bytes: AtomicI64,
}

/// Keep Unix permission bits and sticky bit; drop set-id bits on the host filesystem.
pub fn unix_mode(mode: u16) -> u32 {
    u32::from(mode & 0o1777)
}

const EXTRACT_MASK: u32 = 0o022;

/// Extract the APFS tree under `from` into `dest`, preserving permissions, symlinks, and hard links.
/// `opts.filter` sees directories relative to `from`.
pub fn extract(
    img: &Image,
    from: &str,
    dest: &Path,
    opts: ExtractOptions,
    progress: Option<&(dyn Fn(i64, i64) + Sync)>,
) -> Result<()> {
    let meta = img.with_cached_volume()?;
    let make_reader = || ApfsReader {
        source: img.source.clone(),
        size: img.size,
        meta: meta.clone(),
        cache: HashMap::new(),
        cache_tick: 0,
    };
    let mut walker = make_reader();
    let top = walker.lookup(from)?;
    mkdir_all(dest, 0o755)?;

    // fwprep extracts one volume at a time. Give new entries their final mode on
    // creation even under Android's 0077 umask, saving a chmod per entry. Defer
    // group/other write access until the file or directory is populated.
    let _umask = UmaskGuard::set(EXTRACT_MASK as libc::mode_t);

    let queue = JobQueue::new(4096);
    let stop = AtomicBool::new(false);
    let failure: Mutex<Option<Error>> = Mutex::new(None);
    let fail = |err: Error| {
        let mut slot = failure.lock().unwrap();
        if slot.is_none() {
            *slot = Some(err);
            stop.store(true, Ordering::Release);
            queue.close();
        }
    };

    let done_pair = (Mutex::new(false), Condvar::new());
    let files = AtomicI64::new(0);
    let bytes = AtomicI64::new(0);

    let result = std::thread::scope(|outer| {
        if let Some(cb) = progress {
            outer.spawn(|| {
                let (lock, cv) = &done_pair;
                let mut done = lock.lock().unwrap();
                while !*done {
                    let (guard, _) = cv.wait_timeout(done, Duration::from_secs(1)).unwrap();
                    done = guard;
                    if !*done {
                        cb(files.load(Ordering::Relaxed), bytes.load(Ordering::Relaxed));
                    }
                }
            });
        }

        let mut ext = Extractor {
            opts: &opts,
            jobs: &queue,
            first: HashMap::new(),
            dirs: Vec::new(),
            #[cfg(test)]
            files: AtomicI64::new(0),
            #[cfg(test)]
            bytes: AtomicI64::new(0),
        };
        let after_write = opts.after_write.as_deref();

        let walk_err = std::thread::scope(|inner| {
            for _ in 0..workers() {
                inner.spawn(|| {
                    let mut r = make_reader();
                    let mut buf = vec![0u8; 1 << 20];
                    while let Some(job) = queue.pop() {
                        if stop.load(Ordering::Acquire) {
                            continue;
                        }
                        if let Err(err) = unpack_job(&mut r, &mut buf, &job, after_write, &files, &bytes) {
                            fail(err);
                        }
                    }
                });
            }

            let res = ext.dir(&mut walker, top.id, dest, "", &stop);
            queue.close();
            res
        });

        let mut err = failure.lock().unwrap().take();
        if err.is_none() {
            if let Err(w) = walk_err {
                err = Some(w);
            }
        }
        if err.is_none() {
            if let Err(f) = ext.finish() {
                err = Some(f);
            }
        }

        let (lock, cv) = &done_pair;
        *lock.lock().unwrap() = true;
        cv.notify_all();
        err
    });

    if let Some(cb) = progress {
        cb(files.load(Ordering::Relaxed), bytes.load(Ordering::Relaxed));
    }
    match result {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn mkdir_entry(r: &mut dyn VolumeReader, id: u64, path: &Path, dirs: Option<&mut Vec<DirMode>>) -> Result<()> {
    let f = r.open_file_id(id)?;
    let mode = unix_mode(f.mode) | 0o700;
    let existed = match DirBuilder::new().mode(mode).create(path) {
        Ok(()) => false,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => true,
        Err(e) => return Err(path_err("mkdir", path)(e)),
    };
    if existed || mode & EXTRACT_MASK != 0 {
        match dirs {
            None => chmod(path, mode)?,
            Some(dirs) => dirs.push(DirMode { path: path.to_path_buf(), mode }),
        }
    }
    Ok(())
}

impl Extractor<'_> {
    fn dir(&mut self, r: &mut dyn VolumeReader, id: u64, dest: &Path, rel: &str, stop: &AtomicBool) -> Result<()> {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut entries = r.read_dir_id(id).map_err(|e| errorf!("{rel}: {e}"))?;
        if let Some(filter) = &self.opts.filter {
            entries = filter(rel, entries);
        }
        if !rel.is_empty() {
            if entries.is_empty() {
                self.jobs.push(FileJob { id, path: dest.to_path_buf(), rel: rel.to_string(), first: None }, stop);
                return Ok(());
            }
            mkdir_entry(r, id, dest, Some(&mut self.dirs)).map_err(|e| errorf!("{rel}: {e}"))?;
        }
        for ent in entries {
            let child_rel = if rel.is_empty() { ent.name.clone() } else { format!("{rel}/{}", ent.name) };
            if ent.name.contains('/') || ent.name.contains('\0') || ent.name == "." || ent.name == ".." {
                return Err(errorf!("unsafe name {} in {rel}", quote(&ent.name)));
            }
            let path = dest.join(&ent.name);
            match ent.kind {
                DT_DIR => {
                    self.dir(r, ent.id, &path, &child_rel, stop)?;
                }
                DT_LNK => {
                    let target = r.readlink(ent.id).map_err(|e| errorf!("{child_rel}: {e}"))?;
                    let _ = remove(&path);
                    symlink(&target, &path)?;
                }
                DT_REG => {
                    let first =
                        self.first.entry(ent.id).or_insert_with(|| Arc::new(FileTarget::new(path.clone()))).clone();
                    if stop.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    self.jobs.push(FileJob { id: ent.id, path, rel: child_rel, first: Some(first) }, stop);
                }
                _ => {
                    // Devices, sockets, pipes: none belong in a root that is a host directory.
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn unpack(&self, r: &mut dyn VolumeReader, buf: &mut [u8], job: &FileJob) -> Result<()> {
        unpack_job(r, buf, job, self.opts.after_write.as_deref(), &self.files, &self.bytes)
    }

    /// Restore deferred directory modes, children before parents.
    fn finish(&self) -> Result<()> {
        for dir in self.dirs.iter().rev() {
            chmod(&dir.path, dir.mode)?;
        }
        Ok(())
    }
}

fn unpack_job(
    r: &mut dyn VolumeReader,
    buf: &mut [u8],
    job: &FileJob,
    after_write: Option<&AfterWriteFn>,
    files: &AtomicI64,
    bytes: &AtomicI64,
) -> Result<()> {
    let Some(first) = &job.first else {
        return mkdir_entry(r, job.id, &job.path, None);
    };
    let outcome = first.result.get_or_init(|| {
        let mut res = extract_file(r, buf, job.id, &first.path, files, bytes);
        if res.is_ok() {
            if let Some(cb) = after_write {
                res = cb(&first.path);
            }
        }
        res.map_err(|e| e.to_string())
    });
    if let Err(msg) = outcome {
        return Err(errorf!("{}: {msg}", job.rel));
    }
    if job.path != first.path {
        return link_or_copy(&first.path, &job.path);
    }
    Ok(())
}

/// Android may deny hard links to an app. A copy needs the complete file too.
fn link_or_copy(from: &Path, to: &Path) -> Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => Ok(()),
        Err(err) => {
            // A denied link may not have checked whether the destination exists.
            if let Err(rem_err) = remove(to) {
                if !rem_err.is_not_exist() {
                    return Err(rem_err);
                }
            }
            if err.kind() == std::io::ErrorKind::AlreadyExists && fs::hard_link(from, to).is_ok() {
                return Ok(());
            }
            copy_file(from, to)
        }
    }
}

fn extract_file(
    r: &mut dyn VolumeReader,
    buf: &mut [u8],
    id: u64,
    path: &Path,
    files: &AtomicI64,
    bytes: &AtomicI64,
) -> Result<()> {
    let f = r.open_file_id(id)?;
    let mode = unix_mode(f.mode) | 0o600;
    let (mut out, existing) = match OpenOptions::new().write(true).create_new(true).mode(mode).open(path) {
        Ok(file) => (file, false),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let file = OpenOptions::new().write(true).truncate(true).open(path).map_err(path_err("open", path))?;
            (file, true)
        }
        Err(err) => return Err(path_err("open", path)(err)),
    };
    r.write_file_contents(&f, buf, &mut out, bytes)?;
    out.flush().map_err(path_err("write", path))?;
    if existing || mode & EXTRACT_MASK != 0 {
        out.set_permissions(fs::Permissions::from_mode(mode)).map_err(path_err("chmod", path))?;
    }
    drop(out);
    files.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

pub fn extract_cmd(args: &[String]) -> Result<()> {
    if args.len() < 2 {
        return Err(Error::Usage);
    }
    let img = open_image(&args[0])?;
    let from = args.get(2).map(String::as_str).unwrap_or("");
    extract(
        &img,
        from,
        Path::new(&args[1]),
        ExtractOptions::default(),
        Some(&|files, bytes| {
            println!("progress {files} files {bytes} bytes");
        }),
    )
}

pub fn decrypt_cmd(args: &[String]) -> Result<()> {
    if args.len() != 2 {
        return Err(Error::Usage);
    }
    let file = File::open(&args[0]).map_err(path_err("open", &args[0]))?;
    let size = file.metadata().map_err(path_err("stat", &args[0]))?.len();
    let key = archive_key(&file, size, &PathBuf::from(format!("{}.key", args[0])))?;
    drop(file);
    crate::aea::decrypt_file(&args[0], &args[1], &key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testutil::TempDir;
    use std::os::unix::fs::PermissionsExt;

    /// Build a minimal valid raw APFS container image in memory for testing container parsing,
    /// B-tree lookups, directories, regular files, sparse holes, hard links, symlinks, and decmpfs.
    fn build_test_apfs_image() -> Vec<u8> {
        const BS: usize = 4096;
        let mut img = vec![0u8; BS * 12];

        let put_u16 = |b: &mut [u8], off: usize, v: u16| b[off..off + 2].copy_from_slice(&v.to_le_bytes());
        let put_u32 = |b: &mut [u8], off: usize, v: u32| b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        let put_u64 = |b: &mut [u8], off: usize, v: u64| b[off..off + 8].copy_from_slice(&v.to_le_bytes());

        // Block 0: NXSB container superblock
        {
            let b = &mut img[0..BS];
            b[32..36].copy_from_slice(b"NXSB");
            put_u32(b, 36, BS as u32);
            put_u64(b, 40, 12);
            put_u64(b, 16, 1); // xid
            put_u64(b, 160, 1); // container omap at block 1
            put_u32(b, 180, 1); // max_fs = 1
            put_u64(b, 184, 100); // volume oid = 100
        }

        // Block 1: Container omap header -> tree at block 2
        {
            let b = &mut img[BS..2 * BS];
            put_u64(b, 48, 2);
        }

        // Helper to write a fixed-size root leaf omap node mapping (oid, xid=1) -> paddr
        let write_omap_leaf = |b: &mut [u8], entries: &[(u64, u64)]| {
            put_u16(b, 32, BTNODE_ROOT | 2 | BTNODE_FIXED_KV_SIZE);
            put_u16(b, 34, 0); // level 0
            put_u32(b, 36, entries.len() as u32);
            put_u16(b, 40, 0); // table_space.off = 0 -> toc at 56
            let toc_len = entries.len() * 4;
            put_u16(b, 42, toc_len as u16);
            let keys_base = 56 + toc_len;
            let vals_base = BS - 40;
            for (i, &(oid, paddr)) in entries.iter().enumerate() {
                let k_off = i * 16;
                let v_off = (i + 1) * 16;
                put_u16(b, 56 + 4 * i, k_off as u16);
                put_u16(b, 56 + 4 * i + 2, v_off as u16);
                put_u64(b, keys_base + k_off, oid);
                put_u64(b, keys_base + k_off + 8, 1);
                let val_start = vals_base - v_off;
                put_u32(b, val_start, 0);
                put_u32(b, val_start + 4, BS as u32);
                put_u64(b, val_start + 8, paddr);
            }
        };

        // Block 2: Container omap leaf: oid 100 -> block 3 (APSB)
        write_omap_leaf(&mut img[2 * BS..3 * BS], &[(100, 3)]);

        // Block 3: APSB volume superblock
        {
            let b = &mut img[3 * BS..4 * BS];
            b[32..36].copy_from_slice(b"APSB");
            put_u64(b, 0x108, 1); // unencrypted
            put_u64(b, 0x80, 4); // vol omap at block 4
            put_u32(b, 0x74, 0); // virtual root tree
            put_u64(b, 0x88, 200); // root tree oid = 200
        }

        // Block 4: Volume omap header -> tree at block 5
        {
            let b = &mut img[4 * BS..5 * BS];
            put_u64(b, 48, 5);
        }

        // Block 5: Volume omap leaf: oid 200 -> block 6 (FS B-tree root leaf)
        write_omap_leaf(&mut img[5 * BS..6 * BS], &[(200, 6)]);

        // Block 7: File data for inode 10 ("hello world\n")
        let hello = b"hello world\n";
        img[7 * BS..7 * BS + hello.len()].copy_from_slice(hello);

        // Prepare inline zlib decmpfs attribute for inode 12 ("compressed payload!")
        let comp_plain = b"compressed payload!";
        let mut zlib_enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib_enc.write_all(comp_plain).unwrap();
        let zlib_bytes = zlib_enc.finish().unwrap();
        let mut decmpfs_attr = b"fpmc".to_vec();
        decmpfs_attr.extend_from_slice(&3u32.to_le_bytes());
        decmpfs_attr.extend_from_slice(&(comp_plain.len() as u64).to_le_bytes());
        decmpfs_attr.extend_from_slice(&zlib_bytes);

        // Build FS records sorted by (oid, type)
        let mut recs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let make_inode_val = |private_id: u64, mode: u16, bsd_flags: u32, size: Option<u64>| -> Vec<u8> {
            let mut v = vec![0u8; 92];
            put_u64(&mut v, 8, private_id);
            put_u32(&mut v, 68, bsd_flags);
            put_u16(&mut v, 80, mode);
            if let Some(sz) = size {
                v.extend_from_slice(&1u16.to_le_bytes()); // xfield count = 1
                v.extend_from_slice(&8u16.to_le_bytes()); // used_data
                v.push(8); // INO_EXT_TYPE_DSTREAM
                v.push(0); // flags
                v.extend_from_slice(&40u16.to_le_bytes()); // dstream len
                let mut dstream = vec![0u8; 40];
                put_u64(&mut dstream, 0, sz);
                v.extend_from_slice(&dstream);
            }
            v
        };
        let make_drec = |dir_oid: u64, name: &str, target_oid: u64, dt: u16| -> (Vec<u8>, Vec<u8>) {
            let mut k = ((TYPE_DIR_REC << 60) | dir_oid).to_le_bytes().to_vec();
            let mut name_nul = name.as_bytes().to_vec();
            name_nul.push(0);
            k.extend_from_slice(&(name_nul.len() as u16).to_le_bytes());
            k.extend_from_slice(&name_nul);
            let mut v = vec![0u8; 18];
            put_u64(&mut v, 0, target_oid);
            put_u16(&mut v, 16, dt);
            (k, v)
        };
        let make_xattr = |oid: u64, name: &str, data: &[u8]| -> (Vec<u8>, Vec<u8>) {
            let mut k = ((TYPE_XATTR << 60) | oid).to_le_bytes().to_vec();
            let mut name_nul = name.as_bytes().to_vec();
            name_nul.push(0);
            k.extend_from_slice(&(name_nul.len() as u16).to_le_bytes());
            k.extend_from_slice(&name_nul);
            let mut v = Vec::new();
            v.extend_from_slice(&2u16.to_le_bytes()); // XATTR_DATA_EMBEDDED
            v.extend_from_slice(&(data.len() as u16).to_le_bytes());
            v.extend_from_slice(data);
            (k, v)
        };
        let make_extent = |oid: u64, logical: u64, len: u64, phys: u64| -> (Vec<u8>, Vec<u8>) {
            let mut k = ((TYPE_FILE_EXTENT << 60) | oid).to_le_bytes().to_vec();
            k.extend_from_slice(&logical.to_le_bytes());
            let mut v = Vec::new();
            v.extend_from_slice(&len.to_le_bytes());
            v.extend_from_slice(&phys.to_le_bytes());
            v.extend_from_slice(&0u64.to_le_bytes());
            (k, v)
        };

        // Root dir (oid 2): entries ".file" (skipped), "sub" (oid 5), "hello.txt" (oid 10), "link.txt" (hard link -> oid 10)
        recs.push((
            ((TYPE_INODE << 60) | ROOT_DIR).to_le_bytes().to_vec(),
            make_inode_val(ROOT_DIR, 0o040755, 0, None),
        ));
        recs.push(make_drec(ROOT_DIR, ".file", 10, DT_REG));
        recs.push(make_drec(ROOT_DIR, "sub", 5, DT_DIR));
        recs.push(make_drec(ROOT_DIR, "hello.txt", 10, DT_REG));
        recs.push(make_drec(ROOT_DIR, "link.txt", 10, DT_REG));

        // Subdir (oid 5, mode 0555): entries "sym" (oid 11), "comp.txt" (oid 12)
        recs.push((((TYPE_INODE << 60) | 5).to_le_bytes().to_vec(), make_inode_val(5, 0o040555, 0, None)));
        recs.push(make_drec(5, "sym", 11, DT_LNK));
        recs.push(make_drec(5, "comp.txt", 12, DT_REG));

        // Regular file (oid 10, mode 0644, 12 bytes at block 7)
        recs.push((
            ((TYPE_INODE << 60) | 10).to_le_bytes().to_vec(),
            make_inode_val(10, 0o100644, 0, Some(hello.len() as u64)),
        ));
        recs.push(make_extent(10, 0, BS as u64, 7));

        // Symlink (oid 11 -> "../hello.txt")
        recs.push((((TYPE_INODE << 60) | 11).to_le_bytes().to_vec(), make_inode_val(11, 0o120777, 0, None)));
        recs.push(make_xattr(11, "com.apple.fs.symlink", b"../hello.txt\0"));

        // Compressed file (oid 12, UF_COMPRESSED, inline zlib)
        recs.push((
            ((TYPE_INODE << 60) | 12).to_le_bytes().to_vec(),
            make_inode_val(12, 0o100755, UF_COMPRESSED, None),
        ));
        recs.push(make_xattr(12, "com.apple.decmpfs", &decmpfs_attr));

        // Write FS B-tree root leaf into Block 6
        {
            let b = &mut img[6 * BS..7 * BS];
            put_u16(b, 32, BTNODE_ROOT | 2); // variable-size root leaf
            put_u16(b, 34, 0);
            put_u32(b, 36, recs.len() as u32);
            put_u16(b, 40, 0);
            let toc_len = recs.len() * 8;
            put_u16(b, 42, toc_len as u16);
            let keys_base = 56 + toc_len;
            let vals_base = BS - 40;
            let mut k_cursor = 0usize;
            let mut v_cursor = 0usize;
            for (i, (k, v)) in recs.iter().enumerate() {
                v_cursor += v.len();
                let toc_off = 56 + 8 * i;
                put_u16(b, toc_off, k_cursor as u16);
                put_u16(b, toc_off + 2, k.len() as u16);
                put_u16(b, toc_off + 4, v_cursor as u16);
                put_u16(b, toc_off + 6, v.len() as u16);
                b[keys_base + k_cursor..keys_base + k_cursor + k.len()].copy_from_slice(k);
                let val_start = vals_base - v_cursor;
                b[val_start..val_start + v.len()].copy_from_slice(v);
                k_cursor += k.len();
            }
        }

        img
    }

    #[test]
    fn staged_v54_opens_both_plain_images_before_extracting() {
        let _umask_lock = crate::util::testutil::lock_umask();
        let tmp = TempDir::new();
        let stage = tmp.path().canonicalize().unwrap();
        let root = stage.join("root");
        let image = stage.join("image");
        let tree = stage.join("DeviceTree");
        let ikernel = stage.join("ikernel");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&image).unwrap();
        fs::write(&tree, b"short").unwrap();
        fs::write(&ikernel, []).unwrap();
        let raw = build_test_apfs_image();
        fs::write(image.join("os.img"), &raw).unwrap();
        fs::write(image.join("systemos.img"), b"AEA1").unwrap();
        let install = || crate::install::install_v54_image(&image, &tree, &root, &ikernel);
        assert!(install().unwrap_err().to_string().contains("systemos.img"));
        assert!(fs::read_dir(&root).unwrap().next().is_none());
        assert!(!image.join("systemos.img.key").exists());

        // A leftover download must neither shadow the hosted set nor be removed.
        let archive = image.join(crate::install::firmware_for(crate::install::PHONE_V54_DEVICE).unwrap().system_image);
        fs::write(&archive, b"AEA1").unwrap();
        fs::write(image.join("systemos.img"), &raw).unwrap();
        assert!(install().unwrap_err().to_string().contains("registry"));
        assert_eq!(fs::read(root.join("hello.txt")).unwrap(), b"hello world\n");
        assert_eq!(fs::read(root.join("private/preboot/Cryptexes/OS/hello.txt")).unwrap(), b"hello world\n");
        assert_eq!(fs::read(archive).unwrap(), b"AEA1");
        assert_eq!(fs::read(image.join("os.img")).unwrap(), raw);
        assert_eq!(fs::read(image.join("systemos.img")).unwrap(), raw);
        assert_eq!(fs::read(tree).unwrap(), b"short");
    }

    #[test]
    fn test_apfs_readat_and_extract() {
        let _umask_lock = crate::util::testutil::lock_umask();
        let raw = build_test_apfs_image();
        let size = raw.len() as u64;
        let img = open_image_source("synthetic.dmg", Arc::new(raw), size).unwrap();

        let mut r = img.reader().unwrap();
        let top = r.lookup("").unwrap();
        assert_eq!(top.id, ROOT_DIR);
        let sub = r.lookup("sub").unwrap();
        assert_eq!(sub.id, 5);
        assert_eq!(r.readlink(11).unwrap(), "../hello.txt");
        let comp = r.open_file_id(12).unwrap();
        assert_eq!(comp.size, b"compressed payload!".len() as u64);

        let dest = TempDir::new();
        let progress_state = Mutex::new((0i64, 0i64));
        extract(
            &img,
            "",
            dest.path(),
            ExtractOptions {
                filter: Some(Box::new(|dir, mut entries| {
                    if dir.is_empty() {
                        entries.retain(|e| e.name != ".file");
                    }
                    entries
                })),
                after_write: None,
            },
            Some(&|f, b| {
                *progress_state.lock().unwrap() = (f, b);
            }),
        )
        .unwrap();
        let (last_files, last_bytes) = *progress_state.lock().unwrap();
        assert_eq!(last_files, 2); // hello.txt + sub/comp.txt (link.txt is a hard link)
        assert_eq!(last_bytes, (b"hello world\n".len() + b"compressed payload!".len()) as i64);

        assert!(!dest.join(".file").exists());
        assert_eq!(fs::read(dest.join("hello.txt")).unwrap(), b"hello world\n");
        assert_eq!(fs::read(dest.join("link.txt")).unwrap(), b"hello world\n");
        assert_eq!(fs::read_link(dest.join("sub/sym")).unwrap(), Path::new("../hello.txt"));
        assert_eq!(fs::read(dest.join("sub/comp.txt")).unwrap(), b"compressed payload!");
        assert_eq!(fs::metadata(dest.join("sub/comp.txt")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::metadata(dest.join("sub")).unwrap().permissions().mode() & 0o777, 0o755);
    }

    #[test]
    fn test_gpt_wrapped_apfs_container() {
        let apfs = build_test_apfs_image();
        let sector = 512usize;
        let part_lba = 34u64;
        let part_off = part_lba as usize * sector;
        let mut disk = vec![0u8; part_off + apfs.len()];
        // GPT header at sector 1 (offset 512)
        disk[sector..sector + 8].copy_from_slice(b"EFI PART");
        disk[sector + 72..sector + 80].copy_from_slice(&2u64.to_le_bytes()); // entries LBA = 2
        disk[sector + 80..sector + 84].copy_from_slice(&1u32.to_le_bytes()); // 1 entry
        disk[sector + 84..sector + 88].copy_from_slice(&128u32.to_le_bytes()); // entry size 128
                                                                               // Partition entry 0 at sector 2 (offset 1024)
        let ent = 2 * sector;
        disk[ent] = 1; // non-zero type GUID
        disk[ent + 32..ent + 40].copy_from_slice(&part_lba.to_le_bytes());
        disk[part_off..part_off + apfs.len()].copy_from_slice(&apfs);

        let size = disk.len() as u64;
        let img = open_image_source("gpt.dmg", Arc::new(disk), size).unwrap();
        let mut r = img.reader().unwrap();
        assert_eq!(r.lookup("sub/comp.txt").unwrap().id, 12);
    }

    #[test]
    fn test_install_entries() {
        use crate::install::{install_entries, IOS_CACHE_DIR, MAC_CACHE_DIR};

        const CACHE: &str = "dyld_shared_cache_arm64e";
        let regular = |name: &str| DirEntry { name: name.into(), id: 0, kind: DT_REG };
        let main = regular(CACHE);
        let large = regular(&format!("{CACHE}.81.dyldlinkedit"));
        let other = regular("other.symbols");
        let entries = vec![
            main.clone(),
            regular(&format!("{CACHE}.atlas")),
            large.clone(),
            regular(&format!("{CACHE}.symbols")),
            regular(&format!("{CACHE}.map")),
            other.clone(),
        ];
        for dir in [IOS_CACHE_DIR, MAC_CACHE_DIR] {
            let filter = install_entries(false, dir);
            assert_eq!(
                filter(dir, entries.clone()),
                vec![large.clone(), main.clone(), other.clone()],
                "cache in {dir}"
            );
            let nested = format!("{dir}/nested");
            assert_eq!(filter(&nested, entries.clone()), entries, "filtered another directory");
        }
        assert_eq!(install_entries(true, "")(IOS_CACHE_DIR, entries.clone()), entries, "filtered the wrong volume");
        let watch = install_entries(true, IOS_CACHE_DIR);
        assert_eq!(watch("", vec![regular(".file"), other.clone()]), vec![other.clone()], "system root");
        assert_eq!(watch(IOS_CACHE_DIR, entries.clone()), vec![large, main, other], "system cache");
    }

    /// A small volume exercises the worker ordering without any firmware fixtures.
    #[derive(Clone)]
    struct TestFile {
        mode: u16,
        size: u64,
        data: Vec<u8>,
    }

    #[derive(Clone, Default)]
    struct TestVolume {
        dirs: HashMap<u64, Vec<DirEntry>>,
        files: HashMap<u64, TestFile>,
    }

    impl VolumeReader for TestVolume {
        fn read_dir_id(&mut self, id: u64) -> Result<Vec<DirEntry>> {
            Ok(self.dirs.get(&id).cloned().unwrap_or_default())
        }

        fn open_file_id(&mut self, id: u64) -> Result<ApfsFile> {
            let f = self.files.get(&id).ok_or_else(|| errorf!("missing test file {id}"))?;
            Ok(ApfsFile {
                id,
                private_id: id,
                mode: f.mode,
                bsd_flags: 0,
                size: f.size,
                decmpfs: None,
                resource_fork: None,
            })
        }

        fn readlink(&mut self, _id: u64) -> Result<String> {
            Ok("first".into())
        }

        fn write_file_contents(
            &mut self,
            file: &ApfsFile,
            buf: &mut [u8],
            out: &mut File,
            counter: &AtomicI64,
        ) -> Result<()> {
            let tf = self.files.get(&file.id).ok_or_else(|| errorf!("missing test file {}", file.id))?;
            let mut off = 0usize;
            let total = file.size as usize;
            while off < total {
                let want = buf.len().min(total - off);
                if off + want > tf.data.len() {
                    return Err(Error::msg("unexpected EOF"));
                }
                buf[..want].copy_from_slice(&tf.data[off..off + want]);
                out.write_all(&buf[..want]).map_err(|e| Error::msg(errno_text(&e)))?;
                off += want;
                counter.fetch_add(want as i64, Ordering::Relaxed);
            }
            Ok(())
        }
    }

    /// A subcache can finish before the main file. Its rebase is not idempotent,
    /// and only the final patch step knows which UUID's patches to apply.
    #[test]
    fn test_install_subcache() {
        use crate::cache::{patch_cache, MAC_CACHE_UUID, MAC_CODE_PATCHES};
        use crate::install::{install_options, IOS_CACHE_DIR};

        let dir_guard = TempDir::new();
        let root = dir_guard.path();
        let dir = root.join(IOS_CACHE_DIR);
        mkdir_all(&dir, 0o755).unwrap();

        let put_u16 = |b: &mut [u8], off: usize, v: u16| b[off..off + 2].copy_from_slice(&v.to_le_bytes());
        let put_u32 = |b: &mut [u8], off: usize, v: u32| b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        let put_u64 = |b: &mut [u8], off: usize, v: u64| b[off..off + 8].copy_from_slice(&v.to_le_bytes());

        // Build a synthetic subcache with a slide v5 rebase at 0x1088 and a plain mapping
        // covering MAC_CODE_PATCHES[0].addr.
        let mut b = vec![0u8; 0x3000];
        b[..15].copy_from_slice(b"dyld_v1  arm64e");
        let map_addr = MAC_CODE_PATCHES[0].addr & !0xfff;
        let patch_off = (0x1000 + (MAC_CODE_PATCHES[0].addr - map_addr)) as usize;
        put_u32(&mut b, 0x10, 0x40);
        put_u32(&mut b, 0x14, 1);
        put_u64(&mut b, 0x40, map_addr);
        put_u64(&mut b, 0x48, 0x1000);
        put_u64(&mut b, 0x50, 0x1000);
        put_u32(&mut b, patch_off, MAC_CODE_PATCHES[0].expect[0]);

        put_u32(&mut b, 0x138, 0x200);
        put_u32(&mut b, 0x13c, 1);
        put_u64(&mut b, 0x200 + 8, 0x1000);
        put_u64(&mut b, 0x200 + 16, 0x1000);
        put_u64(&mut b, 0x200 + 24, 0x300);
        put_u64(&mut b, 0x200 + 32, 26);
        put_u32(&mut b, 0x300, 5);
        put_u32(&mut b, 0x304, 0x1000);
        put_u32(&mut b, 0x308, 1);
        put_u64(&mut b, 0x310, 0x10000);
        put_u16(&mut b, 0x318, 0x88);
        put_u64(&mut b, 0x1088, 0x123);

        let mut v = TestVolume::default();
        v.files.insert(1, TestFile { mode: 0o644, size: b.len() as u64, data: b });
        let opts = install_options(root, false, IOS_CACHE_DIR);
        let queue = JobQueue::new(8);
        let e = Extractor {
            opts: &opts,
            jobs: &queue,
            first: HashMap::new(),
            dirs: Vec::new(),
            files: AtomicI64::new(0),
            bytes: AtomicI64::new(0),
        };
        const MAIN: &str = "dyld_shared_cache_arm64e";
        let first = Arc::new(FileTarget::new(dir.join(format!("{MAIN}.01.dylddata"))));
        let alias = root.join("alias");
        let mut buf = vec![0u8; 1024];
        for path in [alias.clone(), first.path.clone()] {
            e.unpack(&mut v, &mut buf, &FileJob { id: 1, path, rel: String::new(), first: Some(Arc::clone(&first)) })
                .unwrap();
        }

        let check = |want_word: u32| {
            let got = fs::read(&alias).unwrap();
            let rebased = u64_le(&got, 0x1088).unwrap();
            assert_eq!(rebased, 0x10123, "rebase: got {rebased:#x}");
            let word = u32_le(&got, patch_off).unwrap();
            assert_eq!(word, want_word, "patch: got {word:#x}, want {want_word:#x}");
        };
        // After unpacking subcache alone: rebased, NOT yet code-patched.
        check(MAC_CODE_PATCHES[0].expect[0]);

        // Now place the main cache file carrying MAC_CACHE_UUID and run patch_cache(dir).
        let mut main_hdr = vec![0u8; 0x100];
        let uuid_bytes: Vec<u8> = (0..MAC_CACHE_UUID.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&MAC_CACHE_UUID[i..i + 2], 16).unwrap())
            .collect();
        main_hdr[0x58..0x58 + uuid_bytes.len()].copy_from_slice(&uuid_bytes);
        write_file(dir.join(MAIN), &main_hdr, 0o600).unwrap();
        patch_cache(&dir).unwrap();
        // After patch_cache: still rebased once (not double-rebased), and now code-patched.
        check(MAC_CODE_PATCHES[0].words[0]);
    }

    #[test]
    fn test_extract_workers() {
        use std::os::unix::fs::MetadataExt;

        let _umask_lock = crate::util::testutil::lock_umask();
        let dir_guard = TempDir::new();
        let root = dir_guard.path();
        let _guard = UmaskGuard::set(EXTRACT_MASK as libc::mode_t);

        const DATA: &[u8] = b"the same file";
        let mut v = TestVolume::default();
        v.dirs.insert(
            1,
            vec![
                DirEntry { id: 2, name: "first".into(), kind: DT_REG },
                DirEntry { id: 3, name: "parent".into(), kind: DT_DIR },
                DirEntry { id: 4, name: "sym".into(), kind: DT_LNK },
            ],
        );
        v.dirs.insert(
            3,
            vec![
                DirEntry { id: 2, name: "alias".into(), kind: DT_REG },
                DirEntry { id: 2, name: "another".into(), kind: DT_REG },
                DirEntry { id: 5, name: "empty".into(), kind: DT_DIR },
                DirEntry { id: 6, name: "exec".into(), kind: DT_REG },
            ],
        );
        v.files.insert(2, TestFile { mode: 0o464, size: DATA.len() as u64, data: DATA.to_vec() });
        v.files.insert(3, TestFile { mode: 0o1777, size: 0, data: Vec::new() });
        v.files.insert(5, TestFile { mode: 0o555, size: 0, data: Vec::new() });
        v.files.insert(6, TestFile { mode: 0o555, size: 0, data: Vec::new() });

        let path = |name: &str| root.join(name);
        write_file(path("first"), b"old contents to truncate", 0o600).unwrap();
        DirBuilder::new().mode(0o700).create(path("parent")).unwrap();
        write_file(path("parent/alias"), b"stale", 0o600).unwrap();

        let opts = ExtractOptions::default();
        let queue = JobQueue::new(8);
        let stop = AtomicBool::new(false);
        let mut e = Extractor {
            opts: &opts,
            jobs: &queue,
            first: HashMap::new(),
            dirs: Vec::new(),
            files: AtomicI64::new(0),
            bytes: AtomicI64::new(0),
        };
        e.dir(&mut v, 1, root, "", &stop).unwrap();
        queue.close();

        // Process both aliases before the original name. Either worker can win the write.
        let original = queue.pop().unwrap();
        assert_eq!(original.path, path("first"));
        let mut rest = Vec::new();
        while let Some(j) = queue.pop() {
            rest.push(j);
        }
        std::thread::scope(|s| {
            for j in rest {
                let e_ref = &e;
                let mut v_clone = v.clone();
                s.spawn(move || {
                    let mut buf = vec![0u8; 3];
                    e_ref.unpack(&mut v_clone, &mut buf, &j).unwrap();
                });
            }
        });
        let mut buf = vec![0u8; 3];
        e.unpack(&mut v, &mut buf, &original).unwrap();
        e.finish().unwrap();

        assert_eq!(e.files.load(Ordering::Relaxed), 2);
        assert_eq!(e.bytes.load(Ordering::Relaxed), DATA.len() as i64);

        for (name, want_mode, want_dir) in [
            ("first", 0o664u32, false),
            ("parent", 0o1777u32, true),
            ("parent/empty", 0o755u32, true),
            ("parent/exec", 0o755u32, false),
        ] {
            let info = fs::metadata(path(name)).unwrap();
            assert_eq!(info.is_dir(), want_dir, "{name}: is_dir mismatch");
            assert_eq!(info.permissions().mode() & 0o1777, want_mode, "{name}: mode mismatch");
        }
        let first_meta = fs::metadata(path("first")).unwrap();
        for name in ["parent/alias", "parent/another"] {
            let alias_meta = fs::metadata(path(name)).unwrap();
            assert_eq!(
                (first_meta.dev(), first_meta.ino()),
                (alias_meta.dev(), alias_meta.ino()),
                "missing hard link {name}"
            );
        }
        assert_eq!(fs::read(path("sym")).unwrap(), DATA);
    }

    #[test]
    fn test_extract_failed_write_does_not_link() {
        let dir_guard = TempDir::new();
        let root = dir_guard.path();
        let mut v = TestVolume::default();
        v.files.insert(1, TestFile { mode: 0o644, size: 2, data: b"x".to_vec() });
        let opts = ExtractOptions::default();
        let queue = JobQueue::new(4);
        let e = Extractor {
            opts: &opts,
            jobs: &queue,
            first: HashMap::new(),
            dirs: Vec::new(),
            files: AtomicI64::new(0),
            bytes: AtomicI64::new(0),
        };
        let first = Arc::new(FileTarget::new(root.join("first")));
        let mut buf = vec![0u8; 2];
        for name in ["first", "alias"] {
            let job = FileJob { id: 1, path: root.join(name), rel: name.into(), first: Some(Arc::clone(&first)) };
            let err = e.unpack(&mut v, &mut buf, &job).unwrap_err();
            assert!(err.to_string().contains("unexpected EOF"), "{name}: {err}");
        }
        assert!(!root.join("alias").exists(), "linked an incomplete file");
    }

    #[test]
    fn test_decmpfs_resource_fork_zlib_and_checksum() {
        // Build a resource-fork kind=4 decmpfs stream with:
        // chunk 0: zlib-compressed 64 KiB
        // chunk 1: stored 64 KiB (0xff marker + raw bytes)
        // chunk 2: short final zlib-compressed 3 bytes ("END")
        let chunk0_plain: Vec<u8> = (0..DECMPFS_CHUNK).map(|i| (i % 251) as u8).collect();
        let chunk1_plain: Vec<u8> = vec![0x5a; DECMPFS_CHUNK];
        let chunk2_plain: Vec<u8> = b"END".to_vec();

        let compress = |raw: &[u8]| -> Vec<u8> {
            let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(raw).unwrap();
            enc.finish().unwrap()
        };
        let c0 = compress(&chunk0_plain);
        let mut c1 = Vec::with_capacity(1 + chunk1_plain.len());
        c1.push(0xff);
        c1.extend_from_slice(&chunk1_plain);
        let c2 = compress(&chunk2_plain);

        // Resource fork header: data_offset at [0..4] (big-endian), then at data_offset:
        // 4-byte resource length + chunk table (count u32 LE, then count * (off u32 LE, len u32 LE)),
        // followed by chunk payloads.
        let data_offset = 256usize;
        let blocks = [&c0[..], &c1[..], &c2[..]];
        let table_len = 4 + 8 * blocks.len();
        let mut fork = vec![0u8; data_offset + 4 + table_len];
        fork[0..4].copy_from_slice(&(data_offset as u32).to_be_bytes());
        let base = data_offset + 4;
        fork[base..base + 4].copy_from_slice(&(blocks.len() as u32).to_le_bytes());
        let mut cursor = table_len;
        for (k, blk) in blocks.iter().enumerate() {
            fork[base + 4 + 8 * k..base + 8 + 8 * k].copy_from_slice(&(cursor as u32).to_le_bytes());
            fork[base + 8 + 8 * k..base + 12 + 8 * k].copy_from_slice(&(blk.len() as u32).to_le_bytes());
            fork.extend_from_slice(blk);
            cursor += blk.len();
        }

        let total_plain = chunk0_plain.len() + chunk1_plain.len() + chunk2_plain.len();
        let mut attr = b"fpmc".to_vec();
        attr.extend_from_slice(&4u32.to_le_bytes());
        attr.extend_from_slice(&(total_plain as u64).to_le_bytes());

        let mut want = Vec::with_capacity(total_plain);
        want.extend_from_slice(&chunk0_plain);
        want.extend_from_slice(&chunk1_plain);
        want.extend_from_slice(&chunk2_plain);

        let mut out = Vec::new();
        let counter = AtomicI64::new(0);
        decmpfs_stream(&attr, Some(&fork), &mut out, &counter).unwrap();
        assert_eq!(out, want);
        assert_eq!(counter.load(Ordering::Relaxed), total_plain as i64);

        // Corrupt the Adler-32 trailer of chunk 0 and verify decompression fails.
        let mut bad_fork = fork.clone();
        bad_fork[base + table_len + c0.len() - 1] ^= 1;
        let mut bad_out = Vec::new();
        assert!(decmpfs_stream(&attr, Some(&bad_fork), &mut bad_out, &AtomicI64::new(0)).is_err());
    }

    #[test]
    fn test_archive_reader_names_archive_in_read_errors() {
        use crate::aea::decrypt::{
            crypt_ctr, expand_header_key, get_hmac, Compression, DecryptSegment, RootHeader, SegmentHeader,
            CHECKSUM_SHA256, SEGMENT_KEY_INFO,
        };
        use hkdf::Hkdf;
        use sha2::{Digest, Sha256};

        let data = vec![0xABu8; 4096];
        let cluster_prk = Arc::new([0x42u8; 32]);
        let mut info = Vec::new();
        info.extend_from_slice(SEGMENT_KEY_INFO);
        info.extend_from_slice(&0u32.to_le_bytes());
        let prk = Hkdf::<Sha256>::from_prk(&cluster_prk[..]).unwrap();
        let key = expand_header_key(&prk, &info).unwrap();
        let mut ciphertext = crypt_ctr(&data, &key.key, &key.iv).unwrap();
        let mac = get_hmac(&key.mac, &ciphertext, &[]);
        // Tamper with ciphertext so HMAC fails on read.
        ciphertext[0] ^= 1;
        let seg = DecryptSegment {
            cluster: 0,
            index: 0,
            header: SegmentHeader {
                compressed_size: ciphertext.len() as u32,
                decompressed_size: data.len() as u32,
                checksum: Sha256::digest(&data).into(),
            },
            mac,
            cluster_prk,
            input: 0,
            output: 0,
        };
        let root = RootHeader {
            file_size: data.len() as u64,
            encrypted_size: ciphertext.len() as u64,
            segment_size: data.len() as u32,
            segments_per_cluster: 1,
            compression: Compression::NONE,
            checksum: CHECKSUM_SHA256,
        };
        let aea_reader = AeaReader::from_parts_for_test(Arc::new(ciphertext), root, vec![seg], 1);
        let wrapped = ArchiveReader { inner: aea_reader, path: "/firmware/cryptex.dmg.aea".into() };
        let mut dst = [0u8; 16];
        let err = wrapped.read_exact_at(&mut dst, 0).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("/firmware/cryptex.dmg.aea:"), "missing archive path in error: {msg}");
        assert!(msg.contains("invalid segment #0 HMAC"), "missing underlying error: {msg}");
    }
}
