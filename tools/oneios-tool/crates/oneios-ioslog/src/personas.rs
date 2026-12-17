//! The pinned decoder consumes a 37-byte UUID field for every catalog persona.
//! iOS also stores short names such as "mobile" at byte offsets. A short table
//! makes the decoder stop before the first event. Expand just these fields on
//! the decoder's private copy. The archive and its evidence paths stay intact.
use macos_unifiedlogs::chunks::{ChunkPreamble, ChunkTag, PREAMBLE_SIZE};

const BODY_HEADER: usize = 24;
const ENTRY: usize = 12;
const FIELD: usize = 37;

fn expand(body: &[u8]) -> Option<Vec<u8>> {
    let header = body.get(..BODY_HEADER)?;
    let word = |i| usize::from(u16::from_le_bytes([header[i], header[i + 1]]));
    let (processes, subchunks, personas, count) = (word(2), word(6), word(10), word(12));
    if count == 0 || processes > personas || personas > subchunks {
        return None;
    }
    let table = body.get(BODY_HEADER + personas..BODY_HEADER + subchunks)?;
    let header_len = (ENTRY * count).next_multiple_of(8);
    let expected = header_len + (FIELD * count).next_multiple_of(8);
    if table.len() >= expected {
        return None;
    }
    let new_start = u16::try_from(personas + expected).ok()?;
    let labels = table.get(header_len..)?;
    let mut names = Vec::with_capacity(count);
    for item in table.get(..ENTRY * count)?.chunks_exact(ENTRY) {
        let offset = u32::from_le_bytes(item[8..12].try_into().ok()?) as usize;
        let rest = labels.get(offset..)?;
        let len = rest.iter().take(FIELD).position(|&c| c == 0)?;
        std::str::from_utf8(&rest[..len]).ok()?;
        names.push(&rest[..len]);
    }
    let mut result = body[..BODY_HEADER + personas + header_len].to_vec();
    result[6..8].copy_from_slice(&new_start.to_le_bytes());
    for (i, name) in names.into_iter().enumerate() {
        let at = BODY_HEADER + personas + ENTRY * i + 8;
        result[at..at + 4].copy_from_slice(&((i * FIELD) as u32).to_le_bytes());
        result.extend_from_slice(name);
        result.resize(result.len() + FIELD - name.len(), 0);
    }
    result.resize(BODY_HEADER + usize::from(new_start), 0);
    result.extend_from_slice(&body[BODY_HEADER + subchunks..]);
    Some(result)
}

pub(super) fn compatible(data: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut copied = 0;
    let mut pos = 0;
    while let Ok((input, h)) = ChunkPreamble::parse(&data[pos..]) {
        if h.data_size > input.len() as u64 {
            break;
        }
        let start = pos + PREAMBLE_SIZE;
        let end = start + h.data_size as usize;
        if h.tag == ChunkTag::Catalog && h.sub_tag == 0x11 {
            if let Some(body) = expand(&data[start..end]) {
                out.extend_from_slice(&data[copied..pos + 8]);
                out.extend((body.len() as u64).to_le_bytes());
                out.extend_from_slice(&body);
                copied = end;
            }
        }
        pos = end.next_multiple_of(8).min(data.len());
    }
    if copied == 0 {
        return data;
    }
    out.extend_from_slice(&data[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use macos_unifiedlogs::catalog::RawCatalogChunk;

    fn short_catalog() -> Vec<u8> {
        let mut body = vec![0; BODY_HEADER + 24];
        body[6] = 72;
        body[12] = 2;
        body[BODY_HEADER + 20] = 37;
        body.extend_from_slice(b"01234567-89AB-CDEF-0123-456789ABCDEF\0mobile\0");
        body.resize(BODY_HEADER + 72, 0);
        body
    }

    #[test]
    fn mixed_names_no_longer_drop_subsequent_chunks() {
        let body = short_catalog();
        assert!(RawCatalogChunk::parse(&body).is_err());
        let mut file = Vec::new();
        for _ in 0..2 {
            file.extend(0x600bu32.to_le_bytes());
            file.extend(0x11u32.to_le_bytes());
            file.extend((body.len() as u64).to_le_bytes());
            file.extend_from_slice(&body);
        }
        file.extend_from_slice(b"tail");
        let full = compatible(file);
        let mut bytes = &full[..];
        for _ in 0..2 {
            let (data, h) = ChunkPreamble::parse(bytes).unwrap();
            let (body, next) = data.split_at(h.data_size as usize);
            let (_, catalog) = RawCatalogChunk::parse(body).unwrap();
            assert_eq!(catalog.personas.len(), 2);
            assert_eq!(&body[BODY_HEADER + 24 + 37..][..7], b"mobile\0");
            bytes = next;
        }
        assert_eq!(bytes, b"tail");
        assert_eq!(compatible(full.clone()), full);
    }

    #[test]
    fn bad_offsets_and_truncated_names_are_left_alone() {
        let mut body = short_catalog();
        body[BODY_HEADER + 20] = 255;
        assert!(expand(&body).is_none());
        body[BODY_HEADER + 20] = 37;
        body[BODY_HEADER + 24 + 37..].fill(b'x');
        assert!(expand(&body).is_none());
        for end in 0..body.len() {
            assert!(expand(&body[..end]).is_none());
        }
    }
}
