// SPDX-License-Identifier: MIT
//! Hardware video decoder and encoder link for `xnuhost --mode ikernel`: `<scratch>/codec.sock`.
//!
//! In hosted OneiOS, iOS's paravirtualized VideoToolbox driver (`DroidVMVTParavirt.cpp` + `DroidVMVTHost.cpp` +
//! `staged/codec_decode.rs`, commits `79c4921c` / `3178358a` / `0cc96d48` / `fc833875`) drives `xnuhost`'s
//! virtio-media device backed by Android NDK `MediaCodec` inside `bin/oneios-encoder` (`runtime/bridges/encoder/`).
//! `ikernel` mode has no virtio: each iOS process runs `runtime/ikernel/src/codec.rs` (`AppleVideoToolboxParavirtualizationDriver`)
//! and connects over `<scratch>/codec.sock` to this server, which drives the same `oneencoder` helper lazily for both:
//! - Hardware **decode** (`H.264`, `HEVC`, `VP9`, `AV1` -> NV12 frames via `c2.qti.*.decoder.low_latency`)
//! - Hardware **encode** (`H.264`, `HEVC` from NV12/P010 -> Annex-B access units via `c2.qti.*.encoder`)
//!
//! Security and isolation:
//! - Same-UID `SO_PEERCRED` check on every accepted client connection; socket permissions `0600`.
//! - **Per-client pool isolation:** `oneios-encoder` writes decoded pictures into a private host pool memfd
//!   (`oneios-codec-host-pool`) that is NEVER shared with guest processes. Each connected client receives an
//!   `O_RDONLY` file descriptor (via `/proc/self/fd/<fd>`, with private-memfd fallback) to its OWN sparse memfd
//!   (`oneios-codec-client-<id>`). Decoded pictures are transferred from the private host pool to the client's
//!   isolated pool across parallel row strips (`super::strips::Strips`, never single-threaded per-frame copies),
//!   immediately returning the host CAPTURE buffer to `MediaCodec`.
//! - **Causal reset-safe format reconfiguration:** on `DecEvent::Format`, previous-generation host pool slices are
//!   quarantined until the helper's causal fence (first new-generation frame, `DecEvent::Eos`, or session close)
//!   proves `DEC_MSG_RESET` has been processed, eliminating stale-write races on reallocated pool offsets while
//!   preserving held client wire buffer indices across format changes.
//!
//! Event-driven architecture:
//! - One `poll(2)` + `eventfd` server thread (no `sleep`, no polling loops, no realtime threads).
//! - Decoder events (`DecodeSink`) and encoder wakeups (`Session::wakes`) both signal `eventfd`.
//! - `oneios-encoder` starts lazily on the first guest codec session and stops cleanly on `CodecServer::stop` / `Drop`.
//!
//! Wire framing (`OCDC` v1, little-endian `SOCK_STREAM`):
//! 16-byte header: `magic = "OCDC"`, `kind: u16`, `flags: u16`, `session: u32`, `len: u32`, followed by `len` bytes.
//!
//! | kind | direction | payload |
//! |---|---|---|
//! | `MSG_HELLO` (0x01) | guest -> host | `version: u32` |
//! | `MSG_HELLO_REPLY` (0x81) | host -> guest | `version: u32`, `decode_codecs: u32`, `pool_bytes: u64`, `backend_name`; `flags` carries `encode_codecs` (`bit 0 = H264, bit 1 = HEVC`); `SCM_RIGHTS` carries client's isolated `O_RDONLY` pool fd |
//! | `MSG_OPEN` (0x02) | guest -> host | `codec_idx: u32` (`0..=3`), `width: u32`, `height: u32` (header `session` = guest tag) |
//! | `MSG_OPENED` (0x82) | host -> guest | `tag: u32`, `error: i32` (header `session` = host session id) |
//! | `MSG_FEED` (0x03) | guest -> host | `pts: i64`, compressed frame bytes (Annex-B or raw VP9/AV1) |
//! | `MSG_RELEASE` (0x04) | guest -> host | `buffer_index: u32` |
//! | `MSG_DRAIN` (0x05) | guest -> host | empty |
//! | `MSG_RESTART` (0x06) | guest -> host | empty |
//! | `MSG_CLOSE` (0x07) | guest -> host | empty |
//! | `MSG_FRAME` (0x83) | host -> guest | `FrameMsg` (44 bytes: `index`, `bytes`, `pts`, `offset`, `error`, `decode_us`, `width`, `height`, `stride`) |
//! | `MSG_EOS` (0x84) | host -> guest | empty |
//! | `MSG_ENC_OPEN` (0x10) | guest -> host | `EncOpenMsg` (36 bytes: `codec_idx`, `input_fourcc`, `width`, `height`, `bitrate_bps`, `gop_frames`, `fps`, `bitrate_mode`, `prepend_headers`) |
//! | `MSG_ENC_OPENED` (0x90) | host -> guest | `tag: u32`, `error: i32`, `coding: u32` |
//! | `MSG_ENC_FEED` (0x11) | guest -> host | `pts_us: i64`, `flags: u32` (`bit 0 = force_key`), packed NV12/P010 bytes |
//! | `MSG_ENC_DRAIN` (0x12) | guest -> host | empty |
//! | `MSG_ENC_SET_BITRATE` (0x13) | guest -> host | `bitrate_bps: u32` |
//! | `MSG_ENC_CLOSE` (0x14) | guest -> host | empty |
//! | `MSG_ENC_CODED` (0x91) | host -> guest | `pts_us: i64`, `flags: u32` (`bit 0 = key`, `bit 1 = eos`), Annex-B bytes |
//! | `MSG_ENC_EOS` (0x92) | host -> guest | empty |
//! | `MSG_ENC_ERROR` (0x93) | host -> guest | `error: i32` |

use std::collections::{BTreeMap, VecDeque};
use std::ffi::CString;
use std::io;
use std::mem::{size_of, zeroed};
use std::ops::Range;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use oneencoder::backend::{Backend, BitrateMode, EncoderConfig, Session};
use oneencoder::backend_helper::HelperBackend;
use oneencoder::backend_stub::StubBackend;
use oneencoder::decoder::{CapLayout, DecEvent, DecodeBackend, DecodeSink, Decoder, PoolMem, StubDecodeBackend};
use oneencoder::proto::{
    codec_name, DECODER_CODECS, MEDIA_PIXFMT_H264, MEDIA_PIXFMT_HEVC, MEDIA_PIXFMT_NV12, MEDIA_PIXFMT_P010,
};
use xh_core::{loge, logi};

use super::strips::Strips;

// ---- Wire Protocol Constants (`OCDC` v1) ---------------------------------------------------------------------------

pub const MAGIC: [u8; 4] = *b"OCDC";
pub const VERSION: u32 = 1;
pub const HEADER_LEN: usize = 16;
/// Maximum payload bytes per message (fits 4K NV12/P010 raw input frames and 4K IDR coded frames).
pub const MAX_PAYLOAD: usize = 32 << 20;

// Decode & handshake messages.
pub const MSG_HELLO: u16 = 0x0001;
pub const MSG_OPEN: u16 = 0x0002;
pub const MSG_FEED: u16 = 0x0003;
pub const MSG_RELEASE: u16 = 0x0004;
pub const MSG_DRAIN: u16 = 0x0005;
pub const MSG_RESTART: u16 = 0x0006;
pub const MSG_CLOSE: u16 = 0x0007;
pub const MSG_HELLO_REPLY: u16 = 0x0081;
pub const MSG_OPENED: u16 = 0x0082;
pub const MSG_FRAME: u16 = 0x0083;
pub const MSG_EOS: u16 = 0x0084;

// Hardware encode messages.
pub const MSG_ENC_OPEN: u16 = 0x0010;
pub const MSG_ENC_FEED: u16 = 0x0011;
pub const MSG_ENC_DRAIN: u16 = 0x0012;
pub const MSG_ENC_SET_BITRATE: u16 = 0x0013;
pub const MSG_ENC_CLOSE: u16 = 0x0014;
pub const MSG_ENC_OPENED: u16 = 0x0090;
pub const MSG_ENC_CODED: u16 = 0x0091;
pub const MSG_ENC_EOS: u16 = 0x0092;
pub const MSG_ENC_ERROR: u16 = 0x0093;

/// VideoToolbox-aligned status codes returned in `MSG_OPENED` / `MSG_ENC_OPENED` / `MSG_ENC_ERROR`.
pub const ERR_NO_CODEC: i32 = -12906; // kVTCouldNotFindVideoDecoderErr
pub const ERR_NO_ENCODER: i32 = -12908; // kVTCouldNotFindVideoEncoderErr
pub const ERR_NO_MEMORY: i32 = -12904; // kVTAllocationFailedErr
pub const ERR_REFUSED: i32 = -12910; // kVTVideoDecoderUnsupportedDataFormatErr
pub const ERR_ENCODER_FAILED: i32 = -12912; // kVTVideoEncoderMalfunctionErr
pub const ERR_BAD_PARAM: i32 = -12902; // kVTParameterErr

/// Encoder codecs bitmask (`bit 0 = H.264`, `bit 1 = HEVC`).
pub const ENCODER_CODECS: [u32; 2] = [MEDIA_PIXFMT_H264, MEDIA_PIXFMT_HEVC];
#[allow(dead_code)]
pub const DEFAULT_DECODE_CODECS: u32 = 0x0f; // H264 | HEVC | VP9 | AV1
#[allow(dead_code)]
pub const DEFAULT_ENCODE_CODECS: u32 = 0x03; // H264 | HEVC

/// CAPTURE buffers allocated per decode session on each layout.
pub const CAPTURE_BUFFERS: usize = 8;
/// Default pool reservation (sparse memfd: untouched pages consume 0 physical RAM).
pub const POOL_BYTES: u64 = 192 << 20;
const MAX_CLIENTS: usize = 64;
const MAX_SESSIONS: usize = 8;
const CODED_BUF_CAP: usize = 8 << 20;
const MIN_PARALLEL_COPY_ROWS: usize = 32;

/// 16-byte `OCDC` wire header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub kind: u16,
    pub flags: u16,
    pub session: u32,
    pub len: u32,
}

impl Header {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..4].copy_from_slice(&MAGIC);
        b[4..6].copy_from_slice(&self.kind.to_le_bytes());
        b[6..8].copy_from_slice(&self.flags.to_le_bytes());
        b[8..12].copy_from_slice(&self.session.to_le_bytes());
        b[12..16].copy_from_slice(&self.len.to_le_bytes());
        b
    }

    /// Decodes a header at the start of `b`, returning `None` on invalid magic or oversized length.
    pub fn decode(b: &[u8]) -> Option<Header> {
        if b.len() < HEADER_LEN || b[0..4] != MAGIC {
            return None;
        }
        let h = Header {
            kind: u16::from_le_bytes([b[4], b[5]]),
            flags: u16::from_le_bytes([b[6], b[7]]),
            session: u32::from_le_bytes(b[8..12].try_into().ok()?),
            len: u32::from_le_bytes(b[12..16].try_into().ok()?),
        };
        (h.len as usize <= MAX_PAYLOAD).then_some(h)
    }
}

