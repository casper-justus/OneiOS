// SPDX-License-Identifier: MIT
//! The video decoder (2026-11-24; README.md "The decoder", docs/hardware.md 7g): the other half of xnuhost's
//! "droidvm,virtio-media" device. iOS's paravirtualized VideoToolbox decoder (DroidVMVTHost.cpp in the guest kernel,
//! its staged edit 6) drives a stateful V4L2 decoder: OUTPUT is the compressed stream (H.264 and HEVC as Annex-B access
//! units, VP9 and AV1 frames as they are), CAPTURE the decoded pictures, NV12. The decoding is a backend's
//! ([`DecodeBackend`]): Android's MediaCodec in the helper process ([`crate::decode_ndk`], through
//! [`crate::backend_helper`]), a stand-in on the PC ([`StubDecodeBackend`]).
//!
//! The pictures are written straight into the guest's CAPTURE buffers, in the media pool ([`PoolMem`]): the helper maps
//! the pool from the RAM's memfd (sent over its socket), so a picture is copied once on the host, from MediaCodec's
//! output buffer into the guest's buffer, and once in the guest, into the IOSurface.
//!
//! A decoder gives its results to a [`DecodeSink`] (the device queues them and wakes its worker: no polling), from
//! whatever thread it decodes on: the picture's layout ([`DecEvent::Format`], then the device's SOURCE_CHANGE), each
//! picture placed in a CAPTURE buffer ([`DecEvent::Frame`]), and the end of a drain ([`DecEvent::Eos`]).
//!
//! [`Core`] is the logic every backend shares, over a [`DecCodec`] (MediaCodec's buffers, or the stand-in's): the frames
//! waiting for an input buffer, the pictures waiting for a CAPTURE buffer, the stream's headers (sent again after a
//! drain, which flushes MediaCodec), the time each frame took.
use crate::proto::*;
use std::collections::VecDeque;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Instant;

/// The CAPTURE layout the device tells the guest (G_FMT): NV12, `stride` bytes a row, `height` luma rows, then
/// `(height + 1) / 2` chroma rows at `stride * height`, as DroidVMVTHost.cpp's copyFrame reads it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapLayout {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

impl CapLayout {
    /// The bytes of one picture.
    pub fn bytes(&self) -> u64 {
        u64::from(self.stride) * (u64::from(self.height) + u64::from(self.height).div_ceil(2))
    }
}

/// What a decoder gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecEvent {
    /// The pictures' layout from now on (the first, or a new one).
    Format(CapLayout),
    /// A picture in CAPTURE buffer `index`: `bytes` used (0 with `error`), the frame's pts, how long it was in the
    /// decoder (us; 0 not known).
    /// `decode_us`: from the frame's feed to its picture placed; of it `wait_us` from the codec's output to a CAPTURE
    /// buffer of the guest's free for it, and `place_us` the copy into that buffer (rt-spam3; 0 from an older helper)
    Frame { index: u32, bytes: u32, pts: i64, error: bool, decode_us: u32, wait_us: u32, place_us: u32 },
    /// The drain is over: every frame fed before it came out.
    Eos,
}

/// Where a decoder's results go (any thread).
pub type DecodeSink = Arc<dyn Fn(DecEvent) + Send + Sync>;

/// One decoder session (`dec_session`). Dropping it closes it.
pub trait Decoder: Send {
    /// One compressed frame (copied: the caller may reuse the buffer at once), `pts` the guest's frame id.
    fn feed(&mut self, data: &[u8], pts: i64) -> Result<(), i32>;
    /// CAPTURE buffer `index`, `size` bytes at `offset` in the media pool, is the decoder's to fill.
    fn capture(&mut self, index: u32, offset: u64, size: u64);
    /// The CAPTURE buffers were taken back (REQBUFS): none is the decoder's.
    fn reset_capture(&mut self);
    /// Every frame fed is to come out (V4L2_DEC_CMD_STOP); then [`DecEvent::Eos`].
    fn drain(&mut self) -> Result<(), i32>;
    /// Frames again after a drain (V4L2_DEC_CMD_START).
    fn restart(&mut self) -> Result<(), i32>;
}

/// A decoder backend (`dec_backend`).
pub trait DecodeBackend: Send + Sync {
    fn name(&self) -> &'static str;
    /// A session for `codec` (one of [`DECODER_CODECS`]) at width x height, its results to `sink`; None when refused.
    fn open_decoder(&self, codec: u32, width: u32, height: u32, sink: DecodeSink) -> Option<Box<dyn Decoder>>;
}

/// The media pool as this process maps it: CAPTURE buffers are written through it.
#[derive(Clone, Copy, Debug)]
pub struct PoolMem {
    host: NonNull<u8>,
    size: u64,
}

// SAFETY: guest RAM mapped for the process's life; a decoder writes only a CAPTURE buffer the guest has queued, which the
// guest does not touch until its DQBUF.
unsafe impl Send for PoolMem {}
// SAFETY: as above.
unsafe impl Sync for PoolMem {}

impl PoolMem {
    /// # Safety
    /// `host` must point at `size` bytes mapped for as long as any copy of this lives.
    pub unsafe fn new(host: *mut u8, size: u64) -> Option<PoolMem> {
        NonNull::new(host).map(|host| PoolMem { host, size })
    }

    /// `[offset, offset + size)` of the pool, if it is inside it.
    ///
    /// # Safety
    /// The range must be a buffer nobody else writes or reads while the slice lives (a queued CAPTURE buffer).
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn slice(&self, offset: u64, size: u64) -> Option<&mut [u8]> {
        let end = offset.checked_add(size)?;
        // SAFETY: inside the mapping (checked); exclusive by the caller's promise.
        (end <= self.size)
            .then(|| unsafe { std::slice::from_raw_parts_mut(self.host.as_ptr().add(offset as usize), size as usize) })
    }

    pub fn size(&self) -> u64 {
        self.size
    }
}

/// A decoded picture's layout in the codec's output buffer: the visible part (`left`, `top`, `width` x `height`), the
/// rows (`stride` bytes, `slice` luma rows before the chroma plane), and the sample size (1: NV12, 2: P010).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutLayout {
    pub width: u32,
    pub height: u32,
    pub left: u32,
    pub top: u32,
    pub stride: u32,
    pub slice: u32,
    pub sample: u32,
}

impl OutLayout {
    /// MediaCodec's output format (its "width", "height", "stride", "slice-height", "color-format" and "crop"; a
    /// missing stride is the width, a missing slice height the height, a missing crop all of it). None when the
    /// picture has no size or is not two-plane 4:2:0.
    #[allow(clippy::too_many_arguments)]
    pub fn from_format(
        width: i32,
        height: i32,
        stride: Option<i32>,
        slice: Option<i32>,
        color: Option<i32>,
        crop: Option<(i32, i32, i32, i32)>,
    ) -> Option<OutLayout> {
        let (w, h) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
        if w == 0 || h == 0 {
            return None;
        }
        let sample = match color {
            Some(c) if c == crate::backend_ndk::COLOR_FORMAT_P010 => 2,
            // NV12 (21), the flexible 4:2:0 (0x7f420888), or none said: two planes of 8-bit samples
            _ => 1,
        };
        let stride = stride.and_then(|s| u32::try_from(s).ok()).filter(|s| *s >= w * sample).unwrap_or(w * sample);
        let slice = slice.and_then(|s| u32::try_from(s).ok()).filter(|s| *s >= h).unwrap_or(h);
        let (left, top, right, bottom) = crop.unwrap_or((0, 0, width - 1, height - 1));
        let (left, top) = (u32::try_from(left).ok()? & !1, u32::try_from(top).ok()? & !1);
        let (right, bottom) = (u32::try_from(right).ok()?, u32::try_from(bottom).ok()?);
        if right < left || bottom < top || right >= w || bottom >= h {
            return None;
        }
        Some(OutLayout { width: right - left + 1, height: bottom - top + 1, left, top, stride, slice, sample })
    }

    /// What the guest's CAPTURE buffers get: the visible part at MediaCodec's own stride for NV12 (each plane one copy
    /// when nothing is cropped at the left or top), at the width rounded up to 64 for P010 (made 8-bit: each sample's
    /// high byte).
    pub fn capture(&self) -> CapLayout {
        let stride = if self.sample == 1 { self.stride } else { self.width.div_ceil(64) * 64 };
        CapLayout { width: self.width, height: self.height, stride }
    }

    /// The bytes an output buffer must have for this layout (its last chroma row may end at the picture's width).
    fn source_bytes(&self) -> usize {
        let chroma_rows = (self.top / 2 + self.height.div_ceil(2)) as usize;
        let last = (self.left * self.sample + self.width * self.sample) as usize;
        self.stride as usize * (self.slice as usize + chroma_rows - 1) + last
    }

    /// The picture of `src` (an output buffer) into `dst` (a CAPTURE buffer) in [`OutLayout::capture`]'s layout. The
    /// bytes used, or None when either is too small.
    pub fn place(&self, src: &[u8], dst: &mut [u8]) -> Option<usize> {
        let cap = self.capture();
        let used = cap.bytes() as usize;
        if dst.len() < used || src.len() < self.source_bytes() {
            return None;
        }
        let (stride, cstride) = (self.stride as usize, cap.stride as usize);
        let (w, h, ch) = (self.width as usize, self.height as usize, self.height.div_ceil(2) as usize);
        let (left, top) = ((self.left * self.sample) as usize, self.top as usize);
        let chroma_src = stride * self.slice as usize;
        let chroma_dst = cstride * h;
        if self.sample == 1 && left == 0 && top == 0 {
            // NV12, nothing cropped at the left or top: each plane in one copy (the last row's padding may be missing)
            let luma = stride * h;
            dst[..luma].copy_from_slice(&src[..luma]);
            let chroma = (stride * ch).min(src.len() - chroma_src);
            dst[chroma_dst..chroma_dst + chroma].copy_from_slice(&src[chroma_src..chroma_src + chroma]);
            return Some(used);
        }
        let row = |plane: usize, y: usize| plane + y * stride + left;
        let copy = |from: &[u8], to: &mut [u8]| {
            if self.sample == 1 {
                to[..w].copy_from_slice(&from[..w]);
            } else {
                for (t, s) in to[..w].iter_mut().zip(from.as_chunks::<2>().0) {
                    *t = s[1]; // the 10-bit sample's top 8 bits
                }
            }
        };
        for y in 0..h {
            let at = row(0, top + y);
            copy(&src[at..at + w * self.sample as usize], &mut dst[y * cstride..]);
        }
        for y in 0..ch {
            let at = row(chroma_src, top / 2 + y);
            copy(&src[at..at + w * self.sample as usize], &mut dst[chroma_dst + y * cstride..]);
        }
        Some(used)
    }

