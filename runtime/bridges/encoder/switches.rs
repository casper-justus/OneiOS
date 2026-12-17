// SPDX-License-Identifier: MIT
//! The encoder's and the decoder's switches (docs/switches.md), set once by xnuhost from its config before the
//! device is made (`encoder-10bit=`, `encoder-warmup=`, and since 2026-11-24 `decoder=` and `decoder-codecs=`, of the
//! image's xnuhost.conf) and passed to the helper process on its command
//! line (`oneios-encoder 3 [no-main10] [no-warmup]`). One relaxed load where each is used. The defaults are main's
//! behaviour (b3da193); the other values are the behaviour before it, so a fault can be pinned by turning one off.
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};

/// What the device does with iOS's 10-bit pictures (`encoder-10bit=`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TenBit {
    /// main10 (b3da193): the device takes P010; HEVC Main10 where the encoder offers it, else 8-bit of the high bytes.
    Main10 = 0,
    /// 8bit: the device takes P010 and codes it 8-bit (the high bytes); Main10 is never tried.
    EightBit = 1,
    /// nv12: the device lists and takes no P010: the guest sends NV12 (its high bytes), as before b3da193 on the host.
    Nv12 = 2,
}

impl TenBit {
    pub fn parse(v: &str) -> Option<TenBit> {
        match v {
            "main10" => Some(TenBit::Main10),
            "8bit" => Some(TenBit::EightBit),
            "nv12" => Some(TenBit::Nv12),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TenBit::Main10 => "main10",
            TenBit::EightBit => "8bit",
            TenBit::Nv12 => "nv12",
        }
    }

    fn from_u8(v: u8) -> TenBit {
        match v {
            1 => TenBit::EightBit,
            2 => TenBit::Nv12,
            _ => TenBit::Main10,
        }
    }
}

static TEN_BIT: AtomicU8 = AtomicU8::new(TenBit::Main10 as u8);
static WARMUP: AtomicBool = AtomicBool::new(true);
/// decoder= (2026-11-24): auto (the device decodes too) or off (an encoder only: iOS decodes in software, as before).
static DECODER: AtomicBool = AtomicBool::new(true);
/// decoder-codecs=: the codecs the decoder offers, bit i of [`crate::proto::DECODER_CODECS`] (h264, hevc, vp9, av1).
static DECODER_CODECS: AtomicU32 = AtomicU32::new(ALL_CODECS);

/// decoder-open-async (2026-12-13, default off; an A/B): a decoder session's STREAMON of OUTPUT is answered at once
/// and the decoder opens on the device's opener thread, not on the vCPU that sent the command with the device's lock
/// held. blob0's Instagram: 56 AV1 opens of 20-33 ms each, 49 of the 72 vCPU stalls "in futex" within 60 ms of one.
static DECODER_OPEN_ASYNC: AtomicBool = AtomicBool::new(false);

/// decoder-place-threads=N (rt-spam3, 2026-12-13; 0, the default: one thread, as before): a decoded picture's copy
/// from MediaCodec's output buffer into the guest's CAPTURE buffer in N strips of rows on N threads (2..=8), so the
/// frame path never has one thread copy a whole picture (decoder.rs OutLayout::place_split). Passed to the helper as
/// `place-threads=N`.
static DECODER_PLACE_THREADS: AtomicU32 = AtomicU32::new(0);
const PLACE_WORDS: [&str; 9] = [
    "place-threads=0",
    "place-threads=1",
    "place-threads=2",
    "place-threads=3",
    "place-threads=4",
    "place-threads=5",
    "place-threads=6",
    "place-threads=7",
    "place-threads=8",
];

/// xnuhost (before the device is made), or the helper from its command line: `decoder-place-threads=` (at most 8).
pub fn set_decoder_place_threads(n: u32) {
    DECODER_PLACE_THREADS.store(n.min(8), Ordering::Relaxed);
}

/// The copy's threads ([`set_decoder_place_threads`]; 0 or 1: one).
pub fn decoder_place_threads() -> u32 {
    DECODER_PLACE_THREADS.load(Ordering::Relaxed)
}

/// decoder-fallback (rt-dec2, 2026-12-13; default off): a decoder component whose drains end with frames fed and no
/// picture out (dec1: c2.qti.av1.decoder.low_latency, 0 of 38 AV1 frames, and c2.qti.avc.decoder.low_latency, 4 of 64
/// H.264 frames: their output format never had a stride, MediaCodec gave no picture before the end of stream) is left
/// for this codec after [`FALLBACK_STRIKES`] such drains in a row, the next open taking the next of the open's
/// attempts, the platform's software decoder last (`c2.android.*`, added to the attempts only with this switch). Off:
/// the drains are counted and said, the attempts stay as they were. Passed to the helper as `fallback`.
static DECODER_FALLBACK: AtomicBool = AtomicBool::new(false);
/// drains in a row ending with frames fed and no picture before a component is left (decoder-fallback)
pub const FALLBACK_STRIKES: u32 = 2;