/// Builds one framed `OCDC` message with `flags = 0`.
pub fn message(kind: u16, session: u32, payload: &[u8]) -> Vec<u8> {
    message_with_flags(kind, 0, session, payload)
}

/// Builds one framed `OCDC` message with explicit header `flags`.
pub fn message_with_flags(kind: u16, flags: u16, session: u32, payload: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(HEADER_LEN + payload.len());
    m.extend_from_slice(&Header { kind, flags, session, len: payload.len() as u32 }.encode());
    m.extend_from_slice(payload);
    m
}

/// `MSG_FRAME` payload (44 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameMsg {
    pub index: u32,
    pub bytes: u32,
    pub pts: i64,
    pub offset: u64,
    pub error: u32,
    pub decode_us: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

impl FrameMsg {
    pub const LEN: usize = 44;

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[0..4].copy_from_slice(&self.index.to_le_bytes());
        b[4..8].copy_from_slice(&self.bytes.to_le_bytes());
        b[8..16].copy_from_slice(&self.pts.to_le_bytes());
        b[16..24].copy_from_slice(&self.offset.to_le_bytes());
        b[24..28].copy_from_slice(&self.error.to_le_bytes());
        b[28..32].copy_from_slice(&self.decode_us.to_le_bytes());
        b[32..36].copy_from_slice(&self.width.to_le_bytes());
        b[36..40].copy_from_slice(&self.height.to_le_bytes());
        b[40..44].copy_from_slice(&self.stride.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Option<FrameMsg> {
        if b.len() < Self::LEN {
            return None;
        }
        let u = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let q = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        Some(FrameMsg {
            index: u(0),
            bytes: u(4),
            pts: q(8) as i64,
            offset: q(16),
            error: u(24),
            decode_us: u(28),
            width: u(32),
            height: u(36),
            stride: u(40),
        })
    }
}

/// `MSG_ENC_OPEN` payload (36 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncOpenMsg {
    /// `0 = H.264`, `1 = HEVC`.
    pub codec: u32,
    /// `MEDIA_PIXFMT_NV12` or `MEDIA_PIXFMT_P010`.
    pub input_fourcc: u32,
    pub width: u32,
    pub height: u32,
    pub bitrate_bps: u32,
    /// `u32::MAX` = backend default; `0 | 1` = all-intra; `> 1` = GOP frames.
    pub gop_frames: u32,
    pub fps: u32,
    /// `BitrateMode` (`0 = Default, 1 = Vbr, 2 = Cbr, 3 = Cq`).
    pub bitrate_mode: u32,
    /// `0 = auto, 1 = false, 2 = true`.
    pub prepend_headers: u32,
}

impl Default for EncOpenMsg {
    fn default() -> Self {
        Self {
            codec: 0,
            input_fourcc: MEDIA_PIXFMT_NV12,
            width: 0,
            height: 0,
            bitrate_bps: 0,
            gop_frames: u32::MAX,
            fps: 0,
            bitrate_mode: 0,
            prepend_headers: 0,
        }
    }
}

impl EncOpenMsg {
    pub const LEN: usize = 36;

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        let fields = [
            self.codec,
            self.input_fourcc,
            self.width,
            self.height,
            self.bitrate_bps,
            self.gop_frames,
            self.fps,
            self.bitrate_mode,
            self.prepend_headers,
        ];
        for (i, v) in fields.into_iter().enumerate() {
            b[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < Self::LEN {
            return None;
        }
        let u = |i: usize| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
        Some(Self {
            codec: u(0),
            input_fourcc: u(1),
            width: u(2),
            height: u(3),
            bitrate_bps: u(4),
            gop_frames: u(5),
            fps: u(6),
            bitrate_mode: u(7),
            prepend_headers: u(8),
        })
    }

    pub fn encoder_config(&self) -> EncoderConfig {
        EncoderConfig {
            bitrate_bps: self.bitrate_bps,
            gop_frames: (self.gop_frames != u32::MAX).then_some(self.gop_frames),
            fps: self.fps,
            bitrate_mode: BitrateMode::from_u32(self.bitrate_mode),
            prepend_headers: match self.prepend_headers {
                1 => Some(false),
                2 => Some(true),
                _ => None,
            },
        }
    }
}

/// `MSG_ENC_CODED` header prefix (12 bytes before Annex-B bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncCodedHead {
    pub pts_us: i64,
    /// `bit 0 = keyframe`, `bit 1 = eos`.
    pub flags: u32,
}

impl EncCodedHead {
    pub const LEN: usize = 12;

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[0..8].copy_from_slice(&self.pts_us.to_le_bytes());
        b[8..12].copy_from_slice(&self.flags.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < Self::LEN {
            return None;
        }
        Some(Self {
            pts_us: i64::from_le_bytes(b[0..8].try_into().unwrap()),
            flags: u32::from_le_bytes(b[8..12].try_into().unwrap()),
        })
    }
}

// ---- Pool Allocator & Isolated Memfd Backing -----------------------------------------------------------------------

/// First-fit 4 KiB-aligned free-extent allocator with coalescing on release.
#[derive(Debug)]
pub struct PoolAlloc {
    free: Vec<(u64, u64)>,
    size: u64,
}

impl PoolAlloc {
    pub fn new(size: u64) -> PoolAlloc {
        PoolAlloc { free: vec![(0, size)], size }
    }

    pub fn alloc(&mut self, bytes: u64) -> Option<u64> {
        let bytes = bytes.checked_add(4095)? & !4095;
        if bytes == 0 {
            return None;
        }
        let i = self.free.iter().position(|&(_, n)| n >= bytes)?;
        let (at, n) = self.free[i];
        if n == bytes {
            self.free.remove(i);
        } else {
            self.free[i] = (at + bytes, n - bytes);
        }
        Some(at)
    }

    pub fn release(&mut self, at: u64, bytes: u64) {
        let bytes = (bytes + 4095) & !4095;
        if bytes == 0 || at > self.size || bytes > self.size - at {
            return;
        }
        let i = self.free.partition_point(|&(o, _)| o < at);
        self.free.insert(i, (at, bytes));
        if i + 1 < self.free.len() && self.free[i].0 + self.free[i].1 == self.free[i + 1].0 {
            self.free[i].1 += self.free[i + 1].1;
            self.free.remove(i + 1);
        }
        if i > 0 && self.free[i - 1].0 + self.free[i - 1].1 == self.free[i].0 {
            self.free[i - 1].1 += self.free[i].1;
            self.free.remove(i);
        }
    }

    pub fn used(&self) -> u64 {
        self.size - self.free.iter().map(|&(_, n)| n).sum::<u64>()
    }
}

/// Shared memory pool backed by a Linux `memfd_create` descriptor.
struct Pool {
    fd: OwnedFd,
    base: *mut u8,
    size: u64,
}

// SAFETY: the mapping lives for the Pool's lifetime; callers synchronize disjoint ranges.
unsafe impl Send for Pool {}
// SAFETY: as above.
unsafe impl Sync for Pool {}

impl Pool {
    fn create(name: &str, size: u64) -> io::Result<Pool> {
        let cname = CString::new(name).unwrap_or_else(|_| CString::new("oneios-codec-pool").unwrap());
        // SAFETY: memfd_create with a NUL-terminated name and MFD_CLOEXEC.
        let raw = unsafe { libc::syscall(libc::SYS_memfd_create, cname.as_ptr(), libc::MFD_CLOEXEC as libc::c_uint) }
            as RawFd;
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fresh descriptor owned by us.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: sizes our own memfd.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: shared RW mapping of our own memfd.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Pool { fd, base: base.cast(), size })
    }

    fn mem(&self) -> Option<PoolMem> {
        // SAFETY: mapped for the Pool's life, which outlives backends (Loop drops backends before Pool).
        unsafe { PoolMem::new(self.base, self.size) }
    }

    /// Returns an `O_RDONLY` file descriptor referencing this memfd via `/proc/self/fd/<fd>`, preventing
    /// guest processes from mapping the client pool `PROT_WRITE`. Falls back to `F_DUPFD_CLOEXEC` only if
    /// `/proc/self/fd` is unavailable (the memfd is still strictly private to that single client).
    fn readonly_fd(&self) -> io::Result<OwnedFd> {
        let proc_path = CString::new(format!("/proc/self/fd/{}", self.fd.as_raw_fd())).unwrap();
        // SAFETY: opens our own memfd path read-only with O_CLOEXEC.
        let ro = unsafe { libc::open(proc_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if ro >= 0 {
            // SAFETY: fresh descriptor owned by us.
            return Ok(unsafe { OwnedFd::from_raw_fd(ro) });
        }
        // SAFETY: dup of our own valid descriptor.
        let dup = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fresh descriptor owned by us.
        Ok(unsafe { OwnedFd::from_raw_fd(dup) })
    }

    /// Returns a read-only slice for `[offset, offset + len)` if in bounds.
    ///
    /// # Safety
    /// Caller ensures no concurrent writer modifies `[offset, offset + len)`.
    unsafe fn slice_ro(&self, offset: u64, len: usize) -> Option<&[u8]> {
        let end = offset.checked_add(len as u64)?;
        // SAFETY: The checked range lies in the live pool mapping and the caller excludes concurrent writers.
        (end <= self.size).then(|| unsafe { std::slice::from_raw_parts(self.base.add(offset as usize), len) })
    }

    /// Returns a mutable slice for `[offset, offset + len)` if in bounds.
    ///
    /// # Safety
    /// Caller ensures exclusive access to `[offset, offset + len)`.
    #[allow(clippy::mut_from_ref)]
    unsafe fn slice_rw(&self, offset: u64, len: usize) -> Option<&mut [u8]> {
        let end = offset.checked_add(len as u64)?;
        // SAFETY: The checked range lies in the live pool mapping and the caller grants exclusive access to it.
        (end <= self.size).then(|| unsafe { std::slice::from_raw_parts_mut(self.base.add(offset as usize), len) })
    }

    /// Reclaims physical pages in a released range (best-effort, retries `EINTR`).
    fn punch_hole(&self, offset: u64, size: u64) {
        let size = (size + 4095) & !4095;
        if size == 0 || offset > self.size || size > self.size - offset {
            return;
        }
        loop {
            // SAFETY: punching a hole in our own memfd range that is no longer referenced.
            let r = unsafe {
                libc::fallocate(
                    self.fd.as_raw_fd(),
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    offset as libc::off_t,
                    size as libc::off_t,
                )
            };
            if r == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break;
            }
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: our own mmap of `size` bytes.
        unsafe { libc::munmap(self.base.cast(), self.size as usize) };
    }
}

/// Copies a decoded NV12 picture from the private helper pool into a client's isolated pool across parallel row strips
/// (never single-threaded for real video frames).
fn copy_picture_parallel(strips: &Strips, src: &[u8], dst: &mut [u8], layout: CapLayout) {
    let bytes = src.len().min(dst.len());
    if bytes == 0 {
        return;
    }
    let stride = layout.stride as usize;
    let total_rows = if stride > 0 && bytes >= stride { bytes / stride } else { 0 };
    if total_rows < MIN_PARALLEL_COPY_ROWS || strips.threads() <= 1 {
        dst[..bytes].copy_from_slice(&src[..bytes]);
        return;
    }
    let src_addr = src.as_ptr() as usize;
    let dst_addr = dst.as_mut_ptr() as usize;
    strips.run(total_rows, &|rows: Range<usize>| {
        let byte_start = rows.start * stride;
        let byte_len = (rows.end - rows.start) * stride;
        // SAFETY: strips partition `0..total_rows` into disjoint row ranges strictly within `bytes`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (src_addr + byte_start) as *const u8,
                (dst_addr + byte_start) as *mut u8,
                byte_len,
            );
        }
    });
    let tail = total_rows * stride;
    if tail < bytes {
        dst[tail..bytes].copy_from_slice(&src[tail..bytes]);
    }
}