    /// [`OutLayout::place`] in `threads` strips of rows (decoder-place-threads, rt-spam3, 2026-12-13): each strip's luma
    /// and chroma rows copied on a thread of its own (the first on the caller's), so a 1080x1920 picture (3 MiB, read
    /// from MediaCodec's output buffer) is never one thread's copy on the frame path. Each row's `width` samples, as
    /// `place` copies them (its one-copy path also copies the rows' padding, which the picture does not use). One thread
    /// or fewer: `place`.
    pub fn place_split(&self, src: &[u8], dst: &mut [u8], threads: usize) -> Option<usize> {
        if threads <= 1 {
            return self.place(src, dst);
        }
        let cap = self.capture();
        let used = cap.bytes() as usize;
        if dst.len() < used || src.len() < self.source_bytes() {
            return None;
        }
        let (stride, cstride) = (self.stride as usize, cap.stride as usize);
        let (w, h, ch) = (self.width as usize, self.height as usize, self.height.div_ceil(2) as usize);
        let (left, top, sample) = ((self.left * self.sample) as usize, self.top as usize, self.sample as usize);
        let chroma_src = stride * self.slice as usize;
        let (luma, chroma) = dst[..used].split_at_mut(cstride * h);
        // rows `first..` of a plane (`plane`: its first source byte, `y0`: its first source row) into `to`
        let rows = |plane: usize, y0: usize, first: usize, to: &mut [u8]| {
            for (r, out) in to.chunks_mut(cstride).enumerate() {
                let at = plane + (y0 + first + r) * stride + left;
                let from = &src[at..at + w * sample];
                if sample == 1 {
                    out[..w].copy_from_slice(from);
                } else {
                    for (t, s) in out[..w].iter_mut().zip(from.as_chunks::<2>().0) {
                        *t = s[1]; // the 10-bit sample's top 8 bits
                    }
                }
            }
        };
        let (per_l, per_c) = (h.div_ceil(threads).max(1), ch.div_ceil(threads).max(1));
        let mut lumas: Vec<_> = luma.chunks_mut(per_l * cstride).map(Some).collect();
        let mut chromas: Vec<_> = chroma.chunks_mut(per_c * cstride).map(Some).collect();
        let strip = |k: usize, l: Option<&mut [u8]>, c: Option<&mut [u8]>| {
            if let Some(l) = l {
                rows(0, top, k * per_l, l);
            }
            if let Some(c) = c {
                rows(chroma_src, top / 2, k * per_c, c);
            }
        };
        let strip = &strip;
        std::thread::scope(|s| {
            for k in 1..threads {
                let (l, c) = (lumas.get_mut(k).and_then(Option::take), chromas.get_mut(k).and_then(Option::take));
                if l.is_some() || c.is_some() {
                    s.spawn(move || strip(k, l, c));
                }
            }
            strip(0, lumas.first_mut().and_then(Option::take), chromas.first_mut().and_then(Option::take));
        });
        Some(used)
    }
}

/// Finds the index of the next `00 00 01` Annex-B start code at or after `i` using a 3-byte skip whenever `data[i + 2]`
/// cannot participate in a start code starting at `i`, `i + 1`, or `i + 2`.
#[inline]
fn find_start_code(data: &[u8], mut i: usize) -> Option<usize> {
    let len = data.len();
    while i + 3 <= len {
        let b2 = data[i + 2];
        if b2 > 1 {
            i += 3;
        } else if b2 == 1 {
            if data[i] == 0 && data[i + 1] == 0 {
                return Some(i);
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    None
}

struct NalUnits<'a> {
    data: &'a [u8],
    next_start: Option<usize>,
}

impl<'a> Iterator for NalUnits<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        loop {
            let start = self.next_start?;
            if let Some(sc) = find_start_code(self.data, start) {
                self.next_start = Some(sc + 3);
                let mut end = sc;
                while end > start && self.data[end - 1] == 0 {
                    end -= 1; // a four-byte start code's zero, or trailing zeros
                }
                if start < end {
                    return Some(&self.data[start..end]);
                }
            } else {
                self.next_start = None;
                if start < self.data.len() {
                    return Some(&self.data[start..]);
                }
                return None;
            }
        }
    }
}

/// The NAL units of an Annex-B access unit, without their start codes (zero-allocation iterator).
fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    NalUnits { data, next_start: find_start_code(data, 0).map(|p| p + 3) }
}

