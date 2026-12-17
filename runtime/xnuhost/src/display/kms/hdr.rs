// SPDX-License-Identifier: MIT
//! Native, direct-window BT.2020 passthrough. Discover once, change connector
//! state only at a transfer boundary, in the same atomic request as the pixels.
use super::*;

pub(crate) const AB30: u32 = u32::from_le_bytes(*b"AB30");
const PQ: u32 = 2;
const HLG: u32 = 4;

// CTA-861 extended tags 5 (colorimetry) and 6 (HDR static metadata).
// Fail closed on truncated data blocks, invalid extension counts and checksums.
fn sink_transfers(edid: &[u8]) -> u32 {
    if edid.len() < 128
        || edid[..8] != [0, 255, 255, 255, 255, 255, 255, 0]
        || edid.len() != (1 + edid[126] as usize) * 128
        || edid.as_chunks::<128>().0.iter().any(|b| b.iter().copied().fold(0u8, u8::wrapping_add) != 0)
    {
        return 0;
    }
    // EDID 1.4 digital input depth (3..6 = 10..16 bits) or an HDMI
    // vendor block advertising 30-bit deep color. max bpc is only a limit.
    let mut deep = edid[18] == 1 && edid[19] >= 4 && edid[20] & 0x80 != 0 && matches!((edid[20] >> 4) & 7, 3..=6);
    let mut bt2020 = false;
    let mut transfers = 0;
    for ext in edid[128..].as_chunks::<128>().0.iter().filter(|b| b[0] == 2 && b[1] >= 3) {
        let end = ext[2] as usize;
        if end == 0 {
            continue;
        }
        let Some(mut blocks) = ext.get(4..end).filter(|_| end <= 127) else { return 0 };
        while let Some((&tag, rest)) = blocks.split_first() {
            let Some((data, tail)) = rest.split_at_checked((tag & 31) as usize) else { return 0 };
            blocks = tail;
            if tag >> 5 == 3 && matches!(data,[0x03,0x0c,0x00,_,_,flags,..] if flags&0x10!=0) {
                deep = true;
            }
            if tag >> 5 != 7 {
                continue;
            }
            match data {
                // BT2020_RGB permits the driver to output either RGB or YCC.
                [5, modes, _, ..] => bt2020 |= modes & 0xc0 == 0xc0,
                [6, eotfs, types, ..] if types & 1 != 0 => transfers |= u32::from(eotfs >> 1) & (PQ | HLG),
                _ => {}
            }
        }
    }
    if bt2020 && deep {
        transfers
    } else {
        0
    }
}

fn plane_supports(raw: RawFd, plane_id: u32) -> bool {
    let mut formats = [0u32; 256];
    let mut p = GetPlane {
        plane_id,
        count_format_types: formats.len() as u32,
        format_type_ptr: formats.as_mut_ptr() as u64,
        ..Default::default()
    };
    call(raw, GETPLANE, &mut p) && formats.get(..p.count_format_types as usize).is_some_and(|f| f.contains(&AB30))
}

#[derive(Clone, Copy)]
pub(crate) struct Output {
    connector: u32,
    props: [u32; 3],
    original: [u64; 3],
    bt2020: u64,
    pub(crate) caps: u32,
    pub(crate) active: u32,
}

impl Output {
    pub(crate) fn discover(raw: RawFd, connector: u32, target: AtomicTarget) -> Option<Self> {
        if !target.uses_fence()
            || !plane_supports(raw, target.plane)
            || target.split_plane.is_some_and(|(p, _)| !plane_supports(raw, p))
        {
            return None;
        }
        let props = object_props(raw, connector, OBJECT_CONNECTOR);
        let (metadata, 0) = find_prop_opt(&props, "HDR_OUTPUT_METADATA")? else { return None };
        let (colorspace, color) = find_prop_opt(&props, "Colorspace")?;
        let bt2020 = find_prop_enum(raw, colorspace, "BT2020_RGB")?;
        let (bpc, depth) = find_prop_opt(&props, "max bpc")?;
        if find_prop_range_max(raw, bpc)? < 10 || color == bt2020 {
            return None;
        }
        let (_, id) = find_prop_opt(&props, "EDID")?;
        let caps = sink_transfers(&read_blob(raw, id.try_into().ok()?)?);
        (caps != 0).then_some(Self {
            connector,
            props: [metadata, colorspace, bpc],
            original: [0, color, depth],
            bt2020,
            caps,
            active: 0,
        })
    }

    fn append(&self, a: &mut InFenceFlipArrays, blob: u32) {
        // The connector may already own the retire fence (the last object).
        let n = a.count_props.iter().sum::<u32>() as usize;
        if a.objs[a.count_objs - 1] != self.connector {
            a.objs[a.count_objs] = self.connector;
            a.count_objs += 1;
        }
        a.count_props[a.count_objs - 1] += 3;
        a.props[n..n + 3].copy_from_slice(&self.props);
        let values = if blob == 0 { self.original } else { [blob as u64, self.bt2020, 10] };
        a.values[n..n + 3].copy_from_slice(&values);
    }
}