/// xnuhost (before the device is made), or the helper from its command line: `decoder-fallback=`.
pub fn set_decoder_fallback(on: bool) {
    DECODER_FALLBACK.store(on, Ordering::Relaxed);
}

/// Whether a component that loses every picture is left ([`set_decoder_fallback`]).
pub fn decoder_fallback() -> bool {
    DECODER_FALLBACK.load(Ordering::Relaxed)
}

/// decoder-capture-buffers=N (2026-12-13; 0, the default: 4, as before): the CAPTURE buffers a decoder session asks
/// for. The guest asks V4L2_CID_MIN_BUFFERS_FOR_CAPTURE plus two; spam3's Instagram HEVC waited 67-89 ms a picture for
/// one of its 4 to come back. At most 12, and each session's at most a third of the media pool (media_device.rs).
static DECODER_CAPTURE_BUFFERS: AtomicU32 = AtomicU32::new(0);

/// xnuhost (before the device is made): `decoder-capture-buffers=` (at most 12).
pub fn set_decoder_capture_buffers(n: u32) {
    DECODER_CAPTURE_BUFFERS.store(n.min(12), Ordering::Relaxed);
}

/// The CAPTURE buffers a decoder session asks for: 4 (as before) with the switch at 0..=4.
pub fn decoder_capture_buffers() -> u32 {
    DECODER_CAPTURE_BUFFERS.load(Ordering::Relaxed).clamp(4, 12)
}

/// NOTE (2026-12-13): not needed. `encctl decode` showed Qualcomm's AV1 decoder takes MP4-style frames without
/// delimiters; the refusals were the two different sequence headers before a session's first frame (decoder-av1-seq).
/// The rest of this comment is the first guess, kept for the record:
/// decoder-av1-td (rt-av1, 2026-12-13; default off): an AV1 frame without a temporal delimiter at its start gets one (the
/// OBU header 0x12, size 0) before it and before the sequence header put in front of it. MP4 samples carry none (AV1 in
/// ISOBMFF drops them), and Qualcomm's AV1 decoder refuses such a buffer: dec2 (Instagram) had every input of
/// c2.qti.av1.decoder(.low_latency) come back from the firmware with V4L2_BUF_FLAG_ERROR (logcat
/// `QC2V4L2PollThread: Unsupported input buffer`), no picture, and decoder-fallback down to dav1d (18 of 58, avg 513 ms).
/// An IVF from ffmpeg (its muxer inserts the delimiters) decoded 15 of 15 on the same component. Passed to the helper as
/// `av1-td`.
static DECODER_AV1_TD: AtomicBool = AtomicBool::new(false);

/// xnuhost (before the device is made), or the helper from its command line: `decoder-av1-td=`.
pub fn set_decoder_av1_td(on: bool) {
    DECODER_AV1_TD.store(on, Ordering::Relaxed);
}

/// Whether an AV1 frame without a temporal delimiter gets one ([`set_decoder_av1_td`]).
pub fn decoder_av1_td() -> bool {
    DECODER_AV1_TD.load(Ordering::Relaxed)
}

/// decoder-av1-sizes (2026-12-13; default off): every OBU of an AV1 frame gets its size field (obu_has_size_field 1, the
/// low-overhead bitstream format of the AV1 spec 5.2, which an IVF from ffmpeg has and Qualcomm's AV1 decoder parses).
/// AV1 in ISOBMFF lets a sample's last OBU leave its size out (it runs to the end of the sample); fed as it is, such
/// an OBU does not parse in the low-overhead format. keep2 (Instagram, decoder-av1-td=1): c2.qti.av1 still gave no
/// picture for 1080x1920 and 1440x2560 frames. Passed to the helper as `av1-sizes`.
static DECODER_AV1_SIZES: AtomicBool = AtomicBool::new(false);

/// xnuhost (before the device is made), or the helper from its command line: `decoder-av1-sizes=`.
pub fn set_decoder_av1_sizes(on: bool) {
    DECODER_AV1_SIZES.store(on, Ordering::Relaxed);
}