// ---- Server Configuration & Lifecycle ------------------------------------------------------------------------------

/// Startup configuration for [`CodecServer`].
#[derive(Clone, Debug)]
pub struct CodecConfig {
    /// `<scratch>/codec.sock`.
    pub socket: String,
    /// `<runtime>/bin/oneios-encoder` (the NDK MediaCodec helper).
    pub helper: String,
    /// Enabled decoder codecs bitmask (`bit 0 = H264, bit 1 = HEVC, bit 2 = VP9, bit 3 = AV1`).
    pub codecs: u32,
    /// Enabled encoder codecs bitmask (`bit 0 = H264, bit 1 = HEVC`).
    pub encode_codecs: u32,
    /// Use the stand-in backends instead of the NDK helper (`ONEIOS_IKERNEL_CODEC_SIM=1`, host tests).
    pub sim: bool,
    /// Pool reservation in bytes (`0` -> [`POOL_BYTES`]).
    pub pool_bytes: u64,
}

impl Default for CodecConfig {
    fn default() -> Self {
        Self {
            socket: String::new(),
            helper: String::new(),
            codecs: 0,
            encode_codecs: DEFAULT_ENCODE_CODECS,
            sim: false,
            pool_bytes: 0,
        }
    }
}

/// Telemetry counters for periodic log summaries and host tests.
#[derive(Debug, Default)]
pub struct Counters {
    pub sessions: AtomicU32,
    pub fed: AtomicU32,
    pub pictures: AtomicU32,
    pub dropped: AtomicU32,
    pub encode_sessions: AtomicU32,
    pub encode_fed: AtomicU32,
    pub encode_coded: AtomicU32,
    pub stale_dropped: AtomicU32,
}

/// Running hardware codec server; stops cleanly on [`CodecServer::stop`] or `Drop`.
pub struct CodecServer {
    wake: Arc<OwnedFd>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    path: String,
    pub counters: Arc<Counters>,
}

type Events = Arc<Mutex<VecDeque<(u32, DecEvent)>>>;

struct HostBuf {
    offset: u64,
    size: u64,
}

struct ClientBuf {
    offset: u64,
    size: u64,
    held: bool,
    retired: bool,
    gone: bool,
}

struct Sess {
    conn: u64,
    decoder: Box<dyn Decoder>,
    codec: usize,
    layout: Option<CapLayout>,
    host_gen: u32,
    host_bufs: Vec<HostBuf>,
    /// Previous-generation host pool slices quarantined until the helper's causal fence proves
    /// `DEC_MSG_RESET` has been processed (first new-gen frame, EOS, or close).
    quarantined_host: Vec<(u64, u64)>,
    client_bufs: Vec<ClientBuf>,
    fed: u32,
    pictures: u32,
    dropped: u32,
    us_sum: u64,
    us_max: u32,
}

struct EncSess {
    conn: u64,
    encoder: Box<dyn Session>,
    codec: usize,
    width: u32,
    height: u32,
    fed: u32,
    coded: u32,
    sync_requests: u32,
    bitrate_changes: u32,
    draining: bool,
}

struct Conn {
    fd: OwnedFd,
    rx: Vec<u8>,
    tx: VecDeque<u8>,
    hello: bool,
    /// Per-client isolated sparse memfd; guest receives only an `O_RDONLY` fd to this pool.
    pool: Option<Pool>,
    pool_alloc: PoolAlloc,
}

struct Loop {
    listener: OwnedFd,
    wake: Arc<OwnedFd>,
    stop: Arc<AtomicBool>,
    backend: Arc<dyn DecodeBackend>,
    enc_backend: Option<Arc<dyn Backend>>,
    helper: Option<Arc<HelperBackend>>,
    /// Private host pool mapped by `oneios-encoder`; never sent to guest processes.
    pool: Arc<Pool>,
    alloc: PoolAlloc,
    strips: Strips,
    codecs: u32,
    encode_codecs: u32,
    events: Events,
    conns: BTreeMap<u64, Conn>,
    sessions: BTreeMap<u32, Sess>,
    enc_sessions: BTreeMap<u32, EncSess>,
    coded_buf: Vec<u8>,
    next_conn: u64,
    next_session: u32,
    counters: Arc<Counters>,
    window: (Instant, u32, u32, u32, u64, u32, u32),
}

fn eventfd() -> io::Result<OwnedFd> {
    // SAFETY: plain eventfd creation.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn wake(fd: &OwnedFd) {
    let one = 1u64;
    // SAFETY: 8-byte write to our eventfd.
    let _ = unsafe { libc::write(fd.as_raw_fd(), (&raw const one).cast(), 8) };
}

fn listen(path: &str) -> io::Result<OwnedFd> {
    let _ = std::fs::remove_file(path);
    // SAFETY: AF_UNIX nonblocking stream socket bound to `path` with mode 0600.
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let mut addr: libc::sockaddr_un = zeroed();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_bytes();
        if bytes.len() >= addr.sun_path.len() {
            return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
        }
        for (d, s) in addr.sun_path.iter_mut().zip(bytes) {
            *d = *s as libc::c_char;
        }
        let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
        if libc::bind(fd, (&raw const addr).cast(), len) != 0 || libc::listen(fd, 16) != 0 {
            return Err(io::Error::last_os_error());
        }
        if let Ok(cpath) = CString::new(path) {
            libc::chmod(cpath.as_ptr(), 0o600);
        }
        Ok(owned)
    }
}

fn same_user(fd: RawFd) -> bool {
    // SAFETY: SO_PEERCRED read into local ucred.
    unsafe {
        let mut cred: libc::ucred = zeroed();
        let mut len = size_of::<libc::ucred>() as libc::socklen_t;
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) == 0
            && cred.uid == libc::getuid()
    }
}

/// Sends `bytes` with one file descriptor via `SCM_RIGHTS`.
fn send_with_fd(sock: RawFd, bytes: &[u8], fd: RawFd) -> bool {
    // SAFETY: local msghdr + single SCM_RIGHTS control buffer.
    unsafe {
        let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut libc::c_void, iov_len: bytes.len() };
        let space = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize;
        let mut control = vec![0u8; space];
        let mut msg: libc::msghdr = zeroed();
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        std::ptr::copy_nonoverlapping((&raw const fd).cast::<u8>(), libc::CMSG_DATA(cmsg), size_of::<RawFd>());
        libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL) == bytes.len() as isize
    }
}

impl CodecServer {
    /// Starts the hardware codec server over `oneios-encoder` (or stand-in backends when `cfg.sim`).
    pub fn start(cfg: CodecConfig) -> Option<CodecServer> {
        let size = if cfg.pool_bytes == 0 { POOL_BYTES } else { cfg.pool_bytes };
        let pool = match Pool::create("oneios-codec-host-pool", size) {
            Ok(p) => Arc::new(p),
            Err(e) => {
                loge!("codec: host pool ({} MiB): {}", size >> 20, e);
                return None;
            }
        };
        let mem = pool.mem()?;
        if cfg.sim {
            Self::start_with_backends(
                cfg,
                pool,
                Arc::new(StubDecodeBackend::new(mem)),
                Some(Arc::new(StubBackend)),
                None,
            )
        } else {
            let helper = HelperBackend::new(&cfg.helper);
            helper.set_pool(pool.fd.as_raw_fd(), 0, pool.size);
            Self::start_with_backends(cfg, pool, helper.clone(), Some(helper.clone()), Some(helper))
        }
    }

    /// Starts the server over the stand-in decode and encode backends (host tests).
    pub fn start_stub(cfg: CodecConfig) -> Option<CodecServer> {
        Self::start(CodecConfig { sim: true, ..cfg })
    }

    #[cfg(test)]
    fn start_with(
        cfg: CodecConfig,
        pool: Arc<Pool>,
        backend: Arc<dyn DecodeBackend>,
        helper: Option<Arc<HelperBackend>>,
    ) -> Option<CodecServer> {
        let enc_backend = helper.as_ref().map(|h| h.clone() as Arc<dyn Backend>);
        Self::start_with_backends(cfg, pool, backend, enc_backend, helper)
    }

