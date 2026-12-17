// SPDX-License-Identifier: MIT
//! "droidvm,virtio-media": xnuhost's stateful V4L2 video encoder and (2026-11-24) decoder device (docs/hardware.md,
//! "Video encoder" and "Video decoder"). It is the host end of the V4L2 codecs UniXNU-droidvm's DroidVMVTHost.cpp
//! drives for iOS's paravirtualized VideoToolbox:
//! - an encoder session: OUTPUT is tightly packed NV12 (or P010) frames, CAPTURE the HEVC/H.264 bitstream (Annex-B);
//!   the encoding is a backend's ([`crate::backend`]): Android's MediaCodec on the phone, a stand-in on the PC.
//! - a decoder session (README.md "The decoder"): OUTPUT is the compressed stream (H.264, HEVC, VP9, AV1), CAPTURE the
//!   pictures, NV12 at the decoder's stride; the decoding is a [`DecodeBackend`]'s, which writes each picture straight
//!   into a queued CAPTURE buffer and tells the device ([`DecEvent`]).
//!
//! A session is an encoder or a decoder by its first S_FMT: OUTPUT in a compressed format makes a decoder, anything
//! else an encoder. The card says which the device offers: "oneios-encoder", or "oneios-encoder+decoder" with a
//! decoder backend and `decoder=auto` (the guest finds its decoder and its encoder by those words).
//!
//! - commandq (0): OPEN/CLOSE/IOCTL/MMAP/MUNMAP, answered on the vCPU thread ([`Device::handle`], the device lock
//!   held).
//! - eventq (1, manual): the guest posts writable event buffers; a worker thread fills one per event (DQBUF of a
//!   returned OUTPUT buffer, a coded or decoded CAPTURE buffer; EOS and SOURCE_CHANGE EVENTs).
//!
//! The worker sleeps until something is for it (2026-11-25): a command, a kick of the event queue (the guest gave event
//! buffers back), a decoder's result, or an encoder's coded unit or drain's end (the helper's receive thread wakes it
//! with each: [`Session::wakes`]). While an encoder session is open or an event waits for a guest buffer it wakes
//! [`MEDIA_IDLE_MS`] after its last look at most (the guard: a lost wake-up costs that much, never a stalled stream);
//! with neither, not at all (a decoder session and a device nobody uses cost no wake-up of their own). Only a backend
//! whose session cannot wake it (the NDK's MediaCodec in-process: encctl) is still asked every millisecond for
//! [`MEDIA_BUSY_MS`] after the guest's last command or its last unit, as every backend was until 2026-11-25. The
//! worker counts its wake-ups by why and says them every [`WAKES_REPORT_MS`] while it wakes ([`wakes_text`]).
//!
//! The sessions' MMAP'd buffers come from the shared media pool, first fit ([`Alloc`]; until 2026-11-24 each of two
//! sessions had a fixed half). A buffer that will not fit is refused at REQBUFS and VideoToolbox keeps its software
//! codec.
use crate::backend::{input_format, Backend, BitrateMode, Coding, EncoderConfig, Session, Wakeup};
use crate::decoder::{CapLayout, DecEvent, DecodeBackend, DecodeSink, Decoder};
use crate::pod::Pod;
use crate::proto::*;
use crate::switches::TenBit;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};
use xh_core::bytes::le;
use xh_core::time::monotonic_ms;
use xh_core::virtio::{Device, Info, Viov, Virtio};
use xh_core::{loge, logi};

/// concurrent sessions, encoders and decoders (the pool's room decides how large each may be)
pub const MEDIA_SESSIONS: usize = 4;
const MEDIA_OUTPUT_BUFS: u32 = 4;
const MEDIA_CAPTURE_BUFS: u32 = 8;
const MEDIA_CODED_HEADROOM: u64 = 65536;
const MEDIA_EVENT_FIFO: usize = 64;
/// a backend that cannot wake the worker ([`Session::wakes`] false) is asked every millisecond this long after the
/// last command or unit
pub const MEDIA_BUSY_MS: u64 = 2000;
/// the worker's guard: while an encoder session is open or an event waits for a guest buffer it looks at least this
/// often (a lost wake-up costs this much at most)
pub const MEDIA_IDLE_MS: u64 = 50;
/// the worker's wake-ups line (`media: 30 s: ...`): at most this often, and only while it wakes
pub const WAKES_REPORT_MS: u64 = 30_000;
/// An encoder session's own line (2026-12-10, `encoder: session N: 10 s: ...`): every this often while it is open,
/// the first window always and the later ones only when a count moved; and one line when it closes.
pub const SESSION_LINE_MS: u64 = 10_000;
const EVENT_BODY: usize = MEDIA_EVENT_BYTES as usize - 8;
/// The coded pictures' line (`encoder: 60 s: ...`) and the decoded ones' (`decoder: 60 s: ...`): at most this often,
/// and only while pictures are coded (decoded) or opens refused.
pub const REPORT_MS: u64 = 60_000;
/// A decoder's compressed frames: each OUTPUT buffer this large at least and at most (the guest asks 2 MiB).
const DEC_OUTPUT_MIN: u32 = 1 << 20;
const DEC_OUTPUT_MAX: u32 = 4 << 20;
/// A decoder's pictures: the sizes it takes (ENUM_FRAMESIZES; c2.qti's decoders start at 96) and the most pixels
/// (4096x2304: two NV12 pictures and the OUTPUT buffers fit the 48 MiB pool).
pub const DEC_MIN_SIZE: u32 = 96;
pub const DEC_MAX_SIZE: u32 = 4096;
pub const DEC_MAX_PIXELS: u64 = 4096 * 2304;
/// The CAPTURE buffers a decoder asks beyond the guest's two (V4L2_CID_MIN_BUFFERS_FOR_CAPTURE): the decoder holds its
/// own pictures; these are only where they are handed over.
const DEC_MIN_CAPTURE: u32 = 2;

/// What G_CTRL says (the guest asks two more): [`DEC_MIN_CAPTURE`], or `decoder-capture-buffers` less two.
fn dec_min_capture() -> u32 {
    crate::switches::decoder_capture_buffers().saturating_sub(2).max(DEC_MIN_CAPTURE)
}

/// The most CAPTURE buffers a decoder session takes at REQBUFS: [`MEDIA_CAPTURE_BUFS`] with `decoder-capture-buffers` at
/// its default (the guest asks 4; as many as fit, as before); with more asked, that many, but no more than fit in a third
/// of the pool (never fewer than 4), so another session still finds room.
fn dec_capture_cap(asked: u32, bytes: u64, pool: u64) -> u32 {
    if asked <= 4 {
        return MEDIA_CAPTURE_BUFS;
    }
    let share = u32::try_from(pool / 3 / bytes.max(1)).unwrap_or(u32::MAX);
    asked.min(share.max(4))
}

/// Counters for the host rig and encctl (`br_encoder_stats`; monotonic).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub sessions: u64,
    pub frames_in: u64,
    pub frames_out: u64,
    pub errors: u64,
    /// coded access units by the session's coding (8-bit, Main10, 10-bit as 8-bit; [`Coding`]'s order)
    pub coded: [u64; 3],
    /// backend opens refused
    pub refused: u64,
    /// the decoder (2026-11-24): its sessions and opens refused, the pictures decoded by codec ([`DECODER_CODECS`]'s
    /// order), the frames fed, the frames dropped (decoded into no picture, or fed and never out by the end of a drain
    /// or the session), and the decode time (the sum and count of the pictures timed, in us)
    pub dec_sessions: u64,
    pub dec_refused: u64,
    pub decoded: [u64; 4],
    pub dec_fed: u64,
    pub dec_dropped: u64,
    pub dec_us: u64,
    pub dec_timed: u64,
    /// rt-spam3: of the decode time, the wait for a CAPTURE buffer and the copy into it (sums, us), over the pictures
    /// a helper said them for
    pub dec_wait_us: u64,
    pub dec_place_us: u64,
    pub dec_split: u64,
    /// the decoders' opens (2026-12-13): timed (from STREAMON to the decoder's answer), the sum of their times (us),
    /// those made off the vCPU (decoder-open-async), and the frames queued while a decoder was opening
    pub dec_opens: u64,
    pub dec_open_us: u64,
    pub dec_opens_off: u64,
    pub dec_feeds_queued: u64,
    /// rt-dec2: the frames dropped by why ([`DROP_DRAIN`], [`DROP_CLOSE`], [`DROP_PLACE`], [`DROP_REFUSED`]), and the
    /// sessions the guest could not open (every one of the [`MEDIA_SESSIONS`] in use: its "stage 1 failed: 12")
    pub dec_drop: [u64; 4],
    /// 2026-12-13: the CAPTURE buffers the decoder sessions were given at REQBUFS (sum, and the REQBUFS counted), and
    /// as each picture left the device, how many of its session's buffers the guest held (sum, pictures), and the
    /// pictures after which it held all of them (the decoder had none left to put a picture in)
    pub dec_capture_made: u64,
    pub dec_capture_asks: u64,
    pub dec_held_sum: u64,
    pub dec_held_pictures: u64,
    pub dec_all_held: u64,
    pub full: u64,
}

/// A dropped frame's why (rt-dec2): fed and not out by a drain's end; fed or waiting and not out at the session's
/// close; out of the codec and not placed in a CAPTURE buffer; its decoder refused or the feed failed.
pub const DROP_DRAIN: usize = 0;
pub const DROP_CLOSE: usize = 1;
pub const DROP_PLACE: usize = 2;
pub const DROP_REFUSED: usize = 3;

impl Stats {
    /// `n` frames dropped for `why` (a `DROP_*`).
    fn dropped(&mut self, why: usize, n: u64) {
        self.dec_dropped += n;
        self.dec_drop[why] += n;
    }
}

/// One encoder session's counts since its backend opened (2026-12-10): the pictures the guest queued (`efrm`/`etil`
/// as QBUF of OUTPUT), the coded units handed back (CAPTURE DQBUF with bytes), their key frames and bytes, and the
/// feed or poll errors. Zm38's movie had no video track and nothing on the host said whether a picture ever came.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncCounts {
    pub frames_in: u64,
    pub units: u64,
    pub keys: u64,
    pub bytes: u64,
    pub errors: u64,
    /// the pictures' sparse sample (2026-12-11, zm73's green photograph: the tiles CMPhoto handed in were Y 0, Cb 0,
    /// Cr 0, an all-zero buffer, and nothing on the host said so): the pictures sampled, the sums of their luma and
    /// chroma means (8-bit scale), and the pictures whose every sample was zero ([`picture_sample`])
    pub sampled: u64,
    pub y_sum: u64,
    pub cb_sum: u64,
    pub cr_sum: u64,
    pub zero: u64,
    /// pictures with a black band along an edge while the picture itself is not black ([`PictureSample::border`])
    pub border: u64,
}

/// One picture's sparse sample: the means of its luma and chroma on a 16 x 16 grid (8-bit scale), and whether every
/// sample was 0 (an all-zero buffer, which codes as green).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PictureSample {
    pub y: u32,
    pub cb: u32,
    pub cr: u32,
    pub zero: bool,
    /// a black band (luma under [`BLACK_Y`] at every sample) along a whole edge, the top, bottom, left or right
    /// 1/64 of the picture, while the grid's mean luma is above it: a picture placed into a larger buffer (2026-12-12)
    pub border: bool,
}

/// Luma at or under this is black (video range starts at 16).
pub const BLACK_Y: u64 = 24;

/// GRID x GRID points of a picture are sampled: 256 luma and 256 chroma pairs, about a microsecond a picture.
const SAMPLE_GRID: u64 = 16;

/// The sparse sample of a tightly packed NV12 (`p010` false) or P010 picture of `w` x `h`; None when the buffer is
/// shorter than the picture.
pub fn picture_sample(buf: &[u8], w: u32, h: u32, p010: bool) -> Option<PictureSample> {
    let (w, h, bytes) = (u64::from(w), u64::from(h), if p010 { 2 } else { 1 });
    if w < 2 || h < 2 || (buf.len() as u64) < w * h * 3 / 2 * bytes {
        return None;
    }
    let at = |i: u64| -> u64 {
        let i = (i * bytes) as usize;
        if p010 {
            u64::from(u16::from_le_bytes([buf[i], buf[i + 1]]) >> 8)
        } else {
            u64::from(buf[i])
        }
    };
    let (mut y, mut cb, mut cr, mut any) = (0u64, 0u64, 0u64, false);
    for gy in 0..SAMPLE_GRID {
        for gx in 0..SAMPLE_GRID {
            let (px, py) = ((gx * 2 + 1) * w / (SAMPLE_GRID * 2), (gy * 2 + 1) * h / (SAMPLE_GRID * 2));
            let l = at(py * w + px);
            let c = w * h + (py / 2) * w + (px & !1);
            let (u, v) = (at(c), at(c + 1));
            any |= l != 0 || u != 0 || v != 0;
            (y, cb, cr) = (y + l, cb + u, cr + v);
        }
    }
    let n = SAMPLE_GRID * SAMPLE_GRID;
    // The four edges' bands, SAMPLE_GRID points along each (half a band in from the edge).
    let (bx, by) = ((w / 128).min(w - 1), (h / 128).min(h - 1));
    let edge_black = |pt: &dyn Fn(u64) -> (u64, u64)| {
        (0..SAMPLE_GRID).all(|i| {
            let (px, py) = pt(i);
            at(py * w + px) <= BLACK_Y
        })
    };
    let along = |i: u64, len: u64| (i * 2 + 1) * len / (SAMPLE_GRID * 2);
    let border = y / n > BLACK_Y
        && (edge_black(&|i| (along(i, w), by))
            || edge_black(&|i| (along(i, w), h - 1 - by))
            || edge_black(&|i| (bx, along(i, h)))
            || edge_black(&|i| (w - 1 - bx, along(i, h))));
    Some(PictureSample { y: (y / n) as u32, cb: (cb / n) as u32, cr: (cr / n) as u32, zero: !any, border })
}

/// The pictures' part of a close line: `; input Y y Cb cb Cr cr (N sampled), all-zero Z`, saying green when every
/// picture was zero; empty when none was sampled.
pub fn sample_text(c: &EncCounts) -> String {
    if c.sampled == 0 {
        return String::new();
    }
    let green = if c.zero == c.sampled { " (green: every picture the guest gave was empty)" } else { "" };
    format!(
        "; input Y {} Cb {} Cr {} ({} sampled), all-zero {}{green}",
        c.y_sum / c.sampled,
        c.cb_sum / c.sampled,
        c.cr_sum / c.sampled,
        c.sampled,
        c.zero
    )
}