/// Whether an AV1 OBU without its size field gets one ([`set_decoder_av1_sizes`]).
pub fn decoder_av1_sizes() -> bool {
    DECODER_AV1_SIZES.load(Ordering::Relaxed)
}

/// decoder-av1-seq (2026-12-13; default off): an AV1 frame that starts with more than one sequence header OBU keeps only
/// the last ([`crate::decoder::av1_one_sequence_header`]), and the one kept to send again after a drain is the last too.
/// The guest puts the av1C's sequence header before a session's first frame; Instagram's frames carry their own,
/// which differs, and Qualcomm's AV1 decoder gives no picture for the pair (the 10 sessions decoder-dump saved from
/// Instagram: 0 of 21 frames; with the first sequence header removed, 21 of 21). Passed to the helper as `av1-seq`.
static DECODER_AV1_SEQ: AtomicBool = AtomicBool::new(false);

/// xnuhost (before the device is made), or the helper from its command line: `decoder-av1-seq=`.
pub fn set_decoder_av1_seq(on: bool) {
    DECODER_AV1_SEQ.store(on, Ordering::Relaxed);
}

/// Whether an AV1 frame keeps only its last sequence header ([`set_decoder_av1_seq`]).
pub fn decoder_av1_seq() -> bool {
    DECODER_AV1_SEQ.load(Ordering::Relaxed)
}

/// decoder-dump (2026-12-13; default off, a debugging tool): the first [`DUMP_FRAMES`] frames of each VP9 or AV1 decoder
/// session, as the guest fed them (before decoder-av1-td or decoder-av1-sizes), saved as an IVF file under [`DUMP_DIR`]
/// (at most [`DUMP_FILES`] files a helper), for `encctl decode FILE` to replay without a session. Passed to the helper
/// as `dump`.
static DECODER_DUMP: AtomicBool = AtomicBool::new(false);

/// Where decoder-dump writes, and how much.
pub const DUMP_DIR: &str = "/data/local/tmp/oneios/decdump";
pub const DUMP_FRAMES: u32 = 120;
pub const DUMP_FILES: u32 = 12;

/// xnuhost (before the device is made), or the helper from its command line: `decoder-dump=`.
pub fn set_decoder_dump(on: bool) {
    DECODER_DUMP.store(on, Ordering::Relaxed);
}

/// Whether decoder sessions are saved ([`set_decoder_dump`]).
pub fn decoder_dump() -> bool {
    DECODER_DUMP.load(Ordering::Relaxed)
}

/// xnuhost (before the device is made): `decoder-open-async=`.
pub fn set_decoder_open_async(on: bool) {
    DECODER_OPEN_ASYNC.store(on, Ordering::Relaxed);
}

/// Whether a decoder opens off the vCPU ([`set_decoder_open_async`]).
pub fn decoder_open_async() -> bool {
    DECODER_OPEN_ASYNC.load(Ordering::Relaxed)
}

/// Every decoder codec.
pub const ALL_CODECS: u32 = 0xf;
const CODEC_WORDS: [&str; 4] = ["h264", "hevc", "vp9", "av1"];

/// xnuhost (before the device is made), or the helper from its command line.
pub fn set(ten: TenBit, warmup: bool) {
    TEN_BIT.store(ten as u8, Ordering::Relaxed);
    WARMUP.store(warmup, Ordering::Relaxed);
}

/// xnuhost (before the device is made): `decoder=` and `decoder-codecs=`.
pub fn set_decoder(on: bool, codecs: u32) {
    DECODER.store(on, Ordering::Relaxed);
    DECODER_CODECS.store(codecs & ALL_CODECS, Ordering::Relaxed);
}

/// Whether the device decodes (decoder=auto).
pub fn decoder() -> bool {
    DECODER.load(Ordering::Relaxed)
}

/// The codecs it decodes, as bits.
pub fn decoder_codecs() -> u32 {
    DECODER_CODECS.load(Ordering::Relaxed)
}

/// `decoder-codecs=`'s words (h264, hevc, vp9, av1, comma separated, at least one) as bits; None for another word.
pub fn parse_codecs(v: &str) -> Option<u32> {
    let mut bits = 0;
    for word in v.split(',').map(str::trim) {
        bits |= 1 << CODEC_WORDS.iter().position(|w| *w == word)?;
    }
    (bits != 0).then_some(bits)
}

/// The bits as `decoder-codecs=`'s words.
pub fn codecs_text(bits: u32) -> String {
    CODEC_WORDS.iter().enumerate().filter(|(i, _)| bits & (1 << i) != 0).map(|(_, w)| *w).collect::<Vec<_>>().join(",")
}