/// AV1's leb128 at `data[at..]`: the value and its length.
pub fn leb128(data: &[u8], at: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for i in 0..8 {
        let b = *data.get(at + i)?;
        value |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// The stream headers a frame carries, as the stream has them (Annex-B with start codes for H.264 and HEVC; OBUs for
/// AV1): the parameter sets (H.264's SPS and PPS, HEVC's VPS, SPS and PPS) or AV1's sequence header. None when the
/// frame has none (and always for VP9, whose key frames carry their own). The decoder keeps the last ones and puts them
/// before the first frame after a drain: MediaCodec forgets them at the flush that ends the drain, and the guest sends
/// them before its first frame only.
pub fn stream_headers(codec: u32, data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    match codec {
        MEDIA_PIXFMT_H264 | MEDIA_PIXFMT_HEVC => {
            for nal in nal_units(data) {
                let header = codec == MEDIA_PIXFMT_H264 && matches!(nal[0] & 0x1f, 7 | 8)
                    || codec == MEDIA_PIXFMT_HEVC && matches!((nal[0] >> 1) & 0x3f, 32..=34);
                if header {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(nal);
                }
            }
        }
        MEDIA_PIXFMT_AV1 => {
            let mut at = 0;
            while at < data.len() {
                let header = data[at];
                let (kind, extension, sized) = ((header >> 3) & 0xf, header & 4 != 0, header & 2 != 0);
                if !sized {
                    break; // an OBU without its size runs to the end: no headers to find after it
                }
                let (size, length) = leb128(data, at + 1 + usize::from(extension))?;
                let end = (at + 1 + usize::from(extension) + length).checked_add(size as usize)?;
                if end > data.len() {
                    break;
                }
                if kind == 1 {
                    // OBU_SEQUENCE_HEADER; decoder-av1-seq: only the last one (a frame after the av1C's may carry its own, and the
                    // two may differ: Instagram's do), the one the decoder must see again after a drain
                    if crate::switches::decoder_av1_seq() {
                        out.clear();
                    }
                    out.extend_from_slice(&data[at..end]);
                }
                at = end;
            }
        }
        _ => {}
    }
    (!out.is_empty()).then_some(out)
}

/// AV1's leb128 of `value`, at most 8 bytes.
fn leb128_bytes(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let b = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// decoder-av1-sizes: the frame with every OBU given its size field (the low-overhead format), or None when every OBU
/// has one already (nothing copied). Only the last OBU can lack it (it runs to the end), as AV1 in ISOBMFF allows for a
/// sample's last OBU. A frame that does not parse is left as it is (None).
pub fn av1_sized(data: &[u8]) -> Option<Vec<u8>> {
    let mut at = 0;
    while at < data.len() {
        let header = data[at];
        let extension = usize::from(header & 4 != 0);
        if header & 2 == 0 {
            let payload = at + 1 + extension;
            if payload > data.len() {
                return None;
            }
            let mut out = Vec::with_capacity(data.len() + 8);
            out.extend_from_slice(&data[..at]);
            out.push(header | 2);
            out.extend_from_slice(&data[at + 1..payload]);
            leb128_bytes((data.len() - payload) as u64, &mut out);
            out.extend_from_slice(&data[payload..]);
            return Some(out);
        }
        let (size, length) = leb128(data, at + 1 + extension)?;
        at = (at + 1 + extension + length).checked_add(usize::try_from(size).ok()?)?;
    }
    None
}

/// decoder-av1-seq (2026-12-13): an AV1 frame that starts with more than one sequence header OBU (after any temporal
/// delimiters) keeps only the last, or None when it has at most one (nothing copied). The guest puts the av1C's
/// configOBUs (a sequence header) before the first frame of a session; a frame that carries its own then has two, and
/// when they differ (Instagram's: the av1C's is not the stream's) Qualcomm's AV1 decoder gives no picture at all.
/// The last one is the stream's own, the one its frames were coded against.
pub fn av1_one_sequence_header(data: &[u8]) -> Option<Vec<u8>> {
    let mut at = 0;
    let mut headers = Vec::new();
    while at < data.len() {
        let header = data[at];
        let (kind, extension) = ((header >> 3) & 0xf, usize::from(header & 4 != 0));
        if header & 2 == 0 || !matches!(kind, 1 | 2) {
            break; // the first OBU that is neither a sequence header nor a temporal delimiter (or has no size)
        }
        let (size, length) = leb128(data, at + 1 + extension)?;
        let end = (at + 1 + extension + length).checked_add(usize::try_from(size).ok()?)?;
        if end > data.len() {
            return None;
        }
        if kind == 1 {
            headers.push((at, end));
        }
        at = end;
    }
    if headers.len() < 2 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    let mut from = 0;
    for &(start, end) in &headers[..headers.len() - 1] {
        out.extend_from_slice(&data[from..start]);
        from = end;
    }
    out.extend_from_slice(&data[from..]);
    Some(out)
}

/// A lasting line's part, once a decoder session (2026-12-13): an AV1 frame's OBUs as fed by the guest (type, size or
/// "to the end" for one without its size field, at most 8) and its first 16 bytes, to compare with what an IVF feeds.
pub fn av1_describe(data: &[u8]) -> String {
    let mut obus = Vec::new();
    let mut at = 0;
    while at < data.len() && obus.len() < 8 {
        let header = data[at];
        let (kind, extension) = ((header >> 3) & 0xf, usize::from(header & 4 != 0));
        if header & 2 == 0 {
            obus.push(format!(
                "{kind} to the end ({} bytes, no size field)",
                data.len().saturating_sub(at + 1 + extension)
            ));
            break;
        }
        match leb128(data, at + 1 + extension) {
            Some((size, length)) => {
                obus.push(format!("{kind} size {size}"));
                at = at.saturating_add(1 + extension + length).saturating_add(size as usize);
            }
            None => {
                obus.push(format!("{kind} size unreadable"));
                break;
            }
        }
    }
    let head: Vec<String> = data.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("{} bytes, OBUs (type, size): {}; first bytes {}", data.len(), obus.join(", "), head.join(" "))
}

/// decoder-dump: an IVF file's 32-byte header (the codec's fourcc, the size; the frame count left 0, which readers ignore).
pub fn ivf_header(codec: u32, width: u32, height: u32) -> [u8; 32] {
    let mut h = [0u8; 32];
    h[..4].copy_from_slice(b"DKIF");
    h[6] = 32;
    h[8..12].copy_from_slice(if codec == MEDIA_PIXFMT_VP9 { b"VP90" } else { b"AV01" });
    h[12..14].copy_from_slice(&(width.min(0xffff) as u16).to_le_bytes());
    h[14..16].copy_from_slice(&(height.min(0xffff) as u16).to_le_bytes());
    h[16..20].copy_from_slice(&30u32.to_le_bytes());
    h[20..24].copy_from_slice(&1u32.to_le_bytes());
    h
}

/// decoder-dump: one session's frames as the guest fed them, saved as an IVF file ([`crate::switches::decoder_dump`]).
pub struct Dump {
    file: std::fs::File,
    frames: u32,
    pub path: String,
}

static DUMP_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

impl Dump {
    /// A new file for a VP9 or AV1 session (None: another codec, the helper's files used up, or the file not made).
    pub fn open(codec: u32, width: u32, height: u32) -> Option<Dump> {
        if codec != MEDIA_PIXFMT_AV1 && codec != MEDIA_PIXFMT_VP9 {
            return None;
        }
        let n = DUMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n >= crate::switches::DUMP_FILES {
            return None;
        }
        let dir = crate::switches::DUMP_DIR;
        std::fs::create_dir_all(dir).ok()?;
        let kind = if codec == MEDIA_PIXFMT_VP9 { "vp9" } else { "av1" };
        let path = format!("{dir}/{kind}-{width}x{height}-{}-{n}.ivf", std::process::id());
        let mut file = std::fs::File::create(&path).ok()?;
        std::io::Write::write_all(&mut file, &ivf_header(codec, width, height)).ok()?;
        Some(Dump { file, frames: 0, path })
    }

    /// A frame (its pts kept); false once the session has [`crate::switches::DUMP_FRAMES`] or a write failed.
    pub fn frame(&mut self, data: &[u8], pts: i64) -> bool {
        if self.frames >= crate::switches::DUMP_FRAMES {
            return false;
        }
        self.frames += 1;
        let mut h = [0u8; 12];
        h[..4].copy_from_slice(&(data.len() as u32).to_le_bytes());
        h[4..].copy_from_slice(&pts.to_le_bytes());
        std::io::Write::write_all(&mut self.file, &h).is_ok() && std::io::Write::write_all(&mut self.file, data).is_ok()
    }
}

/// AV1's temporal delimiter OBU (obu_type 2, obu_has_size_field 1, obu_size 0): what starts a temporal unit in the
/// low-overhead format. AV1 in MP4 (and so VideoToolbox's samples) leaves it out; decoder-av1-td puts it back.
pub const AV1_TD: [u8; 2] = [0x12, 0x00];

/// Whether an AV1 frame starts with a temporal delimiter OBU (obu_type 2).
pub fn starts_with_td(data: &[u8]) -> bool {
    data.first().is_some_and(|b| (b >> 3) & 0xf == 2)
}

/// The line a decoder session says at its first AV1 frame without a temporal delimiter (rt-av1; once a session).
pub fn td_line(what: &str, added: bool) -> String {
    if added {
        format!(
            "decoder: {what}: its frames have no temporal delimiter (AV1 from MP4): one is put before each \
             (decoder-av1-td=1)"
        )
    } else {
        format!(
            "decoder: {what}: its frames have no temporal delimiter (AV1 from MP4) and none is put before them \
             (decoder-av1-td=0; Qualcomm's AV1 decoder takes them: its refusals were two sequence headers, decoder-av1-seq)"
        )
    }
}

/// MediaCodec's flags of an input or output buffer that the decoder uses.
pub const DEC_FLAG_END_OF_STREAM: u32 = 4;

/// A codec's buffers, as [`Core`] uses them: MediaCodec's (by index), or the stand-in's.
pub trait DecCodec {
    fn input_buffer(&mut self, index: usize) -> Option<&mut [u8]>;
    /// Whether the codec took it.
    fn queue_input(&mut self, index: usize, size: usize, pts: i64, flags: u32) -> bool;
    fn output_buffer(&mut self, index: usize) -> Option<&[u8]>;
    fn release_output(&mut self, index: usize);
}

/// An output buffer's description: where its picture is, its pts, its flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutInfo {
    pub offset: usize,
    pub size: usize,
    pub pts: i64,
    pub flags: u32,
}

/// Frames kept for the decode time (their pts and when they were fed), at most this many.
const TIMED: usize = 64;

/// A duration in whole microseconds (at least 1, at most u32::MAX).
fn micros(d: std::time::Duration) -> u32 {
    u32::try_from(d.as_micros()).unwrap_or(u32::MAX).max(1)
}

/// The decoding logic every backend shares (`dec_core`).
pub struct Core {
    codec: u32,
    pool: PoolMem,
    sink: DecodeSink,
    /// the codec's input buffers free to fill, and the frames waiting for one (data, pts, flags)
    free_inputs: VecDeque<usize>,
    pending: VecDeque<(Vec<u8>, i64, u32)>,
    /// pictures decoded and waiting for a CAPTURE buffer, and the CAPTURE buffers free (index, offset, size)
    /// pictures out of the codec waiting for a CAPTURE buffer, and when each came out (rt-spam3: the wait's time)
    ready: VecDeque<(usize, OutInfo, Instant)>,
    captures: VecDeque<(u32, u64, u64)>,
    /// true when a 0-byte EOS output buffer arrived while decoded pictures were still waiting in `ready` for CAPTURE
    /// buffers: `DecEvent::Eos` is emitted only once `ready` drains completely.
    eos_pending: bool,
    layout: Option<OutLayout>,
    told: Option<CapLayout>,
    fed: VecDeque<(i64, Instant)>,
    headers: Vec<u8>,
    resend: bool,
    /// frames fed that the codec could not take (too large for its input buffer) or came out without a picture
    pub lost: u64,
    /// output buffers of no bytes without the end of stream (released: no picture; rt-dec2's count)
    pub empty: u64,
    /// frames fed and pictures out of the codec since the last drain's end (or the start), for the drain's verdict
    fed_since: u64,
    out_since: u64,
    /// the last drain's end not yet taken ([`Core::take_drain`]): the frames fed before it and the pictures out
    drained: Option<(u64, u64)>,
    /// AV1 frames fed with no temporal delimiter at their start, and those given one (decoder-av1-td; rt-av1)
    pub td_missing: u64,
    pub td_added: u64,
    /// AV1 frames given a size field for their last OBU (decoder-av1-sizes), and the first frame's description, once
    /// (taken by the backend for its line: [`av1_describe`])
    pub sizes_added: u64,
    /// AV1 frames that had more than one sequence header, all but the last dropped (decoder-av1-seq)
    pub seq_dropped: u64,
    pub first_av1: Option<String>,
    av1_seen: bool,
    /// decoder-dump: this session's file, while it takes frames
    pub dump: Option<Dump>,
}

impl Core {
    pub fn new(codec: u32, pool: PoolMem, sink: DecodeSink) -> Core {
        Core {
            codec,
            pool,
            sink,
            free_inputs: VecDeque::new(),
            pending: VecDeque::new(),
            ready: VecDeque::new(),
            captures: VecDeque::new(),
            eos_pending: false,
            layout: None,
            told: None,
            fed: VecDeque::with_capacity(TIMED),
            headers: Vec::new(),
            resend: false,
            lost: 0,
            empty: 0,
            fed_since: 0,
            out_since: 0,
            drained: None,
            td_missing: 0,
            td_added: 0,
            sizes_added: 0,
            seq_dropped: 0,
            first_av1: None,
            av1_seen: false,
            dump: None,
        }
    }

    /// A frame fed: copied straight into a free codec input buffer when none are queued, else held until one frees.
    /// Its headers are kept; after a drain the kept ones go before it.
    pub fn feed(&mut self, c: &mut dyn DecCodec, data: &[u8], pts: i64) {
        if let Some(d) = self.dump.as_mut() {
            if !d.frame(data, pts) {
                self.dump = None;
            }
        }
        let sized = if self.codec == MEDIA_PIXFMT_AV1 {
            if !self.av1_seen {
                self.av1_seen = true;
                self.first_av1 = Some(av1_describe(data));
            }
            if crate::switches::decoder_av1_sizes() {
                av1_sized(data)
            } else {
                None
            }
        } else {
            None
        };
        if sized.is_some() {
            self.sizes_added += 1;
        }
        let data = sized.as_deref().unwrap_or(data);
        // decoder-av1-seq: one sequence header, the stream's own (the av1C's put first by the guest dropped)
        let one = if self.codec == MEDIA_PIXFMT_AV1 && crate::switches::decoder_av1_seq() {
            av1_one_sequence_header(data)
        } else {
            None
        };
        if one.is_some() {
            self.seq_dropped += 1;
        }
        let data = one.as_deref().unwrap_or(data);
        let prepend_headers = match stream_headers(self.codec, data) {
            Some(h) => {
                self.headers = h;
                false
            }
            None => self.resend && !self.headers.is_empty(),
        };
        self.resend = false;
        // decoder-av1-td: a temporal delimiter first, before the headers put in front (an MP4 sample has none)
        let td: &[u8] = if self.codec == MEDIA_PIXFMT_AV1 && !starts_with_td(data) {
            self.td_missing += 1;
            if crate::switches::decoder_av1_td() {
                self.td_added += 1;
                &AV1_TD
            } else {
                &[]
            }
        } else {
            &[]
        };
        self.fed_since += 1;
        if self.fed.len() >= TIMED {
            self.fed.pop_front();
        }
        self.fed.push_back((pts, Instant::now()));
        if self.pending.is_empty() {
            if let Some(index) = self.free_inputs.pop_front() {
                let hdr_len = td.len() + if prepend_headers { self.headers.len() } else { 0 };
                let total = hdr_len + data.len();
                let size = match c.input_buffer(index) {
                    Some(buf) if buf.len() >= total => {
                        buf[..td.len()].copy_from_slice(td);
                        if prepend_headers {
                            buf[td.len()..hdr_len].copy_from_slice(&self.headers);
                        }
                        buf[hdr_len..total].copy_from_slice(data);
                        total
                    }
                    _ => {
                        self.lost += 1; // larger than the codec's input buffer (max-input-size): never decoded
                        0
                    }
                };
                if !c.queue_input(index, size, pts, 0) {
                    self.lost += 1;
                }
                return;
            }
        }
        let mut frame =
            Vec::with_capacity(td.len() + data.len() + if prepend_headers { self.headers.len() } else { 0 });
        frame.extend_from_slice(td);
        if prepend_headers {
            frame.extend_from_slice(&self.headers);
        }
        frame.extend_from_slice(data);
        self.pending.push_back((frame, pts, 0));
        self.pump_inputs(c);
    }

    /// The end of the stream is queued after the frames fed: every picture comes out, then the end's buffer.
    pub fn drain(&mut self, c: &mut dyn DecCodec) {
        self.pending.push_back((Vec::new(), 0, DEC_FLAG_END_OF_STREAM));
        self.pump_inputs(c);
    }

    /// MediaCodec was flushed (after a drain): its buffers' indices are gone; the next frame gets the headers again.
    pub fn flushed(&mut self) {
        self.free_inputs.clear();
        self.ready.clear();
        self.eos_pending = false;
        self.resend = !self.headers.is_empty();
        (self.fed_since, self.out_since) = (0, 0);
    }

    pub fn input_available(&mut self, c: &mut dyn DecCodec, index: usize) {
        self.free_inputs.push_back(index);
        self.pump_inputs(c);
    }

    fn pump_inputs(&mut self, c: &mut dyn DecCodec) {
        while !self.free_inputs.is_empty() && !self.pending.is_empty() {
            let (index, (data, pts, flags)) =
                (self.free_inputs.pop_front().unwrap(), self.pending.pop_front().unwrap());
            let size = match c.input_buffer(index) {
                Some(buf) if buf.len() >= data.len() => {
                    buf[..data.len()].copy_from_slice(&data);
                    data.len()
                }
                _ => {
                    self.lost += 1; // larger than the codec's input buffer (max-input-size): never decoded
                    0
                }
            };
            if !c.queue_input(index, size, pts, flags) {
                self.lost += 1;
            }
        }
    }

    /// The codec's output format changed: the device is told when the guest's layout changes.
    pub fn format_changed(&mut self, layout: Option<OutLayout>) {
        self.layout = layout;
        if let Some(cap) = layout.map(|l| l.capture()).filter(|c| self.told != Some(*c)) {
            self.told = Some(cap);
            (self.sink)(DecEvent::Format(cap));
        }
    }

    pub fn output_available(&mut self, c: &mut dyn DecCodec, index: usize, info: OutInfo) {
        if info.size == 0 {
            c.release_output(index);
            if info.flags & DEC_FLAG_END_OF_STREAM != 0 {
                self.drain_ended();
                if self.ready.is_empty() {
                    (self.sink)(DecEvent::Eos);
                } else {
                    // Hardware decoders (e.g. c2.qti.*.decoder) emit a separate 0-byte EOS output buffer after the
                    // last picture; hold EOS until every earlier picture in `ready` has been placed in a CAPTURE buffer.
                    self.eos_pending = true;
                }
            }
            self.empty += u64::from(info.flags & DEC_FLAG_END_OF_STREAM == 0);
            return;
        }
        self.ready.push_back((index, info, Instant::now()));
        self.out_since += 1;
        if info.flags & DEC_FLAG_END_OF_STREAM != 0 {
            self.drain_ended();
        }
        self.pump_outputs(c);
    }

    /// The end of stream came out of the codec: the drain's frames fed and pictures out, for [`Core::take_drain`].
    fn drain_ended(&mut self) {
        self.drained = Some((self.fed_since, self.out_since));
        (self.fed_since, self.out_since) = (0, 0);
    }

    /// The last drain's end, once (rt-dec2): the frames fed before it and the pictures the codec gave for them. A drain
    /// with frames fed and no picture is a component that lost them (decoder-fallback).
    pub fn take_drain(&mut self) -> Option<(u64, u64)> {
        self.drained.take()
    }

    /// A CAPTURE buffer of the guest's is free to fill.
    pub fn capture(&mut self, c: &mut dyn DecCodec, index: u32, offset: u64, size: u64) {
        self.captures.retain(|(i, _, _)| *i != index);
        self.captures.push_back((index, offset, size));
        self.pump_outputs(c);
    }

    pub fn reset_capture(&mut self) {
        self.captures.clear();
    }

    fn decode_us(&mut self, pts: i64) -> u32 {
        match self.fed.iter().position(|(p, _)| *p == pts) {
            Some(i) => {
                let (_, at) = self.fed.remove(i).unwrap();
                u32::try_from(at.elapsed().as_micros()).unwrap_or(u32::MAX).max(1)
            }
            None => 0,
        }
    }

    fn pump_outputs(&mut self, c: &mut dyn DecCodec) {
        while !self.ready.is_empty() && !self.captures.is_empty() {
            let ((index, info, out_at), (capture, offset, size)) =
                (self.ready.pop_front().unwrap(), self.captures.pop_front().unwrap());
            let wait_us = micros(out_at.elapsed());
            let threads = crate::switches::decoder_place_threads() as usize;
            let placing = Instant::now();
            // SAFETY: a CAPTURE buffer the guest queued: nobody touches it until the DQBUF this frame becomes.
            let dst = unsafe { self.pool.slice(offset, size) };
            let placed = match (self.layout, c.output_buffer(index), dst) {
                (Some(layout), Some(out), Some(dst)) => {
                    out.get(info.offset..info.offset + info.size).and_then(|src| layout.place_split(src, dst, threads))
                }
                _ => None,
            };
            let place_us = micros(placing.elapsed());
            c.release_output(index);
            let decode_us = self.decode_us(info.pts);
            let (bytes, error) = match placed {
                Some(n) => (n as u32, false),
                None => {
                    self.lost += 1;
                    (0, true)
                }
            };
            (self.sink)(DecEvent::Frame { index: capture, bytes, pts: info.pts, error, decode_us, wait_us, place_us });
            if info.flags & DEC_FLAG_END_OF_STREAM != 0 {
                self.eos_pending = false;
                (self.sink)(DecEvent::Eos);
            }
        }
        if self.eos_pending && self.ready.is_empty() {
            self.eos_pending = false;
            (self.sink)(DecEvent::Eos);
        }
    }
}

/// The stand-in decoder's codec: no decoding. Every frame comes out as a picture whose luma is the frame's bytes summed
/// (mod 256) and whose chroma is 128, one frame late (the previous frame's comes out when a new one is fed; a drain
/// brings out the last), so the device's and the guest's paths (SOURCE_CHANGE, CAPTURE, a drain) run as with a real
/// decoder. Its pictures are `width` x `height` at a stride of the width rounded up to 64, in a buffer 16 rows taller.
pub struct StubCodec {
    width: u32,
    height: u32,
    inputs: Vec<Vec<u8>>,
    queued: VecDeque<(usize, usize, i64, u32)>,
    held: Option<(i64, u8)>,
    /// pictures (pts, luma, flags) and the end (None) decoded while every output buffer was taken: they come out
    /// in order as buffers are released, as MediaCodec holds them (it never drops one)
    waiting: VecDeque<Option<(i64, u8, u32)>>,
    outputs: Vec<Option<Vec<u8>>>,
    /// output buffers ready, for the caller to hand to the core (index, info)
    pub out: VecDeque<(usize, OutInfo)>,
}

const STUB_BUFFERS: usize = 4;

impl StubCodec {
    pub fn new(width: u32, height: u32) -> StubCodec {
        StubCodec {
            width,
            height,
            inputs: vec![vec![0; 2 << 20]; STUB_BUFFERS],
            queued: VecDeque::new(),
            held: None,
            waiting: VecDeque::new(),
            outputs: vec![None; STUB_BUFFERS],
            out: VecDeque::new(),
        }
    }

    pub fn layout(&self) -> OutLayout {
        let stride = self.width.div_ceil(64) * 64;
        OutLayout {
            width: self.width,
            height: self.height,
            left: 0,
            top: 0,
            stride,
            slice: self.height + 16,
            sample: 1,
        }
    }

    /// The input buffers free at the start.
    pub fn first_inputs(&self) -> std::ops::Range<usize> {
        0..STUB_BUFFERS
    }

    /// A picture (or the end, None) comes out after those that wait for an output buffer.
    fn picture(&mut self, p: Option<(i64, u8, u32)>) {
        self.waiting.push_back(p);
        self.place_waiting();
    }

    /// The waiting pictures into the free output buffers, in order; the end needs no buffer. Before this, a picture
    /// with every buffer taken was dropped: with the end on it (the last frame of a drain), no end came out, and
    /// `encctl decode` on a host failed 1 run in 3 ("nothing from the decoder for 5 s: 4 of 5 frames out", v0.1.21's
    /// first release run): the guest had not queued its capture buffers yet when the drain came.
    fn place_waiting(&mut self) {
        while let Some(&front) = self.waiting.front() {
            let Some((pts, luma, flags)) = front else {
                self.waiting.pop_front();
                self.out.push_back((usize::MAX, OutInfo { flags: DEC_FLAG_END_OF_STREAM, ..OutInfo::default() }));
                continue;
            };
            let Some(slot) = self.outputs.iter().position(Option::is_none) else { return };
            self.waiting.pop_front();
            let l = self.layout();
            let mut buf = vec![128u8; l.source_bytes()];
            buf[..(l.stride * l.slice) as usize].fill(luma);
            let size = buf.len();
            self.outputs[slot] = Some(buf);
            self.out.push_back((slot, OutInfo { offset: 0, size, pts, flags }));
        }
    }

    /// The queued inputs decoded: their pictures (one frame late) and input buffers back. The freed input indices.
    pub fn run(&mut self) -> Vec<usize> {
        self.place_waiting();
        let mut freed = Vec::new();
        while let Some((index, size, pts, flags)) = self.queued.pop_front() {
            freed.push(index);
            if flags & DEC_FLAG_END_OF_STREAM != 0 {
                let last = self.held.take().map(|(p, luma)| (p, luma, DEC_FLAG_END_OF_STREAM));
                self.picture(last);
                continue;
            }
            let luma = self.inputs[index][..size].iter().fold(0u8, |a, b| a.wrapping_add(*b));
            if let Some((p, l)) = self.held.replace((pts, luma)) {
                self.picture(Some((p, l, 0)));
            }
        }
        freed
    }
}

impl DecCodec for StubCodec {
    fn input_buffer(&mut self, index: usize) -> Option<&mut [u8]> {
        self.inputs.get_mut(index).map(Vec::as_mut_slice)
    }

    fn queue_input(&mut self, index: usize, size: usize, pts: i64, flags: u32) -> bool {
        self.queued.push_back((index, size, pts, flags));
        true
    }

    fn output_buffer(&mut self, index: usize) -> Option<&[u8]> {
        self.outputs.get(index).and_then(Option::as_deref)
    }

    fn release_output(&mut self, index: usize) {
        if let Some(o) = self.outputs.get_mut(index) {
            *o = None;
        }
    }
}

/// A stand-in decoder session: [`Core`] over a [`StubCodec`], run at each call.
pub struct StubDecoder {
    core: Core,
    codec: StubCodec,
}

impl StubDecoder {
    pub fn new(codec: u32, width: u32, height: u32, pool: PoolMem, sink: DecodeSink) -> StubDecoder {
        let mut d = StubDecoder { core: Core::new(codec, pool, sink), codec: StubCodec::new(width, height) };
        let layout = d.codec.layout();
        for i in d.codec.first_inputs() {
            d.core.input_available(&mut d.codec, i);
        }
        d.core.format_changed(Some(layout)); // a real codec says it before its first picture
        d
    }

    fn run(&mut self) {
        loop {
            let freed = self.codec.run();
            let outs: Vec<(usize, OutInfo)> = self.codec.out.drain(..).collect();
            if freed.is_empty() && outs.is_empty() {
                break;
            }
            for (index, info) in outs {
                if index == usize::MAX {
                    (self.core.sink)(DecEvent::Eos);
                } else {
                    self.core.output_available(&mut self.codec, index, info);
                }
            }
            for i in freed {
                self.core.input_available(&mut self.codec, i);
            }
        }
    }
}

impl Decoder for StubDecoder {
    fn feed(&mut self, data: &[u8], pts: i64) -> Result<(), i32> {
        self.core.feed(&mut self.codec, data, pts);
        self.run();
        Ok(())
    }

    fn capture(&mut self, index: u32, offset: u64, size: u64) {
        self.core.capture(&mut self.codec, index, offset, size);
        self.run();
    }

    fn reset_capture(&mut self) {
        self.core.reset_capture();
    }

    fn drain(&mut self) -> Result<(), i32> {
        self.core.drain(&mut self.codec);
        self.run();
        Ok(())
    }

    fn restart(&mut self) -> Result<(), i32> {
        // a real codec is flushed here: its buffers and the held picture are gone
        self.codec.held = None;
        self.codec.waiting.clear();
        self.codec.out.clear();
        self.codec.outputs.iter_mut().for_each(|o| *o = None);
        self.core.flushed();
        for i in self.codec.first_inputs() {
            self.core.input_available(&mut self.codec, i);
        }
        Ok(())
    }
}

/// The stand-in decoder backend ("stand-in"): xnuhost's own on a PC boot (no MediaCodec), and the helper's on a host.
pub struct StubDecodeBackend {
    pool: PoolMem,
}

impl StubDecodeBackend {
    pub fn new(pool: PoolMem) -> StubDecodeBackend {
        StubDecodeBackend { pool }
    }
}

impl DecodeBackend for StubDecodeBackend {
    fn name(&self) -> &'static str {
        "stand-in"
    }

    fn open_decoder(&self, codec: u32, width: u32, height: u32, sink: DecodeSink) -> Option<Box<dyn Decoder>> {
        if decoder_index(codec).is_none()
            || width == 0
            || height == 0
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
        {
            return None;
        }
        Some(Box::new(StubDecoder::new(codec, width, height, self.pool, sink)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn layout(w: u32, h: u32, stride: u32, slice: u32) -> OutLayout {
        OutLayout { width: w, height: h, left: 0, top: 0, stride, slice, sample: 1 }
    }

    #[test]
    fn a_picture_is_placed_at_the_codecs_stride_plane_by_plane() {
        // 4x4 at stride 8, slice 6: luma rows 0..4 of 8 bytes, chroma at 8*6
        let l = layout(4, 4, 8, 6);
        let mut src = vec![0u8; 8 * 6 + 8 * 2];
        for (i, b) in src.iter_mut().enumerate() {
            *b = i as u8;
        }
        let mut dst = vec![0xeeu8; 8 * 6];
        assert_eq!(l.place(&src, &mut dst), Some(8 * 6));
        assert_eq!(&dst[..32], &src[..32]);
        assert_eq!(&dst[32..48], &src[48..64]);
        // too small either way
        assert_eq!(l.place(&src[..59], &mut dst), None);
        assert_eq!(l.place(&src, &mut dst[..47]), None);
        // the last chroma row may stop at the picture's width
        assert_eq!(l.place(&src[..8 * 6 + 8 + 4], &mut dst), Some(48));
    }

    #[test]
    fn a_cropped_or_ten_bit_picture_is_placed_row_by_row() {
        // crop (2, 2)-(5, 3): a 4x2 part of an 8x4 picture at stride 8, slice 4
        let l = OutLayout::from_format(8, 4, Some(8), Some(4), Some(21), Some((2, 2, 5, 3))).unwrap();
        assert_eq!((l.width, l.height, l.left, l.top), (4, 2, 2, 2));
        let src: Vec<u8> = (0..48).collect();
        let mut dst = vec![0u8; 8 * 3];
        assert_eq!(l.place(&src, &mut dst), Some(24));
        assert_eq!(&dst[..4], &[18, 19, 20, 21]); // row 2 from x 2
        assert_eq!(&dst[8..12], &[26, 27, 28, 29]);
        assert_eq!(&dst[16..20], &[42, 43, 44, 45]); // chroma row 1 (top / 2) from x 2
                                                     // P010: the high bytes, at the width rounded to 64
        let p =
            OutLayout::from_format(2, 2, Some(4), Some(2), Some(crate::backend_ndk::COLOR_FORMAT_P010), None).unwrap();
        assert_eq!((p.sample, p.capture().stride), (2, 64));
        let src = [0x40, 1, 0x40, 2, 0x40, 3, 0x40, 4, 0x40, 5, 0x40, 6];
        let mut dst = vec![0u8; 64 * 3];
        assert_eq!(p.place(&src[..12], &mut dst), Some(192));
        assert_eq!((&dst[..2], &dst[64..66], &dst[128..130]), (&[1u8, 2][..], &[3u8, 4][..], &[5u8, 6][..]));
        // no size, an odd crop, a stride too small: what MediaCodec says is taken where it holds
        assert!(OutLayout::from_format(0, 4, None, None, None, None).is_none());
        assert!(OutLayout::from_format(8, 4, None, None, None, Some((0, 0, 8, 3))).is_none());
        assert_eq!(OutLayout::from_format(8, 4, Some(4), Some(2), None, None).unwrap().stride, 8);
    }

    /// decoder-place-threads (rt-spam3): a picture placed in strips on several threads has every row's picture bytes
    /// as `place` gives them, for the one-copy layout, a cropped one and a 10-bit one, at 2..8 threads and at more
    /// threads than rows; too small either way is None as with `place`.
    #[test]
    fn a_picture_placed_in_strips_is_the_same_picture() {
        let layouts = [
            layout(1080, 1920, 1088, 1920),
            OutLayout::from_format(64, 36, Some(96), Some(40), Some(21), Some((6, 4, 59, 33))).unwrap(),
            OutLayout::from_format(70, 18, Some(160), Some(20), Some(crate::backend_ndk::COLOR_FORMAT_P010), None)
                .unwrap(),
            layout(4, 4, 8, 6),
        ];
        for l in layouts {
            let mut src = vec![0u8; l.source_bytes()];
            for (i, b) in src.iter_mut().enumerate() {
                *b = (i * 7 + i / 251) as u8;
            }
            let cap = l.capture();
            let used = cap.bytes() as usize;
            let mut one = vec![0u8; used];
            assert_eq!(l.place(&src, &mut one), Some(used));
            let rows = (l.height + l.height.div_ceil(2)) as usize;
            for threads in [2, 3, 4, 8, 64] {
                let mut many = vec![0u8; used];
                assert_eq!(l.place_split(&src, &mut many, threads), Some(used));
                for r in 0..rows {
                    let at = r * cap.stride as usize;
                    let w = l.width as usize;
                    assert_eq!(many[at..at + w], one[at..at + w], "{l:?} at {threads} threads, row {r}");
                }
            }
            assert_eq!(l.place_split(&src[..src.len() - 1], &mut one, 4), None);
            assert_eq!(l.place_split(&src, &mut one[..used - 1], 4), None);
        }
    }

    #[test]
    fn the_headers_of_each_codec_are_found() {
        let h264 = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9, 9, 0];
        assert_eq!(stream_headers(MEDIA_PIXFMT_H264, &h264).unwrap(), [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3]);
        assert_eq!(stream_headers(MEDIA_PIXFMT_H264, &[0, 0, 1, 0x41, 7]), None);
        // HEVC: VPS 32, SPS 33, PPS 34 (type in bits 1-6), then an IDR slice (19)
        let hevc = [0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1, 0, 0, 1, 0x26, 1, 5];
        assert_eq!(stream_headers(MEDIA_PIXFMT_HEVC, &hevc).unwrap().len(), 3 * 6);
        // AV1: a temporal delimiter (2), a sequence header (1) of 3 bytes, a frame (6) of 2
        let av1 = [0x12, 0, 0x0a, 3, 7, 8, 9, 0x32, 2, 1, 1];
        assert_eq!(stream_headers(MEDIA_PIXFMT_AV1, &av1).unwrap(), [0x0a, 3, 7, 8, 9]);
        assert_eq!(stream_headers(MEDIA_PIXFMT_AV1, &[0x32, 2, 1, 1]), None);
        assert_eq!(stream_headers(MEDIA_PIXFMT_VP9, &h264), None);
    }

    fn pool(bytes: &mut [u8]) -> PoolMem {
        // SAFETY: the test's buffer outlives the decoder.
        unsafe { PoolMem::new(bytes.as_mut_ptr(), bytes.len() as u64) }.unwrap()
    }

    fn sink() -> (DecodeSink, Arc<Mutex<Vec<DecEvent>>>) {
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = Arc::clone(&got);
        (Arc::new(move |e| g.lock().unwrap().push(e)), got)
    }

    #[test]
    fn the_stand_in_decodes_one_frame_late_drains_and_sends_its_headers_again_after_a_restart() {
        let mut mem = vec![0u8; 1 << 20];
        let (s, got) = sink();
        let mut d = StubDecodeBackend::new(pool(&mut mem)).open_decoder(MEDIA_PIXFMT_H264, 64, 32, s).unwrap();
        let cap = CapLayout { width: 64, height: 32, stride: 64 };
        assert_eq!(got.lock().unwrap()[..], [DecEvent::Format(cap)]);
        d.capture(0, 0, cap.bytes());
        d.capture(1, 65536, cap.bytes());
        d.feed(&[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3], 10).unwrap();
        d.feed(&[0, 0, 0, 1, 0x41, 4], 11).unwrap();
        {
            let g = got.lock().unwrap();
            assert_eq!(g.len(), 2); // frame 10 out once 11 came
            assert!(matches!(g[1], DecEvent::Frame { index: 0, pts: 10, error: false, .. }));
        }
        let first = [0u8, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3];
        assert_eq!(mem[0], first.iter().fold(0u8, |a, b| a.wrapping_add(*b))); // the luma: the frame's bytes summed
        assert_eq!(mem[64 * 32], 128);
        d.drain().unwrap();
        {
            let g = got.lock().unwrap();
            assert!(matches!(g[2], DecEvent::Frame { index: 1, pts: 11, .. }));
            assert_eq!(g[3], DecEvent::Eos);
        }
        // after the restart the kept headers go before the next frame (summed into its luma)
        d.restart().unwrap();
        d.capture(0, 0, cap.bytes());
        d.feed(&[0, 0, 0, 1, 0x41, 5], 12).unwrap();
        d.drain().unwrap();
        let g = got.lock().unwrap();
        assert!(matches!(g[4], DecEvent::Frame { index: 0, pts: 12, .. }), "{g:?}");
        let headers: u8 = [0u8, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2].iter().fold(0, |a, b| a.wrapping_add(*b));
        assert_eq!(mem[0], headers.wrapping_add(0x41 + 5 + 1));
        assert_eq!(g[5], DecEvent::Eos);
    }

    #[test]
    fn a_picture_waits_for_a_capture_buffer_and_a_frame_for_an_input_buffer() {
        let mut mem = vec![0u8; 1 << 20];
        let (s, got) = sink();
        let mut c = StubCodec::new(64, 32);
        let mut core = Core::new(MEDIA_PIXFMT_VP9, pool(&mut mem), s);
        core.format_changed(Some(c.layout()));
        core.feed(&mut c, &[1, 2, 3], 1); // no input buffer yet: waits
        assert!(c.queued.is_empty());
        core.input_available(&mut c, 0);
        assert_eq!(c.queued.len(), 1);
        core.feed(&mut c, &[4], 2);
        c.run();
        core.input_available(&mut c, 0);
        c.run();
        let (index, info) = c.out.pop_front().unwrap();
        core.output_available(&mut c, index, info); // no CAPTURE buffer: it waits
        assert_eq!(got.lock().unwrap().len(), 1);
        let cap = c.layout().capture();
        core.capture(&mut c, 3, 4096, cap.bytes());
        let g = got.lock().unwrap();
        assert!(matches!(g[1], DecEvent::Frame { index: 3, pts: 1, error: false, decode_us: 1.., .. }), "{g:?}");
        assert_eq!(mem[4096], 6);
        assert!(c.outputs.iter().all(Option::is_none)); // released
    }

    #[test]
    fn the_stand_in_keeps_a_picture_while_every_output_buffer_is_taken() {
        // v0.1.21's first release run: the last picture of a drain came while the guest had no capture buffer yet,
        // every output buffer was taken, and the picture with the end on it was dropped: no end came out.
        let mut c = StubCodec::new(64, 32);
        let frames = STUB_BUFFERS + 2;
        for i in 0..frames {
            c.queue_input(i % STUB_BUFFERS, 1, i as i64, 0);
            c.run();
        }
        c.queue_input(0, 0, 0, DEC_FLAG_END_OF_STREAM);
        c.run();
        // STUB_BUFFERS pictures out, none released: the rest (the last with the end on it) wait
        assert_eq!(c.out.len(), STUB_BUFFERS);
        assert_eq!(c.waiting.len(), frames - STUB_BUFFERS);
        let mut seen = Vec::new();
        while let Some((index, info)) = c.out.pop_front() {
            seen.push((info.pts, info.flags));
            c.release_output(index);
            c.run();
        }
        let want: Vec<(i64, u32)> =
            (0..frames as i64).map(|p| (p, if p == frames as i64 - 1 { DEC_FLAG_END_OF_STREAM } else { 0 })).collect();
        assert_eq!(seen, want);
        assert!(c.waiting.is_empty());
        // with nothing held, the end comes out after the waiting pictures, without a buffer
        let mut c = StubCodec::new(64, 32);
        c.outputs.iter_mut().for_each(|o| *o = Some(Vec::new()));
        c.queue_input(0, 1, 7, 0);
        c.run();
        c.queue_input(1, 1, 8, 0);
        c.run(); // picture 7 waits
        c.held = None; // as if picture 8 had come out with the end already
        c.queue_input(2, 0, 0, DEC_FLAG_END_OF_STREAM);
        c.run();
        assert!(c.out.is_empty() && c.waiting.len() == 2);
        c.release_output(0);
        c.run();
        let got: Vec<usize> = c.out.iter().map(|(i, _)| *i).collect();
        assert_eq!(got, vec![0, usize::MAX]);
    }

    /// A codec that takes every frame and gives no picture (dec1's c2.qti.av1.decoder.low_latency, as the host saw it).
    struct Mute(Vec<u8>);

    impl DecCodec for Mute {
        fn input_buffer(&mut self, _index: usize) -> Option<&mut [u8]> {
            Some(&mut self.0)
        }
        fn queue_input(&mut self, _index: usize, _size: usize, _pts: i64, _flags: u32) -> bool {
            true
        }
        fn output_buffer(&mut self, _index: usize) -> Option<&[u8]> {
            None
        }
        fn release_output(&mut self, _index: usize) {}
    }

    /// rt-dec2: a drain's verdict (frames fed, pictures out) is taken once at its end; outputs of no bytes are counted;
    /// a restart starts the count again.
    #[test]
    fn a_drain_says_its_frames_fed_and_pictures_out() {
        let mut mem = vec![0u8; 4096];
        let (sink, got) = sink();
        let mut core = Core::new(MEDIA_PIXFMT_AV1, pool(&mut mem), sink);
        let mut c = Mute(vec![0; 64]);
        for i in 0..3 {
            core.input_available(&mut c, i);
        }
        core.feed(&mut c, &[0x32, 2, 1, 1], 1);
        core.feed(&mut c, &[0x32, 2, 1, 2], 2);
        core.drain(&mut c);
        assert_eq!(core.take_drain(), None);
        core.output_available(&mut c, 0, OutInfo { size: 0, ..OutInfo::default() }); // no bytes, no end
        core.output_available(&mut c, 1, OutInfo { flags: DEC_FLAG_END_OF_STREAM, ..OutInfo::default() });
        assert_eq!(core.take_drain(), Some((2, 0)));
        assert_eq!(core.take_drain(), None);
        assert_eq!(core.empty, 1);
        assert_eq!(*got.lock().unwrap(), [DecEvent::Eos]);
        // after the restart, one frame and its picture: (1, 1)
        core.flushed();
        core.input_available(&mut c, 0);
        core.feed(&mut c, &[0x32, 2, 1, 3], 3);
        core.output_available(&mut c, 0, OutInfo { size: 16, pts: 3, ..OutInfo::default() });
        core.output_available(&mut c, 1, OutInfo { flags: DEC_FLAG_END_OF_STREAM, ..OutInfo::default() });
        assert_eq!(core.take_drain(), Some((1, 1)));
    }

    #[test]
    fn zero_byte_eos_waits_for_queued_ready_pictures() {
        let mut mem = vec![0u8; 1 << 20];
        let (s, got) = sink();
        let mut c = StubCodec::new(64, 32);
        let mut core = Core::new(MEDIA_PIXFMT_H264, pool(&mut mem), s);
        let cap = c.layout().capture();
        core.format_changed(Some(c.layout()));
        for i in c.first_inputs() {
            core.input_available(&mut c, i);
        }
        core.feed(&mut c, &[1], 10);
        core.feed(&mut c, &[2], 20);
        core.feed(&mut c, &[3], 30);
        c.run();
        assert_eq!(c.out.len(), 2);
        // Deliver both decoded pictures with NO CAPTURE buffers queued yet, then a separate 0-byte EOS buffer.
        while let Some((index, info)) = c.out.pop_front() {
            core.output_available(&mut c, index, info);
        }
        core.output_available(&mut c, 2, OutInfo { offset: 0, size: 0, pts: 0, flags: DEC_FLAG_END_OF_STREAM });
        // EOS must NOT have been emitted ahead of the two ready pictures.
        assert_eq!(got.lock().unwrap().len(), 1, "only Format should be emitted before CAPTURE buffers arrive");

        // Supply CAPTURE buffer for picture 1 -> Frame 10 arrives, still no EOS.
        core.capture(&mut c, 0, 0, cap.bytes());
        assert_eq!(got.lock().unwrap().len(), 2);
        assert!(matches!(got.lock().unwrap()[1], DecEvent::Frame { pts: 10, error: false, .. }));

        // Supply CAPTURE buffer for picture 2 -> Frame 20 arrives, followed immediately by EOS.
        core.capture(&mut c, 1, 65536, cap.bytes());
        let g = got.lock().unwrap();
        assert_eq!(g.len(), 4, "expected Format + 2 Frames + Eos, got {g:?}");
        assert!(matches!(g[2], DecEvent::Frame { pts: 20, error: false, .. }));
        assert_eq!(g[3], DecEvent::Eos);
    }

    #[test]
    #[ignore]
    fn bench_decoder_feed_and_nal() {
        use std::hint::black_box;
        use std::sync::atomic::{AtomicU64, Ordering};

        const FRAME_BYTES: usize = 64 * 1024;
        const ITERS: usize = 5_000;
        const WARMUP: usize = 100;

        // Build synthetic 64 KiB Annex-B H.264 frames:
        // 1) IDR keyframe with SPS + PPS + IDR slice
        // 2) Non-IDR P-frame slice
        // Both include occasional 0x00 0x00 0x03 emulation-prevention bytes as in real bitstreams.
        let fill_slice = |buf: &mut [u8], seed: u8| {
            for (i, b) in buf.iter_mut().enumerate() {
                *b = ((i.wrapping_mul(17).wrapping_add(seed as usize)) % 251 + 1) as u8;
            }
            for off in (256..buf.len().saturating_sub(4)).step_by(512) {
                buf[off] = 0;
                buf[off + 1] = 0;
                buf[off + 2] = 3;
            }
        };

        let mut idr = vec![0u8; FRAME_BYTES];
        let hdr = [
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x44, 0x00, 0x00, 0x03,
            0x00, 0x04, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0, 0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00,
        ];
        idr[..hdr.len()].copy_from_slice(&hdr);
        fill_slice(&mut idr[hdr.len()..], 0x11);

        let mut non_idr = vec![0u8; FRAME_BYTES];
        let p_hdr = [0, 0, 0, 1, 0x41, 0x9a, 0x24, 0x6c];
        non_idr[..p_hdr.len()].copy_from_slice(&p_hdr);
        fill_slice(&mut non_idr[p_hdr.len()..], 0x37);

        let mut mem = vec![0u8; 64 << 10];
        let frames_out = Arc::new(AtomicU64::new(0));
        let sink: DecodeSink = {
            let f = Arc::clone(&frames_out);
            Arc::new(move |e| {
                if matches!(e, DecEvent::Frame { error: false, .. }) {
                    f.fetch_add(1, Ordering::Relaxed);
                }
            })
        };

        let mut codec = StubCodec::new(64, 32);
        let mut core = Core::new(MEDIA_PIXFMT_H264, pool(&mut mem), sink);
        let cap = codec.layout().capture();
        core.format_changed(Some(codec.layout()));
        for i in codec.first_inputs() {
            core.input_available(&mut codec, i);
        }
        core.capture(&mut codec, 0, 0, cap.bytes());

        let step = |core: &mut Core, codec: &mut StubCodec, frame: &[u8], pts: i64| {
            core.feed(codec, black_box(frame), pts);
            for freed in codec.run() {
                core.input_available(codec, freed);
            }
            while let Some((index, info)) = codec.out.pop_front() {
                core.output_available(codec, index, info);
                core.capture(codec, 0, 0, cap.bytes());
            }
        };

        // Warmup
        for i in 0..WARMUP {
            let f = if i % 60 == 0 { &idr } else { &non_idr };
            step(&mut core, &mut codec, f, i as i64);
        }

        let before = frames_out.load(Ordering::Relaxed);
        let t0 = Instant::now();
        for i in 0..ITERS {
            let f = if i % 60 == 0 { &idr } else { &non_idr };
            step(&mut core, &mut codec, f, (WARMUP + i) as i64);
        }
        core.drain(&mut codec);
        for freed in codec.run() {
            core.input_available(&mut codec, freed);
        }
        while let Some((index, info)) = codec.out.pop_front() {
            if index != usize::MAX {
                core.output_available(&mut codec, index, info);
                core.capture(&mut codec, 0, 0, cap.bytes());
            }
        }
        let elapsed = t0.elapsed();

        let produced = frames_out.load(Ordering::Relaxed) - before;
        assert_eq!(core.lost, 0);
        assert!(produced >= ITERS as u64, "expected at least {ITERS} frames, got {produced}");
        black_box(produced);

        let ms = elapsed.as_secs_f64() * 1e3;
        let mb = (ITERS * FRAME_BYTES) as f64 / 1e6;
        let mb_s = mb / elapsed.as_secs_f64();
        let us_per_frame = elapsed.as_secs_f64() * 1e6 / ITERS as f64;
        println!(
            "BENCH bench_decoder_feed_and_nal: {ITERS} x 64 KiB ({mb:.1} MB) in {ms:.2} ms \
             ({mb_s:.1} MB/s, {us_per_frame:.2} us/frame)"
        );
    }

    #[test]
    fn nal_units_skip_matches_reference_edge_cases() {
        let cases: &[&[u8]] = &[
            b"",
            b"\x00\x00",
            b"\x00\x00\x01",
            b"\x00\x00\x01\x00\x00\x01\x65\x88",
            b"\x99\x00\x01\x00\x00\x01\x67\x42\x00\x00\x00\x01\x68\xce\x00\x00\x01\x65\xaa\x00",
            b"\x01\x00\x00\x01\x41\x00\x00\x00\x00\x01\x42\x00\x00\x01",
            b"\x00\x00\x00\x01\x67\x64\x00\x00\x03\x00\x01\x00\x00\x01\x68\xeb",
        ];
        for &data in cases {
            let mut starts = Vec::new();
            let mut i = 0;
            while i + 3 <= data.len() {
                if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                    starts.push(i + 3);
                    i += 3;
                } else {
                    i += 1;
                }
            }
            let ends: Vec<usize> = starts
                .iter()
                .skip(1)
                .map(|&s| {
                    let mut e = s - 3;
                    while e > 0 && data[e - 1] == 0 {
                        e -= 1;
                    }
                    e
                })
                .chain(std::iter::once(data.len()))
                .collect();
            let expected: Vec<&[u8]> =
                starts.into_iter().zip(ends).filter(|(s, e)| s < e).map(|(s, e)| &data[s..e]).collect();
            let got: Vec<&[u8]> = nal_units(data).collect();
            assert_eq!(got, expected, "mismatch for {data:02x?}");
        }
    }

    /// A codec that keeps what was queued in its input buffers (rt-av1).
    struct Recorder {
        inputs: Vec<Vec<u8>>,
        queued: Vec<(Vec<u8>, u32)>,
    }

    impl DecCodec for Recorder {
        fn input_buffer(&mut self, index: usize) -> Option<&mut [u8]> {
            self.inputs.get_mut(index).map(Vec::as_mut_slice)
        }
        fn queue_input(&mut self, index: usize, size: usize, _pts: i64, flags: u32) -> bool {
            self.queued.push((self.inputs[index][..size].to_vec(), flags));
            true
        }
        fn output_buffer(&mut self, _index: usize) -> Option<&[u8]> {
            None
        }
        fn release_output(&mut self, _index: usize) {}
    }

    /// decoder-av1-sizes (2026-12-13): an MP4 sample's last OBU without its size field gets one; a frame whose OBUs all
    /// have one is not copied; the first frame of a session is described once.
    /// decoder-av1-seq: of the sequence headers before a frame (the av1C's, then the stream's own) only the last is fed, and
    /// the one sent again after a drain is that one. The shape is Instagram's first frames (two sequence headers that
    /// differ, then the frame OBU); the switch is only read here and in `stream_headers`.
    #[test]
    fn an_av1_frame_keeps_only_its_last_sequence_header_with_the_switch() {
        let two = [0x0a, 2, 0x11, 0x22, 0x0a, 2, 0x33, 0x44, 0x32, 1, 0x55];
        assert_eq!(av1_one_sequence_header(&two).unwrap(), [0x0a, 2, 0x33, 0x44, 0x32, 1, 0x55]);
        let td = [0x12, 0, 0x0a, 1, 0x11, 0x0a, 1, 0x33, 0x30, 0x55];
        assert_eq!(av1_one_sequence_header(&td).unwrap(), [0x12, 0, 0x0a, 1, 0x33, 0x30, 0x55]);
        assert_eq!(av1_one_sequence_header(&[0x0a, 2, 0x33, 0x44, 0x32, 1, 0x55]), None, "one: left as it is");
        assert_eq!(av1_one_sequence_header(&[0x32, 1, 0x55, 0x0a, 1, 1, 0x0a, 1, 2]), None, "only before the frame");
        assert_eq!(av1_one_sequence_header(&[0x0a, 9, 1]), None, "a frame that does not parse is left as it is");
        crate::switches::set_decoder_av1_seq(true);
        assert_eq!(stream_headers(MEDIA_PIXFMT_AV1, &two).unwrap(), [0x0a, 2, 0x33, 0x44]);
        let mut bytes = vec![0u8; 4096];
        let (s, _) = sink();
        let mut core = Core::new(MEDIA_PIXFMT_AV1, pool(&mut bytes), s);
        let mut c = Recorder { inputs: vec![vec![0; 64]; 4], queued: Vec::new() };
        core.input_available(&mut c, 0);
        core.feed(&mut c, &two, 0);
        let b = &c.queued[0].0;
        assert_eq!(b.strip_prefix(&AV1_TD[..]).unwrap_or(b), [0x0a, 2, 0x33, 0x44, 0x32, 1, 0x55]);
        assert_eq!(core.seq_dropped, 1);
        crate::switches::set_decoder_av1_seq(false);
        assert_eq!(stream_headers(MEDIA_PIXFMT_AV1, &two).unwrap(), [0x0a, 2, 0x11, 0x22, 0x0a, 2, 0x33, 0x44]);
    }

    /// decoder-dump: the file it writes (a header, then each frame's size, pts and bytes) is an IVF `encctl decode` reads.
    #[test]
    fn a_dump_is_an_ivf_encctl_reads() {
        let mut f = ivf_header(MEDIA_PIXFMT_AV1, 1080, 1920).to_vec();
        for (pts, frame) in [(0i64, vec![0x0a, 1, 0]), (33, vec![0x32, 0x01, 0x42])] {
            f.extend_from_slice(&(frame.len() as u32).to_le_bytes());
            f.extend_from_slice(&pts.to_le_bytes());
            f.extend_from_slice(&frame);
        }
        let (codec, w, h, frames) = crate::encctl_decode::read_ivf(&f).unwrap();
        assert_eq!((codec, w, h), (MEDIA_PIXFMT_AV1, 1080, 1920));
        assert_eq!(frames, [&[0x0a, 1, 0][..], &[0x32, 0x01, 0x42][..]]);
        assert_eq!(&ivf_header(MEDIA_PIXFMT_VP9, 640, 360)[8..12], b"VP90");
        assert!(Dump::open(MEDIA_PIXFMT_H264, 640, 360).is_none(), "VP9 and AV1 only");
    }

    #[test]
    fn an_av1_frames_last_obu_gets_its_size_only_with_the_switch() {
        // sized: a sequence header (type 1, 2 bytes) and a frame OBU (type 6, 2 bytes)
        assert_eq!(av1_sized(&[0x0a, 2, 0xaa, 0xbb, 0x32, 2, 1, 1]), None);
        // the frame OBU without its size (0x30: type 6, no size field) runs to the end: 3 bytes
        let mp4 = [0x0a, 2, 0xaa, 0xbb, 0x30, 1, 2, 3];
        assert_eq!(av1_sized(&mp4).unwrap(), [0x0a, 2, 0xaa, 0xbb, 0x32, 3, 1, 2, 3]);
        // with an extension byte (0x34: type 6, extension, no size), and a payload of 200 bytes (leb128 0xc8 0x01)
        let mut ext = vec![0x34, 0x08];
        ext.extend(std::iter::repeat_n(7u8, 200));
        let got = av1_sized(&ext).unwrap();
        assert_eq!(&got[..4], &[0x36, 0x08, 0xc8, 0x01]);
        assert_eq!(got.len(), 204);
        assert_eq!(leb128(&got, 2), Some((200, 2)));
        assert_eq!(av1_sized(&[0x32, 9, 1]), None, "a frame that does not parse is left as it is");
        let d = av1_describe(&mp4);
        assert!(
            d.starts_with(
                "8 bytes, OBUs (type, size): 1 size 2, 6 to the end (3 bytes, no size field); first bytes 0a 02"
            ),
            "{d}"
        );
        for on in [false, true] {
            crate::switches::set_decoder_av1_sizes(on);
            let mut bytes = vec![0u8; 4096];
            let (s, _) = sink();
            let mut core = Core::new(MEDIA_PIXFMT_AV1, pool(&mut bytes), s);
            let mut c = Recorder { inputs: vec![vec![0; 64]; 4], queued: Vec::new() };
            core.input_available(&mut c, 0);
            core.feed(&mut c, &mp4, 0);
            assert!(core.first_av1.take().unwrap().contains("6 to the end"));
            core.feed(&mut c, &[0x30, 4, 4], 1); // held: no input buffer free
            core.input_available(&mut c, 1);
            assert!(core.first_av1.is_none(), "once a session");
            // the decoder-av1-td test runs beside this one and may have that switch on: its delimiter is left out here
            let q = |i: usize| -> Vec<u8> {
                let b = &c.queued[i].0;
                b.strip_prefix(&AV1_TD[..]).unwrap_or(b).to_vec()
            };
            if on {
                assert_eq!(q(0), [0x0a, 2, 0xaa, 0xbb, 0x32, 3, 1, 2, 3]);
                assert_eq!(q(1), [0x32, 2, 4, 4]);
                assert_eq!(core.sizes_added, 2);
            } else {
                assert_eq!(q(0), mp4.to_vec());
                assert_eq!(core.sizes_added, 0);
            }
            // the sequence header is found and kept either way (it has its size)
        }
        crate::switches::set_decoder_av1_sizes(false);
    }

    /// decoder-av1-td (rt-av1): an AV1 frame from MP4 (no temporal delimiter) gets one first, before the sequence
    /// header the guest or the core puts in front; a frame that has one, and the other codecs, are left as they are.
    #[test]
    fn an_av1_frame_without_a_temporal_delimiter_gets_one_only_with_the_switch() {
        // the guest's first frame: the av1C's sequence header (OBU type 1, size 2), then a frame OBU (type 6, size 2)
        let first = [0x0a, 2, 0xaa, 0xbb, 0x32, 2, 1, 1];
        let next = [0x32, 2, 2, 2];
        let with_td = [0x12, 0, 0x32, 2, 3, 3];
        for on in [false, true] {
            crate::switches::set_decoder_av1_td(on);
            let mut bytes = vec![0u8; 4096];
            let (s, _) = sink();
            let mut core = Core::new(MEDIA_PIXFMT_AV1, pool(&mut bytes), s);
            let mut c = Recorder { inputs: vec![vec![0; 64]; 8], queued: Vec::new() };
            core.input_available(&mut c, 0);
            core.feed(&mut c, &first, 0); // straight into the free buffer
            core.feed(&mut c, &next, 1); // held, then queued from pending
            core.feed(&mut c, &with_td, 2);
            core.input_available(&mut c, 1);
            core.input_available(&mut c, 2);
            // after a drain the kept sequence header goes before the next frame: after the delimiter
            core.flushed();
            core.input_available(&mut c, 3);
            core.feed(&mut c, &next, 3);
            let got: Vec<Vec<u8>> = c.queued.iter().map(|(b, _)| b.clone()).collect();
            let td: &[u8] = if on { &AV1_TD } else { &[] };
            assert_eq!(got[0], [td, &first[..]].concat(), "on={on}");
            assert_eq!(got[1], [td, &next[..]].concat(), "on={on}");
            assert_eq!(got[2], with_td.to_vec(), "a frame with its delimiter is left as it is");
            assert_eq!(got[3], [td, &first[..4], &next[..]].concat(), "on={on}: delimiter, kept header, frame");
            assert_eq!((core.td_missing, core.td_added), (3, if on { 3 } else { 0 }));
        }
        crate::switches::set_decoder_av1_td(false);
        // other codecs: never
        crate::switches::set_decoder_av1_td(true);
        let mut bytes = vec![0u8; 4096];
        let (s, _) = sink();
        let mut core = Core::new(MEDIA_PIXFMT_VP9, pool(&mut bytes), s);
        let mut c = Recorder { inputs: vec![vec![0; 64]; 1], queued: Vec::new() };
        core.input_available(&mut c, 0);
        core.feed(&mut c, &next, 0);
        assert_eq!(c.queued[0].0, next.to_vec());
        assert_eq!(core.td_missing, 0);
        crate::switches::set_decoder_av1_td(false);
        assert!(td_line("AV1 1080x1920", true).contains("one is put before each (decoder-av1-td=1)"));
        assert!(td_line("AV1 1080x1920", false).contains("decoder-av1-seq"));
    }
}