/// The counts of an encoder session's line: `frames in N, coded N (keyframes N), N KiB, errors N`.
pub fn enc_counts_text(c: &EncCounts) -> String {
    format!(
        "frames in {}, coded {} (keyframes {}), {} KiB, errors {}",
        c.frames_in,
        c.units,
        c.keys,
        c.bytes.div_ceil(1024),
        c.errors
    )
}

/// An encoder session's 10 s line: the counts of the window `from`..`now` (`ms` long); the first window says it when
/// no picture came at all. Since 2026-12-12 also the bitrate the window's units make, the rate the encoder was asked
/// (`asked`, [`asked_text`]), and the window's pictures: their mean luma and chroma and how many had a black band
/// along an edge (zm149's 1080p30 movie was coded at about 101 Mbit/s against the 8.3 asked, and nothing said so).
pub fn session_window_text(id: u32, from: &EncCounts, now: &EncCounts, first: bool, ms: u64, asked: &str) -> String {
    let d = EncCounts {
        frames_in: now.frames_in - from.frames_in,
        units: now.units - from.units,
        keys: now.keys - from.keys,
        bytes: now.bytes - from.bytes,
        errors: now.errors - from.errors,
        sampled: now.sampled - from.sampled,
        y_sum: now.y_sum - from.y_sum,
        cb_sum: now.cb_sum - from.cb_sum,
        cr_sum: now.cr_sum - from.cr_sum,
        zero: now.zero - from.zero,
        border: now.border - from.border,
    };
    let none = if first && now.frames_in == 0 { ": no picture from the guest since the open" } else { "" };
    let rate = if ms > 0 { d.bytes as f64 * 8.0 / 1000.0 / ms as f64 } else { 0.0 };
    let mean = |sum: u64| sum / d.sampled.max(1);
    let pictures = if d.sampled > 0 {
        format!(
            "; input Y {} Cb {} Cr {} ({} sampled), black-bordered {}, all-zero {}",
            mean(d.y_sum),
            mean(d.cb_sum),
            mean(d.cr_sum),
            d.sampled,
            d.border,
            d.zero
        )
    } else {
        String::new()
    };
    format!(
        "encoder: session {id}: {} s: {}{none}; coded {rate:.1} Mbit/s{}{pictures}",
        SESSION_LINE_MS / 1000,
        enc_counts_text(&d),
        if asked.is_empty() { String::new() } else { format!(", asked {asked}") }
    )
}

/// What the encoder was asked for, as [`crate::backend_ndk::resolve_codec_params`] maps the session's controls:
/// `VBR 10.4 Mbit/s at 30 fps` (or CBR), `CQ quality 90 at 30 fps` for a still.
pub fn asked_text(codec: u32, width: u32, height: u32, config: &EncoderConfig) -> String {
    let p = crate::backend_ndk::resolve_codec_params(codec, width, height, config, true);
    match p.quality {
        Some(q) => format!("CQ quality {q} at {} fps", p.fps),
        None => format!(
            "{} {:.1} Mbit/s at {} fps",
            if p.bitrate_mode == crate::backend_ndk::BITRATE_MODE_CBR { "CBR" } else { "VBR" },
            p.bitrate_bps as f64 / 1e6,
            p.fps
        ),
    }
}

/// The timestamp MediaCodec is given for the guest's frame `id` (the V4L2 buffer's `tv_sec` is VideoToolbox's frame
/// number, 0, 1, 2, ...), `step_us` apart: one frame time at the session's rate ([`frame_step_us`]). Until 2026-12-12
/// the id was given as seconds (`id * 1_000_000`): the encoder's rate control saw one frame a second and spent a
/// second's bitrate on each (zm149: 101 Mbit/s at 30 frames a second, 3.4 Mbit a frame, against 8.3 Mbit/s asked).
pub fn frame_pts_us(id: i64, step_us: i64) -> i64 {
    id.saturating_mul(step_us)
}

/// The guest's frame id back from a coded unit's timestamp ([`frame_pts_us`]'s inverse).
pub fn frame_id(pts_us: i64, step_us: i64) -> i64 {
    (pts_us + step_us / 2).div_euclid(step_us.max(1))
}

/// One frame time in microseconds at the session's rate (its S_PARM, else 30: what MediaCodec is configured at).
pub fn frame_step_us(config: &EncoderConfig) -> i64 {
    let fps = if config.fps > 0 { config.fps.clamp(1, 240) } else { 30 };
    1_000_000 / i64::from(fps)
}

/// An encoder session's close line: its whole counts, how long it was open, and the pictures fed and never coded.
pub fn session_close_text(id: u32, what: &str, open_ms: u64, c: &EncCounts) -> String {
    let none = if c.frames_in == 0 { "; no picture from the guest" } else { "" };
    format!(
        "encoder: session {id} closed after {}.{} s ({what}): {}; not coded {}{}{none}",
        open_ms / 1000,
        open_ms % 1000 / 100,
        enc_counts_text(c),
        c.frames_in.saturating_sub(c.units),
        sample_text(c)
    )
}

#[derive(Clone, Copy, Debug, Default)]
struct Buf {
    /// into the pool (and the mmap handle)
    offset: u64,
    size: u64,
    /// on the device's side of the V4L2 queue
    queued: bool,
}

/// What a session is, by its first S_FMT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Role {
    #[default]
    None,
    Encoder,
    Decoder,
}

/// What the guest asked of a decoder still opening (decoder-open-async), in its order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    /// QBUF of OUTPUT buffer `index`, `used` bytes, its timestamp
    Feed {
        index: usize,
        used: u64,
        sec: i64,
    },
    /// DECODER_CMD STOP and START
    Drain,
    Restart,
}

/// A decoder to open on the opener thread: the session's slot and id, what to open, its results' sink, since when.
struct OpenJob {
    slot: usize,
    id: u32,
    codec: u32,
    width: u32,
    height: u32,
    sink: DecodeSink,
    since: Instant,
}

/// An open done on the opener thread, for the worker: the decoder (None: refused) and the time from STREAMON (us).
struct Opened {
    slot: usize,
    id: u32,
    dec: Option<Box<dyn Decoder>>,
    us: u64,
}

/// A decoder session's results, from the decoder's thread to the worker.
type DecQueue = Arc<Mutex<VecDeque<DecEvent>>>;

#[derive(Default)]
struct MediaSession {
    used: bool,
    id: u32,
    role: Role,
    /// the encoder's codec (from CAPTURE) and input (NV12 or P010; 0 before S_FMT: NV12); the decoder's codec (from
    /// OUTPUT); the size from OUTPUT
    codec: u32,
    width: u32,
    height: u32,
    input: u32,
    /// V4L2 encoder controls (S_CTRL / S_EXT_CTRLS / S_PARM) applied at open and dynamically while running.
    enc_config: EncoderConfig,
    /// Pending `V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME` button control for the next queued OUTPUT frame.
    force_key: bool,
    /// The backend refused this session at its first picture: its later pictures are refused without asking again.
    enc_refused: bool,
    output_on: bool,
    capture_on: bool,
    draining: bool,
    output: Vec<Buf>,
    capture: Vec<Buf>,
    enc: Option<Box<dyn Session>>,
    /// the encoder's backend wakes the worker with its units ([`Session::wakes`]): no 1 ms looks for it
    wakes: bool,
    /// a decoder: its OUTPUT buffers' size, the decoder, its results, the pictures' layout (from its first result),
    /// the frames fed and out (pictures or errors) since the last drain's end
    out_size: u32,
    dec: Option<Box<dyn Decoder>>,
    events: Option<DecQueue>,
    /// decoder-open-async: the decoder opens on the opener thread; what the guest asked meanwhile, done at its open
    /// ([`Pending`]); its open refused (the session's later frames and commands are refused: EIO)
    opening: bool,
    pending: Vec<Pending>,
    open_failed: bool,
    layout: Option<CapLayout>,
    fed: u64,
    out: u64,
    /// an encoder (2026-12-10): when its backend opened (0: not), its counts, and its 10 s window (the counts and
    /// time at its start; whether a window was said)
    opened_ms: u64,
    counts: EncCounts,
    win_from: EncCounts,
    win_ms: u64,
    win_said: bool,
    /// [`frame_step_us`] at the encoder's open, and what it was asked ([`asked_text`])
    pts_step_us: i64,
    asked: String,
}

impl MediaSession {
    fn buffers(&mut self, kind: u32) -> Option<&mut Vec<Buf>> {
        match kind {
            MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE => Some(&mut self.output),
            MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE => Some(&mut self.capture),
            _ => None,
        }
    }
}

/// The pool's buffers, first fit, 4 KiB aligned: (offset, size), by offset.
#[derive(Default)]
pub struct Alloc {
    size: u64,
    used: Vec<(u64, u64)>,
}

impl Alloc {
    pub fn new(size: u64) -> Alloc {
        Alloc { size, used: Vec::new() }
    }

    /// `size` bytes, None when no gap is large enough.
    pub fn take(&mut self, size: u64) -> Option<u64> {
        let size = size.checked_add(0xfff)? & !0xfff;
        let mut at = 0;
        for (i, &(offset, length)) in self.used.iter().enumerate() {
            if offset - at >= size {
                self.used.insert(i, (at, size));
                return Some(at);
            }
            at = offset + length;
        }
        (self.size.checked_sub(at)? >= size).then(|| {
            self.used.push((at, size));
            at
        })
    }

    pub fn give(&mut self, offset: u64) {
        self.used.retain(|&(o, _)| o != offset);
    }

    /// The pool's size.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The bytes in use.
    pub fn in_use(&self) -> u64 {
        self.used.iter().map(|(_, l)| l).sum()
    }
}

/// A pending event, filled into a guest event buffer by the worker.
struct Event {
    kind: u32,
    session: u32,
    body: [u8; EVENT_BODY],
    body_len: usize,
}

/// The host mapping of the media pool: guest memory the MMAP'd buffers live in.
struct Pool {
    host: NonNull<u8>,
    size: u64,
}

// SAFETY: the pool is guest RAM mapped for the process's life; it is touched only with the device lock held, on a
// buffer the guest has handed over (a queued OUTPUT buffer, a queued CAPTURE buffer).
unsafe impl Send for Pool {}

impl Pool {
    /// `[offset, offset + size)` of the pool, if it is inside it.
    fn at(&self, offset: u64, size: u64) -> Option<*mut u8> {
        // SAFETY: inside the pool (checked).
        (offset.checked_add(size)? <= self.size).then(|| unsafe { self.host.as_ptr().add(offset as usize) })
    }
}

/// A 60 s window of counters: the counters when it began, when (0: none open), the largest decode time in it.
#[derive(Default)]
struct Window {
    from: Stats,
    since_ms: u64,
    max_us: u32,
    /// the decoder's window: its longest open (us)
    max_open_us: u64,
    /// the decoder's window: its longest copy into a CAPTURE buffer (us, rt-spam3)
    max_place_us: u32,
}

struct State {
    sessions: [MediaSession; MEDIA_SESSIONS],
    alloc: Alloc,
    fifo: VecDeque<Event>,
    next_session: u32,
    /// the worker asks the backend every millisecond until then
    busy_until_ms: u64,
    stats: Stats,
    /// the 60 s lines ([`REPORT_MS`]): the encoder's and the decoder's
    report: Window,
    dec_report: Window,
}

/// The worker's wake-ups since the device was made (2026-11-25), by why: `woken` by something for it (a command, a
/// kick, a decoder's result, an encoder's unit: data), `timed_out` at its guard or a line's time with nothing for it,
/// `ticks` its 1 ms looks for a backend that cannot wake it ([`MEDIA_BUSY_MS`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wakes {
    pub woken: u64,
    pub timed_out: u64,
    pub ticks: u64,
}

impl Wakes {
    pub fn total(&self) -> u64 {
        self.woken + self.timed_out + self.ticks
    }
}

/// The worker's sleep: `wake` under its own lock (not the device's), and its wake-ups counted.
#[derive(Default)]
struct Wake {
    wake: Mutex<bool>,
    cond: Condvar,
    stop: AtomicBool,
    woken: AtomicU64,
    timed_out: AtomicU64,
    ticks: AtomicU64,
}

impl Wake {
    /// Something for the worker: a command, a kick of the guest's, a decoder's result, an encoder's coded unit (the
    /// device lock held or not). One that comes while the worker works is kept for its next sleep, which returns at
    /// once: none is lost.
    fn wake(&self) {
        *self.wake.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.cond.notify_one();
    }

    /// The worker's sleep: until it is woken, or `ms` at most (0: no limit); counted by which. Whether it was woken.
    fn sleep(&self, ms: u64) -> bool {
        let woken = self.wake.lock().unwrap_or_else(PoisonError::into_inner);
        let mut woken = if ms != 0 {
            let limit = Duration::from_millis(ms);
            self.cond.wait_timeout_while(woken, limit, |w| !*w).unwrap_or_else(PoisonError::into_inner).0
        } else {
            self.cond.wait_while(woken, |w| !*w).unwrap_or_else(PoisonError::into_inner)
        };
        let was = std::mem::replace(&mut *woken, false);
        drop(woken);
        let counter = if was { &self.woken } else { &self.timed_out };
        counter.fetch_add(1, Ordering::Relaxed);
        was
    }

    /// A 1 ms look for a backend that cannot wake the worker (a wake-up meanwhile is kept for the next sleep).
    fn tick(&self) {
        std::thread::sleep(Duration::from_millis(1));
        self.ticks.fetch_add(1, Ordering::Relaxed);
    }

    fn counts(&self) -> Wakes {
        Wakes {
            woken: self.woken.load(Ordering::Relaxed),
            timed_out: self.timed_out.load(Ordering::Relaxed),
            ticks: self.ticks.load(Ordering::Relaxed),
        }
    }
}

/// The wake-ups line (2026-11-25): the worker's wake-ups since `from` by why. With every backend waking it, "1 ms
/// looks" stays 0 and "by the timeout" is its guard's few (and this line's own); until 2026-11-25 an encoder session
/// cost about 2,000 1 ms looks after each command.
pub fn wakes_text(from: &Wakes, now: &Wakes) -> String {
    format!(
        "media: {} s: worker woken {}: by data (commands, kicks, results, coded units) {}, by the timeout {}; \
         1 ms looks {}",
        WAKES_REPORT_MS / 1000,
        now.total() - from.total(),
        now.woken - from.woken,
        now.timed_out - from.timed_out,
        now.ticks - from.ticks
    )
}