pub fn ten_bit() -> TenBit {
    TenBit::from_u8(TEN_BIT.load(Ordering::Relaxed))
}

/// encoder-warmup (b3da193): the helper starts at the guest's first virtio-media session and opens one HEVC encoder at
/// once; off: it starts at the first encode and opens nothing ahead (its binder threads start either way: a fix, not a
/// choice).
pub fn warmup() -> bool {
    WARMUP.load(Ordering::Relaxed)
}

/// The helper's command line words after its fd.
pub fn helper_args() -> Vec<&'static str> {
    let mut a = Vec::new();
    if ten_bit() != TenBit::Main10 {
        a.push("no-main10"); // the helper never sees P010 with nv12, so this word covers both
    }
    if !warmup() {
        a.push("no-warmup");
    }
    let n = decoder_place_threads() as usize;
    if n > 1 {
        a.push(PLACE_WORDS[n.min(8)]);
    }
    if decoder_fallback() {
        a.push("fallback");
    }
    if decoder_av1_td() {
        a.push("av1-td");
    }
    if decoder_av1_sizes() {
        a.push("av1-sizes");
    }
    if decoder_dump() {
        a.push("dump");
    }
    if decoder_av1_seq() {
        a.push("av1-seq");
    }
    a
}

/// The helper: its command line words (after the fd).
pub fn from_helper_args<'a>(words: impl Iterator<Item = &'a str>) {
    let (mut ten, mut warm) = (TenBit::Main10, true);
    for w in words {
        match w {
            "no-main10" => ten = TenBit::EightBit,
            "no-warmup" => warm = false,
            "fallback" => set_decoder_fallback(true),
            "av1-td" => set_decoder_av1_td(true),
            "av1-sizes" => set_decoder_av1_sizes(true),
            "dump" => set_decoder_dump(true),
            "av1-seq" => set_decoder_av1_seq(true),
            w if w.starts_with("place-threads=") => {
                set_decoder_place_threads(w["place-threads=".len()..].parse().unwrap_or(0));
            }
            _ => {}
        }
    }
    set(ten, warm);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words() {
        // These switches are process-global in production. Keep the test
        // mutations out of the process running the other encoder tests.
        const CHILD: &str = "ONEIOS_ENCODER_SWITCHES_TEST_CHILD";
        if std::env::var_os(CHILD).as_deref() != Some(std::ffi::OsStr::new("1")) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "switches::tests::words", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .expect("start isolated encoder switch test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("ENCODER_SWITCHES_CHILD_OK"),
                "isolated switch test failed: {}\\n{}\\n{}",
                output.status,
                stdout,
                stderr
            );
            return;
        }
        for w in ["main10", "8bit", "nv12"] {
            let t = TenBit::parse(w).unwrap();
            assert_eq!((t.as_str(), TenBit::from_u8(t as u8)), (w, t));
        }
        assert_eq!(TenBit::parse("10"), None);
        assert_eq!(parse_codecs("h264,hevc,vp9,av1"), Some(ALL_CODECS));
        assert_eq!(parse_codecs("vp9, h264"), Some(0b101));
        assert_eq!((parse_codecs("vp8"), parse_codecs("")), (None, None));
        assert_eq!(codecs_text(0b1010), "hevc,av1");
        assert_eq!(codecs_text(ALL_CODECS), "h264,hevc,vp9,av1");
        // decoder-place-threads: to the helper as a word, read back there
        set_decoder_place_threads(4);
        assert!(helper_args().contains(&"place-threads=4"));
        set_decoder_place_threads(0);
        assert!(!helper_args().iter().any(|w| w.starts_with("place-threads")));
        from_helper_args(["place-threads=12"].into_iter());
        assert_eq!(decoder_place_threads(), 8);
        set_decoder_place_threads(0);
        // decoder-fallback: a word too
        set_decoder_fallback(true);
        assert!(helper_args().contains(&"fallback"));
        set_decoder_fallback(false);
        assert!(!helper_args().contains(&"fallback"));
        from_helper_args(["fallback"].into_iter());
        assert!(decoder_fallback());
        set_decoder_fallback(false);
        // decoder-av1-td: a word too
        set_decoder_av1_td(true);
        assert!(helper_args().contains(&"av1-td"));
        set_decoder_av1_td(false);
        assert!(!helper_args().contains(&"av1-td"));
        from_helper_args(["av1-td"].into_iter());
        assert!(decoder_av1_td());
        set_decoder_av1_td(false);
        println!("ENCODER_SWITCHES_CHILD_OK");
    }
}
