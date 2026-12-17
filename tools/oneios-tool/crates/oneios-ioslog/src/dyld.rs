//! Native roots can have a complete tracev3 catalog but no uuidtext/dsc file.
//! Build only the missing string table in memory from the owner's matching cache.
use anyhow::{ensure, Context, Result};
use oneios_a64::dsc::{u32_at, Cache, Macho};
use std::path::Path;
use uuid::Uuid;

struct Image<'a> {
    start: u64,
    size: u32,
    uuid: [u8; 16],
    path: &'a str,
}

struct Strings<'a> {
    offset: u64,
    bytes: &'a [u8],
    image: usize,
}

// dsch v2 uses 64-bit cache-relative addresses and 32-bit file offsets.
fn table(images: &[Image<'_>], ranges: &[Strings<'_>]) -> Result<Vec<u8>> {
    ensure!(!ranges.is_empty(), "no log string sections in cache");
    let mut data_offset = 16 + 24 * ranges.len() + 32 * images.len();
    let mut out = Vec::with_capacity(data_offset);
    out.extend(0x64736368u32.to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out.extend(u32::try_from(ranges.len())?.to_le_bytes());
    out.extend(u32::try_from(images.len())?.to_le_bytes());
    for range in ranges {
        ensure!(range.image < images.len(), "invalid image index");
        out.extend(range.offset.to_le_bytes());
        out.extend(u32::try_from(data_offset)?.to_le_bytes());
        out.extend(u32::try_from(range.bytes.len())?.to_le_bytes());
        out.extend((range.image as u64).to_le_bytes());
        data_offset = data_offset.checked_add(range.bytes.len()).context("string table overflow")?;
    }
    for image in images {
        out.extend(image.start.to_le_bytes());
        out.extend(image.size.to_le_bytes());
        out.extend(image.uuid);
        out.extend(u32::try_from(data_offset)?.to_le_bytes());
        data_offset = data_offset.checked_add(image.path.len() + 1).context("image name overflow")?;
    }
    ensure!(data_offset <= 512 * 1024 * 1024, "oversized dyld log string table");
    out.try_reserve_exact(data_offset - out.len())?;
    for range in ranges {
        out.extend_from_slice(range.bytes);
    }
    for image in images {
        out.extend_from_slice(image.path.as_bytes());
        out.push(0);
    }
    Ok(out)
}

pub fn strings(main: &Path) -> Result<(Uuid, Vec<u8>)> {
    let cache = Cache::open(main)?;
    let id = Uuid::from_slice(cache.files[0].data().get(88..104).context("missing cache UUID")?)?;
    ensure!(!id.is_nil(), "empty cache UUID");
    let mut images = Vec::new();
    let mut ranges = Vec::new();
    for (address, path) in &cache.images {
        let size = u32_at(cache.read(*address, 32)?, 20)? as usize;
        let macho = Macho::parse(cache.read(*address, size + 32)?).with_context(|| format!("reading {path}"))?;
        let Some(text) = macho.segment("__TEXT") else { continue };
        let Some(uuid) = macho.uuid else { continue };
        let image = images.len();
        images.push(Image {
            start: text.vmaddr.checked_sub(cache.shared_region_start).context("image precedes cache")?,
            size: text.vmsize.try_into()?,
            uuid,
            path,
        });
        for section in &macho.sections {
            if !matches!(section.name.as_str(), "__oslogstring" | "__cstring") || section.size == 0 {
                continue;
            }
            let offset = section.addr.checked_sub(cache.shared_region_start).context("section precedes cache")?;
            ensure!(section.size <= cache.shared_region_size.saturating_sub(offset), "invalid log string range");
            ranges.push(Strings { offset, bytes: cache.read(section.addr, section.size.try_into()?)?, image });
        }
    }
    Ok((id, table(&images, &ranges)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use macos_unifiedlogs::dsc::RawSharedCacheStrings;

    #[test]
    fn resolves_split_cache_formats_and_library_uuid() {
        let a = 0x1_1000_0000;
        let images = [Image { start: a, size: 2048, uuid: [7; 16], path: "/System/Test" }];
        let ranges = [Strings { offset: a + 128, bytes: b"first\0second %d\0", image: 0 }];
        let bytes = table(&images, &ranges).unwrap();
        let (_, parsed) = RawSharedCacheStrings::parse(&bytes).unwrap();
        let entry = parsed.format_string(a + 134).unwrap();
        assert_eq!(entry.library_path, "/System/Test");
        assert_eq!(entry.library_uuid, Uuid::from_bytes([7; 16]));
        assert_eq!(entry.format_string, "second %d");
        assert!(parsed.format_string(a + 127).is_none());
        assert!(parsed.format_string(a + 144).is_none());
        assert!(table(&[], &ranges).is_err());
    }
}