/// The wake-ups line's window: it opens at the first wake-up after the last line, and the line is said
/// [`WAKES_REPORT_MS`] later (a worker that sleeps says nothing).
#[derive(Default)]
struct WakesWindow {
    from: Wakes,
    since_ms: u64,
}

impl WakesWindow {
    /// The ms until the line is due (0: no window open), and the line when it is due.
    fn step(&mut self, now: Wakes, now_ms: u64) -> (u64, Option<String>) {
        if self.since_ms == 0 {
            if now == self.from {
                return (0, None);
            }
            self.since_ms = now_ms.max(1);
        }
        let gone = now_ms.saturating_sub(self.since_ms);
        if gone < WAKES_REPORT_MS {
            return (WAKES_REPORT_MS - gone, None);
        }
        let line = wakes_text(&self.from, &now);
        (self.from, self.since_ms) = (now, 0);
        (0, Some(line))
    }
}

/// The device model (`media_state`).
pub struct MediaDevice {
    backend: Arc<dyn Backend>,
    decoder: Option<Arc<dyn DecodeBackend>>,
    pool: Pool,
    state: RefCell<State>,
    wake: Arc<Wake>,
    /// decoder-open-async: the opener thread's queue (made at the first open off the vCPU) and its results
    opener: RefCell<Option<mpsc::Sender<OpenJob>>>,
    opened: Arc<Mutex<Vec<Opened>>>,
}

pub type MediaVirtio = Virtio<MediaDevice>;

impl State {
    /// A decoder's open, timed (`off`: on the opener thread).
    fn count_open(&mut self, us: u64, off: bool) {
        self.stats.dec_opens += 1;
        self.stats.dec_open_us += us;
        self.stats.dec_opens_off += u64::from(off);
        self.dec_report.max_open_us = self.dec_report.max_open_us.max(us);
    }

    fn new(pool_size: u64) -> State {
        State {
            sessions: Default::default(),
            alloc: Alloc::new(pool_size),
            fifo: VecDeque::with_capacity(MEDIA_EVENT_FIFO),
            next_session: 0,
            busy_until_ms: 0,
            stats: Stats::default(),
            report: Window::default(),
            dec_report: Window::default(),
        }
    }

    fn session(&mut self, id: u32) -> Option<&mut MediaSession> {
        self.sessions.iter_mut().find(|s| s.used && s.id == id)
    }

    fn push_event(&mut self, kind: u32, session: u32, body: &[u8]) {
        if self.fifo.len() >= MEDIA_EVENT_FIFO {
            self.stats.errors += 1;
            return;
        }
        let body_len = body.len().min(EVENT_BODY);
        let mut e = Event { kind, session, body: [0; EVENT_BODY], body_len };
        e.body[..body_len].copy_from_slice(&body[..body_len]);
        self.fifo.push_back(e);
    }

    /// A session ends (CLOSE, reset): its buffers back to the pool, its backend closed, the decoder's frames never out
    /// counted as dropped.
    fn end_session(&mut self, slot: usize) {
        let s = &mut self.sessions[slot];
        for b in s.output.iter().chain(s.capture.iter()) {
            self.alloc.give(b.offset);
        }
        if s.role == Role::Decoder {
            let lost = s.fed.saturating_sub(s.out)
                + s.pending.iter().filter(|p| matches!(p, Pending::Feed { .. })).count() as u64;
            self.stats.dropped(DROP_CLOSE, lost);
        }
        if let Some(line) = close_line(s, monotonic_ms()) {
            logi!("{line}");
        }
        *s = MediaSession::default(); // closes the encoder's or decoder's session
    }

    /// The encoder sessions' 10 s lines due at `now_ms` ([`SESSION_LINE_MS`]): the first window of a session always
    /// (so a session the guest gives no picture says so 10 s after its open), a later one only when a count moved.
    fn session_lines(&mut self, now_ms: u64) -> Vec<String> {
        let mut lines = Vec::new();
        for s in self.sessions.iter_mut().filter(|s| s.used && s.role == Role::Encoder && s.opened_ms != 0) {
            if now_ms.saturating_sub(s.win_ms) < SESSION_LINE_MS {
                continue;
            }
            if !s.win_said || s.counts != s.win_from {
                let ms = now_ms.saturating_sub(s.win_ms);
                lines.push(session_window_text(s.id, &s.win_from, &s.counts, !s.win_said, ms, &s.asked));
            }
            (s.win_from, s.win_ms, s.win_said) = (s.counts, now_ms, true);
        }
        lines
    }

    /// The buffers of a queue made again (REQBUFS): the old ones back to the pool.
    fn give_queue(&mut self, slot: usize, kind: u32) {
        let s = &mut self.sessions[slot];
        if let Some(bufs) = s.buffers(kind) {
            for b in bufs.drain(..) {
                self.alloc.give(b.offset);
            }
        }
    }
}

/// An encoder session's close line ([`session_close_text`]), None for a session whose encoder never opened (a
/// decoder, the guest's start-up check, an open refused: those have their own lines).
fn close_line(s: &MediaSession, now_ms: u64) -> Option<String> {
    if s.role != Role::Encoder || s.opened_ms == 0 {
        return None;
    }
    let what = format!("{} {}x{}", codec_name(s.codec), s.width, s.height);
    Some(session_close_text(s.id, &what, now_ms.saturating_sub(s.opened_ms), &s.counts))
}

/// The 60 s line (2026-11-23): the pictures coded since `from` by their path, the opens refused and the sessions.
pub fn report_text(from: &Stats, now: &Stats) -> String {
    let coded = |c: Coding| now.coded[c as usize] - from.coded[c as usize];
    format!(
        "encoder: {} s: coded 8-bit {}, 10-bit as Main10 {}, 10-bit as 8-bit {}; opens refused {}; sessions {}",
        REPORT_MS / 1000,
        coded(Coding::Eight),
        coded(Coding::Main10),
        coded(Coding::TenAsEight),
        now.refused - from.refused,
        now.sessions - from.sessions
    )
}

/// The decoder's 60 s line (2026-11-24): the pictures decoded since `from` by codec, the decode time (from a frame's
/// feed to its picture: average and largest), the frames dropped, the sessions and opens refused, and the backend.
pub fn dec_report_text(
    from: &Stats,
    now: &Stats,
    max_us: u32,
    max_open_us: u64,
    backend: &str,
    max_place_us: u32,
) -> String {
    let decoded = |i: usize| now.decoded[i] - from.decoded[i];
    let timed = now.dec_timed - from.dec_timed;
    let avg = if timed == 0 { 0.0 } else { (now.dec_us - from.dec_us) as f64 / timed as f64 / 1000.0 };
    let opens = now.dec_opens - from.dec_opens;
    let open_avg = if opens == 0 { 0.0 } else { (now.dec_open_us - from.dec_open_us) as f64 / opens as f64 / 1000.0 };
    let mut line = format!(
        "decoder: {} s: decoded H.264 {}, HEVC {}, VP9 {}, AV1 {} of {} fed; decode time avg {avg:.1} ms, max {} ms; \
         dropped {} (at a drain's end {}, at close {}, not placed {}, refused {}); sessions {}, opens refused {} \
         ({backend}), opens with every session in use {}; opens {opens} ({} off the vCPU, decoder-open-async), \
         open time avg {open_avg:.1} ms, max {:.1} ms; frames queued while opening {}",
        REPORT_MS / 1000,
        decoded(0),
        decoded(1),
        decoded(2),
        decoded(3),
        now.dec_fed - from.dec_fed,
        max_us.div_ceil(1000),
        now.dec_dropped - from.dec_dropped,
        now.dec_drop[DROP_DRAIN] - from.dec_drop[DROP_DRAIN],
        now.dec_drop[DROP_CLOSE] - from.dec_drop[DROP_CLOSE],
        now.dec_drop[DROP_PLACE] - from.dec_drop[DROP_PLACE],
        now.dec_drop[DROP_REFUSED] - from.dec_drop[DROP_REFUSED],
        now.dec_sessions - from.dec_sessions,
        now.dec_refused - from.dec_refused,
        now.full - from.full,
        now.dec_opens_off - from.dec_opens_off,
        max_open_us as f64 / 1000.0,
        now.dec_feeds_queued - from.dec_feeds_queued
    );
    // rt-spam3: what of the decode time was the codec, the wait for the guest's CAPTURE buffers, and the copy
    let split = now.dec_split - from.dec_split;
    if split != 0 {
        let ms = |us: u64| us as f64 / split as f64 / 1000.0;
        let (wait, place) = (now.dec_wait_us - from.dec_wait_us, now.dec_place_us - from.dec_place_us);
        line.push_str(&format!(
            "; of the decode time ({split} pictures): waiting for the guest's capture buffers avg {:.1} ms, copying into \
             them avg {:.2} ms (max {:.1} ms, decoder-place-threads={})",
            ms(wait),
            ms(place),
            f64::from(max_place_us) / 1000.0,
            crate::switches::decoder_place_threads()
        ));
    }
    // 2026-12-13: the CAPTURE buffers a session had, and how many the guest held as each picture left
    let (asks, pictures) =
        (now.dec_capture_asks - from.dec_capture_asks, now.dec_held_pictures - from.dec_held_pictures);
    if pictures != 0 {
        let made = now.dec_capture_made - from.dec_capture_made;
        line.push_str(&format!(
            "; capture buffers {} a session ({asks} asked, decoder-capture-buffers={}); as a picture left, the guest \
             held avg {:.1} of them, all of them {} times",
            if asks == 0 { "-".to_string() } else { format!("{:.1}", made as f64 / asks as f64) },
            crate::switches::decoder_capture_buffers(),
            (now.dec_held_sum - from.dec_held_sum) as f64 / pictures as f64,
            now.dec_all_held - from.dec_all_held
        ));
    }
    line
}

/// The 60 s window: it opens at the first picture coded or open refused after the last line, and the line is said
/// [`REPORT_MS`] later (nothing while nothing is coded). The ms until it is due, 0 with no window open.
fn report(st: &mut State, now_ms: u64) -> u64 {
    let w = &mut st.report;
    if w.since_ms == 0 {
        if st.stats.coded == w.from.coded && st.stats.refused == w.from.refused {
            w.from = st.stats; // other counters moved: not a reason for a line
            return 0;
        }
        w.since_ms = now_ms.max(1);
    }
    let gone = now_ms.saturating_sub(w.since_ms);
    if gone < REPORT_MS {
        return REPORT_MS - gone;
    }
    logi!("{}", report_text(&w.from, &st.stats));
    (w.from, w.since_ms) = (st.stats, 0);
    0
}

/// The decoder's window, as [`report`]'s: it opens at a picture decoded, a frame dropped or an open refused.
fn dec_report(st: &mut State, now_ms: u64, backend: &str) -> u64 {
    let w = &mut st.dec_report;
    if w.since_ms == 0 {
        let moved = st.stats.decoded != w.from.decoded
            || st.stats.dec_dropped != w.from.dec_dropped
            || st.stats.dec_refused != w.from.dec_refused
            || st.stats.full != w.from.full
            || st.stats.dec_opens != w.from.dec_opens;
        if !moved {
            w.from = st.stats;
            w.max_us = 0;
            w.max_open_us = 0;
            w.max_place_us = 0;
            return 0;
        }
        w.since_ms = now_ms.max(1);
    }
    let gone = now_ms.saturating_sub(w.since_ms);
    if gone < REPORT_MS {
        return REPORT_MS - gone;
    }
    logi!("{}", dec_report_text(&w.from, &st.stats, w.max_us, w.max_open_us, backend, w.max_place_us));
    (w.from, w.since_ms, w.max_us, w.max_open_us, w.max_place_us) = (st.stats, 0, 0, 0, 0);
    0
}

/// A DQBUF event: a struct v4l2_buffer (+ one plane) for the returned buffer.
fn push_dqbuf(st: &mut State, slot: usize, kind: u32, index: usize, bytesused: u32, flags: u32, sec: i64) {
    let s = &st.sessions[slot];
    let size = if kind == MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE { s.capture[index].size } else { s.output[index].size };
    let mut b = MediaV4l2Buffer {
        index: index as u32,
        type_: kind,
        memory: MEDIA_MEMORY_MMAP,
        flags,
        sec,
        length: 1,
        ..Default::default()
    };
    b.plane.bytesused = bytesused;
    b.plane.length = size as u32;
    let id = s.id;
    st.push_event(MEDIA_EVT_DQBUF, id, b.as_bytes());
}

/// An EVENT (struct v4l2_event: its type first; SOURCE_CHANGE's changes, V4L2_EVENT_SRC_CH_RESOLUTION, at 8).
fn push_v4l2_event(st: &mut State, session: u32, kind: u32) {
    let mut ev = [0u32; 16];
    ev[0] = kind;
    if kind == MEDIA_EVENT_SOURCE_CHANGE {
        ev[2] = 1;
    }
    st.push_event(MEDIA_EVT_EVENT, session, ev.as_bytes());
}

/// Whether `format` is one the decoder takes on OUTPUT (the backend there, `decoder=auto`, the codec in
/// `decoder-codecs=`).
fn decoder_format(decoder: bool, format: u32) -> bool {
    decoder && decoder_index(format).is_some_and(|i| crate::switches::decoder_codecs() & (1 << i) != 0)
}

impl MediaDevice {
    /// Whether this device decodes (a decoder backend and `decoder=auto`).
    fn decodes(&self) -> bool {
        self.decoder.is_some() && crate::switches::decoder()
    }

