// SPDX-License-Identifier: GPL-3.0-or-later

use crate::readat::{ReadAt, Section};
use crate::util::{errno_text, errorf, Error, Result};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;

pub struct IpswMember<'a> {
    pub name: &'a str,
    pub size: u64,
    pub stored: bool,
}

#[derive(Debug)]
struct Member {
    method: u16,
    flags: u16,
    size: u64,
    compressed: u64,
    header: u64,
    crc: u32,
}

pub struct LocalIpsw {
    source: Arc<dyn ReadAt>,
    size: u64,
    members: HashMap<String, Member>,
    tree_: String,
}

const BAD_ZIP: &str = "zip: not a valid zip file";
const BAD_CRC: &str = "zip: checksum error";

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn read_at(source: &dyn ReadAt, bytes: &mut [u8], offset: u64) -> Result<()> {
    source.read_exact_at(bytes, offset).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            Error::msg("unexpected EOF")
        } else {
            Error::msg(errno_text(&e))
        }
    })
}

pub fn open_local_ipsw(mut file: File, expected_size: u64, members: &[IpswMember<'_>]) -> Result<LocalIpsw> {
    let size = file
        .seek(SeekFrom::End(0))
        .map_err(|e| errorf!("local IPSW must be seekable: seek local IPSW: {}", errno_text(&e)))?;
    if size != expected_size {
        return Err(errorf!("wrong IPSW size: {size} (expected {expected_size})"));
    }
    parse_local_ipsw(Arc::new(file), size, members)
}

/// Locate the central directory and recover its base offset for prefixed ZIPs.
fn directory(source: &dyn ReadAt, size: u64) -> Result<(u64, u64, u64, u64)> {
    let start = size.saturating_sub(65 * 1024);
    let mut tail = vec![0; (size - start) as usize];
    read_at(source, &mut tail, start)?;
    let end = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|&at| &tail[at..at + 4] == b"PK\x05\x06" && at + 22 + u16_at(&tail, at + 20) as usize <= tail.len())
        .ok_or_else(|| Error::msg(BAD_ZIP))?;
    let (mut count, mut length, mut offset) =
        (u16_at(&tail, end + 10) as u64, u32_at(&tail, end + 12) as u64, u32_at(&tail, end + 16) as u64);
    let mut end_offset = start + end as u64;
    let needs_zip64 = count == u16::MAX as u64
        || length == u32::MAX as u64
        || offset == u32::MAX as u64
        || u16_at(&tail, end + 4) == u16::MAX
        || u16_at(&tail, end + 6) == u16::MAX
        || u16_at(&tail, end + 8) == u16::MAX;
    if needs_zip64 {
        let mut locator = [0; 20];
        if let Some(locator_offset) = end_offset.checked_sub(20) {
            read_at(source, &mut locator, locator_offset)?;
            if &locator[..4] == b"PK\x06\x07" && u32_at(&locator, 4) == 0 && u32_at(&locator, 16) <= 1 {
                end_offset = u64_at(&locator, 8);
                if end_offset > locator_offset {
                    return Err(Error::msg(BAD_ZIP));
                }
                let mut record = [0; 56];
                read_at(source, &mut record, end_offset)?;
                if &record[..4] != b"PK\x06\x06" {
                    return Err(Error::msg(BAD_ZIP));
                }
                (count, length, offset) = (u64_at(&record, 32), u64_at(&record, 40), u64_at(&record, 48));
            }
        }
    }
    let calculated = end_offset.checked_sub(length).ok_or_else(|| Error::msg(BAD_ZIP))?;
    let mut signature = [0; 4];
    let start =
        if calculated > offset && source.read_exact_at(&mut signature, offset).is_ok() && &signature == b"PK\x01\x02" {
            offset
        } else {
            calculated
        };
    if start >= size || count > (size - start) / 46 {
        return Err(Error::msg(BAD_ZIP));
    }
    Ok((start, end_offset, offset, count))
}