// Linux hdr_output_metadata, descriptor type 0, followed by hdr_metadata_infoframe.
// Unknown mastering primaries, luminance and light levels stay zero.
fn metadata(transfer: u32) -> Option<[u8; 32]> {
    let mut data = [0; 32];
    data[4] = match transfer {
        PQ => 2,
        HLG => 3,
        _ => return None,
    };
    Some(data)
}

pub(crate) fn check(raw: RawFd, target: AtomicTarget, fb: u32, output: Output) -> u32 {
    if test_atomic_flip_io(raw, target, fb).is_err() {
        return 0;
    }
    let mut allowed = 0;
    for transfer in [PQ, HLG] {
        if output.caps & transfer == 0 {
            continue;
        }
        let mut a = build_in_fence_flip_arrays(target, fb, None, (None, None), 0);
        // No completion fence for a check. Only the planes and connector participate.
        a.count_objs -= 1;
        a.count_props[a.count_objs] = 0;
        if transition(raw, output, transfer, &mut a, true).is_ok() {
            allowed |= transfer;
        }
    }
    allowed
}

pub(crate) fn transition(
    raw: RawFd,
    output: Output,
    transfer: u32,
    arrays: &mut InFenceFlipArrays,
    test_only: bool,
) -> std::io::Result<()> {
    let blob = if transfer == 0 {
        0
    } else {
        let data = metadata(transfer).filter(|_| transfer & output.caps != 0).ok_or(std::io::ErrorKind::Unsupported)?;
        let mut blob = CreateBlob { data: data.as_ptr() as u64, length: data.len() as u32, blob_id: 0 };
        if !call(raw, CREATEPROPBLOB, &mut blob) {
            return Err(std::io::Error::last_os_error());
        }
        if blob.blob_id == 0 {
            return Err(std::io::Error::other("missing HDR blob"));
        }
        blob.blob_id
    };
    let mut req = Atomic::default();
    output.append(arrays, blob);
    req.objs_ptr = arrays.objs.as_mut_ptr() as u64;
    req.count_props_ptr = arrays.count_props.as_mut_ptr() as u64;
    req.props_ptr = arrays.props.as_mut_ptr() as u64;
    req.prop_values_ptr = arrays.values.as_mut_ptr() as u64;
    req.count_objs = arrays.count_objs as u32;
    // The kernel takes its own reference on a successful commit.
    req.flags = ATOMIC_ALLOW_MODESET | if test_only { ATOMIC_TEST_ONLY } else { 0 };
    let result = if call(raw, ATOMIC, &mut req) { Ok(()) } else { Err(std::io::Error::last_os_error()) };
    if blob != 0 {
        call(raw, DESTROYPROPBLOB, &mut DestroyBlob { blob_id: blob });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cta_requires_bt2020_static_type_and_valid_edid() {
        let mut e = [0u8; 256];
        e[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        e[126] = 1;
        e[128..140].copy_from_slice(&[2, 3, 12, 0, 0xe3, 5, 0xc0, 0, 0xe3, 6, 12, 1]);
        fn checked(mut e: [u8; 256]) -> u32 {
            for b in e.as_chunks_mut::<128>().0 {
                b[127] = b[..127].iter().copied().fold(0u8, u8::wrapping_sub);
            }
            sink_transfers(&e)
        }
        assert_eq!(checked(e), 0);
        e[18..21].copy_from_slice(&[1, 4, 0xb0]);
        assert_eq!(checked(e), PQ | HLG);
        assert_eq!(sink_transfers(&e), 0);
        e[138] = 4;
        assert_eq!(checked(e), PQ);
        e[138] = 8;
        assert_eq!(checked(e), HLG);
        e[139] = 0;
        assert_eq!(checked(e), 0);
        e[139] = 1;
        e[134] = 0x40;
        assert_eq!(checked(e), 0);
        e[134] = 0xc0;
        e[130] = 11;
        assert_eq!(checked(e), 0);
        assert!(metadata(PQ | HLG).is_none());
        assert_eq!(metadata(PQ).unwrap()[4], 2);
        assert_eq!(metadata(HLG).unwrap()[4], 3);
    }
    #[test]
    fn split_planes_preserve_fences_and_restore_exact_values() {
        let output =
            Output { connector: 31, props: [61, 62, 63], original: [0, 7, 12], bt2020: 9, caps: PQ, active: 0 };
        for fence in [
            AtomicFenceKind::ConnRetireFence { connector: 31, prop: 30 },
            AtomicFenceKind::CrtcOutFence { crtc: 41, prop: 30 },
        ] {
            let target = AtomicTarget { plane: 1, fb_prop: 10, split_plane: Some((2, 20)), fence };
            for blob in [0, 100] {
                let mut a = build_in_fence_flip_arrays(target, 44, Some(4), (Some(11), Some(21)), 99);
                output.append(&mut a, blob);
                assert_eq!(a.count_props, if a.objs[2] == 31 { [2, 2, 4, 0] } else { [2, 2, 1, 3] });
                assert_eq!(a.props, [10, 11, 20, 21, 30, 61, 62, 63]);
                assert_eq!(&a.values[..5], &[44, 4, 44, 4, 99]);
                assert_eq!(&a.values[5..], if blob == 0 { &output.original } else { &[100, 9, 10] });
            }
        }
    }
}