    /// A session's backend is opened at its first picture (the first OUTPUT QBUF), once both queues are streaming and
    /// the codec and size are known: not at STREAMON (2026-12-12), so that the V4L2 controls and S_PARM a session sets
    /// after STREAMON and before its first picture (VideoToolbox sets a session's properties after it starts it: the
    /// frame rate, the key frame interval, the bit rate and its mode) are what MediaCodec is configured with, and a
    /// session that never codes a picture (AVFoundation's and CMPhoto's probes of the encoder's properties) opens no
    /// MediaCodec.
    fn maybe_open_encoder(&self, st: &mut State, slot: usize) {
        let s = &mut st.sessions[slot];
        if s.role != Role::Encoder
            || s.enc.is_some()
            || !s.output_on
            || !s.capture_on
            || s.codec == 0
            || s.width == 0
            || s.height == 0
        {
            return;
        }
        let input = if s.input == 0 { MEDIA_PIXFMT_NV12 } else { s.input };
        let config = s.enc_config;
        s.enc = self.backend.open_with_config(s.codec, input, s.width, s.height, &config);
        if let Some(enc) = s.enc.as_mut() {
            let wake = Arc::clone(&self.wake);
            let wakeup: Wakeup = Arc::new(move || wake.wake());
            s.wakes = enc.wakes(wakeup);
            s.opened_ms = monotonic_ms().max(1);
            s.win_ms = s.opened_ms;
            s.pts_step_us = frame_step_us(&config);
            s.asked = asked_text(s.codec, s.width, s.height, &config);
        }
        let (id, codec, w, h, wakes) = (s.id, s.codec, s.width, s.height, s.wakes);
        let name = if codec == MEDIA_PIXFMT_HEVC { "HEVC" } else { "H.264" };
        let p010 = if input == MEDIA_PIXFMT_P010 { " (P010 input)" } else { "" };
        match s.enc.as_ref().map(|e| e.coding()) {
            None => {
                st.stats.errors += 1;
                st.stats.refused += 1;
                loge!("encoder: backend {} refused {name} {w}x{h}{p010}", self.backend.name());
                st.sessions[slot].enc_refused = true;
            }
            Some(coding) => {
                st.stats.sessions += 1;
                // which path codes it, once a session (2026-11-23)
                // and whether the worker waits for its units or asks every 1 ms (2026-11-25)
                let looks = if wakes { "" } else { "; asked every 1 ms (the backend cannot wake the worker)" };
                let stream_cfg = if config != EncoderConfig::default() {
                    format!(
                        " [bitrate={} bps, gop={:?}, fps={}, mode={:?}]",
                        config.bitrate_bps, config.gop_frames, config.fps, config.bitrate_mode
                    )
                } else {
                    String::new()
                };
                logi!(
                    "encoder: session {id}: {name} {w}x{h} on {}: {}{stream_cfg}{looks}",
                    self.backend.name(),
                    coding.text()
                );
            }
        }
    }

    /// A decoder session's decoder, at its OUTPUT's STREAMON (the guest's dsta waits for it: a refusal is its
    /// error, and VideoToolbox decodes in software). A Linux errno.
    ///
    /// decoder-open-async (2026-12-13): the STREAMON is answered at once and the decoder opens on the opener thread
    /// ([`opener`]), without the device's lock: a MediaCodec open is 20-33 ms (blob0's AV1), the vCPU that sent the
    /// command and every vCPU that wanted the device waited that long. Meanwhile the guest's frames and drains wait
    /// in the session ([`Pending`]) and are done at the open ([`MediaDevice::finish_opens`]). A refusal then comes
    /// as the frames' buffers back with the error flag and EIO for the session's later frames: VideoToolbox no longer
    /// falls back to software for that stream (S_FMT still refuses what the device cannot decode, so it is rare).
    fn open_decoder(&self, st: &mut State, slot: usize) -> u32 {
        let Some(backend) = self.decoder.as_ref() else { return libc::EINVAL as u32 };
        let s = &mut st.sessions[slot];
        if s.dec.is_some() || s.opening {
            return 0;
        }
        if s.open_failed {
            return libc::EIO as u32;
        }
        let queue: DecQueue = Arc::default();
        let (q, wake) = (Arc::clone(&queue), Arc::clone(&self.wake));
        let sink: DecodeSink = Arc::new(move |e| {
            q.lock().unwrap_or_else(PoisonError::into_inner).push_back(e);
            wake.wake();
        });
        let (id, codec, w, h) = (s.id, s.codec, s.width, s.height);
        let since = Instant::now();
        if crate::switches::decoder_open_async() {
            let job = OpenJob { slot, id, codec, width: w, height: h, sink: Arc::clone(&sink), since };
            if self.send_open(job) {
                s.opening = true;
                s.events = Some(queue);
                return 0;
            }
            // no opener thread: on the vCPU, as without the switch
        }
        s.dec = backend.open_decoder(codec, w, h, sink);
        let us = since.elapsed().as_micros() as u64;
        st.count_open(us, false);
        let s = &mut st.sessions[slot];
        if s.dec.is_none() {
            st.stats.dec_refused += 1;
            loge!(
                "decoder: backend {} refused {} {w}x{h}: VideoToolbox decodes it in software",
                backend.name(),
                codec_name(codec)
            );
            return libc::EIO as u32;
        }
        s.events = Some(queue);
        st.stats.dec_sessions += 1;
        logi!(
            "decoder: session {id}: {} {w}x{h} on {} (opened in {:.1} ms on the vCPU)",
            codec_name(codec),
            backend.name(),
            us as f64 / 1000.0
        );
        0
    }

    /// An open for the opener thread (made at the first): false when there is no thread.
    fn send_open(&self, job: OpenJob) -> bool {
        let mut opener = self.opener.borrow_mut();
        if opener.is_none() {
            let Some(backend) = self.decoder.clone() else { return false };
            let (tx, rx) = mpsc::channel();
            let (opened, wake) = (Arc::clone(&self.opened), Arc::clone(&self.wake));
            let made = std::thread::Builder::new()
                .name("media-open".into())
                .spawn(move || opener_thread(rx, backend, opened, wake));
            if made.is_err() {
                loge!("decoder: no opener thread: decoders open on the vCPU");
                return false;
            }
            *opener = Some(tx);
        }
        opener.as_ref().is_some_and(|tx| tx.send(job).is_ok())
    }

    /// The opens the opener thread finished (the worker, the device's lock held): a session still waiting gets its
    /// decoder and what the guest asked meanwhile is done in its order; one closed meanwhile has its decoder closed;
    /// a refusal gives the frames' buffers back with the error flag.
    fn finish_opens(&self, st: &mut State) {
        let done: Vec<Opened> = std::mem::take(&mut *self.opened.lock().unwrap_or_else(PoisonError::into_inner));
        let backend = self.decoder.as_ref().map_or("", |d| d.name());
        for o in done {
            st.count_open(o.us, true);
            let s = &mut st.sessions[o.slot];
            if !(s.used && s.id == o.id && s.opening) {
                continue; // closed meanwhile: dropping the decoder closes it
            }
            s.opening = false;
            let pending = std::mem::take(&mut s.pending);
            let (id, codec, w, h) = (s.id, s.codec, s.width, s.height);
            let ms = o.us as f64 / 1000.0;
            let Some(dec) = o.dec else {
                s.open_failed = true;
                s.events = None;
                st.stats.dec_refused += 1;
                loge!(
                    "decoder: backend {backend} refused {} {w}x{h} after {ms:.1} ms off the vCPU: the session's \
                     frames come back with an error",
                    codec_name(codec)
                );
                for p in pending {
                    match p {
                        Pending::Feed { index, sec, .. } => {
                            st.stats.dropped(DROP_REFUSED, 1);
                            push_dqbuf(
                                st,
                                o.slot,
                                MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE,
                                index,
                                0,
                                MEDIA_BUF_FLAG_ERROR,
                                sec,
                            );
                        }
                        Pending::Drain => push_v4l2_event(st, id, MEDIA_EVENT_EOS),
                        Pending::Restart => {}
                    }
                }
                continue;
            };
            s.dec = Some(dec);
            st.stats.dec_sessions += 1;
            logi!(
                "decoder: session {id}: {} {w}x{h} on {backend} (opened in {ms:.1} ms off the vCPU; {} asked meanwhile)",
                codec_name(codec),
                pending.len()
            );
            // the CAPTURE buffers queued meanwhile, then the frames and commands in their order
            let s = &mut st.sessions[o.slot];
            let queued: Vec<(u32, u64, u64)> = s
                .capture
                .iter()
                .enumerate()
                .filter(|(_, b)| b.queued)
                .map(|(i, b)| (i as u32, b.offset, b.size))
                .collect();
            if let Some(d) = s.dec.as_mut() {
                for (i, offset, size) in queued {
                    d.capture(i, offset, size);
                }
            }
            for p in pending {
                match p {
                    Pending::Feed { index, used, sec } => {
                        let rc = self.feed(st, o.slot, index, used, sec);
                        if rc != 0 {
                            // the guest was told 0 at its QBUF: the buffer comes back with the error flag
                            st.stats.dropped(DROP_REFUSED, 1);
                            push_dqbuf(
                                st,
                                o.slot,
                                MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE,
                                index,
                                0,
                                MEDIA_BUF_FLAG_ERROR,
                                sec,
                            );
                        }
                    }
                    Pending::Drain => {
                        if let Some(d) = st.sessions[o.slot].dec.as_mut() {
                            let _ = d.drain();
                        }
                    }
                    Pending::Restart => {
                        if let Some(d) = st.sessions[o.slot].dec.as_mut() {
                            let _ = d.restart();
                        }
                    }
                }
            }
        }
    }

    /// S_FMT: an encoder's (CAPTURE coded, OUTPUT NV12 or P010) or a decoder's (OUTPUT compressed; CAPTURE NV12).
    fn set_format(&self, s: &mut MediaSession, f: &mut MediaV4l2Format) -> u32 {
        let decoder = f.type_ == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE && decoder_format(self.decodes(), f.pixelformat);
        if decoder || s.role == Role::Decoder {
            if s.role == Role::Encoder || (f.type_ == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE && !decoder) {
                return libc::EINVAL as u32;
            }
            if f.type_ == MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE {
                return if f.pixelformat == MEDIA_PIXFMT_NV12 { 0 } else { libc::EINVAL as u32 };
            }
            let (w, h) = (f.width, f.height);
            if w < DEC_MIN_SIZE / 2 || h < DEC_MIN_SIZE / 2 || w > DEC_MAX_SIZE || h > DEC_MAX_SIZE {
                return libc::EINVAL as u32;
            }
            if u64::from(w) * u64::from(h) > DEC_MAX_PIXELS || s.dec.is_some() || s.opening {
                return libc::EINVAL as u32;
            }
            s.role = Role::Decoder;
            (s.codec, s.width, s.height) = (f.pixelformat, w, h);
            let asked = if f.planes[0].sizeimage == 0 { 2 << 20 } else { f.planes[0].sizeimage };
            s.out_size = asked.clamp(DEC_OUTPUT_MIN, DEC_OUTPUT_MAX);
            f.num_planes = 1;
            f.planes[0].sizeimage = s.out_size;
            f.planes[0].bytesperline = 0;
            return 0;
        }
        if f.type_ == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE {
            // NV12, or P010 (2026-11-23: iOS's 10-bit surfaces, two bytes a sample); encoder-10bit=nv12
            // (docs/switches.md): no P010, and the guest sends NV12 (the high bytes) then
            let refused = f.pixelformat == MEDIA_PIXFMT_P010 && crate::switches::ten_bit() == TenBit::Nv12;
            if !input_format(f.pixelformat) || refused || f.width == 0 || f.height == 0 {
                return libc::EINVAL as u32;
            }
            s.role = Role::Encoder;
            (s.width, s.height, s.input) = (f.width, f.height, f.pixelformat);
            let bytes = if f.pixelformat == MEDIA_PIXFMT_P010 { 2 } else { 1 };
            f.num_planes = 1;
            f.planes[0].bytesperline = f.width.wrapping_mul(bytes);
            f.planes[0].sizeimage = picture_bytes(f.pixelformat, f.width, f.height) as u32;
        } else if f.type_ == MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE {
            if f.pixelformat != MEDIA_PIXFMT_HEVC && f.pixelformat != MEDIA_PIXFMT_H264 {
                return libc::EINVAL as u32;
            }
            s.role = Role::Encoder;
            s.codec = f.pixelformat;
            f.num_planes = 1;
            if f.planes[0].sizeimage == 0 {
                f.planes[0].sizeimage = f.width.wrapping_mul(f.height) / 2 + MEDIA_CODED_HEADROOM as u32;
            }
        } else {
            return libc::EINVAL as u32;
        }
        0
    }

    /// The formats of ENUM_FMT: OUTPUT takes NV12 and P010 (an encoder's) and, decoding, each codec of
    /// `decoder-codecs=`; CAPTURE gives HEVC and H.264 (an encoder's) and, decoding, NV12.
    fn formats(&self, kind: u32) -> Vec<u32> {
        let decodes = self.decodes();
        let mut f = Vec::new();
        if kind == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE {
            f.push(MEDIA_PIXFMT_NV12);
            if crate::switches::ten_bit() != TenBit::Nv12 {
                f.push(MEDIA_PIXFMT_P010);
            }
            f.extend(DECODER_CODECS.iter().filter(|c| decoder_format(decodes, **c)));
        } else if kind == MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE {
            f.extend([MEDIA_PIXFMT_HEVC, MEDIA_PIXFMT_H264]);
            if decodes {
                f.push(MEDIA_PIXFMT_NV12);
            }
        }
        f
    }

    /// REQBUFS: `want` buffers of `kind` (0: none); the count made.
    fn request_buffers(&self, st: &mut State, slot: usize, kind: u32, want: u32) -> Result<u32, u32> {
        let s = &st.sessions[slot];
        let decoder = s.role == Role::Decoder;
        let (cap, size, least) = match (kind, decoder) {
            (MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE, false) => {
                let input = if s.input == 0 { MEDIA_PIXFMT_NV12 } else { s.input };
                (MEDIA_OUTPUT_BUFS, picture_bytes(input, s.width, s.height), want.min(MEDIA_OUTPUT_BUFS))
            }
            // the coded units: as many as fit, one at least (the guest's VideoToolbox host takes any count from 1;
            // at 3840x2160 its four OUTPUT pictures, 49.8 MB, leave room for one or two in the pool)
            (MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE, false) => {
                (MEDIA_CAPTURE_BUFS, u64::from(s.width) * u64::from(s.height) / 2 + MEDIA_CODED_HEADROOM, 1)
            }
            (MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE, true) => (MEDIA_OUTPUT_BUFS, u64::from(s.out_size), 2),
            // the decoder's pictures: as many as fit, two at least
            (MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE, true) => match s.layout {
                Some(l) => (
                    dec_capture_cap(crate::switches::decoder_capture_buffers(), l.bytes(), st.alloc.size()),
                    l.bytes(),
                    2,
                ),
                None => return Err(libc::EINVAL as u32),
            },
            _ => return Err(libc::EINVAL as u32),
        };
        st.give_queue(slot, kind);
        if decoder && kind == MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE {
            if let Some(d) = st.sessions[slot].dec.as_mut() {
                d.reset_capture();
            }
        }
        let want = want.min(cap);
        let mut bufs = Vec::with_capacity(want as usize);
        for _ in 0..want {
            match st.alloc.take(size) {
                Some(offset) => bufs.push(Buf { offset, size, queued: false }),
                None => break,
            }
        }
        if (bufs.len() as u32) < least.min(want) {
            for b in &bufs {
                st.alloc.give(b.offset);
            }
            st.stats.errors += 1;
            return Err(libc::ENOMEM as u32); // the pool is too full: VT keeps software
        }
        let made = bufs.len() as u32;
        if decoder && kind == MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE && made != 0 {
            st.stats.dec_capture_made += u64::from(made);
            st.stats.dec_capture_asks += 1;
        }
        *st.sessions[slot].buffers(kind).unwrap() = bufs;
        Ok(made)
    }