pub fn parse_local_ipsw(source: Arc<dyn ReadAt>, size: u64, members: &[IpswMember<'_>]) -> Result<LocalIpsw> {
    let (start, end, base_offset, count) = directory(source.as_ref(), size)?;
    let mut cursor = start;
    let mut seen: HashMap<String, (Member, bool)> = HashMap::new();
    let mut read_count = 0u64;
    let mut fields = Vec::new();
    while cursor + 46 <= end {
        let mut header = [0; 46];
        read_at(source.as_ref(), &mut header, cursor)?;
        if &header[..4] != b"PK\x01\x02" {
            break;
        }
        let name_size = u16_at(&header, 28) as usize;
        let extra_size = u16_at(&header, 30) as usize;
        let comment_size = u16_at(&header, 32) as u64;
        let field_offset = cursor + 46;
        cursor = field_offset + (name_size + extra_size) as u64 + comment_size;
        if cursor > end {
            return Err(Error::msg("unexpected EOF"));
        }
        fields.resize(name_size + extra_size, 0);
        read_at(source.as_ref(), &mut fields, field_offset)?;
        read_count += 1;
        let mut member = Member {
            method: u16_at(&header, 10),
            flags: u16_at(&header, 8),
            size: u32_at(&header, 24).into(),
            compressed: u32_at(&header, 20).into(),
            header: u32_at(&header, 42).into(),
            crc: u32_at(&header, 16),
        };
        let mut extra = &fields[name_size..];
        while extra.len() >= 4 {
            let id = u16_at(extra, 0);
            let length = u16_at(extra, 2) as usize;
            let Some(field) = extra.get(4..4 + length) else { break };
            if id == 1 {
                let mut large = field.chunks_exact(8);
                for value in [&mut member.size, &mut member.compressed, &mut member.header] {
                    if *value == u32::MAX as u64 {
                        let bytes = large.next().ok_or_else(|| Error::msg(BAD_ZIP))?;
                        *value = u64_at(bytes, 0);
                    }
                }
            }
            extra = &extra[4 + length..];
        }
        member.header =
            (i128::from(member.header) + i128::from(start) - i128::from(base_offset)).try_into().unwrap_or(u64::MAX);
        if let Some(wanted) = members.iter().find(|m| m.name.as_bytes() == &fields[..name_size]) {
            use std::collections::hash_map::Entry;
            match seen.entry(wanted.name.to_owned()) {
                Entry::Vacant(e) => {
                    e.insert((member, false));
                }
                Entry::Occupied(mut e) => e.get_mut().1 = true,
            }
        }
    }
    if read_count as u16 != count as u16 {
        return Err(Error::msg(BAD_ZIP));
    }
    let Some(tree) = members.first() else { return Err(Error::msg("missing device tree member")) };
    let mut selected = HashMap::new();
    for expected in members {
        let name = expected.name;
        let missing = || errorf!("missing or wrong-sized member {name}");
        let (member, duplicate) = seen.remove(name).ok_or_else(missing)?;
        if duplicate {
            return Err(errorf!("duplicate member {name}"));
        }
        if member.size != expected.size {
            return Err(missing());
        }
        if expected.stored && (member.method != 0 || member.compressed != expected.size) {
            return Err(errorf!("{name} is compressed; direct reading requires ZIP Store"));
        }
        selected.insert(name.to_owned(), member);
    }
    Ok(LocalIpsw { source, size, members: selected, tree_: tree.name.to_owned() })
}

impl LocalIpsw {
    fn data_offset(&self, member: &Member) -> Result<u64> {
        if member.header.checked_add(30).is_none_or(|end| end > self.size) {
            return Err(Error::msg("unexpected EOF"));
        }
        let mut header = [0; 30];
        read_at(self.source.as_ref(), &mut header, member.header)?;
        if &header[..4] != b"PK\x03\x04" {
            return Err(Error::msg(BAD_ZIP));
        }
        Ok(member.header + 30 + u16_at(&header, 26) as u64 + u16_at(&header, 28) as u64)
    }

    pub fn section(&self, name: &str) -> Result<(Arc<dyn ReadAt>, u64)> {
        let member =
            self.members.get(name).filter(|m| m.method == 0).ok_or_else(|| errorf!("not a stored member: {name}"))?;
        let offset = self
            .data_offset(member)
            .ok()
            .filter(|&offset| offset.checked_add(member.size).is_some_and(|end| end <= self.size))
            .ok_or_else(|| errorf!("invalid member range: {name}"))?;
        Ok((Arc::new(Section { source: self.source.clone(), off: offset, size: member.size }), member.size))
    }

    pub fn tree(&self) -> Result<Vec<u8>> {
        let member = &self.members[&self.tree_];
        let offset = self.data_offset(member)?;
        let end = offset
            .checked_add(member.compressed)
            .filter(|&end| end <= self.size)
            .ok_or_else(|| Error::msg("unexpected EOF"))?;
        let section = Section { source: self.source.clone(), off: offset, size: member.compressed };
        let stream = crate::readat::ReadAtStream::new(&section, member.compressed);
        let input: Box<dyn Read + '_> = match member.method {
            0 => Box::new(stream),
            8 => Box::new(flate2::read::DeflateDecoder::new(stream)),
            _ => return Err(Error::msg("zip: unsupported compression algorithm")),
        };
        let mut tree = Vec::new();
        input.take(member.size.saturating_add(1)).read_to_end(&mut tree).map_err(|err| Error::msg(errno_text(&err)))?;
        if tree.len() as u64 != member.size {
            return Err(Error::msg("device tree size mismatch"));
        }
        if member.flags & 8 != 0 {
            let mut descriptor = [0u8; 16];
            read_at(self.source.as_ref(), &mut descriptor[..4], end)?;
            let crc_at = if &descriptor[..4] == b"PK\x07\x08" { 4 } else { 0 };
            read_at(self.source.as_ref(), &mut descriptor[4..crc_at + 12], end + 4)?;
            if u32_at(&descriptor, crc_at) != member.crc {
                return Err(Error::msg(BAD_CRC));
            }
        }
        if crc32fast::hash(&tree) != member.crc {
            return Err(Error::msg(BAD_CRC));
        }
        Ok(tree)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testutil::TempDir;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn build_zip(members: &[IpswMember<'_>], compressed_all: bool, duplicate: bool, zip64: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        let mut entries: Vec<(&str, u16, &[u8])> = members
            .iter()
            .enumerate()
            .map(|(i, m)| (m.name, if i == 0 || compressed_all { 8u16 } else { 0u16 }, &b"abc"[..]))
            .collect();
        if duplicate {
            entries.push((members[0].name, 0, b"abc"));
        }
        for (name, method, plain) in &entries {
            let header_off = out.len() as u64;
            let crc = crc32fast::hash(plain);
            let payload = if *method == 8 {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(plain).unwrap();
                enc.finish().unwrap()
            } else {
                plain.to_vec()
            };
            // Local file header
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&payload);

            // Central directory entry
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&45u16.to_le_bytes());
            cd.extend_from_slice(&45u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            if zip64 {
                cd.extend_from_slice(&u32::MAX.to_le_bytes());
                cd.extend_from_slice(&u32::MAX.to_le_bytes());
            } else {
                cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                cd.extend_from_slice(&(plain.len() as u32).to_le_bytes());
            }
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            let extra_len: u16 = if zip64 { 28 } else { 0 };
            cd.extend_from_slice(&extra_len.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            if zip64 {
                cd.extend_from_slice(&u32::MAX.to_le_bytes());
            } else {
                cd.extend_from_slice(&(header_off as u32).to_le_bytes());
            }
            cd.extend_from_slice(name.as_bytes());
            if zip64 {
                cd.extend_from_slice(&1u16.to_le_bytes());
                cd.extend_from_slice(&24u16.to_le_bytes());
                cd.extend_from_slice(&(plain.len() as u64).to_le_bytes());
                cd.extend_from_slice(&(payload.len() as u64).to_le_bytes());
                cd.extend_from_slice(&header_off.to_le_bytes());
            }
        }
        let cd_off = out.len() as u64;
        let cd_len = cd.len() as u64;
        out.extend_from_slice(&cd);
        if zip64 {
            let z64_off = out.len() as u64;
            out.extend_from_slice(b"PK\x06\x06");
            out.extend_from_slice(&44u64.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
            out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
            out.extend_from_slice(&cd_len.to_le_bytes());
            out.extend_from_slice(&cd_off.to_le_bytes());

            out.extend_from_slice(b"PK\x06\x07");
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&z64_off.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
        }
        // EOCD
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        let count_field = if zip64 { u16::MAX } else { entries.len() as u16 };
        let len_field = if zip64 { u32::MAX } else { cd_len as u32 };
        let off_field = if zip64 { u32::MAX } else { cd_off as u32 };
        out.extend_from_slice(&count_field.to_le_bytes());
        out.extend_from_slice(&count_field.to_le_bytes());
        out.extend_from_slice(&len_field.to_le_bytes());
        out.extend_from_slice(&off_field.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn run_member_set(members: &[IpswMember<'_>], zip64: bool) {
        let raw = build_zip(members, false, false, zip64);
        let mut a = parse_local_ipsw(Arc::new(raw.clone()), raw.len() as u64, members).unwrap();
        let tree = a.tree().unwrap();
        assert_eq!(tree, b"abc");
        let (r, n) = a.section(members[1].name).unwrap();
        assert_eq!(n, 3);
        let mut buf = [0u8; 3];
        r.read_exact_at(&mut buf, 0).unwrap();
        assert_eq!(&buf, b"abc");
        let err = r.read_exact_at(&mut buf, 3).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        // Corrupt the device tree CRC in the central directory.
        a.members.get_mut(members[0].name).unwrap().crc ^= 1;
        assert!(a.tree().is_err(), "device tree CRC corruption accepted");
        // Reject compressed stored member and duplicate member.
        for bad in [build_zip(members, true, false, zip64), build_zip(members, false, true, zip64)] {
            assert!(
                parse_local_ipsw(Arc::new(bad.clone()), bad.len() as u64, members).is_err(),
                "invalid archive accepted"
            );
        }
    }

    #[test]
    fn local_ipsw_devices_and_zip64() {
        let sets: &[&[IpswMember<'_>]] = &[
            &[
                IpswMember { name: "Firmware/all_flash/DeviceTree.d27ap.im4p", size: 3, stored: false },
                IpswMember { name: "090-18554-169.dmg.aea", size: 3, stored: true },
                IpswMember { name: "090-18552-169.dmg.aea", size: 3, stored: true },
            ],
            &[
                IpswMember { name: "Firmware/all_flash/DeviceTree.n207sap.im4p", size: 3, stored: false },
                IpswMember { name: "090-00001-001.dmg.aea", size: 3, stored: true },
            ],
            &[
                IpswMember { name: "Firmware/all_flash/DeviceTree.j310ap.im4p", size: 3, stored: false },
                IpswMember { name: "090-00002-001.dmg.aea", size: 3, stored: true },
                IpswMember { name: "090-00003-001.dmg.aea", size: 3, stored: true },
            ],
        ];
        for members in sets {
            run_member_set(members, false);
            run_member_set(members, true);
        }
    }

    #[test]
    fn open_local_ipsw_checks_file_size() {
        let dir = TempDir::new();
        let path = dir.join("test.ipsw");
        let members = [
            IpswMember { name: "Firmware/all_flash/DeviceTree.d27ap.im4p", size: 3, stored: false },
            IpswMember { name: "root.dmg.aea", size: 3, stored: true },
        ];
        let raw = build_zip(&members, false, false, false);
        std::fs::write(&path, &raw).unwrap();
        let f = File::open(&path).unwrap();
        let err = open_local_ipsw(f, raw.len() as u64 + 1, &members).err().unwrap();
        assert!(err.to_string().contains("wrong IPSW size"));
        let f = File::open(&path).unwrap();
        let ipsw = open_local_ipsw(f, raw.len() as u64, &members).unwrap();
        assert_eq!(ipsw.tree().unwrap(), b"abc");
    }
}