    fn start_with_backends(
        cfg: CodecConfig,
        pool: Arc<Pool>,
        backend: Arc<dyn DecodeBackend>,
        enc_backend: Option<Arc<dyn Backend>>,
        helper: Option<Arc<HelperBackend>>,
    ) -> Option<CodecServer> {
        let listener = match listen(&cfg.socket) {
            Ok(l) => l,
            Err(e) => {
                loge!("codec: cannot listen on {}: {}", cfg.socket, e);
                return None;
            }
        };
        let wake_fd = Arc::new(eventfd().ok()?);
        let stop = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(Counters::default());
        let codecs = cfg.codecs & 0x0f;
        let encode_codecs = if enc_backend.is_some() { cfg.encode_codecs & 0x03 } else { 0 };
        let dec_names: Vec<&str> =
            (0..4).filter(|i| codecs & (1 << i) != 0).map(|i| codec_name(DECODER_CODECS[i])).collect();
        let enc_names: Vec<&str> =
            (0..2).filter(|i| encode_codecs & (1 << i) != 0).map(|i| codec_name(ENCODER_CODECS[i])).collect();
        let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
        logi!(
            "codec: listening on {} (backend {}, decode [{}], encode [{}], pool {} MiB, isolated client pools)",
            cfg.socket,
            backend.name(),
            dec_names.join(" "),
            enc_names.join(" "),
            pool.size >> 20
        );
        let mut lp = Loop {
            listener,
            wake: wake_fd.clone(),
            stop: stop.clone(),
            backend,
            enc_backend,
            helper,
            alloc: PoolAlloc::new(pool.size),
            pool,
            strips: Strips::for_cpus("xh-codec-copy", cpus),
            codecs,
            encode_codecs,
            events: Arc::default(),
            conns: BTreeMap::new(),
            sessions: BTreeMap::new(),
            enc_sessions: BTreeMap::new(),
            coded_buf: vec![0u8; CODED_BUF_CAP],
            next_conn: 1,
            next_session: 1,
            counters: counters.clone(),
            window: (Instant::now(), 0, 0, 0, 0, 0, 0),
        };
        let thread = std::thread::Builder::new().name("xh-codec-link".into()).spawn(move || lp.run()).ok()?;
        Some(CodecServer { wake: wake_fd, stop, thread: Some(thread), path: cfg.socket, counters })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        wake(&self.wake);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for CodecServer {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Loop {
    fn run(&mut self) {
        loop {
            let mut fds = vec![
                libc::pollfd { fd: self.listener.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: self.wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            let ids: Vec<u64> = self.conns.keys().copied().collect();
            for id in &ids {
                let c = &self.conns[id];
                let events = libc::POLLIN | if c.tx.is_empty() { 0 } else { libc::POLLOUT };
                fds.push(libc::pollfd { fd: c.fd.as_raw_fd(), events, revents: 0 });
            }
            // Event-driven wait; 60 s timeout only drives periodic summary logging when active.
            // SAFETY: valid pollfd slice owned by this thread.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 60_000) };
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                loge!("codec: poll: {}", e);
                break;
            }
            if fds[1].revents != 0 {
                let mut v = 0u64;
                // SAFETY: drains our eventfd.
                let _ = unsafe { libc::read(self.wake.as_raw_fd(), (&raw mut v).cast(), 8) };
            }
            self.handle_events();
            self.poll_all_encoders();
            if fds[0].revents & libc::POLLIN != 0 {
                self.accept();
            }
            for (i, id) in ids.iter().enumerate() {
                let re = fds[2 + i].revents;
                if re == 0 {
                    continue;
                }
                let mut gone = re & (libc::POLLERR | libc::POLLNVAL) != 0;
                if !gone && re & (libc::POLLIN | libc::POLLHUP) != 0 {
                    gone = !self.read(*id);
                }
                if !gone && re & libc::POLLOUT != 0 {
                    gone = !self.flush(*id);
                }
                if gone {
                    self.drop_conn(*id);
                }
            }
            self.handle_events();
            self.poll_all_encoders();
            self.report(false);
        }
        let ids: Vec<u64> = self.conns.keys().copied().collect();
        for id in ids {
            self.drop_conn(id);
        }
        if let Some(h) = self.helper.take() {
            h.stop();
        }
    }

    fn accept(&mut self) {
        loop {
            // SAFETY: nonblocking accept4 on our listener.
            let fd = unsafe {
                libc::accept4(
                    self.listener.as_raw_fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                )
            };
            if fd < 0 {
                return;
            }
            // SAFETY: fresh descriptor owned by us.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            if !same_user(fd.as_raw_fd()) || self.conns.len() >= MAX_CLIENTS {
                continue;
            }
            let id = self.next_conn;
            self.next_conn += 1;
            self.conns.insert(
                id,
                Conn {
                    fd,
                    rx: Vec::new(),
                    tx: VecDeque::new(),
                    hello: false,
                    pool: None,
                    pool_alloc: PoolAlloc::new(self.pool.size),
                },
            );
        }
    }

    fn read(&mut self, id: u64) -> bool {
        let mut buf = [0u8; 64 * 1024];
        loop {
            let Some(c) = self.conns.get_mut(&id) else { return false };
            // SAFETY: read into local stack buffer.
            let n = unsafe { libc::read(c.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n == 0 {
                return false;
            }
            if n < 0 {
                let e = io::Error::last_os_error();
                return matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted);
            }
            c.rx.extend_from_slice(&buf[..n as usize]);
            loop {
                let Some(c) = self.conns.get_mut(&id) else { return false };
                if c.rx.len() < HEADER_LEN {
                    break;
                }
                let Some(h) = Header::decode(&c.rx) else { return false };
                let total = HEADER_LEN + h.len as usize;
                if c.rx.len() < total {
                    break;
                }
                let payload = c.rx[HEADER_LEN..total].to_vec();
                c.rx.drain(..total);
                if !self.message(id, h, &payload) {
                    return false;
                }
            }
        }
    }

    fn send(&mut self, id: u64, bytes: &[u8]) {
        let Some(c) = self.conns.get_mut(&id) else { return };
        c.tx.extend(bytes);
        let _ = self.flush(id);
    }

    fn flush(&mut self, id: u64) -> bool {
        let Some(c) = self.conns.get_mut(&id) else { return false };
        while !c.tx.is_empty() {
            let (a, _) = c.tx.as_slices();
            // SAFETY: send from queued slice with MSG_NOSIGNAL.
            let n = unsafe { libc::send(c.fd.as_raw_fd(), a.as_ptr().cast(), a.len(), libc::MSG_NOSIGNAL) };
            if n < 0 {
                let e = io::Error::last_os_error();
                return matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted);
            }
            c.tx.drain(..n as usize);
        }
        true
    }

    fn message(&mut self, id: u64, h: Header, p: &[u8]) -> bool {
        let u = |at: usize| p.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
        if h.kind != MSG_HELLO && !self.conns.get(&id).is_some_and(|c| c.hello) {
            return false;
        }
        match h.kind {
            MSG_HELLO => {
                if h.session != 0 || p.len() != 4 || u(0) != Some(VERSION) || self.conns[&id].hello {
                    return false;
                }
                let client_pool = match Pool::create(&format!("oneios-codec-client-{id}"), self.pool.size) {
                    Ok(pool) => pool,
                    Err(e) => {
                        loge!("codec: client {id} isolated pool: {e}");
                        return false;
                    }
                };
                let ro_fd = match client_pool.readonly_fd() {
                    Ok(fd) => fd,
                    Err(e) => {
                        loge!("codec: client {id} readonly pool fd: {e}");
                        return false;
                    }
                };
                let mut reply = Vec::with_capacity(32);
                reply.extend_from_slice(&VERSION.to_le_bytes());
                reply.extend_from_slice(&self.codecs.to_le_bytes());
                reply.extend_from_slice(&client_pool.size.to_le_bytes());
                reply.extend_from_slice(self.backend.name().as_bytes());
                let m = message_with_flags(MSG_HELLO_REPLY, (self.encode_codecs & 0x03) as u16, 0, &reply);
                let c = self.conns.get_mut(&id).unwrap();
                if !send_with_fd(c.fd.as_raw_fd(), &m, ro_fd.as_raw_fd()) {
                    return false;
                }
                c.pool = Some(client_pool);
                c.hello = true;
            }
            MSG_OPEN => {
                let (Some(codec), Some(w), Some(hgt)) = (u(0), u(4), u(8)) else { return false };
                let (session, err) = self.open_decode(id, codec as usize, w, hgt);
                let mut reply = [0u8; 8];
                reply[0..4].copy_from_slice(&h.session.to_le_bytes());
                reply[4..8].copy_from_slice(&err.to_le_bytes());
                self.send(id, &message(MSG_OPENED, session, &reply));
            }
            MSG_FEED => {
                let Some(pts) = p.get(0..8).map(|b| i64::from_le_bytes(b.try_into().unwrap())) else { return false };
                if let Some(s) = self.sessions.get_mut(&h.session).filter(|s| s.conn == id) {
                    s.fed += 1;
                    self.counters.fed.fetch_add(1, Ordering::Relaxed);
                    if s.decoder.feed(&p[8..], pts).is_err() {
                        let m = FrameMsg { pts, error: 1, ..FrameMsg::default() };
                        s.dropped += 1;
                        self.counters.dropped.fetch_add(1, Ordering::Relaxed);
                        self.send(id, &message(MSG_FRAME, h.session, &m.encode()));
                    }
                }
            }
            MSG_RELEASE => {
                let Some(index) = u(0) else { return false };
                self.release(id, h.session, index as usize);
            }
            MSG_DRAIN | MSG_RESTART => {
                if let Some(s) = self.sessions.get_mut(&h.session).filter(|s| s.conn == id) {
                    let r = if h.kind == MSG_DRAIN { s.decoder.drain() } else { s.decoder.restart() };
                    if r.is_err() && h.kind == MSG_DRAIN {
                        self.send(id, &message(MSG_EOS, h.session, &[]));
                    }
                }
            }
            MSG_CLOSE => self.close_decode(h.session, Some(id)),
            MSG_ENC_OPEN => {
                let Some(req) = EncOpenMsg::decode(p) else { return false };
                let (session, err, coding) = self.open_encode(id, req);
                let mut reply = [0u8; 12];
                reply[0..4].copy_from_slice(&h.session.to_le_bytes());
                reply[4..8].copy_from_slice(&err.to_le_bytes());
                reply[8..12].copy_from_slice(&coding.to_le_bytes());
                self.send(id, &message(MSG_ENC_OPENED, session, &reply));
            }
            MSG_ENC_FEED => {
                if p.len() < 12 {
                    return false;
                }
                let pts_us = i64::from_le_bytes(p[0..8].try_into().unwrap());
                let flags = u32::from_le_bytes(p[8..12].try_into().unwrap());
                let force_key = (flags & 1) != 0;
                if let Some(s) = self.enc_sessions.get_mut(&h.session).filter(|s| s.conn == id) {
                    s.fed += 1;
                    s.sync_requests += u32::from(force_key);
                    self.counters.encode_fed.fetch_add(1, Ordering::Relaxed);
                    if s.encoder.feed(&p[12..], pts_us, force_key).is_err() {
                        self.send(id, &message(MSG_ENC_ERROR, h.session, &ERR_ENCODER_FAILED.to_le_bytes()));
                    } else {
                        self.poll_encoder(h.session);
                    }
                }
            }
            MSG_ENC_DRAIN => {
                if let Some(s) = self.enc_sessions.get_mut(&h.session).filter(|s| s.conn == id) {
                    s.draining = true;
                    if s.encoder.drain().is_err() {
                        s.draining = false;
                        self.send(id, &message(MSG_ENC_ERROR, h.session, &ERR_ENCODER_FAILED.to_le_bytes()));
                    } else {
                        self.poll_encoder(h.session);
                    }
                }
            }
            MSG_ENC_SET_BITRATE => {
                let Some(bitrate_bps) = u(0) else { return false };
                if let Some(s) = self.enc_sessions.get_mut(&h.session).filter(|s| s.conn == id) {
                    if s.encoder.set_bitrate(bitrate_bps).is_err() {
                        self.send(id, &message(MSG_ENC_ERROR, h.session, &ERR_ENCODER_FAILED.to_le_bytes()));
                    } else {
                        s.bitrate_changes += 1;
                    }
                }
            }
            MSG_ENC_CLOSE => self.close_encode(h.session, Some(id)),
            _ => return false,
        }
        true
    }

    fn next_session_id(&mut self) -> u32 {
        let session = self.next_session;
        self.next_session = self.next_session.wrapping_add(1).max(1);
        session
    }

    fn open_decode(&mut self, conn: u64, codec: usize, width: u32, height: u32) -> (u32, i32) {
        if codec >= 4 || self.codecs & (1 << codec) == 0 {
            return (0, ERR_NO_CODEC);
        }
        if self.sessions.len() + self.enc_sessions.len() >= MAX_SESSIONS {
            return (0, ERR_NO_MEMORY);
        }
        let session = self.next_session_id();
        let events = self.events.clone();
        let waker = self.wake.clone();
        let sink: DecodeSink = Arc::new(move |e| {
            events.lock().unwrap_or_else(|p| p.into_inner()).push_back((session, e));
            wake(&waker);
        });
        let Some(decoder) = self.backend.open_decoder(DECODER_CODECS[codec], width, height, sink) else {
            loge!("codec: the {} decoder refused {}x{}", self.backend.name(), width, height);
            return (0, ERR_REFUSED);
        };
        self.counters.sessions.fetch_add(1, Ordering::Relaxed);
        logi!("codec: session {} open: decode {} {}x{}", session, codec_name(DECODER_CODECS[codec]), width, height);
        self.sessions.insert(
            session,
            Sess {
                conn,
                decoder,
                codec,
                layout: None,
                host_gen: 0,
                host_bufs: Vec::new(),
                quarantined_host: Vec::new(),
                client_bufs: Vec::new(),
                fed: 0,
                pictures: 0,
                dropped: 0,
                us_sum: 0,
                us_max: 0,
            },
        );
        (session, 0)
    }

    fn open_encode(&mut self, conn: u64, req: EncOpenMsg) -> (u32, i32, u32) {
        let codec = req.codec as usize;
        if codec >= ENCODER_CODECS.len() || self.encode_codecs & (1 << codec) == 0 {
            return (0, ERR_NO_ENCODER, 0);
        }
        if req.input_fourcc != MEDIA_PIXFMT_NV12 && req.input_fourcc != MEDIA_PIXFMT_P010 {
            return (0, ERR_BAD_PARAM, 0);
        }
        if req.width == 0 || req.height == 0 || (req.width & 1) != 0 || (req.height & 1) != 0 {
            return (0, ERR_BAD_PARAM, 0);
        }
        if self.sessions.len() + self.enc_sessions.len() >= MAX_SESSIONS {
            return (0, ERR_NO_MEMORY, 0);
        }
        let Some(enc_backend) = self.enc_backend.as_ref() else {
            return (0, ERR_NO_ENCODER, 0);
        };
        let cfg = req.encoder_config();
        let Some(mut encoder) =
            enc_backend.open_with_config(ENCODER_CODECS[codec], req.input_fourcc, req.width, req.height, &cfg)
        else {
            loge!(
                "codec: the {} encoder refused {} {}x{}",
                enc_backend.name(),
                codec_name(ENCODER_CODECS[codec]),
                req.width,
                req.height
            );
            return (0, ERR_ENCODER_FAILED, 0);
        };
        let waker = self.wake.clone();
        let _ = encoder.wakes(Arc::new(move || wake(&waker)));
        let coding = encoder.coding() as u32;
        let session = self.next_session_id();
        self.counters.encode_sessions.fetch_add(1, Ordering::Relaxed);
        logi!(
            "codec: session {} open: encode {} {}x{} ({}) requested {:?} bps={} fps={} gop={:?}",
            session,
            codec_name(ENCODER_CODECS[codec]),
            req.width,
            req.height,
            encoder.coding().text(),
            cfg.bitrate_mode,
            cfg.bitrate_bps,
            cfg.fps,
            cfg.gop_frames
        );
        self.enc_sessions.insert(
            session,
            EncSess {
                conn,
                encoder,
                codec,
                width: req.width,
                height: req.height,
                fed: 0,
                coded: 0,
                sync_requests: 0,
                bitrate_changes: 0,
                draining: false,
            },
        );
        (session, 0, coding)
    }

    fn poll_all_encoders(&mut self) {
        let ids: Vec<u32> = self.enc_sessions.keys().copied().collect();
        for id in ids {
            self.poll_encoder(id);
        }
    }

    fn poll_encoder(&mut self, session: u32) {
        let mut out_msgs: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut saw_coded = 0u32;
        if let Some(s) = self.enc_sessions.get_mut(&session) {
            loop {
                match s.encoder.poll(&mut self.coded_buf) {
                    Ok(p) => {
                        if p.bytes > 0 {
                            let flags = u32::from(p.key) | (u32::from(p.eos) << 1);
                            let head = EncCodedHead { pts_us: p.pts_us, flags };
                            let mut payload = Vec::with_capacity(EncCodedHead::LEN + p.bytes);
                            payload.extend_from_slice(&head.encode());
                            payload.extend_from_slice(&self.coded_buf[..p.bytes]);
                            out_msgs.push((s.conn, message(MSG_ENC_CODED, session, &payload)));
                            s.coded += 1;
                            saw_coded += 1;
                        }
                        if p.eos {
                            s.draining = false;
                            out_msgs.push((s.conn, message(MSG_ENC_EOS, session, &[])));
                            break;
                        }
                        if p.bytes == 0 {
                            break;
                        }
                    }
                    Err(_) => {
                        s.draining = false;
                        out_msgs.push((s.conn, message(MSG_ENC_ERROR, session, &ERR_ENCODER_FAILED.to_le_bytes())));
                        break;
                    }
                }
            }
        }
        if saw_coded > 0 {
            self.counters.encode_coded.fetch_add(saw_coded, Ordering::Relaxed);
        }
        for (conn, bytes) in out_msgs {
            self.send(conn, &bytes);
        }
    }

    fn release(&mut self, conn_id: u64, session: u32, index: usize) {
        let release_range = {
            let Some(s) = self.sessions.get_mut(&session).filter(|s| s.conn == conn_id) else { return };
            let Some(b) = s.client_bufs.get_mut(index).filter(|b| b.held && !b.gone) else { return };
            b.held = false;
            if b.retired {
                b.gone = true;
                Some((b.offset, b.size))
            } else {
                None
            }
        };
        if let Some((offset, size)) = release_range {
            if let Some(c) = self.conns.get_mut(&conn_id) {
                if let Some(pool) = c.pool.as_ref() {
                    pool.punch_hole(offset, size);
                }
                c.pool_alloc.release(offset, size);
            }
        }
    }

    fn release_quarantined_host(&mut self, session: u32) {
        let ranges = {
            let Some(s) = self.sessions.get_mut(&session) else { return };
            std::mem::take(&mut s.quarantined_host)
        };
        for (offset, size) in ranges {
            self.alloc.release(offset, size);
        }
    }

    fn close_decode(&mut self, session: u32, conn: Option<u64>) {
        if conn.is_some_and(|c| self.sessions.get(&session).is_some_and(|s| s.conn != c)) {
            return;
        }
        let Some(s) = self.sessions.remove(&session) else { return };
        // Drop the decoder first so no helper callback can touch host pool slices anymore.
        drop(s.decoder);
        for b in &s.host_bufs {
            self.alloc.release(b.offset, b.size);
        }
        for (offset, size) in s.quarantined_host {
            self.alloc.release(offset, size);
        }
        if let Some(c) = self.conns.get_mut(&s.conn) {
            for b in s.client_bufs.iter().filter(|b| !b.gone) {
                if let Some(pool) = c.pool.as_ref() {
                    pool.punch_hole(b.offset, b.size);
                }
                c.pool_alloc.release(b.offset, b.size);
            }
        }
        let avg = if s.pictures != 0 { s.us_sum / u64::from(s.pictures) } else { 0 };
        logi!(
            "codec: session {} closed: decode {}, fed {}, pictures {}, dropped {}, decode avg {} us max {} us",
            session,
            codec_name(DECODER_CODECS[s.codec]),
            s.fed,
            s.pictures,
            s.dropped,
            avg,
            s.us_max
        );
    }

    fn close_encode(&mut self, session: u32, conn: Option<u64>) {
        if conn.is_some_and(|c| self.enc_sessions.get(&session).is_some_and(|s| s.conn != c)) {
            return;
        }
        let Some(s) = self.enc_sessions.remove(&session) else { return };
        drop(s.encoder);
        logi!(
            "codec: session {} closed: encode {} {}x{}, fed {}, coded {}, sync requests {}, bitrate changes {}",
            session,
            codec_name(ENCODER_CODECS[s.codec]),
            s.width,
            s.height,
            s.fed,
            s.coded,
            s.sync_requests,
            s.bitrate_changes
        );
    }

    fn drop_conn(&mut self, id: u64) {
        let dec_ids: Vec<u32> = self.sessions.iter().filter(|(_, s)| s.conn == id).map(|(k, _)| *k).collect();
        for s in dec_ids {
            self.close_decode(s, None);
        }
        let enc_ids: Vec<u32> = self.enc_sessions.iter().filter(|(_, s)| s.conn == id).map(|(k, _)| *k).collect();
        for s in enc_ids {
            self.close_encode(s, None);
        }
        self.conns.remove(&id);
    }

    fn handle_events(&mut self) {
        loop {
            let next = self.events.lock().unwrap_or_else(|p| p.into_inner()).pop_front();
            let Some((session, event)) = next else { return };
            let Some(conn_id) = self.sessions.get(&session).map(|s| s.conn) else { continue };
            match event {
                DecEvent::Format(layout) => self.format(session, layout),
                DecEvent::Frame { index, bytes, pts, error, decode_us, .. } => {
                    self.handle_decode_frame(conn_id, session, index as usize, bytes, pts, error, decode_us);
                }
                DecEvent::Eos => {
                    // Causal fence: EOS arrives only after all pre-reset frames and DEC_MSG_RESET complete.
                    self.release_quarantined_host(session);
                    self.send(conn_id, &message(MSG_EOS, session, &[]));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_decode_frame(
        &mut self,
        conn_id: u64,
        session: u32,
        host_index: usize,
        bytes: u32,
        pts: i64,
        error: bool,
        decode_us: u32,
    ) {
        let (layout, host_offset, host_size, is_stale) = {
            let Some(s) = self.sessions.get(&session) else { return };
            let layout = s.layout.unwrap_or_default();
            let expected = layout.bytes();
            let Some(hb) = s.host_bufs.get(host_index) else {
                self.counters.stale_dropped.fetch_add(1, Ordering::Relaxed);
                return;
            };
            // If old-generation host buffers are still quarantined waiting for DEC_MSG_RESET acknowledgment
            // and a frame arrives with a payload size that does not match the new generation's layout,
            // it belongs to a pre-reset buffer in flight: drop it without releasing the quarantine yet.
            let stale = !error && bytes > 0 && !s.quarantined_host.is_empty() && u64::from(bytes) != expected;
            (layout, hb.offset, hb.size, stale)
        };
        if is_stale {
            self.counters.stale_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // Causal fence: once a frame matching the new generation's layout arrives, the helper has
        // processed DEC_MSG_RESET and moved onto new-generation CAPTURE buffers.
        if !error && bytes > 0 {
            self.release_quarantined_host(session);
        }

        let bad = error || bytes == 0;
        if bad {
            let s = self.sessions.get_mut(&session).unwrap();
            s.dropped += 1;
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            s.decoder.capture(host_index as u32, host_offset, host_size);
            let m = FrameMsg {
                index: host_index as u32,
                bytes,
                pts,
                offset: 0,
                error: 1,
                decode_us,
                width: layout.width,
                height: layout.height,
                stride: layout.stride,
            };
            self.send(conn_id, &message(MSG_FRAME, session, &m.encode()));
            return;
        }

        // Choose a free client slot (preserving `host_index` when available for wire-index stability).
        let client_slot = {
            let s = self.sessions.get_mut(&session).unwrap();
            let chosen = if s
                .client_bufs
                .get(host_index)
                .is_some_and(|b| !b.held && !b.retired && !b.gone && b.size >= u64::from(bytes))
            {
                Some(host_index)
            } else {
                s.client_bufs.iter().position(|b| !b.held && !b.retired && !b.gone && b.size >= u64::from(bytes))
            };
            chosen.map(|idx| {
                let b = &mut s.client_bufs[idx];
                b.held = true;
                (idx, b.offset)
            })
        };

        let Some((client_idx, client_offset)) = client_slot else {
            let s = self.sessions.get_mut(&session).unwrap();
            s.dropped += 1;
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            s.decoder.capture(host_index as u32, host_offset, host_size);
            let m = FrameMsg {
                index: host_index as u32,
                bytes: 0,
                pts,
                offset: 0,
                error: 1,
                decode_us,
                width: layout.width,
                height: layout.height,
                stride: layout.stride,
            };
            self.send(conn_id, &message(MSG_FRAME, session, &m.encode()));
            return;
        };

        // Transfer decoded pixels from private host pool -> client's isolated pool using parallel row strips,
        // then immediately return the host pool buffer to MediaCodec so a slow guest never starves the decoder.
        let copy_ok = if let Some(c) = self.conns.get(&conn_id) {
            if let Some(client_pool) = c.pool.as_ref() {
                // SAFETY: `host_offset` is exclusively held by us until `s.decoder.capture` below;
                // `client_offset` is exclusively held by us until `MSG_FRAME` is sent below.
                unsafe {
                    match (
                        self.pool.slice_ro(host_offset, bytes as usize),
                        client_pool.slice_rw(client_offset, bytes as usize),
                    ) {
                        (Some(src), Some(dst)) => {
                            copy_picture_parallel(&self.strips, src, dst, layout);
                            true
                        }
                        _ => false,
                    }
                }
            } else {
                false
            }
        } else {
            false
        };

        let s = self.sessions.get_mut(&session).unwrap();
        // Always return the host CAPTURE buffer to the decoder immediately after the parallel strip copy.
        s.decoder.capture(host_index as u32, host_offset, host_size);

        if !copy_ok {
            if let Some(b) = s.client_bufs.get_mut(client_idx) {
                b.held = false;
            }
            s.dropped += 1;
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            let m = FrameMsg {
                index: client_idx as u32,
                bytes: 0,
                pts,
                offset: 0,
                error: 1,
                decode_us,
                width: layout.width,
                height: layout.height,
                stride: layout.stride,
            };
            self.send(conn_id, &message(MSG_FRAME, session, &m.encode()));
            return;
        }

        s.pictures += 1;
        s.us_sum += u64::from(decode_us);
        s.us_max = s.us_max.max(decode_us);
        self.counters.pictures.fetch_add(1, Ordering::Relaxed);
        self.window.5 = self.window.5.max(decode_us);
        self.window.4 += u64::from(decode_us);

        let m = FrameMsg {
            index: client_idx as u32,
            bytes,
            pts,
            offset: client_offset,
            error: 0,
            decode_us,
            width: layout.width,
            height: layout.height,
            stride: layout.stride,
        };
        self.send(conn_id, &message(MSG_FRAME, session, &m.encode()));
    }

    /// Reconfigures CAPTURE buffers on a new decoded picture layout.
    ///
    /// - Host pool slices from the previous generation are quarantined (never freed immediately) until the
    ///   helper's causal fence proves `DEC_MSG_RESET` has taken effect.
    /// - Client pool slices still held by the guest keep their wire index and isolated pool range until
    ///   `MSG_RELEASE` arrives.
    fn format(&mut self, session: u32, layout: CapLayout) {
        let size = layout.bytes();
        let conn_id = {
            let s = self.sessions.get_mut(&session).unwrap();
            s.decoder.reset_capture();
            s.host_gen = s.host_gen.wrapping_add(1);
            for old in s.host_bufs.drain(..) {
                s.quarantined_host.push((old.offset, old.size));
            }
            s.layout = Some(layout);
            s.conn
        };

        // Allocate fresh private host pool slices for the new generation.
        let mut host_given = 0usize;
        {
            let s = self.sessions.get_mut(&session).unwrap();
            for i in 0..CAPTURE_BUFFERS {
                let Some(at) = self.alloc.alloc(size) else { break };
                s.host_bufs.push(HostBuf { offset: at, size });
                s.decoder.capture(i as u32, at, size);
                host_given += 1;
            }
        }

        // Reconfigure the client's isolated pool slots while keeping held buffers' indices alive.
        let mut client_given = 0usize;
        let mut client_free_ranges = Vec::new();
        {
            let s = self.sessions.get_mut(&session).unwrap();
            for b in s.client_bufs.iter_mut().filter(|b| !b.gone) {
                if b.held {
                    b.retired = true;
                } else {
                    b.gone = true;
                    client_free_ranges.push((b.offset, b.size));
                }
            }
            while s.client_bufs.last().is_some_and(|b| b.gone) {
                s.client_bufs.pop();
            }
        }
        if let Some(c) = self.conns.get_mut(&conn_id) {
            for (offset, old_size) in client_free_ranges {
                if let Some(pool) = c.pool.as_ref() {
                    pool.punch_hole(offset, old_size);
                }
                c.pool_alloc.release(offset, old_size);
            }
            let s = self.sessions.get_mut(&session).unwrap();
            for _ in 0..CAPTURE_BUFFERS {
                let Some(at) = c.pool_alloc.alloc(size) else { break };
                let idx = s.client_bufs.iter().position(|b| b.gone).unwrap_or(s.client_bufs.len());
                let b = ClientBuf { offset: at, size, held: false, retired: false, gone: false };
                if idx == s.client_bufs.len() {
                    s.client_bufs.push(b);
                } else {
                    s.client_bufs[idx] = b;
                }
                client_given += 1;
            }
        }

        let given = host_given.min(client_given);
        if given < 2 {
            loge!(
                "codec: session {}: only {} buffers of {} KiB in pool ({} of {} MiB host used)",
                session,
                given,
                size >> 10,
                self.alloc.used() >> 20,
                self.pool.size >> 20
            );
        }
        logi!(
            "codec: session {} pictures {}x{} stride {}, {} buffers (gen {})",
            session,
            layout.width,
            layout.height,
            layout.stride,
            given,
            self.sessions[&session].host_gen
        );
    }

    fn report(&mut self, force: bool) {
        let (at, fed0, pic0, drop0, ..) = self.window;
        if !force && at.elapsed().as_secs() < 60 {
            return;
        }
        let c = &self.counters;
        let (fed, pic, dropped) =
            (c.fed.load(Ordering::Relaxed), c.pictures.load(Ordering::Relaxed), c.dropped.load(Ordering::Relaxed));
        if fed != fed0 || pic != pic0 || dropped != drop0 {
            let n = pic - pic0;
            let avg = if n != 0 { self.window.4 / u64::from(n) } else { 0 };
            logi!(
                "codec: 60 s: sessions {}, fed {}, pictures {}, dropped {}, decode avg {} us max {} us, pool used {} of {} MiB",
                self.sessions.len(),
                fed - fed0,
                n,
                dropped - drop0,
                avg,
                self.window.5,
                self.alloc.used() >> 20,
                self.pool.size >> 20
            );
        }
        self.window = (Instant::now(), fed, pic, dropped, 0, 0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    fn path(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("oneios-codec-{}-{}", std::process::id(), name));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("codec.sock").display().to_string()
    }

    fn server(name: &str, codecs: u32) -> CodecServer {
        CodecServer::start_stub(CodecConfig {
            socket: path(name),
            codecs,
            encode_codecs: DEFAULT_ENCODE_CODECS,
            pool_bytes: 64 << 20,
            ..CodecConfig::default()
        })
        .expect("the server starts")
    }

    struct Peer {
        s: UnixStream,
        pool: Option<OwnedFd>,
        encode_codecs: u16,
    }

    impl Peer {
        fn connect(path: &str) -> Peer {
            let s = UnixStream::connect(path).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            Peer { s, pool: None, encode_codecs: 0 }
        }

        fn send(&mut self, kind: u16, session: u32, payload: &[u8]) {
            self.s.write_all(&message(kind, session, payload)).unwrap();
        }

        fn recv(&mut self) -> (Header, Vec<u8>) {
            let mut h = [0u8; HEADER_LEN];
            self.s.read_exact(&mut h).unwrap();
            let h = Header::decode(&h).unwrap();
            let mut p = vec![0u8; h.len as usize];
            self.s.read_exact(&mut p).unwrap();
            (h, p)
        }

        fn hello(&mut self) -> (u32, u64) {
            self.hello_with_backend("stand-in")
        }

        fn hello_with_backend(&mut self, backend: &str) -> (u32, u64) {
            self.send(MSG_HELLO, 0, &VERSION.to_le_bytes());
            let fd = self.s.as_raw_fd();
            let mut buf = [0u8; 256];
            // SAFETY: recvmsg into local buffers with room for one SCM_RIGHTS fd.
            let (n, got) = unsafe {
                let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
                let space = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize;
                let mut control = vec![0u8; space];
                let mut msg: libc::msghdr = zeroed();
                msg.msg_iov = &raw mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = control.as_mut_ptr().cast();
                msg.msg_controllen = space as _;
                let n = libc::recvmsg(fd, &mut msg, 0);
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                let mut got: RawFd = -1;
                if !cmsg.is_null() && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    std::ptr::copy_nonoverlapping(libc::CMSG_DATA(cmsg), (&raw mut got).cast::<u8>(), 4);
                }
                (n, got)
            };
            assert!(n >= (HEADER_LEN + 16) as isize, "a whole reply");
            assert!(got >= 0, "the pool's descriptor came with it");
            // SAFETY: the descriptor the reply carried.
            self.pool = Some(unsafe { OwnedFd::from_raw_fd(got) });
            let h = Header::decode(&buf).unwrap();
            assert_eq!(h.kind, MSG_HELLO_REPLY);
            self.encode_codecs = h.flags;
            let p = &buf[HEADER_LEN..HEADER_LEN + h.len as usize];
            assert_eq!(u32::from_le_bytes(p[0..4].try_into().unwrap()), VERSION);
            assert_eq!(&p[16..], backend.as_bytes());
            (u32::from_le_bytes(p[4..8].try_into().unwrap()), u64::from_le_bytes(p[8..16].try_into().unwrap()))
        }

        fn open(&mut self, codec: u32, w: u32, h: u32) -> (u32, i32) {
            let mut p = Vec::new();
            for v in [codec, w, h] {
                p.extend_from_slice(&v.to_le_bytes());
            }
            self.send(MSG_OPEN, 77, &p);
            let (h, p) = self.recv();
            assert_eq!(h.kind, MSG_OPENED);
            assert_eq!(u32::from_le_bytes(p[0..4].try_into().unwrap()), 77, "the tag comes back");
            (h.session, i32::from_le_bytes(p[4..8].try_into().unwrap()))
        }

        fn feed(&mut self, session: u32, pts: i64, data: &[u8]) {
            let mut p = pts.to_le_bytes().to_vec();
            p.extend_from_slice(data);
            self.send(MSG_FEED, session, &p);
        }

        fn open_encode(&mut self, req: EncOpenMsg) -> (u32, i32, u32) {
            self.send(MSG_ENC_OPEN, 88, &req.encode());
            let (h, p) = self.recv();
            assert_eq!(h.kind, MSG_ENC_OPENED);
            assert_eq!(u32::from_le_bytes(p[0..4].try_into().unwrap()), 88);
            (
                h.session,
                i32::from_le_bytes(p[4..8].try_into().unwrap()),
                u32::from_le_bytes(p[8..12].try_into().unwrap()),
            )
        }

        fn feed_encode(&mut self, session: u32, pts_us: i64, force_key: bool, nv12: &[u8]) {
            let mut p = Vec::with_capacity(12 + nv12.len());
            p.extend_from_slice(&pts_us.to_le_bytes());
            p.extend_from_slice(&u32::from(force_key).to_le_bytes());
            p.extend_from_slice(nv12);
            self.send(MSG_ENC_FEED, session, &p);
        }
    }

    #[test]
    fn the_wire_round_trips() {
        let h = Header { kind: MSG_FRAME, flags: 3, session: 9, len: 44 };
        assert_eq!(Header::decode(&h.encode()), Some(h));
        let mut bad = h.encode();
        bad[0] = b'X';
        assert_eq!(Header::decode(&bad), None);
        let big = Header { len: (MAX_PAYLOAD + 1) as u32, ..h };
        assert_eq!(Header::decode(&big.encode()), None);
        let f = FrameMsg {
            index: 3,
            bytes: 100,
            pts: -5,
            offset: 1 << 33,
            error: 0,
            decode_us: 7,
            width: 1920,
            height: 1080,
            stride: 1920,
        };
        assert_eq!(FrameMsg::decode(&f.encode()), Some(f));

        let eo = EncOpenMsg {
            codec: 1,
            input_fourcc: MEDIA_PIXFMT_P010,
            width: 1920,
            height: 1080,
            bitrate_bps: 8_000_000,
            gop_frames: 60,
            fps: 30,
            bitrate_mode: BitrateMode::Vbr as u32,
            prepend_headers: 2,
        };
        assert_eq!(EncOpenMsg::decode(&eo.encode()), Some(eo));
        let cfg = eo.encoder_config();
        assert_eq!(cfg.bitrate_bps, 8_000_000);
        assert_eq!(cfg.gop_frames, Some(60));
        assert_eq!(cfg.fps, 30);
        assert_eq!(cfg.bitrate_mode, BitrateMode::Vbr);
        assert_eq!(cfg.prepend_headers, Some(true));

        let ch = EncCodedHead { pts_us: 123_456, flags: 3 };
        assert_eq!(EncCodedHead::decode(&ch.encode()), Some(ch));
    }

    #[test]
    fn the_pool_is_first_fit_and_coalesces() {
        let mut a = PoolAlloc::new(64 << 10);
        let x = a.alloc(5000).unwrap();
        let y = a.alloc(4096).unwrap();
        let z = a.alloc(4096).unwrap();
        assert_eq!((x, y, z), (0, 8192, 12288));
        assert_eq!(a.used(), 16384);
        a.release(y, 4096);
        assert_eq!(a.alloc(4000), Some(8192), "the hole is reused first");
        a.release(8192, 4096);
        a.release(x, 5000);
        a.release(z, 4096);
        assert_eq!(a.used(), 0);
        assert_eq!(a.free, vec![(0, 64 << 10)], "every range coalesced back into one");
        assert_eq!(a.alloc(128 << 10), None);
    }

    #[test]
    fn capabilities_come_with_the_pool() {
        let srv = server("caps", 0xf);
        let mut p = Peer::connect(&srv.path);
        let (codecs, pool) = p.hello();
        assert_eq!(codecs, 0xf, "H.264, HEVC, VP9 and AV1");
        assert_eq!(p.encode_codecs, 0x3, "H.264 and HEVC encode advertised in header flags");
        assert_eq!(pool, 64 << 20);
        let srv2 = server("caps2", 0x3);
        let mut q = Peer::connect(&srv2.path);
        assert_eq!(q.hello().0, 0x3, "decoder-codecs= limits the list");
        assert_eq!(q.open(2, 640, 360).1, ERR_NO_CODEC, "VP9 left out is refused");
    }

    #[test]
    fn a_session_decodes_into_the_pool_and_drains() {
        let srv = server("session", 0xf);
        let mut p = Peer::connect(&srv.path);
        p.hello();
        let (session, err) = p.open(0, 64, 48);
        assert_eq!(err, 0);
        assert_ne!(session, 0);
        p.feed(session, 100, &[1, 2, 3]);
        p.feed(session, 101, &[4, 5]);
        let (h, f) = p.recv();
        assert_eq!((h.kind, h.session), (MSG_FRAME, session));
        let f = FrameMsg::decode(&f).unwrap();
        assert_eq!((f.pts, f.error, f.width, f.height), (100, 0, 64, 48));
        assert!(f.bytes > 0 && f.stride >= 64);
        let fd = p.pool.as_ref().unwrap().as_raw_fd();
        let mut px = [0u8; 1];
        // SAFETY: pread into a local byte.
        assert_eq!(unsafe { libc::pread(fd, px.as_mut_ptr().cast(), 1, f.offset as libc::off_t) }, 1);
        assert_eq!(px[0], 6);
        p.send(MSG_RELEASE, session, &f.index.to_le_bytes());
        p.send(MSG_DRAIN, session, &[]);
        let (h, f2) = p.recv();
        assert_eq!(h.kind, MSG_FRAME);
        assert_eq!(FrameMsg::decode(&f2).unwrap().pts, 101);
        let (h, _) = p.recv();
        assert_eq!(h.kind, MSG_EOS);
        p.send(MSG_RESTART, session, &[]);
        p.send(MSG_CLOSE, session, &[]);
        p.feed(session, 102, &[9]);
        let (s2, err) = p.open(1, 32, 32);
        assert_eq!(err, 0);
        assert_ne!(s2, session);
        assert_eq!(srv.counters.sessions.load(Ordering::Relaxed), 2);
        assert_eq!(srv.counters.pictures.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn clients_get_isolated_readonly_pools() {
        let srv = server("isolated-pools", 0xf);
        let mut a = Peer::connect(&srv.path);
        let mut b = Peer::connect(&srv.path);
        a.hello();
        b.hello();

        // Each client receives a distinct memfd inode and cannot map it writable when /proc/self/fd is available.
        let fd_a = a.pool.as_ref().unwrap().as_raw_fd();
        let fd_b = b.pool.as_ref().unwrap().as_raw_fd();
        // SAFETY: fstat on our own valid fds.
        let (ino_a, ino_b) = unsafe {
            let (mut sa, mut sb): (libc::stat, libc::stat) = (zeroed(), zeroed());
            assert_eq!(libc::fstat(fd_a, &mut sa), 0);
            assert_eq!(libc::fstat(fd_b, &mut sb), 0);
            (sa.st_ino, sb.st_ino)
        };
        assert_ne!(ino_a, ino_b, "clients must receive separate isolated pool memfds");

        if std::path::Path::new("/proc/self/fd").is_dir() {
            // SAFETY: attempting MAP_SHARED PROT_WRITE on an O_RDONLY memfd must fail with EACCES.
            let mapped = unsafe {
                libc::mmap(std::ptr::null_mut(), 4096, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd_a, 0)
            };
            assert_eq!(mapped, libc::MAP_FAILED, "client pool fd must be read-only");
        }

        // Decode distinct luma byte in client A and verify client B's pool at the same offset does NOT see it.
        let (sa, 0) = a.open(0, 64, 48) else { panic!("open a") };
        a.feed(sa, 1, &[42]);
        a.feed(sa, 2, &[99]);
        let (_, f_bytes) = a.recv();
        let fa = FrameMsg::decode(&f_bytes).unwrap();
        let mut px_a = [0u8; 1];
        let mut px_b = [0u8; 1];
        // SAFETY: pread from each client's own pool fd.
        unsafe {
            assert_eq!(libc::pread(fd_a, px_a.as_mut_ptr().cast(), 1, fa.offset as libc::off_t), 1);
            assert_eq!(libc::pread(fd_b, px_b.as_mut_ptr().cast(), 1, fa.offset as libc::off_t), 1);
        }
        assert_eq!(px_a[0], 42);
        assert_eq!(px_b[0], 0, "client B must never observe client A's decoded pixels");
    }

    struct ChangingFormat;

    impl DecodeBackend for ChangingFormat {
        fn name(&self) -> &'static str {
            "changing-format-test"
        }

        fn open_decoder(&self, _: u32, _: u32, _: u32, sink: DecodeSink) -> Option<Box<dyn Decoder>> {
            sink(DecEvent::Format(CapLayout { width: 64, height: 64, stride: 64 }));
            Some(Box::new(ChangingDecoder { sink, captures: Vec::new() }))
        }
    }

    struct ChangingDecoder {
        sink: DecodeSink,
        captures: Vec<u32>,
    }

    impl Decoder for ChangingDecoder {
        fn feed(&mut self, _: &[u8], pts: i64) -> Result<(), i32> {
            let (index, width, height) = match pts {
                1 => (1, 64, 64),
                2 => {
                    (self.sink)(DecEvent::Format(CapLayout { width: 128, height: 64, stride: 128 }));
                    return Ok(());
                }
                99 => {
                    // Simulate a stale in-flight frame from old 64x64 geometry arriving right after Format(128x64).
                    (self.sink)(DecEvent::Frame {
                        index: 1,
                        bytes: 64 * (64 + 32),
                        pts: 99,
                        error: false,
                        decode_us: 3,
                        wait_us: 0,
                        place_us: 0,
                    });
                    return Ok(());
                }
                _ => (0, 128, 64),
            };
            let at = self.captures.iter().position(|i| *i == index).ok_or(libc::EINVAL)?;
            self.captures.remove(at);
            (self.sink)(DecEvent::Frame {
                index,
                bytes: width * (height + height / 2),
                pts,
                error: false,
                decode_us: 5,
                wait_us: 0,
                place_us: 0,
            });
            Ok(())
        }

        fn capture(&mut self, index: u32, _: u64, _: u64) {
            self.captures.push(index);
        }

        fn reset_capture(&mut self) {
            self.captures.clear();
        }

        fn drain(&mut self) -> Result<(), i32> {
            (self.sink)(DecEvent::Eos);
            Ok(())
        }

        fn restart(&mut self) -> Result<(), i32> {
            Ok(())
        }
    }

    #[test]
    fn a_held_capture_keeps_its_wire_index_across_a_format_change() {
        let path = path("format-change");
        let pool = Arc::new(Pool::create("oneios-codec-test-fmt", 1 << 20).unwrap());
        let server = CodecServer::start_with(
            CodecConfig { socket: path, codecs: 1, ..CodecConfig::default() },
            pool,
            Arc::new(ChangingFormat),
            None,
        )
        .unwrap();
        let mut p = Peer::connect(&server.path);
        p.hello_with_backend("changing-format-test");
        let (session, 0) = p.open(0, 64, 64) else { panic!("open failed") };
        p.send(MSG_DRAIN, session, &[]);
        assert_eq!(p.recv().0.kind, MSG_EOS);
        p.feed(session, 1, &[1]);
        let original = FrameMsg::decode(&p.recv().1).unwrap();
        assert_eq!((original.index, original.error, original.width), (1, 0, 64));
        p.feed(session, 2, &[1]);
        // Simulate a stale old-geometry frame arriving before reset fence: must be dropped safely!
        p.feed(session, 99, &[1]);
        p.send(MSG_DRAIN, session, &[]);
        assert_eq!(p.recv().0.kind, MSG_EOS);
        assert_eq!(server.counters.stale_dropped.load(Ordering::Relaxed), 1);
        p.feed(session, 3, &[1]);
        let new = FrameMsg::decode(&p.recv().1).unwrap();
        assert_eq!((new.index, new.error, new.width), (0, 0, 128));
        assert_ne!(new.offset, original.offset);
        p.send(MSG_RELEASE, session, &original.index.to_le_bytes());
        p.send(MSG_RELEASE, session, &new.index.to_le_bytes());
        p.feed(session, 4, &[1]);
        let reused = FrameMsg::decode(&p.recv().1).unwrap();
        assert_eq!((reused.index, reused.error, reused.offset), (0, 0, new.offset));
    }

    #[test]
    fn encoder_controls_reach_backend_and_failures_are_not_eos() {
        struct TestEncoder;
        impl Backend for TestEncoder {
            fn name(&self) -> &'static str {
                "test-encoder"
            }
            fn open(&self, _: u32, _: u32, _: u32, _: u32) -> Option<Box<dyn Session>> {
                None
            }
            fn open_with_config(
                &self,
                codec: u32,
                input: u32,
                w: u32,
                h: u32,
                config: &EncoderConfig,
            ) -> Option<Box<dyn Session>> {
                assert_eq!((codec, input, w, h), (MEDIA_PIXFMT_HEVC, MEDIA_PIXFMT_NV12, 128, 128));
                assert_eq!(
                    *config,
                    EncoderConfig {
                        bitrate_bps: 4_000_000,
                        fps: 60,
                        gop_frames: Some(90),
                        bitrate_mode: BitrateMode::Cbr,
                        prepend_headers: Some(true)
                    }
                );
                Some(Box::new(TestEncoder))
            }
        }
        impl Session for TestEncoder {
            fn feed(&mut self, _: &[u8], pts: i64, force_key: bool) -> Result<(), i32> {
                assert_eq!((pts, force_key), (16_667, true));
                Err(libc::EIO)
            }
            fn set_bitrate(&mut self, bps: u32) -> Result<(), i32> {
                assert_eq!(bps, 3_500_000);
                Err(libc::EIO)
            }
            fn drain(&mut self) -> Result<(), i32> {
                Err(libc::EIO)
            }
            fn poll(&mut self, _: &mut [u8]) -> Result<oneencoder::backend::Polled, i32> {
                Ok(Default::default())
            }
        }
        let pool = Arc::new(Pool::create("oneios-codec-test-controls", 1 << 20).unwrap());
        let server = CodecServer::start_with_backends(
            CodecConfig { socket: path("controls"), codecs: 1, ..CodecConfig::default() },
            pool,
            Arc::new(ChangingFormat),
            Some(Arc::new(TestEncoder)),
            None,
        )
        .unwrap();
        let mut p = Peer::connect(&server.path);
        p.hello_with_backend("changing-format-test");
        let (sid, err, _) = p.open_encode(EncOpenMsg {
            codec: 1,
            width: 128,
            height: 128,
            bitrate_bps: 4_000_000,
            fps: 60,
            gop_frames: 90,
            bitrate_mode: 2,
            prepend_headers: 2,
            ..Default::default()
        });
        assert_eq!(err, 0);
        p.feed_encode(sid, 16_667, true, &vec![0; 128 * 128 * 3 / 2]);
        p.send(MSG_ENC_SET_BITRATE, sid, &3_500_000u32.to_le_bytes());
        p.send(MSG_ENC_DRAIN, sid, &[]);
        for _ in 0..3 {
            let (h, payload) = p.recv();
            assert_eq!((h.kind, h.session), (MSG_ENC_ERROR, sid));
            assert_eq!(payload, ERR_ENCODER_FAILED.to_le_bytes());
        }
    }

    #[test]
    fn hardware_encode_session_lifecycle_h264_and_hevc() {
        let srv = server("encode", 0xf);
        let mut p = Peer::connect(&srv.path);
        p.hello();

        for (codec_idx, label) in [(0u32, "H.264"), (1u32, "HEVC")] {
            let req = EncOpenMsg {
                codec: codec_idx,
                input_fourcc: MEDIA_PIXFMT_NV12,
                width: 64,
                height: 64,
                bitrate_bps: 2_000_000,
                gop_frames: 30,
                fps: 30,
                bitrate_mode: BitrateMode::Vbr as u32,
                prepend_headers: 2,
            };
            let (sid, err, coding) = p.open_encode(req);
            assert_eq!(err, 0, "{label} open failed");
            assert_ne!(sid, 0);
            assert_eq!(coding, 0, "8-bit NV12 coding");

            let nv12 = vec![0x80u8; 64 * 64 * 3 / 2];
            p.feed_encode(sid, 1000, true, &nv12);
            let (h, payload) = p.recv();
            assert_eq!((h.kind, h.session), (MSG_ENC_CODED, sid));
            let head = EncCodedHead::decode(&payload).unwrap();
            assert_eq!(head.pts_us, 1000);
            assert_ne!(head.flags & 1, 0, "{label} first frame must be a keyframe");
            let annex_b = &payload[EncCodedHead::LEN..];
            assert!(annex_b.starts_with(&[0, 0, 0, 1]), "{label} coded output must be Annex-B");

            p.send(MSG_ENC_SET_BITRATE, sid, &4_000_000u32.to_le_bytes());
            p.send(MSG_ENC_DRAIN, sid, &[]);
            let (h, _) = p.recv();
            assert_eq!((h.kind, h.session), (MSG_ENC_EOS, sid));
            p.send(MSG_ENC_CLOSE, sid, &[]);
        }

        // Unsupported codec index or odd dimensions are cleanly refused.
        let (_, bad_codec, _) = p.open_encode(EncOpenMsg { codec: 9, width: 64, height: 64, ..EncOpenMsg::default() });
        assert_eq!(bad_codec, ERR_NO_ENCODER);
        let (_, bad_dim, _) = p.open_encode(EncOpenMsg { codec: 0, width: 63, height: 64, ..EncOpenMsg::default() });
        assert_eq!(bad_dim, ERR_BAD_PARAM);

        assert_eq!(srv.counters.encode_sessions.load(Ordering::Relaxed), 2);
        assert_eq!(srv.counters.encode_fed.load(Ordering::Relaxed), 2);
        assert_eq!(srv.counters.encode_coded.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn parallel_strip_copy_matches_full_nv12_frame() {
        let strips = Strips::new("t-codec-copy", 3);
        let layout = CapLayout { width: 1280, height: 720, stride: 1280 };
        let len = layout.bytes() as usize;
        let src: Vec<u8> = (0..len).map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xff) as u8).collect();
        let mut dst = vec![0u8; len];
        copy_picture_parallel(&strips, &src, &mut dst, layout);
        assert_eq!(dst, src);
    }

    #[test]
    fn clients_are_isolated_and_a_gone_client_frees_its_sessions() {
        let srv = server("isolation", 0xf);
        let mut a = Peer::connect(&srv.path);
        let mut b = Peer::connect(&srv.path);
        a.hello();
        b.hello();
        let (sa, _) = a.open(0, 64, 64);
        let (sb, _) = b.open(0, 64, 64);
        b.feed(sa, 1, &[1]);
        b.send(MSG_CLOSE, sa, &[]);
        a.feed(sa, 10, &[1]);
        a.feed(sa, 11, &[1]);
        let (h, f) = a.recv();
        assert_eq!((h.session, FrameMsg::decode(&f).unwrap().pts), (sa, 10), "a's own frame only");
        b.feed(sb, 20, &[2]);
        b.feed(sb, 21, &[2]);
        let (h, f) = b.recv();
        assert_eq!((h.session, FrameMsg::decode(&f).unwrap().pts), (sb, 20));
        drop(a);
        b.send(MSG_DRAIN, sb, &[]);
        let (h, _) = b.recv();
        assert_eq!(h.kind, MSG_FRAME);
        let (h, _) = b.recv();
        assert_eq!(h.kind, MSG_EOS);
    }

    #[test]
    fn a_peer_that_breaks_the_wire_is_dropped_and_teardown_is_clean() {
        let mut srv = server("teardown", 0xf);
        let mut p = Peer::connect(&srv.path);
        p.send(MSG_OPEN, 0, &[0; 12]);
        let mut b = [0u8; 1];
        assert_eq!(p.s.read(&mut b).unwrap_or(0), 0, "closed");
        let mut q = Peer::connect(&srv.path);
        q.hello();
        q.open(0, 64, 64);
        srv.stop();
        assert!(!std::path::Path::new(&srv.path).exists(), "the socket is removed");
        assert_eq!(q.s.read(&mut b).unwrap_or(0), 0, "the client sees the end");
    }
}