    /// Applies one V4L2 stateful encoder control (`S_CTRL` / `S_EXT_CTRLS`, or validates it when `dry_run`).
    fn apply_encoder_ctrl(s: &mut MediaSession, id: u32, value: i32, dry_run: bool) -> Result<(), u32> {
        match id {
            MEDIA_CID_MPEG_VIDEO_BITRATE => {
                if value < 0 {
                    return Err(libc::EINVAL as u32);
                }
                if !dry_run {
                    let bps = value as u32;
                    s.enc_config.bitrate_bps = bps;
                    if bps > 0 {
                        if let Some(enc) = s.enc.as_mut() {
                            let _ = enc.set_bitrate(bps);
                        }
                    }
                }
                Ok(())
            }
            MEDIA_CID_MPEG_VIDEO_BITRATE_MODE => {
                let mode = match value as u32 {
                    MEDIA_MPEG_VIDEO_BITRATE_MODE_VBR => BitrateMode::Vbr,
                    MEDIA_MPEG_VIDEO_BITRATE_MODE_CBR => BitrateMode::Cbr,
                    MEDIA_MPEG_VIDEO_BITRATE_MODE_CQ => BitrateMode::Cq,
                    _ => return Err(libc::EINVAL as u32),
                };
                if !dry_run {
                    s.enc_config.bitrate_mode = mode;
                }
                Ok(())
            }
            MEDIA_CID_MPEG_VIDEO_GOP_SIZE | MEDIA_CID_MPEG_VIDEO_H264_I_PERIOD => {
                if value < 0 {
                    return Err(libc::EINVAL as u32);
                }
                if !dry_run {
                    s.enc_config.gop_frames = Some(value as u32);
                }
                Ok(())
            }
            MEDIA_CID_MPEG_VIDEO_REPEAT_SEQ_HEADER => {
                if !dry_run {
                    s.enc_config.prepend_headers = Some(value != 0);
                }
                Ok(())
            }
            MEDIA_CID_MPEG_VIDEO_FORCE_KEY_FRAME => {
                if !dry_run {
                    s.force_key = true;
                }
                Ok(())
            }
            MEDIA_CID_MPEG_VIDEO_B_FRAMES
            | MEDIA_CID_MPEG_VIDEO_BITRATE_PEAK
            | MEDIA_CID_MPEG_VIDEO_HEADER_MODE
            | MEDIA_CID_MPEG_VIDEO_H264_PROFILE
            | MEDIA_CID_MPEG_VIDEO_H264_LEVEL => Ok(()),
            _ => Err(libc::EINVAL as u32),
        }
    }

    fn read_encoder_ctrl(s: &MediaSession, id: u32) -> Option<i32> {
        match id {
            MEDIA_CID_MPEG_VIDEO_BITRATE => Some(s.enc_config.bitrate_bps as i32),
            MEDIA_CID_MPEG_VIDEO_BITRATE_MODE => Some(match s.enc_config.bitrate_mode {
                BitrateMode::Cbr => MEDIA_MPEG_VIDEO_BITRATE_MODE_CBR as i32,
                BitrateMode::Cq => MEDIA_MPEG_VIDEO_BITRATE_MODE_CQ as i32,
                BitrateMode::Default | BitrateMode::Vbr => MEDIA_MPEG_VIDEO_BITRATE_MODE_VBR as i32,
            }),
            MEDIA_CID_MPEG_VIDEO_GOP_SIZE | MEDIA_CID_MPEG_VIDEO_H264_I_PERIOD => {
                Some(s.enc_config.gop_frames.unwrap_or(0) as i32)
            }
            MEDIA_CID_MPEG_VIDEO_REPEAT_SEQ_HEADER => Some(i32::from(s.enc_config.prepend_headers.unwrap_or(false))),
            MEDIA_CID_MPEG_VIDEO_B_FRAMES => Some(0),
            _ => None,
        }
    }

    /// IOCTL on a session: `nr` the _IOC_NR, `payload` the structure the guest sent (`len` valid bytes), changed in
    /// place for the bytes written back. A Linux errno (0 on success).
    fn ioctl(&self, st: &mut State, slot: usize, nr: u32, payload: &mut [u8], len: usize) -> u32 {
        let decoder = st.sessions[slot].role == Role::Decoder;
        match nr {
            MEDIA_VIDIOC_S_FMT => {
                if len < std::mem::size_of::<MediaV4l2Format>() {
                    return libc::EINVAL as u32;
                }
                let mut f = MediaV4l2Format::read_from(payload);
                let rc = self.set_format(&mut st.sessions[slot], &mut f);
                if rc == 0 {
                    f.write_to(payload);
                }
                rc
            }
            MEDIA_VIDIOC_G_FMT if decoder => {
                // the decoder's pictures (after its SOURCE_CHANGE): NV12 at the decoder's stride
                if len < std::mem::size_of::<MediaV4l2Format>() {
                    return libc::EINVAL as u32;
                }
                let s = &st.sessions[slot];
                let mut f = MediaV4l2Format::read_from(payload);
                match (f.type_, s.layout) {
                    (MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE, Some(l)) => {
                        (f.width, f.height, f.pixelformat, f.num_planes) = (l.width, l.height, MEDIA_PIXFMT_NV12, 1);
                        f.planes[0].bytesperline = l.stride;
                        f.planes[0].sizeimage = l.bytes() as u32;
                    }
                    (MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE, _) => {
                        (f.width, f.height, f.pixelformat, f.num_planes) = (s.width, s.height, s.codec, 1);
                        f.planes[0].sizeimage = s.out_size;
                    }
                    _ => return libc::EINVAL as u32,
                }
                f.write_to(payload);
                0
            }
            MEDIA_VIDIOC_G_CTRL if decoder => {
                // struct v4l2_control: id, value
                if len < 8 || le::u32(payload, 0) != MEDIA_CID_MIN_BUFFERS_FOR_CAPTURE {
                    return libc::EINVAL as u32;
                }
                payload[4..8].copy_from_slice(&dec_min_capture().to_le_bytes());
                0
            }
            MEDIA_VIDIOC_REQBUFS => {
                if len < 20 {
                    return libc::EINVAL as u32;
                }
                let mut r = <[u32; 5]>::read_from(payload);
                match self.request_buffers(st, slot, r[1], r[0]) {
                    Ok(made) => {
                        r[0] = made;
                        r.write_to(payload);
                        0
                    }
                    Err(e) => e,
                }
            }
            MEDIA_VIDIOC_QUERYBUF => {
                if len < std::mem::size_of::<MediaV4l2Buffer>() {
                    return libc::EINVAL as u32;
                }
                let s = &st.sessions[slot];
                let mut b = MediaV4l2Buffer::read_from(payload);
                let bufs = if b.type_ == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE { &s.output } else { &s.capture };
                let Some(buf) = bufs.get(b.index as usize) else { return libc::EINVAL as u32 };
                b.length = 1;
                b.plane.length = buf.size as u32;
                b.plane.m = buf.offset; // the mmap handle (MMAP turns it into a place in the pool)
                b.write_to(payload);
                0
            }
            MEDIA_VIDIOC_QBUF => {
                if len < std::mem::size_of::<MediaV4l2Buffer>() {
                    return libc::EINVAL as u32;
                }
                let b = MediaV4l2Buffer::read_from(payload);
                let rc = if decoder { self.queue_decoder(st, slot, &b) } else { self.queue_encoder(st, slot, &b) };
                if rc == 0 {
                    b.write_to(payload);
                }
                rc
            }
            MEDIA_VIDIOC_STREAMON | MEDIA_VIDIOC_STREAMOFF => {
                if len < 4 {
                    return libc::EINVAL as u32;
                }
                let on = nr == MEDIA_VIDIOC_STREAMON;
                let kind = le::u32(payload, 0);
                let s = &mut st.sessions[slot];
                match kind {
                    MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE => s.output_on = on,
                    MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE => {
                        s.capture_on = on;
                        if !on && decoder {
                            // the pictures' buffers are the guest's again
                            s.capture.iter_mut().for_each(|b| b.queued = false);
                            if let Some(d) = s.dec.as_mut() {
                                d.reset_capture();
                            }
                        }
                    }
                    _ => return libc::EINVAL as u32,
                }
                if on && decoder && kind == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE {
                    let rc = self.open_decoder(st, slot);
                    if rc != 0 {
                        st.sessions[slot].output_on = false;
                    }
                    return rc;
                }
                // the encoder's backend opens at the session's first picture (queue_encoder), with the controls set by then
                0
            }
            MEDIA_VIDIOC_SUBSCRIBE_EVENT => 0, // EOS / SOURCE_CHANGE: accepted, delivered on the eventq
            MEDIA_VIDIOC_ENCODER_CMD => {
                if len < 4 {
                    return libc::EINVAL as u32;
                }
                let s = &mut st.sessions[slot];
                if le::u32(payload, 0) == MEDIA_ENC_CMD_STOP && !s.draining {
                    if let Some(enc) = s.enc.as_mut() {
                        s.draining = true;
                        let _ = enc.drain();
                    }
                }
                0
            }
            MEDIA_VIDIOC_DECODER_CMD if decoder => {
                // struct v4l2_decoder_cmd: cmd first. STOP: every frame out, then EOS; START: frames again after it.
                if len < 4 {
                    return libc::EINVAL as u32;
                }
                let s = &mut st.sessions[slot];
                if s.open_failed {
                    return libc::EIO as u32;
                }
                if s.opening {
                    // decoder-open-async: done at the open, in its place among the frames
                    match le::u32(payload, 0) {
                        MEDIA_DEC_CMD_STOP if !s.draining => {
                            s.draining = true;
                            s.pending.push(Pending::Drain);
                        }
                        MEDIA_DEC_CMD_STOP => {}
                        MEDIA_DEC_CMD_START => {
                            s.draining = false;
                            s.pending.push(Pending::Restart);
                        }
                        _ => return libc::EINVAL as u32,
                    }
                    return 0;
                }
                let Some(dec) = s.dec.as_mut() else { return libc::EINVAL as u32 };
                let rc = match le::u32(payload, 0) {
                    MEDIA_DEC_CMD_STOP if !s.draining => {
                        s.draining = true;
                        dec.drain()
                    }
                    MEDIA_DEC_CMD_STOP => Ok(()),
                    MEDIA_DEC_CMD_START => {
                        s.draining = false;
                        dec.restart()
                    }
                    _ => return libc::EINVAL as u32,
                };
                rc.map_or_else(|e| e as u32, |()| 0)
            }
            MEDIA_VIDIOC_ENUM_FRAMESIZES => {
                // struct v4l2_frmsizeenum: index, pixel_format, type, then stepwise min/max/step of width and height.
                // A decoder's formats have sizes; the encoder lets VideoToolbox decide.
                if len < 36 || le::u32(payload, 0) != 0 || !decoder_format(self.decodes(), le::u32(payload, 4)) {
                    return libc::EINVAL as u32;
                }
                let sizes = [MEDIA_FRMSIZE_TYPE_STEPWISE, DEC_MIN_SIZE, DEC_MAX_SIZE, 2, DEC_MIN_SIZE, DEC_MAX_SIZE, 2];
                payload[8..36].copy_from_slice(sizes.as_bytes());
                0
            }
            MEDIA_VIDIOC_ENUM_FMT => {
                // struct v4l2_fmtdesc: index, type, flags, description[32], pixelformat (at 44). The guest's
                // transport lists each queue's formats once at start (DroidVMVirtioMedia.c check(), up to 16 an
                // answer of 0 gives it), and the decoder its OUTPUT once (staged DroidVMVTHost.cpp decoderCodecs);
                // past the list EINVAL ends their loops, as V4L2 says.
                if len < 48 {
                    return libc::EINVAL as u32;
                }
                let Some(&format) = self.formats(le::u32(payload, 4)).get(le::u32(payload, 0) as usize) else {
                    return libc::EINVAL as u32;
                };
                payload[44..48].copy_from_slice(&format.to_le_bytes());
                0
            }
            MEDIA_VIDIOC_S_CTRL if !decoder => {
                if len < std::mem::size_of::<MediaV4l2Control>() {
                    return libc::EINVAL as u32;
                }
                let c = MediaV4l2Control::read_from(payload);
                match Self::apply_encoder_ctrl(&mut st.sessions[slot], c.id, c.value, false) {
                    Ok(()) => 0,
                    Err(e) => e,
                }
            }
            MEDIA_VIDIOC_G_CTRL if !decoder => {
                if len >= std::mem::size_of::<MediaV4l2Control>() {
                    let mut c = MediaV4l2Control::read_from(payload);
                    if let Some(v) = Self::read_encoder_ctrl(&st.sessions[slot], c.id) {
                        c.value = v;
                        c.write_to(payload);
                    }
                }
                0
            }
            MEDIA_VIDIOC_S_EXT_CTRLS | MEDIA_VIDIOC_TRY_EXT_CTRLS if !decoder => {
                let hdr_len = std::mem::size_of::<MediaV4l2ExtControls>();
                if len < hdr_len {
                    return libc::EINVAL as u32;
                }
                let mut hdr = MediaV4l2ExtControls::read_from(payload);
                let count = hdr.count as usize;
                let need = count.checked_mul(MEDIA_V4L2_EXT_CONTROL_BYTES).and_then(|n| hdr_len.checked_add(n));
                if !need.is_some_and(|n| n <= len) {
                    return libc::EINVAL as u32;
                }
                let dry_run = nr == MEDIA_VIDIOC_TRY_EXT_CTRLS;
                for i in 0..count {
                    let off = hdr_len + i * MEDIA_V4L2_EXT_CONTROL_BYTES;
                    let id = le::u32(payload, off);
                    let value = le::u32(payload, off + 12) as i32;
                    if let Err(e) = Self::apply_encoder_ctrl(&mut st.sessions[slot], id, value, dry_run) {
                        hdr.error_idx = i as u32;
                        hdr.write_to(payload);
                        return e;
                    }
                }
                0
            }
            MEDIA_VIDIOC_G_EXT_CTRLS if !decoder => {
                let hdr_len = std::mem::size_of::<MediaV4l2ExtControls>();
                if len < hdr_len {
                    return libc::EINVAL as u32;
                }
                let mut hdr = MediaV4l2ExtControls::read_from(payload);
                let count = hdr.count as usize;
                let need = count.checked_mul(MEDIA_V4L2_EXT_CONTROL_BYTES).and_then(|n| hdr_len.checked_add(n));
                if !need.is_some_and(|n| n <= len) {
                    return libc::EINVAL as u32;
                }
                for i in 0..count {
                    let off = hdr_len + i * MEDIA_V4L2_EXT_CONTROL_BYTES;
                    let id = le::u32(payload, off);
                    match Self::read_encoder_ctrl(&st.sessions[slot], id) {
                        Some(v) => payload[off + 12..off + 16].copy_from_slice(&v.to_le_bytes()),
                        None => {
                            hdr.error_idx = i as u32;
                            hdr.write_to(payload);
                            return libc::EINVAL as u32;
                        }
                    }
                }
                0
            }
            MEDIA_VIDIOC_S_PARM if !decoder => {
                if len < std::mem::size_of::<MediaV4l2StreamParm>() {
                    return libc::EINVAL as u32;
                }
                let mut p = MediaV4l2StreamParm::read_from(payload);
                if p.type_ != MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE && p.type_ != MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE {
                    return libc::EINVAL as u32;
                }
                let s = &mut st.sessions[slot];
                if p.timeperframe_num > 0 && p.timeperframe_den > 0 {
                    let num = u64::from(p.timeperframe_num);
                    let den = u64::from(p.timeperframe_den);
                    s.enc_config.fps = ((den + num / 2) / num).clamp(1, 240) as u32;
                } else {
                    p.timeperframe_num = 1;
                    p.timeperframe_den = if s.enc_config.fps > 0 { s.enc_config.fps } else { 30 };
                }
                p.capability = MEDIA_CAP_TIMEPERFRAME;
                p.write_to(payload);
                0
            }
            MEDIA_VIDIOC_G_PARM if !decoder => {
                if len < std::mem::size_of::<MediaV4l2StreamParm>() {
                    return libc::EINVAL as u32;
                }
                let mut p = MediaV4l2StreamParm::read_from(payload);
                if p.type_ != MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE && p.type_ != MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE {
                    return libc::EINVAL as u32;
                }
                let fps = st.sessions[slot].enc_config.fps;
                p.capability = MEDIA_CAP_TIMEPERFRAME;
                p.timeperframe_num = 1;
                p.timeperframe_den = if fps > 0 { fps } else { 30 };
                p.write_to(payload);
                0
            }
            MEDIA_VIDIOC_G_FMT => 0, // not needed by the encoder path
            _ => libc::ENOTTY as u32,
        }
    }

    /// QBUF of an encoder: an OUTPUT frame to the backend (its buffer free again at once), a CAPTURE buffer to fill.
    fn queue_encoder(&self, st: &mut State, slot: usize, b: &MediaV4l2Buffer) -> u32 {
        if b.type_ == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE
            && st.sessions[slot].enc.is_none()
            && !st.sessions[slot].enc_refused
        {
            self.maybe_open_encoder(st, slot); // the first picture: the controls set so far configure MediaCodec
        }
        let s = &mut st.sessions[slot];
        let index = b.index as usize;
        if b.type_ == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE {
            let (Some(buf), Some(enc)) = (s.output.get(index), s.enc.as_mut()) else {
                return libc::EINVAL as u32;
            };
            let used = u64::from(b.plane.bytesused);
            let force_key = s.force_key || (b.flags & MEDIA_BUF_FLAG_KEYFRAME != 0);
            let rc = match self.pool.at(buf.offset, used) {
                Some(at) => {
                    // SAFETY: a queued OUTPUT buffer inside the pool: the guest does not touch it until DQBUF.
                    let nv12 = unsafe { std::slice::from_raw_parts(at, used as usize) };
                    // every picture's sparse sample (512 reads), for the close line
                    if let Some(p) = picture_sample(nv12, s.width, s.height, s.input == MEDIA_PIXFMT_P010) {
                        let c = &mut s.counts;
                        c.sampled += 1;
                        (c.y_sum, c.cb_sum, c.cr_sum) =
                            (c.y_sum + u64::from(p.y), c.cb_sum + u64::from(p.cb), c.cr_sum + u64::from(p.cr));
                        c.zero += u64::from(p.zero);
                        c.border += u64::from(p.border);
                    }
                    enc.feed(nv12, frame_pts_us(b.sec, s.pts_step_us.max(1)), force_key)
                }
                None => Err(libc::EINVAL),
            };
            if let Err(e) = rc {
                st.stats.errors += 1;
                st.sessions[slot].counts.errors += 1;
                return e as u32;
            }
            s.force_key = false;
            s.counts.frames_in += 1;
            st.stats.frames_in += 1;
            // MediaCodec copies the input; the OUTPUT buffer is free again at once.
            push_dqbuf(st, slot, MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE, index, 0, 0, b.sec);
        } else if b.type_ == MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE {
            let Some(buf) = s.capture.get_mut(index) else { return libc::EINVAL as u32 };
            buf.queued = true; // free for the worker to fill
        } else {
            return libc::EINVAL as u32;
        }
        0
    }
    /// OUTPUT buffer `index`'s first `used` bytes to the session's decoder, the buffer back to the guest. An errno.
    fn feed(&self, st: &mut State, slot: usize, index: usize, used: u64, sec: i64) -> u32 {
        let s = &mut st.sessions[slot];
        let (Some(buf), Some(dec)) = (s.output.get(index), s.dec.as_mut()) else {
            return libc::EINVAL as u32;
        };
        let used = used.min(buf.size);
        let rc = match self.pool.at(buf.offset, used) {
            // SAFETY: a queued OUTPUT buffer inside the pool: the guest does not touch it until DQBUF.
            Some(at) => dec.feed(unsafe { std::slice::from_raw_parts(at, used as usize) }, sec),
            None => Err(libc::EINVAL),
        };
        if let Err(e) = rc {
            st.stats.errors += 1;
            return e as u32;
        }
        s.fed += 1;
        st.stats.dec_fed += 1;
        push_dqbuf(st, slot, MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE, index, 0, 0, sec);
        0
    }

    /// QBUF of a decoder: an OUTPUT frame to the decoder (copied: its buffer free again at once), a CAPTURE buffer
    /// the decoder's to fill (it says when: [`DecEvent::Frame`]). While the decoder opens (decoder-open-async) a frame
    /// waits in the session, its buffer the device's until it is fed.
    fn queue_decoder(&self, st: &mut State, slot: usize, b: &MediaV4l2Buffer) -> u32 {
        let s = &mut st.sessions[slot];
        let index = b.index as usize;
        if b.type_ == MEDIA_BUF_TYPE_VIDEO_OUTPUT_MPLANE {
            if s.open_failed {
                return libc::EIO as u32;
            }
            if s.opening {
                let Some(buf) = s.output.get(index) else { return libc::EINVAL as u32 };
                let used = u64::from(b.plane.bytesused).min(buf.size);
                s.pending.push(Pending::Feed { index, used, sec: b.sec });
                st.stats.dec_feeds_queued += 1;
                return 0;
            }
            return self.feed(st, slot, index, u64::from(b.plane.bytesused), b.sec);
        } else if b.type_ == MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE {
            let Some(buf) = s.capture.get_mut(index) else { return libc::EINVAL as u32 };
            buf.queued = true;
            let (offset, size) = (buf.offset, buf.size);
            if let Some(dec) = s.dec.as_mut() {
                dec.capture(b.index, offset, size);
            }
        } else {
            return libc::EINVAL as u32;
        }
        0
    }

    /// Flushes the event FIFO into the guest's posted event buffers (the device lock held).
    fn flush_events(&self, dev: &MediaVirtio, st: &mut State) {
        while let Some(e) = st.fifo.front() {
            let mut iov = [Viov::EMPTY; 2];
            let Some((head, _)) = dev.pop(MEDIA_QUEUE_EVENT, &mut iov) else { break }; // no guest buffer: keep it
            let part = &iov[0];
            let mut written = 0;
            if part.writable() && part.len() >= 8 {
                part.write_at(0, &e.kind.to_le_bytes());
                part.write_at(4, &e.session.to_le_bytes());
                let body = e.body_len.min(part.len() as usize - 8);
                part.write_at(8, &e.body[..body]);
                written = 8 + body as u32;
            }
            dev.push(MEDIA_QUEUE_EVENT, head, written);
            st.fifo.pop_front();
        }
    }

    /// Pulls coded access units out of each streaming session's backend and turns them into CAPTURE DQBUF events.
    fn pump(&self, st: &mut State) {
        for slot in 0..MEDIA_SESSIONS {
            loop {
                let s = &mut st.sessions[slot];
                if !s.used || !s.capture_on || s.enc.is_none() {
                    break;
                }
                let Some(index) = s.capture.iter().position(|b| b.queued) else { break }; // none free; next poll
                let buf = s.capture[index];
                let Some(dst) = self.pool.at(buf.offset, buf.size) else { break };
                // SAFETY: a queued CAPTURE buffer inside the pool: the guest does not touch it until DQBUF.
                let dst = unsafe { std::slice::from_raw_parts_mut(dst, buf.size as usize) };
                let enc = s.enc.as_mut().unwrap();
                let coding = enc.coding();
                let polled = match enc.poll(dst) {
                    Ok(p) => p,
                    Err(_) => {
                        st.stats.errors += 1;
                        st.sessions[slot].counts.errors += 1;
                        break;
                    }
                };
                if polled.bytes == 0 && !polled.eos {
                    break; // nothing ready yet
                }
                let flags = if polled.key { MEDIA_BUF_FLAG_KEYFRAME } else { 0 }
                    | if polled.eos { MEDIA_BUF_FLAG_LAST } else { 0 };
                s.capture[index].queued = false;
                let id = s.id;
                push_dqbuf(
                    st,
                    slot,
                    MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE,
                    index,
                    polled.bytes as u32,
                    flags,
                    frame_id(polled.pts_us, st.sessions[slot].pts_step_us.max(1)),
                );
                st.busy_until_ms = monotonic_ms() + MEDIA_BUSY_MS; // the backend is giving: the next may follow at once
                if polled.bytes > 0 {
                    st.stats.frames_out += 1;
                    st.stats.coded[coding as usize] += 1;
                    let c = &mut st.sessions[slot].counts;
                    c.units += 1;
                    c.keys += u64::from(polled.key);
                    c.bytes += polled.bytes as u64;
                }
                if polled.eos {
                    push_v4l2_event(st, id, MEDIA_EVENT_EOS);
                    st.sessions[slot].draining = false;
                    break;
                }
            }
        }
    }

    /// Each decoder session's results into V4L2 events: its layout (SOURCE_CHANGE), its pictures (DQBUF of their
    /// CAPTURE buffers), a drain's end (EOS), counted.
    fn pump_decoders(&self, st: &mut State) {
        for slot in 0..MEDIA_SESSIONS {
            let Some(queue) = st.sessions[slot].events.clone() else { continue };
            let events: Vec<DecEvent> = queue.lock().unwrap_or_else(PoisonError::into_inner).drain(..).collect();
            for e in events {
                let s = &mut st.sessions[slot];
                let (id, codec) = (s.id, s.codec);
                match e {
                    DecEvent::Format(l) => {
                        if s.layout != Some(l) {
                            s.layout = Some(l);
                            logi!(
                                "decoder: session {id}: pictures {}x{} at a stride of {}",
                                l.width,
                                l.height,
                                l.stride
                            );
                            push_v4l2_event(st, id, MEDIA_EVENT_SOURCE_CHANGE);
                        }
                    }
                    DecEvent::Frame { index, bytes, pts, error, decode_us, wait_us, place_us } => {
                        let i = index as usize;
                        if !s.capture.get(i).is_some_and(|b| b.queued) {
                            st.stats.errors += 1; // not a buffer the decoder had
                            continue;
                        }
                        s.capture[i].queued = false;
                        s.out += 1;
                        let held = s.capture.iter().filter(|b| !b.queued).count() as u64;
                        st.stats.dec_held_sum += held;
                        st.stats.dec_held_pictures += 1;
                        if held == s.capture.len() as u64 {
                            st.stats.dec_all_held += 1;
                        }
                        let flags = if error { MEDIA_BUF_FLAG_ERROR } else { 0 };
                        push_dqbuf(st, slot, MEDIA_BUF_TYPE_VIDEO_CAPTURE_MPLANE, i, bytes, flags, pts);
                        if error {
                            st.stats.dropped(DROP_PLACE, 1);
                        } else if let Some(c) = decoder_index(codec) {
                            st.stats.decoded[c] += 1;
                        }
                        if decode_us != 0 {
                            st.stats.dec_us += u64::from(decode_us);
                            st.stats.dec_timed += 1;
                            st.dec_report.max_us = st.dec_report.max_us.max(decode_us);
                        }
                        if wait_us != 0 || place_us != 0 {
                            st.stats.dec_wait_us += u64::from(wait_us);
                            st.stats.dec_place_us += u64::from(place_us);
                            st.stats.dec_split += 1;
                            st.dec_report.max_place_us = st.dec_report.max_place_us.max(place_us);
                        }
                    }
                    DecEvent::Eos => {
                        // what the drain did not bring out never will
                        let lost = s.fed.saturating_sub(s.out);
                        st.stats.dropped(DROP_DRAIN, lost);
                        (s.fed, s.out, s.draining) = (0, 0, false);
                        push_v4l2_event(st, id, MEDIA_EVENT_EOS);
                    }
                }
            }
        }
    }

    /// One turn of the worker: pump, flush, and the 60 s lines when due. Whether an encoder session is open or an
    /// event waits (the worker then looks again [`MEDIA_IDLE_MS`] later at most: its guard), whether the busy time of
    /// a backend that cannot wake the worker runs (it is asked every 1 ms then), and the ms until a 60 s line is due
    /// (0: no window open).
    fn work(&self, dev: &MediaVirtio) -> (bool, bool, u64) {
        let mut st = self.state.borrow_mut();
        self.finish_opens(&mut st);
        self.pump(&mut st);
        self.pump_decoders(&mut st);
        self.flush_events(dev, &mut st);
        let now = monotonic_ms();
        let backend = self.decoder.as_ref().map_or("", |d| d.name());
        // each open encoder session's 10 s line (the worker looks every MEDIA_IDLE_MS at most while one is open)
        for line in st.session_lines(now) {
            logi!("{line}");
        }
        let due = [report(&mut st, now), dec_report(&mut st, now, backend)];
        let report_in = due.iter().copied().filter(|d| *d != 0).min().unwrap_or(0);
        // Something may still come without a command: an encoder's backend may hold a frame, an event may wait for a
        // buffer (the guest's kick wakes the worker when it gives one). A decoder wakes the worker with each result,
        // an encoder's backend with each unit ([`Session::wakes`]); one that cannot is asked every 1 ms while busy.
        let open = !st.fifo.is_empty() || st.sessions.iter().any(|s| s.used && s.role != Role::Decoder);
        let polled = st.sessions.iter().any(|s| s.used && s.enc.is_some() && !s.wakes);
        (open, polled && now < st.busy_until_ms, report_in)
    }

    fn command(&self, reads: &[&Viov], writes: &[&Viov]) -> Option<u32> {
        let mut cmd = [0u8; 20];
        let cmd_len = reads[0].len() as usize;
        reads[0].read_at(0, &mut cmd);
        let op = le::u32(&cmd, 0);
        let mut st = self.state.borrow_mut();
        st.busy_until_ms = monotonic_ms() + MEDIA_BUSY_MS; // a command: the worker looks at once, and often for a while
        self.wake.wake();
        // CLOSE comes with no buffer for an answer (DroidVMVirtioMedia.c droidvm_media_close sends the command
        // alone), so it is done before the answer's buffer is asked for. Until 2026-11-15 a command without one was
        // dropped: no session was ever closed, and the device's sessions were used up by the guest's start-up check
        // and the first encode.
        if op == MEDIA_CMD_CLOSE {
            if cmd_len >= 12 {
                if let Some(slot) = st.sessions.iter().position(|s| s.used && s.id == le::u32(&cmd, 8)) {
                    st.end_session(slot); // closes the backend's session
                }
            }
            let resp = writes.first().filter(|w| w.len() >= 8)?;
            resp.fill(0, 0, 8);
            return Some(8);
        }
        let resp = *writes.first()?;
        let cap = resp.len() as usize;
        if cap < 8 {
            return None;
        }
        resp.fill(0, 0, cap);
        let status = |code: u32| {
            resp.write_at(0, &code.to_le_bytes());
        };
        let written = match op {
            MEDIA_CMD_OPEN => {
                if cap < 16 {
                    8
                } else if let Some(slot) = st.sessions.iter().position(|s| !s.used) {
                    st.next_session += 1;
                    let id = st.next_session;
                    st.sessions[slot] = MediaSession { used: true, id, ..Default::default() };
                    // the backend gets ready for an encoder (the helper starts at the guest's first session: its
                    // transport's check at boot), so the first encode does not wait for MediaCodec's first load
                    self.backend.prepare();
                    resp.write_at(8, &id.to_le_bytes());
                    16
                } else {
                    st.stats.full += 1; // the guest's "stage 1 failed: 12"
                    status(libc::ENOMEM as u32);
                    16
                }
            }
            MEDIA_CMD_IOCTL if cmd_len >= 16 => {
                let slot = st.sessions.iter().position(|s| s.used && s.id == le::u32(&cmd, 8));
                let nr = le::u32(&cmd, 12);
                let mut scratch = [0u8; 1024];
                let len = reads.get(1).map_or(0, |out| out.read_at(0, &mut scratch));
                let back = writes.get(1).map_or(0, |inp| (inp.len() as usize).min(scratch.len()));
                let code = match slot {
                    Some(slot) => self.ioctl(&mut st, slot, nr, &mut scratch, len),
                    None => libc::ENODEV as u32,
                };
                status(code);
                if let Some(inp) = writes.get(1) {
                    if code == 0 {
                        inp.write_at(0, &scratch[..back]);
                    }
                }
                8 + back as u32
            }
            MEDIA_CMD_MMAP if cmd_len >= 20 && cap >= 24 => {
                let offset = u64::from(le::u32(&cmd, 16));
                let found = st.session(le::u32(&cmd, 8)).and_then(|s| {
                    s.output.iter().chain(s.capture.iter()).find(|b| b.offset == offset).map(|b| (offset, b.size))
                });
                // The answer is the buffer's place in the pool, not its address: the guest adds its media-host-pool
                // base (DroidVMVirtioMedia.c droidvm_media_mmap: `at > pool_size` is refused, then gpa = pool_base
                // + at). Until 2026-11-15 the pool's guest address was added here too, which the guest's bound
                // refused for every buffer.
                let (at, size) = found.unwrap_or((0, 0));
                status(if size != 0 { 0 } else { libc::EINVAL as u32 });
                resp.write_at(8, &at.to_le_bytes());
                resp.write_at(16, &size.to_le_bytes());
                24
            }
            MEDIA_CMD_IOCTL | MEDIA_CMD_MMAP | MEDIA_CMD_MUNMAP => 8,
            _ => {
                status(libc::ENOTTY as u32);
                8
            }
        };
        Some(written)
    }

    /// The counters (`br_encoder_get_stats`).
    pub fn stats(&self) -> Stats {
        self.state.borrow().stats
    }

    /// The pool's bytes in use (the tests: every buffer given back).
    pub fn pool_in_use(&self) -> u64 {
        self.state.borrow().alloc.in_use()
    }
}

impl Device for MediaDevice {
    fn handle(&self, _dev: &MediaVirtio, queue: u32, _head: u16, iov: &[Viov]) -> Option<u32> {
        if queue != MEDIA_QUEUE_COMMAND {
            return Some(0);
        }
        let reads: Vec<&Viov> = iov.iter().filter(|v| !v.writable()).take(4).collect();
        let writes: Vec<&Viov> = iov.iter().filter(|v| v.writable()).take(4).collect();
        if reads.first().is_none_or(|r| r.len() < 8) {
            return Some(0);
        }
        Some(self.command(&reads, &writes).unwrap_or(0))
    }

    fn config_read(&self, _dev: &MediaVirtio, offset: u32, _size: u32) -> u32 {
        match offset {
            0 => MEDIA_CAP_VIDEO_M2M_MPLANE | MEDIA_CAP_STREAMING, // device_caps
            4 => 1,                                                // device_type: 1 = encoder (host rig)
            8..40 => {
                // card: "oneios-encoder", or "oneios-encoder+decoder" when it decodes (the guest's decoderDevice and
                // encoderDevice look for the two words)
                let name: &[u8] = if self.decodes() { b"oneios-encoder+decoder" } else { b"oneios-encoder" };
                let mut card = [0u8; 36];
                card[..name.len()].copy_from_slice(name);
                let at = (offset - 8) as usize;
                le::u32(&card, at)
            }
            _ => 0,
        }
    }

    /// eventq: the guest gave event buffers back; the worker fills them (an event may have waited for one).
    fn kick(&self, _dev: &MediaVirtio, _queue: u32) {
        self.wake.wake();
    }

    /// Both queues honour the guest's VIRTQ_AVAIL_F_NO_INTERRUPT (2026-11-25): the staged DroidVMVirtioMedia.c (edit 7)
    /// sets it on the command queue, whose answers it reads as soon as its notify returns (commands are answered inside
    /// it, [`Self::command`]), and clears it on the event queue, whose interrupt wakes its event worker. With
    /// oneios-codec-irq=0 it sets it on both and polls: the line then stays down, as nothing waits for it.
    fn quiet_queues(&self) -> u32 {
        1 << MEDIA_QUEUE_COMMAND | 1 << MEDIA_QUEUE_EVENT
    }

    fn reset(&self, _dev: &MediaVirtio) {
        let mut st = self.state.borrow_mut();
        for slot in 0..MEDIA_SESSIONS {
            if st.sessions[slot].used {
                st.end_session(slot);
            }
        }
        st.fifo.clear();
    }
}

impl Drop for MediaDevice {
    fn drop(&mut self) {
        // The worker holds the device weakly: it ends at its next wake-up.
        self.wake.stop.store(true, Ordering::Release);
        self.wake.wake();
    }
}

/// The opener thread (decoder-open-async): each decoder opened in turn (one at a time, as on the vCPU under the
/// device's lock before), the result to the worker. It ends when the device (its queue's sender) is gone.
fn opener_thread(
    rx: mpsc::Receiver<OpenJob>,
    backend: Arc<dyn DecodeBackend>,
    opened: Arc<Mutex<Vec<Opened>>>,
    wake: Arc<Wake>,
) {
    while let Ok(job) = rx.recv() {
        let dec = backend.open_decoder(job.codec, job.width, job.height, job.sink);
        let us = job.since.elapsed().as_micros() as u64;
        opened.lock().unwrap_or_else(PoisonError::into_inner).push(Opened { slot: job.slot, id: job.id, dec, us });
        wake.wake();
    }
}

fn worker(dev: Weak<MediaVirtio>, wake: Arc<Wake>) {
    let mut line = WakesWindow::default();
    while !wake.stop.load(Ordering::Acquire) {
        let Some(dev) = dev.upgrade() else { break };
        let (open, busy, report_in) = {
            let guard = dev.lock();
            guard.work(&dev)
        };
        drop(dev);
        // the wake-ups line (2026-11-25): once every 30 s while the worker wakes, with no lock held
        let (line_in, said) = line.step(wake.counts(), monotonic_ms());
        if let Some(said) = said {
            logi!("{said}");
        }
        if busy {
            wake.tick(); // a backend that cannot wake the worker: asked again in 1 ms
        } else {
            // until a command, a kick, a decoder's result or an encoder's unit; with an encoder session open or an
            // event waiting, its guard at most; and no longer than a line's window (one wake-up for each)
            let guard = if open { MEDIA_IDLE_MS } else { 0 };
            let limit = [guard, report_in, line_in].into_iter().filter(|ms| *ms != 0).min().unwrap_or(0);
            wake.sleep(limit);
        }
    }
}

/// The "droidvm,virtio-media" device on xnuhost's transport (`br_encoder_create`). `pool_host` is the host mapping of
/// the media pool (guest physical `pool_gpa`, `pool_size` bytes) in which the MMAP'd V4L2 buffers live; the guest maps
/// the same pool through its device-tree media-host-pool property. With `decoder` (and `decoder=auto`) it decodes too.
/// None when the device could not be made.
///
/// # Safety
/// `pool_host` must point at `pool_size` bytes of guest RAM, mapped for as long as the device lives.
pub unsafe fn create(
    base: u64,
    spi: u32,
    backend: Option<Arc<dyn Backend>>,
    decoder: Option<Arc<dyn DecodeBackend>>,
    pool_host: *mut u8,
    pool_gpa: u64,
    pool_size: u64,
) -> Option<Arc<MediaVirtio>> {
    let (Some(backend), Some(host)) = (backend, NonNull::new(pool_host)) else {
        logi!("encoder: off: no media pool or backend");
        return None;
    };
    if pool_size < 2 << 20 {
        logi!("encoder: off: no media pool or backend");
        return None;
    }
    let name = backend.name();
    let wake = Arc::new(Wake::default());
    let device = MediaDevice {
        backend,
        decoder,
        pool: Pool { host, size: pool_size },
        state: RefCell::new(State::new(pool_size)),
        wake: Arc::clone(&wake),
        opener: RefCell::new(None),
        opened: Arc::default(),
    };
    let decodes = device.decodes();
    let decoder_name = device.decoder.as_ref().map(|d| d.name());
    let info =
        Info { device_id: MEDIA_VIRTIO_DEVICE_ID, features: 0, nqueues: MEDIA_NQUEUES, manual: 1 << MEDIA_QUEUE_EVENT };
    let dev = Virtio::create(base, spi, info, device, "virtio-media").ok()?;
    let weak = Arc::downgrade(&dev);
    if std::thread::Builder::new().name("encoder".into()).spawn(move || worker(weak, wake)).is_err() {
        loge!("encoder: no worker thread");
    }
    logi!(
        "encoder: on: {name} backend, media pool {} MiB at {pool_gpa:#x} ({MEDIA_SESSIONS} sessions)",
        pool_size >> 20
    );
    match (decoder_name, decodes) {
        (Some(d), true) => {
            let codecs: Vec<&str> =
                DECODER_CODECS.iter().filter(|c| decoder_format(true, **c)).map(|c| codec_name(*c)).collect();
            logi!("decoder: on: {d} backend, {} (decoder-codecs=)", codecs.join(", "));
        }
        (Some(_), false) => logi!("decoder: off (decoder=off): VideoToolbox decodes in software"),
        (None, _) => logi!("decoder: off: no decoder backend: VideoToolbox decodes in software"),
    }
    Some(dev)
}

/// The counters of a device (`br_encoder_get_stats`).
pub fn stats(dev: &MediaVirtio) -> Stats {
    dev.lock().stats()
}

/// The worker's wake-ups of a device since it was made, by why (the tests; the `media: 30 s` line says them).
pub fn wakes(dev: &MediaVirtio) -> Wakes {
    dev.lock().wake.counts()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wakes_line_comes_once_a_window_and_only_while_the_worker_wakes() {
        let mut w = WakesWindow::default();
        // a worker that never woke: no window, no line
        assert_eq!(w.step(Wakes::default(), 1000), (0, None));
        // the first wake-up opens it; the line 30 s later, with the counts since
        let a = Wakes { woken: 3, timed_out: 1, ticks: 0 };
        assert_eq!(w.step(a, 1000), (WAKES_REPORT_MS, None));
        let b = Wakes { woken: 903, timed_out: 21, ticks: 0 };
        assert_eq!(w.step(b, 1000 + WAKES_REPORT_MS - 1), (1, None));
        let (due, line) = w.step(b, 1000 + WAKES_REPORT_MS);
        assert_eq!(due, 0);
        assert_eq!(
            line.as_deref(),
            Some(
                "media: 30 s: worker woken 924: by data (commands, kicks, results, coded units) 903, by the timeout \
                 21; 1 ms looks 0"
            )
        );
        // nothing since: no window again; a 1 ms poller's looks show
        assert_eq!(w.step(b, 99_000), (0, None));
        let c = Wakes { ticks: 2000, ..b };
        assert_eq!(w.step(c, 100_000), (WAKES_REPORT_MS, None));
        let line = w.step(c, 130_000).1.expect("the line");
        assert!(line.contains("worker woken 2000: ") && line.ends_with("1 ms looks 2000"), "{line}");
    }

    #[test]
    fn a_wake_up_while_the_worker_works_is_kept_for_its_next_sleep() {
        let wake = Wake::default();
        assert!(!wake.sleep(1), "nothing for it: the timeout");
        wake.wake();
        assert!(wake.sleep(10_000), "woken before it slept: at once");
        wake.wake();
        wake.tick(); // a 1 ms look keeps it too
        assert!(wake.sleep(0), "no limit, but woken");
        assert_eq!(wake.counts(), Wakes { woken: 2, timed_out: 1, ticks: 1 });
    }

    #[test]
    fn the_60_s_line_comes_only_while_pictures_are_coded() {
        let mut st = State::new(1 << 20);
        // nothing coded: no window, whatever else moves
        st.stats.frames_in = 3;
        assert_eq!(report(&mut st, 1000), 0);
        // a picture coded: the window opens, the line is due 60 s later
        st.stats.coded[Coding::Main10 as usize] += 2;
        st.stats.coded[Coding::TenAsEight as usize] += 1;
        st.stats.sessions += 1;
        assert_eq!(report(&mut st, 5000), REPORT_MS);
        assert_eq!(report(&mut st, 5000 + REPORT_MS - 1), 1);
        st.stats.refused += 1;
        assert_eq!(
            report_text(&st.report.from, &st.stats),
            "encoder: 60 s: coded 8-bit 0, 10-bit as Main10 2, 10-bit as 8-bit 1; opens refused 1; sessions 1"
        );
        assert_eq!(report(&mut st, 5000 + REPORT_MS), 0); // said: the window is closed
        assert_eq!((st.report.from, st.report.since_ms), (st.stats, 0));
        // nothing more coded: no new window
        assert_eq!(report(&mut st, 200_000), 0);
        st.stats.coded[Coding::Eight as usize] += 1;
        assert_eq!(report(&mut st, 300_000), REPORT_MS);
        assert_eq!(
            report_text(&st.report.from, &st.stats),
            "encoder: 60 s: coded 8-bit 1, 10-bit as Main10 0, 10-bit as 8-bit 0; opens refused 0; sessions 0"
        );
    }

    #[test]
    fn the_decoders_60_s_line_comes_only_while_pictures_are_decoded() {
        let mut st = State::new(1 << 20);
        st.stats.dec_fed = 5; // fed, nothing out yet: no window
        assert_eq!(dec_report(&mut st, 1000, "x"), 0);
        st.stats.decoded[2] += 58;
        st.stats.decoded[0] += 2;
        st.stats.dec_fed += 57;
        st.stats.dropped(DROP_DRAIN, 1);
        st.stats.full += 2;
        st.stats.dec_sessions += 1;
        (st.stats.dec_us, st.stats.dec_timed) = (60 * 4500, 60);
        (st.stats.dec_opens, st.stats.dec_open_us, st.stats.dec_opens_off, st.stats.dec_feeds_queued) =
            (2, 50_000, 1, 3);
        assert_eq!(dec_report(&mut st, 2000, "x"), REPORT_MS);
        st.dec_report.max_us = 12_001;
        assert_eq!(
            dec_report_text(&st.dec_report.from, &st.stats, st.dec_report.max_us, 31_400, "mediacodec-helper", 0),
            "decoder: 60 s: decoded H.264 2, HEVC 0, VP9 58, AV1 0 of 57 fed; decode time avg 4.5 ms, max 13 ms; \
             dropped 1 (at a drain's end 1, at close 0, not placed 0, refused 0); sessions 1, opens refused 0 \
             (mediacodec-helper), opens with every session in use 2; opens 2 (1 off the vCPU, decoder-open-async), \
             open time avg 25.0 ms, max 31.4 ms; frames queued while opening 3"
        );
        // rt-spam3: what of the decode time was the wait for a capture buffer and the copy
        (st.stats.dec_wait_us, st.stats.dec_place_us, st.stats.dec_split) = (60 * 3000, 60 * 1500, 60);
        assert!(dec_report_text(&st.dec_report.from, &st.stats, 0, 0, "x", 2_400).ends_with(
            "; of the decode time (60 pictures): waiting for the guest's capture buffers avg 3.0 ms, copying into them \
             avg 1.50 ms (max 2.4 ms, decoder-place-threads=0)"
        ));
        // 2026-12-13: the CAPTURE buffers a session had and how many the guest held as each picture left
        (st.stats.dec_capture_made, st.stats.dec_capture_asks) = (8, 2);
        (st.stats.dec_held_sum, st.stats.dec_held_pictures, st.stats.dec_all_held) = (180, 60, 12);
        assert!(dec_report_text(&st.dec_report.from, &st.stats, 0, 0, "x", 0).ends_with(
            "; capture buffers 4.0 a session (2 asked, decoder-capture-buffers=4); as a picture left, the guest held \
             avg 3.0 of them, all of them 12 times"
        ));
        assert_eq!(dec_report(&mut st, 2000 + REPORT_MS, "x"), 0);
        assert_eq!((st.dec_report.since_ms, st.dec_report.max_us), (0, 0));
        assert_eq!(dec_report(&mut st, 900_000, "x"), 0); // nothing new
    }

    #[test]
    fn a_decoder_session_takes_more_capture_buffers_only_when_asked_and_only_its_share_of_the_pool() {
        let pool = 48 << 20;
        let p720 = 768 * 1280 * 3 / 2; // 1.4 MiB: spam3's Instagram HEVC
        let p1080 = 1088 * 1920 * 3 / 2; // 3 MiB
                                         // the default: as before (the guest asks 4; as many as fit, up to 8)
        assert_eq!(dec_capture_cap(0, p1080, pool), MEDIA_CAPTURE_BUFS);
        assert_eq!(dec_capture_cap(4, p720, pool), MEDIA_CAPTURE_BUFS);
        // more asked: that many, within a third of the pool, never fewer than 4
        assert_eq!(dec_capture_cap(12, p720, pool), 11);
        assert_eq!(dec_capture_cap(8, p720, pool), 8);
        assert_eq!(dec_capture_cap(12, p1080, pool), 5);
        assert_eq!(dec_capture_cap(12, 4096 * 2304 * 3 / 2, pool), 4);
        // what G_CTRL says: two, or the asked count less the guest's two
        assert_eq!(dec_min_capture(), DEC_MIN_CAPTURE);
    }

    #[test]
    fn an_encoder_session_says_its_counts_every_10_s_and_at_its_close() {
        let mut st = State::new(1 << 20);
        let open = 50_000;
        st.sessions[1] = MediaSession {
            used: true,
            id: 4,
            role: Role::Encoder,
            codec: MEDIA_PIXFMT_HEVC,
            width: 1920,
            height: 1080,
            opened_ms: open,
            win_ms: open,
            ..Default::default()
        };
        // a session nobody opened an encoder for (the start-up check) says nothing
        st.sessions[0] = MediaSession { used: true, id: 1, role: Role::Encoder, ..Default::default() };
        assert!(st.session_lines(open + SESSION_LINE_MS - 1).is_empty());
        assert!(close_line(&st.sessions[0], open + 60_000).is_none());
        // zm38: no picture in the first 10 s: said once
        assert_eq!(
            st.session_lines(open + SESSION_LINE_MS),
            ["encoder: session 4: 10 s: frames in 0, coded 0 (keyframes 0), 0 KiB, errors 0: no picture from the \
              guest since the open; coded 0.0 Mbit/s"]
        );
        // still nothing: no more lines
        assert!(st.session_lines(open + 2 * SESSION_LINE_MS).is_empty());
        // pictures: the window's own counts
        st.sessions[1].counts =
            EncCounts { frames_in: 300, units: 298, keys: 10, bytes: 3 << 20, errors: 0, ..Default::default() };
        assert_eq!(
            st.session_lines(open + 3 * SESSION_LINE_MS),
            ["encoder: session 4: 10 s: frames in 300, coded 298 (keyframes 10), 3072 KiB, errors 0; coded 2.5 Mbit/s"]
        );
        st.sessions[1].counts.frames_in += 30;
        st.sessions[1].counts.units += 31;
        st.sessions[1].counts.bytes += 100;
        assert_eq!(
            st.session_lines(open + 4 * SESSION_LINE_MS),
            ["encoder: session 4: 10 s: frames in 30, coded 31 (keyframes 0), 1 KiB, errors 0; coded 0.0 Mbit/s"]
        );
        assert_eq!(
            close_line(&st.sessions[1], open + 43_650).unwrap(),
            "encoder: session 4 closed after 43.6 s (HEVC 1920x1080): frames in 330, coded 329 (keyframes 10), \
             3073 KiB, errors 0; not coded 1"
        );
        // the pictures' sample (2026-12-11, zm73): all-zero tiles say green
        let zero = vec![0u8; 512 * 512 * 3 / 2];
        assert_eq!(
            picture_sample(&zero, 512, 512, false),
            Some(PictureSample { y: 0, cb: 0, cr: 0, zero: true, border: false })
        );
        assert_eq!(picture_sample(&zero[1..], 512, 512, false), None);
        let mut grey = vec![100u8; 64 * 64];
        grey.extend(std::iter::repeat_n([120u8, 140], 64 * 32).flatten());
        assert_eq!(
            picture_sample(&grey, 64, 64, false),
            Some(PictureSample { y: 100, cb: 120, cr: 140, zero: false, border: false })
        );
        let p010: Vec<u8> = grey.iter().flat_map(|&v| (u16::from(v) << 8).to_le_bytes()).collect();
        assert_eq!(
            picture_sample(&p010, 64, 64, true),
            Some(PictureSample { y: 100, cb: 120, cr: 140, zero: false, border: false })
        );
        // a black band along an edge of a picture that is not black (2026-12-12): counted; a black picture is not
        let (bw, bh) = (256u32, 128u32);
        let mut banded = vec![120u8; (bw * bh) as usize];
        for row in 0..4 {
            banded[(row * bw) as usize..((row + 1) * bw) as usize].fill(16);
        }
        banded.extend(std::iter::repeat_n([128u8, 128], (bw * bh / 4) as usize).flatten());
        assert!(picture_sample(&banded, bw, bh, false).unwrap().border, "the top band");
        let mut left = vec![120u8; (bw * bh) as usize];
        for row in 0..bh {
            left[(row * bw) as usize..(row * bw + 4) as usize].fill(16);
        }
        left.extend(std::iter::repeat_n([128u8, 128], (bw * bh / 4) as usize).flatten());
        assert!(picture_sample(&left, bw, bh, false).unwrap().border, "the left band");
        let mut black = vec![16u8; (bw * bh) as usize];
        black.extend(std::iter::repeat_n([128u8, 128], (bw * bh / 4) as usize).flatten());
        assert!(!picture_sample(&black, bw, bh, false).unwrap().border, "a black picture has no border");
        // the frame id as MediaCodec's timestamp, one frame time apart, and back (zm149: ids given as seconds)
        let step = frame_step_us(&EncoderConfig::default());
        assert_eq!(step, 33_333);
        assert_eq!(frame_pts_us(30, step), 999_990);
        for id in [0i64, 1, 2, 29, 30, 1_000_000] {
            assert_eq!(frame_id(frame_pts_us(id, step), step), id);
        }
        assert_eq!(frame_step_us(&EncoderConfig { fps: 60, ..Default::default() }), 16_666);
        // the window line's rate, the asked rate and the pictures
        let from = EncCounts::default();
        let now = EncCounts {
            frames_in: 300,
            units: 300,
            keys: 5,
            bytes: 12_960_000,
            sampled: 300,
            y_sum: 300 * 42,
            cb_sum: 300 * 147,
            cr_sum: 300 * 130,
            border: 2,
            ..Default::default()
        };
        let asked = asked_text(MEDIA_PIXFMT_HEVC, 1920, 1080, &EncoderConfig::default());
        assert_eq!(asked, "VBR 10.4 Mbit/s at 30 fps");
        assert_eq!(
            session_window_text(10, &from, &now, false, 10_000, &asked),
            "encoder: session 10: 10 s: frames in 300, coded 300 (keyframes 5), 12657 KiB, errors 0; coded 10.4 \
             Mbit/s, asked VBR 10.4 Mbit/s at 30 fps; input Y 42 Cb 147 Cr 130 (300 sampled), black-bordered 2, \
             all-zero 0"
        );
        assert_eq!(asked_text(MEDIA_PIXFMT_HEVC, 512, 512, &EncoderConfig::default()), "CQ quality 90 at 30 fps");
        let c = EncCounts { frames_in: 2, units: 2, sampled: 2, zero: 2, ..Default::default() };
        assert_eq!(
            sample_text(&c),
            "; input Y 0 Cb 0 Cr 0 (2 sampled), all-zero 2 (green: every picture the guest gave was empty)"
        );
        let c = EncCounts { sampled: 2, y_sum: 200, cb_sum: 256, cr_sum: 256, zero: 1, ..Default::default() };
        assert_eq!(sample_text(&c), "; input Y 100 Cb 128 Cr 128 (2 sampled), all-zero 1");
        assert_eq!(sample_text(&EncCounts::default()), "");
        st.sessions[1].counts = EncCounts { errors: 2, ..Default::default() };
        assert_eq!(
            close_line(&st.sessions[1], open + 1_000).unwrap(),
            "encoder: session 4 closed after 1.0 s (HEVC 1920x1080): frames in 0, coded 0 (keyframes 0), 0 KiB, \
             errors 2; not coded 0; no picture from the guest"
        );
        // a decoder session has no such line
        st.sessions[2] = MediaSession { used: true, id: 5, role: Role::Decoder, opened_ms: 1, ..Default::default() };
        assert!(close_line(&st.sessions[2], 10).is_none());
        st.end_session(1);
        assert!(!st.sessions[1].used);
    }

    #[test]
    fn the_pool_is_given_first_fit_and_taken_back() {
        let mut a = Alloc::new(64 << 10);
        let (x, y, z) = (a.take(4096).unwrap(), a.take(5000).unwrap(), a.take(4096).unwrap());
        assert_eq!((x, y, z), (0, 4096, 12288));
        assert_eq!(a.take(52 << 10), None); // 48 KiB left of 64
        a.give(y);
        assert_eq!(a.take(8192), Some(4096)); // the gap y left
        assert_eq!(a.take(52 << 10), None);
        assert_eq!(a.take(48 << 10), Some(16384));
        assert_eq!(a.in_use(), 64 << 10);
        for o in [x, 4096, z, 16384] {
            a.give(o);
        }
        assert_eq!(a.in_use(), 0);
        assert_eq!(a.take(u64::MAX), None);
    }
}
