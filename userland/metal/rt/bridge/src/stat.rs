// SPDX-License-Identifier: MIT
//! The GPU readback tool (docs/gpu.md "The GPU readback tool"; rt patch 0056): what a named kernel or render pass left in
//! the textures and buffers it reaches, read back after its command buffer completes and said one line a resource.
//!
//! Off unless a boot word names kernels or command buffer labels (`oneios-gpu-stat-kernels=`, `oneios-gpu-stat-labels=`;
//! `userland/metal/rt/RtSwitches.inc` turns them into `METAL2VULKAN_GPU_STAT_*`). Off, a command buffer, an encoder, a
//! dispatch and a label each pay one load of a `OnceLock` and nothing else: no system call, no allocation.
//!
//! On, a compute dispatch whose function matches (or any of a command buffer whose label matches, for the first
//! `METAL2VULKAN_GPU_STAT_LABEL_COUNT` such command buffers) copies, right after it and before the encoder's next
//! dispatch, a grid of rows of each texture its kernel reaches and samples of each buffer (rt 0056's copies between
//! dispatches), into one Shared block of its own; a render pass whose pipelines' functions match copies its colour
//! attachments the same way after it ends, in a blit encoder of its own. When the command buffer completes, each
//! resource's samples are decoded by the Vulkan format the copy moved and said as one line:
//!
//! `gpu-stat: cb 12 "label" #3 compute NAME (threadgroups 63x47x1, threadgroup 32x32x1): w tex 1 RG8Unorm 2016x1512
//! R8G8_UNORM: mean 0.502 0.498 min 0.443 0.451 max 0.561 0.553 (64x64 points, NaN 0, inf 0, zero 0)`
//!
//! and, for each two-channel texture of a dispatch that also reaches a one-channel one (a chroma plane beside its
//! luma), the two-channel means by the one-channel value's quarter at the same place: `... by r tex 0's value: [0,.25)
//! 3000 at 0.500 0.500; ...`. At most `METAL2VULKAN_GPU_STAT_MAX` dispatches and passes a process (default 256).

use crate::abi::device::{device_of, DeviceRef};
use ash::vk;
use metal2vulkan_runtime as rt;
use std::collections::VecDeque;
use std::ffi::{c_char, CString};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// A name pattern of a boot word's list: a whole name, or a prefix where it ends in `*` (`*` alone: every name).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pattern {
    Name(String),
    Prefix(String),
}

impl Pattern {
    pub(crate) fn matches(&self, name: &str) -> bool {
        match self {
            Pattern::Name(whole) => whole == name,
            Pattern::Prefix(start) => name.starts_with(start.as_str()),
        }
    }
}

/// The patterns of a comma-separated list; empty items are skipped.
pub(crate) fn patterns(list: Option<&str>) -> Vec<Pattern> {
    let items = list.unwrap_or("").split(',').map(str::trim).filter(|item| !item.is_empty());
    items
        .map(|item| match item.strip_suffix('*') {
            Some(start) => Pattern::Prefix(start.to_string()),
            None => Pattern::Name(item.to_string()),
        })
        .collect()
}

fn any(patterns: &[Pattern], name: &str) -> bool {
    patterns.iter().any(|pattern| pattern.matches(name))
}

/// What the boot words asked for.
#[derive(Debug)]
pub(crate) struct Config {
    /// Compute functions, and render pipelines' fragment (or vertex) functions, read back at every dispatch or pass.
    pub(crate) kernels: Vec<Pattern>,
    /// Command buffer labels whose every compute dispatch and render pass is read back.
    pub(crate) labels: Vec<Pattern>,
    /// How many command buffers of a matching label are read back, in all (default 1).
    pub(crate) label_count: u32,
    /// How many dispatches and passes a process reads back, in all (default 256).
    pub(crate) max: u32,
    /// The sample grid's side: rows of a texture and points of a row (4..=256, default 64).
    pub(crate) grid: u32,
    /// From the first dispatch or pass of one of these on, every dispatch and pass is read back (zm82: the stages before
    /// a named one, whose names were not known).
    pub(crate) from: Vec<Pattern>,
    /// At the first dispatch or pass the tool wants, the names of up to this many before it are said (default 0).
    pub(crate) trail: u32,
}

impl Config {
    /// The configuration of the variables' values; `None` (off) where neither list names anything.
    pub(crate) fn of(
        kernels: Option<&str>,
        labels: Option<&str>,
        label_count: Option<&str>,
        max: Option<&str>,
        grid: Option<&str>,
        from: Option<&str>,
        trail: Option<&str>,
    ) -> Option<Config> {
        let (kernels, labels, from) = (patterns(kernels), patterns(labels), patterns(from));
        if kernels.is_empty() && labels.is_empty() && from.is_empty() {
            return None;
        }
        let number =
            |text: Option<&str>, default: u32| text.and_then(|t| t.trim().parse::<u32>().ok()).unwrap_or(default);
        Some(Config {
            kernels,
            labels,
            label_count: number(label_count, 1),
            max: number(max, 256),
            grid: number(grid, 64).clamp(4, 256),
            from,
            trail: number(trail, 0).min(TRAIL_MAX),
        })
    }
}

/// The process's configuration, read once from `METAL2VULKAN_GPU_STAT_KERNELS`, `_LABELS`, `_LABEL_COUNT`, `_MAX` and
/// `_GRID`; `None` (the tool off) where neither list is set.
pub(crate) fn config() -> Option<&'static Config> {
    static CONFIG: OnceLock<Option<Config>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let var = |name: &str| std::env::var(format!("METAL2VULKAN_GPU_STAT_{name}")).ok();
            let config = Config::of(
                var("KERNELS").as_deref(),
                var("LABELS").as_deref(),
                var("LABEL_COUNT").as_deref(),
                var("MAX").as_deref(),
                var("GRID").as_deref(),
                var("FROM").as_deref(),
                var("TRAIL").as_deref(),
            );
            if let Some(c) = &config {
                say(&format!(
                    "gpu-stat: on (kernels {:?}, labels {:?}, {} labelled command buffers, at most {} reads, grid {}, from {:?}, trail {})",
                    c.kernels, c.labels, c.label_count, c.max, c.grid, c.from, c.trail
                ));
            }
            config
        })
        .as_ref()
}

type Sink = unsafe extern "C" fn(*const c_char);
static SINK: OnceLock<Sink> = OnceLock::new();

/// Where the tool's lines go: the plug-in passes its `os_log` writer (RtSwitches.inc) as it loads. Without one they go
/// to standard error (the host tests).
#[unsafe(no_mangle)]
pub extern "C" fn nmb_gpu_stat_sink(sink: Option<Sink>) {
    if let Some(sink) = sink {
        let _ = SINK.set(sink);
    }
}

pub(crate) fn say(line: &str) {
    match (SINK.get(), CString::new(line)) {
        // SAFETY: the sink takes a C string for the length of the call (RtSwitches.inc's writer).
        (Some(sink), Ok(text)) => unsafe { sink(text.as_ptr()) },
        _ => eprintln!("{line}"),
    }
}

/// The lasting line for the first two-plane texture of each Metal format over each surface 4CC a process makes (16 pairs
/// at most): `native-metal: two-plane texture: format 546 over a 'p420' surface, 1180x2556, held in RGB10A2Unorm`.
/// zm184: the render server's texture over the front video preview's packed 10-bit surfaces was refused 1461 times and
/// no line said which formats it did get (rt 0069). To the plug-in's `os_log` writer (`nmb_gpu_stat_sink`), else
/// standard error.
pub(crate) fn two_plane_made(format: u64, fourcc: u32, width: u32, height: u32, held: rt::PixelFormat) {
    static SEEN: Mutex<Vec<(u64, u32)>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() >= 16 || seen.contains(&(format, fourcc)) {
        return;
    }
    seen.push((format, fourcc));
    drop(seen);
    say(&two_plane_line(format, fourcc, width, height, held));
}

/// [`two_plane_made`]'s line.
pub(crate) fn two_plane_line(format: u64, fourcc: u32, width: u32, height: u32, held: rt::PixelFormat) -> String {
    let code: String =
        fourcc.to_be_bytes().iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '?' }).collect();
    format!(
        "native-metal: two-plane texture: format {format} over a '{code}' surface, {width}x{height}, held in {held:?}"
    )
}

/// Dispatches and passes read back so far, against `Config::max`; command buffers taken whole, against
/// `Config::label_count`; command buffers numbered.
static TAKEN: AtomicU32 = AtomicU32::new(0);
static LABELLED: AtomicU32 = AtomicU32::new(0);
static NUMBER: AtomicU64 = AtomicU64::new(0);

/// `from`'s first match was seen: every dispatch and pass is wanted from then on.
static FROM_SEEN: AtomicBool = AtomicBool::new(false);
/// The trail: the last dispatches' and passes' names (`cb N name`), said once at the first one the tool wants.
const TRAIL_MAX: u32 = 200;
static TRAIL: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static TRAIL_SAID: AtomicBool = AtomicBool::new(false);

/// Keeps `names` in the trail (at most `keep`), or, at the first wanted one, says the trail and stops keeping it.
fn trail_note(keep: u32, number: u64, names: &[&str], wanted: bool) {
    if TRAIL_SAID.load(Ordering::Relaxed) {
        return;
    }
    let mut trail = TRAIL.lock().unwrap_or_else(|p| p.into_inner());
    if wanted {
        if !TRAIL_SAID.swap(true, Ordering::Relaxed) {
            let before: Vec<String> = trail.drain(..).collect();
            for line in trail_lines(&before, number, names) {
                say(&line);
            }
        }
        return;
    }
    if trail.len() >= keep as usize {
        trail.pop_front();
    }
    trail.push_back(format!("cb {number} {}", if names.is_empty() { "no pipeline".into() } else { names.join(",") }));
}

/// The most of a line os_log keeps whole: zm83's trail of 200 names came cut at 997 characters.
const LINE_MAX: usize = 900;

/// The trail's lines: the dispatches and passes before the first one the tool wanted, oldest first, each line at most
/// `LINE_MAX` long and numbered (`part 1/3`).
pub(crate) fn trail_lines(before: &[String], number: u64, names: &[&str]) -> Vec<String> {
    let head = format!("gpu-stat: the {} dispatches and passes before cb {number} {}", before.len(), names.join(","));
    let mut parts: Vec<String> = vec![String::new()];
    for entry in before {
        let last = parts.last_mut().expect("one part");
        if !last.is_empty() && head.len() + 16 + last.len() + 2 + entry.len() > LINE_MAX {
            parts.push(String::new());
        }
        let last = parts.last_mut().expect("one part");
        if !last.is_empty() {
            last.push_str("; ");
        }
        last.push_str(entry);
    }
    let n = parts.len();
    parts.into_iter().enumerate().map(|(i, part)| format!("{head} (part {}/{n}): {part}", i + 1)).collect()
}

/// A read back allowed by the process's budget.
fn take(config: &Config) -> bool {
    TAKEN.fetch_add(1, Ordering::Relaxed) < config.max
}

/// One command buffer's part: its label, whether every dispatch and pass of it is read back, and what was.
pub(crate) struct CommandBufferStat {
    number: u64,
    label: Mutex<Option<String>>,
    whole: AtomicBool,
    reads: AtomicU32,
    probes: Mutex<Vec<Probe>>,
}

impl CommandBufferStat {
    pub(crate) fn new() -> Arc<CommandBufferStat> {
        Arc::new(CommandBufferStat {
            number: NUMBER.fetch_add(1, Ordering::Relaxed) + 1,
            label: Mutex::new(None),
            whole: AtomicBool::new(false),
            reads: AtomicU32::new(0),
            probes: Mutex::new(Vec::new()),
        })
    }

    /// `setLabel:`: a label of the list takes the command buffer whole, while the count of such command buffers lasts.
    pub(crate) fn set_label(&self, config: &Config, label: &str) {
        *self.label.lock().unwrap_or_else(|p| p.into_inner()) = Some(label.to_string());
        if !self.whole.load(Ordering::Relaxed)
            && any(&config.labels, label)
            && LABELLED.fetch_add(1, Ordering::Relaxed) < config.label_count
        {
            self.whole.store(true, Ordering::Relaxed);
            say(&format!("gpu-stat: cb {} \"{label}\": every compute dispatch and render pass read back", self.number));
        }
    }

    /// Whether a dispatch or pass of `names` is read back (and the budget allows it). With `from`, its first match turns
    /// every later dispatch and pass on; with `trail`, the first one wanted says the names of those before it.
    fn wants<'a>(&self, config: &Config, names: impl Iterator<Item = &'a str>) -> bool {
        let names: Vec<&str> = names.collect();
        if !config.from.is_empty()
            && !FROM_SEEN.load(Ordering::Relaxed)
            && names.iter().any(|name| any(&config.from, name))
            && !FROM_SEEN.swap(true, Ordering::Relaxed)
        {
            say(&format!(
                "gpu-stat: cb {} from {} on, every compute dispatch and render pass read back",
                self.number,
                names.join(",")
            ));
        }
        let wanted = self.whole.load(Ordering::Relaxed)
            || FROM_SEEN.load(Ordering::Relaxed)
            || names.iter().any(|name| any(&config.kernels, name));
        if config.trail > 0 {
            trail_note(config.trail, self.number, &names, wanted);
        }
        wanted && take(config)
    }

    fn keep(&self, what: String, entries: Vec<Entry>) {
        let index = self.reads.fetch_add(1, Ordering::Relaxed) + 1;
        self.probes.lock().unwrap_or_else(|p| p.into_inner()).push(Probe { index, what, entries });
    }

    /// The completed handler's part: every probe's lines, then nothing is kept.
    pub(crate) fn report(&self, failed: Option<String>) {
        let probes = std::mem::take(&mut *self.probes.lock().unwrap_or_else(|p| p.into_inner()));
        if probes.is_empty() {
            return;
        }
        let label = self.label.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let head = match &label {
            Some(label) => format!("gpu-stat: cb {} \"{label}\"", self.number),
            None => format!("gpu-stat: cb {}", self.number),
        };
        if let Some(why) = failed {
            say(&format!("{head}: the command buffer failed ({why}); its reads below are not to be trusted"));
        }
        for probe in probes {
            for line in probe.lines(&head) {
                say(&line);
            }
        }
    }
}

/// One dispatch's or pass's reads.
struct Probe {
    index: u32,
    what: String,
    entries: Vec<Entry>,
}

/// One resource's read: what it is (`w tex 1 RG8Unorm 2016x1512`) and its bytes.
struct Entry {
    tag: String,
    read: Read,
}

enum Read {
    /// `rows` rows of `columns` texels of `format`, `bytes` each, `stride` bytes apart from `at` in `buffer`.
    Texels { buffer: rt::Buffer, format: vk::Format, bytes: u32, columns: u32, rows: u32, stride: u64 },
    /// `len` bytes of a buffer's samples, in `buffer`.
    Words { buffer: rt::Buffer, len: u64 },
    /// No read, and why.
    None(String),
}

/// What a dispatch or pass reaches, to read back.
pub(crate) enum Target {
    Texture { tag: String, texture: rt::Texture, level: u32, slice: u32 },
    Buffer { tag: String, buffer: rt::Buffer, offset: u64 },
}

/// The copies of one dispatch or pass: through a compute encoder between dispatches (rt 0056), or a blit encoder.
pub(crate) trait Copier {
    fn texture(
        &mut self,
        texture: &rt::Texture,
        at: rt::TexturePlace,
        size: [u32; 3],
        into: &rt::Buffer,
        layout: rt::BufferLayout,
    ) -> Result<(), rt::Error>;
    fn buffer(&mut self, from: &rt::Buffer, offset: u64, into: &rt::Buffer, at: u64, len: u64)
        -> Result<(), rt::Error>;
}

impl Copier for rt::ComputeCommandEncoder {
    fn texture(
        &mut self,
        texture: &rt::Texture,
        at: rt::TexturePlace,
        size: [u32; 3],
        into: &rt::Buffer,
        layout: rt::BufferLayout,
    ) -> Result<(), rt::Error> {
        self.copy_texture_to_buffer(texture, at, size, into, layout)
    }
    fn buffer(
        &mut self,
        from: &rt::Buffer,
        offset: u64,
        into: &rt::Buffer,
        at: u64,
        len: u64,
    ) -> Result<(), rt::Error> {
        self.copy_buffer_to_buffer(from, offset, into, at, len)
    }
}

impl Copier for rt::BlitCommandEncoder {
    fn texture(
        &mut self,
        texture: &rt::Texture,
        at: rt::TexturePlace,
        size: [u32; 3],
        into: &rt::Buffer,
        layout: rt::BufferLayout,
    ) -> Result<(), rt::Error> {
        self.copy_from_texture_to_buffer(texture, at, size, into, layout)
    }
    fn buffer(
        &mut self,
        from: &rt::Buffer,
        offset: u64,
        into: &rt::Buffer,
        at: u64,
        len: u64,
    ) -> Result<(), rt::Error> {
        self.copy_from_buffer_to_buffer(from, offset, into, at, len)
    }
}

/// A read's room in the probe's block: 256-byte aligned.
fn room(len: u64) -> u64 {
    len.div_ceil(256) * 256
}

/// The rows of a texture of `height` rows a grid of `grid` samples: the middles of `grid` equal bands, or every row.
pub(crate) fn sample_rows(height: u32, grid: u32) -> Vec<u32> {
    let n = grid.min(height).max(1);
    (0..n).map(|i| ((2 * u64::from(i) + 1) * u64::from(height) / (2 * u64::from(n))) as u32).collect()
}

/// The byte ranges of a buffer region of `len` bytes read: all of it up to 1 MiB (whole words), else `grid` pieces of
/// 256 bytes spread over it. Each is (offset in the region, length).
pub(crate) fn sample_ranges(len: u64, grid: u32) -> Vec<(u64, u64)> {
    let len = len & !3;
    if len == 0 {
        return Vec::new();
    }
    if len <= 1 << 20 {
        return vec![(0, len)];
    }
    let n = u64::from(grid.max(2));
    (0..n).map(|i| ((i * (len - 256) / (n - 1)) & !3, 256)).collect()
}

/// The largest texture read (its rows' bytes): past it the texture is said without a read.
const MOST: u64 = 32 << 20;

/// Records the copies of `targets` with `copier` into a Shared block taken on `device`, and keeps them as `what`'s
/// probe in `stat`, for its completed handler.
pub(crate) fn read_back(
    stat: &CommandBufferStat,
    config: &Config,
    device: DeviceRef,
    what: String,
    targets: Vec<Target>,
    copier: &mut dyn Copier,
) {
    // The plan: each target's bytes, or why none.
    enum Plan {
        Texels { texture: rt::Texture, level: u32, slice: u32, format: vk::Format, bytes: u32, w: u32, rows: Vec<u32> },
        Words { buffer: rt::Buffer, offset: u64, ranges: Vec<(u64, u64)> },
        None(String),
    }
    let mut plans = Vec::new();
    for target in targets {
        let (tag, plan) = match target {
            Target::Texture { tag, texture, level, slice } => {
                let d = texture.descriptor();
                let (w, h) = ((d.width >> level).max(1), (d.height >> level).max(1));
                let plan = match texture.copy_element() {
                    None => Plan::None("no copy of its texels".into()),
                    Some((format, bytes)) => {
                        let rows = sample_rows(h, config.grid);
                        if rows.len() as u64 * u64::from(w) * u64::from(bytes) > MOST {
                            Plan::None("too large to read".into())
                        } else {
                            Plan::Texels { texture: texture.clone(), level, slice, format, bytes, w, rows }
                        }
                    }
                };
                (format!("{tag} {w}x{h}"), plan)
            }
            Target::Buffer { tag, buffer, offset } => {
                let len = buffer.length().saturating_sub(offset);
                let ranges = sample_ranges(len, config.grid);
                (format!("{tag} len {} at {offset}", buffer.length()), Plan::Words { buffer, offset, ranges })
            }
        };
        plans.push((tag, plan));
    }
    let need = |plan: &Plan| match plan {
        Plan::Texels { bytes, w, rows, .. } => room(rows.len() as u64 * u64::from(*w) * u64::from(*bytes)),
        Plan::Words { ranges, .. } => room(ranges.iter().map(|r| r.1).sum()),
        Plan::None(_) => 0,
    };
    let total: u64 = plans.iter().map(|(_, plan)| need(plan)).sum();
    let rt_device = &device_of(device).device;
    let block = match total {
        0 => None,
        _ => match rt_device.take_block(rt::MemoryClass::Shared, total) {
            Ok(block) => Some(block),
            Err(why) => {
                stat.keep(what, vec![Entry { tag: "all".into(), read: Read::None(format!("no Shared block: {why}")) }]);
                return;
            }
        },
    };
    let mut at = 0u64;
    let mut entries = Vec::new();
    for (tag, plan) in plans {
        let room = need(&plan);
        let into = || match &block {
            Some(block) => rt_device.new_buffer(block.id, at, room.max(4), None),
            None => Err(rt::Error::Quiesced),
        };
        let read = match plan {
            Plan::None(why) => Read::None(why),
            Plan::Texels { texture, level, slice, format, bytes, w, rows } => match into() {
                Err(why) => Read::None(format!("no buffer: {why}")),
                Ok(buffer) => {
                    let stride = u64::from(w) * u64::from(bytes);
                    let copied = rows.iter().enumerate().try_for_each(|(i, &y)| {
                        let place = rt::TexturePlace { slice, level, origin: [0, y, 0] };
                        let layout =
                            rt::BufferLayout { offset: i as u64 * stride, bytes_per_row: stride, bytes_per_image: 0 };
                        copier.texture(&texture, place, [w, 1, 1], &buffer, layout)
                    });
                    match copied {
                        Ok(()) => Read::Texels { buffer, format, bytes, columns: w, rows: rows.len() as u32, stride },
                        Err(why) => Read::None(format!("copy: {why}")),
                    }
                }
            },
            Plan::Words { buffer: from, offset, ranges } => match into() {
                Err(why) => Read::None(format!("no buffer: {why}")),
                Ok(buffer) => {
                    let mut put = 0u64;
                    let copied = ranges.iter().try_for_each(|&(start, len)| {
                        copier.buffer(&from, offset + start, &buffer, put, len)?;
                        put += len;
                        Ok::<(), rt::Error>(())
                    });
                    match copied {
                        Ok(()) => Read::Words { buffer, len: put },
                        Err(why) => Read::None(format!("copy: {why}")),
                    }
                }
            },
        };
        at += room;
        entries.push(Entry { tag, read });
    }
    stat.keep(what, entries);
}

/// A texel's channels as numbers (unorm and snorm normalized, integers as they are, floats decoded), in R, G, B, A
/// order; `None` for a format the tool does not decode.
pub(crate) fn texel(format: vk::Format, bytes: &[u8]) -> Option<Vec<f64>> {
    let u8s = |n: usize| bytes.get(..n).map(|b| b.iter().map(|&v| f64::from(v) / 255.0).collect::<Vec<_>>());
    let i8s = |n: usize| {
        bytes.get(..n).map(|b| b.iter().map(|&v| (f64::from(v as i8) / 127.0).max(-1.0)).collect::<Vec<_>>())
    };
    let raw8 = |n: usize, signed: bool| {
        bytes
            .get(..n)
            .map(|b| b.iter().map(|&v| if signed { f64::from(v as i8) } else { f64::from(v) }).collect::<Vec<_>>())
    };
    let words16 = |n: usize| -> Option<Vec<u16>> {
        bytes.get(..2 * n).map(|b| b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect())
    };
    let words32 = |n: usize| -> Option<Vec<u32>> {
        bytes.get(..4 * n).map(|b| b.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
    };
    use vk::Format as F;
    Some(match format {
        F::R8_UNORM | F::R8_SRGB => u8s(1)?,
        F::R8G8_UNORM | F::R8G8_SRGB => u8s(2)?,
        F::R8G8B8A8_UNORM | F::R8G8B8A8_SRGB => u8s(4)?,
        F::B8G8R8A8_UNORM | F::B8G8R8A8_SRGB => {
            let v = u8s(4)?;
            vec![v[2], v[1], v[0], v[3]]
        }
        F::R8_SNORM => i8s(1)?,
        F::R8G8_SNORM => i8s(2)?,
        F::R8G8B8A8_SNORM => i8s(4)?,
        F::R8_UINT => raw8(1, false)?,
        F::R8G8_UINT => raw8(2, false)?,
        F::R8G8B8A8_UINT => raw8(4, false)?,
        F::R8_SINT => raw8(1, true)?,
        F::R8G8_SINT => raw8(2, true)?,
        F::R8G8B8A8_SINT => raw8(4, true)?,
        F::R16_UNORM | F::D16_UNORM => words16(1)?.into_iter().map(|v| f64::from(v) / 65535.0).collect(),
        F::R16G16_UNORM => words16(2)?.into_iter().map(|v| f64::from(v) / 65535.0).collect(),
        F::R16G16B16A16_UNORM => words16(4)?.into_iter().map(|v| f64::from(v) / 65535.0).collect(),
        F::R16_SNORM | F::R16G16_SNORM | F::R16G16B16A16_SNORM => {
            let n = match format {
                F::R16_SNORM => 1,
                F::R16G16_SNORM => 2,
                _ => 4,
            };
            words16(n)?.into_iter().map(|v| (f64::from(v as i16) / 32767.0).max(-1.0)).collect()
        }
        F::R16_UINT => words16(1)?.into_iter().map(f64::from).collect(),
        F::R16G16_UINT => words16(2)?.into_iter().map(f64::from).collect(),
        F::R16G16B16A16_UINT => words16(4)?.into_iter().map(f64::from).collect(),
        F::R16_SINT => words16(1)?.into_iter().map(|v| f64::from(v as i16)).collect(),
        F::R16G16_SINT => words16(2)?.into_iter().map(|v| f64::from(v as i16)).collect(),
        F::R16G16B16A16_SINT => words16(4)?.into_iter().map(|v| f64::from(v as i16)).collect(),
        F::R16_SFLOAT => words16(1)?.into_iter().map(|v| f64::from(rt::half_value(v))).collect(),
        F::R16G16_SFLOAT => words16(2)?.into_iter().map(|v| f64::from(rt::half_value(v))).collect(),
        F::R16G16B16A16_SFLOAT => words16(4)?.into_iter().map(|v| f64::from(rt::half_value(v))).collect(),
        F::R32_UINT => words32(1)?.into_iter().map(f64::from).collect(),
        F::R32G32_UINT => words32(2)?.into_iter().map(f64::from).collect(),
        F::R32G32B32A32_UINT => words32(4)?.into_iter().map(f64::from).collect(),
        F::R32_SINT => words32(1)?.into_iter().map(|v| f64::from(v as i32)).collect(),
        F::R32G32_SINT => words32(2)?.into_iter().map(|v| f64::from(v as i32)).collect(),
        F::R32G32B32A32_SINT => words32(4)?.into_iter().map(|v| f64::from(v as i32)).collect(),
        F::R32_SFLOAT | F::D32_SFLOAT => words32(1)?.into_iter().map(|v| f64::from(f32::from_bits(v))).collect(),
        F::R32G32_SFLOAT => words32(2)?.into_iter().map(|v| f64::from(f32::from_bits(v))).collect(),
        F::R32G32B32A32_SFLOAT => words32(4)?.into_iter().map(|v| f64::from(f32::from_bits(v))).collect(),
        F::A2B10G10R10_UNORM_PACK32 | F::A2R10G10B10_UNORM_PACK32 | F::A2B10G10R10_UINT_PACK32 => {
            let v = words32(1)?[0];
            let (scale, top) = match format {
                F::A2B10G10R10_UINT_PACK32 => (1.0, 1.0),
                _ => (1023.0, 3.0),
            };
            let (low, mid, high) = (f64::from(v & 0x3ff), f64::from((v >> 10) & 0x3ff), f64::from((v >> 20) & 0x3ff));
            let alpha = f64::from(v >> 30) / top;
            match format {
                F::A2R10G10B10_UNORM_PACK32 => vec![high / scale, mid / scale, low / scale, alpha],
                _ => vec![low / scale, mid / scale, high / scale, alpha],
            }
        }
        F::B10G11R11_UFLOAT_PACK32 => {
            let v = words32(1)?[0];
            vec![small_float(v & 0x7ff, 6), small_float((v >> 11) & 0x7ff, 6), small_float(v >> 22, 5)]
        }
        F::E5B9G9R9_UFLOAT_PACK32 => {
            let v = words32(1)?[0];
            let scale = 2f64.powi((v >> 27) as i32 - 15 - 9);
            vec![
                f64::from(v & 0x1ff) * scale,
                f64::from((v >> 9) & 0x1ff) * scale,
                f64::from((v >> 18) & 0x1ff) * scale,
            ]
        }
        _ => return None,
    })
}

/// The Vulkan format a texture's texels were copied as, by name for those `texel` decodes (ash is built without
/// `Debug` names), else its number.
fn vk_name(format: vk::Format) -> String {
    use vk::Format as F;
    let name = match format {
        F::R8_UNORM => "R8_UNORM",
        F::R8_SRGB => "R8_SRGB",
        F::R8G8_UNORM => "R8G8_UNORM",
        F::R8G8B8A8_UNORM => "R8G8B8A8_UNORM",
        F::R8G8B8A8_SRGB => "R8G8B8A8_SRGB",
        F::B8G8R8A8_UNORM => "B8G8R8A8_UNORM",
        F::B8G8R8A8_SRGB => "B8G8R8A8_SRGB",
        F::R8_UINT => "R8_UINT",
        F::R16_UNORM => "R16_UNORM",
        F::R16G16_UNORM => "R16G16_UNORM",
        F::R16G16B16A16_UNORM => "R16G16B16A16_UNORM",
        F::R16_UINT => "R16_UINT",
        F::R16G16_UINT => "R16G16_UINT",
        F::R16_SFLOAT => "R16_SFLOAT",
        F::R16G16_SFLOAT => "R16G16_SFLOAT",
        F::R16G16B16A16_SFLOAT => "R16G16B16A16_SFLOAT",
        F::R32_UINT => "R32_UINT",
        F::R32_SFLOAT => "R32_SFLOAT",
        F::R32G32_SFLOAT => "R32G32_SFLOAT",
        F::R32G32B32A32_SFLOAT => "R32G32B32A32_SFLOAT",
        F::A2B10G10R10_UNORM_PACK32 => "A2B10G10R10_UNORM_PACK32",
        F::A2R10G10B10_UNORM_PACK32 => "A2R10G10B10_UNORM_PACK32",
        F::B10G11R11_UFLOAT_PACK32 => "B10G11R11_UFLOAT_PACK32",
        F::D32_SFLOAT => "D32_SFLOAT",
        _ => return format!("VkFormat {}", format.as_raw()),
    };
    name.to_string()
}

/// An unsigned float of 5 exponent bits and `mantissa` bits (the 11- and 10-bit floats of B10G11R11).
fn small_float(bits: u32, mantissa: u32) -> f64 {
    let (exp, man) = ((bits >> mantissa) & 0x1f, f64::from(bits & ((1 << mantissa) - 1)));
    let one = f64::from(1u32 << mantissa);
    match exp {
        0 => man / one * 2f64.powi(-14),
        31 if man == 0.0 => f64::INFINITY,
        31 => f64::NAN,
        _ => (1.0 + man / one) * 2f64.powi(exp as i32 - 15),
    }
}

/// Channels' statistics over the samples: the finite values' sum, least and most, the NaNs and infinities, and the
/// samples whose every channel is 0.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Stats {
    pub(crate) count: u64,
    pub(crate) sum: Vec<f64>,
    pub(crate) finite: Vec<u64>,
    pub(crate) min: Vec<f64>,
    pub(crate) max: Vec<f64>,
    pub(crate) nan: u64,
    pub(crate) inf: u64,
    pub(crate) zero: u64,
}

impl Stats {
    pub(crate) fn add(&mut self, channels: &[f64]) {
        if self.sum.len() < channels.len() {
            self.sum.resize(channels.len(), 0.0);
            self.finite.resize(channels.len(), 0);
            self.min.resize(channels.len(), f64::INFINITY);
            self.max.resize(channels.len(), f64::NEG_INFINITY);
        }
        self.count += 1;
        let mut zero = true;
        for (c, &v) in channels.iter().enumerate() {
            zero &= v == 0.0;
            if v.is_nan() {
                self.nan += 1;
            } else if v.is_infinite() {
                self.inf += 1;
            } else {
                self.sum[c] += v;
                self.finite[c] += 1;
                self.min[c] = self.min[c].min(v);
                self.max[c] = self.max[c].max(v);
            }
        }
        self.zero += u64::from(zero);
    }

    pub(crate) fn means(&self) -> Vec<f64> {
        self.sum.iter().zip(&self.finite).map(|(s, &n)| if n > 0 { s / n as f64 } else { f64::NAN }).collect()
    }
}

fn list(values: &[f64]) -> String {
    values.iter().map(|v| format!("{v:.3}")).collect::<Vec<_>>().join(" ")
}

/// A texture read's samples: `grid` points spread along each row (all of a row narrower than that), in row order.
pub(crate) fn texel_samples(
    bytes: &[u8],
    format: vk::Format,
    size: u32,
    columns: u32,
    rows: u32,
    stride: u64,
    grid: u32,
) -> Option<Vec<Vec<f64>>> {
    let xs = sample_rows(columns, grid);
    let mut samples = Vec::with_capacity(xs.len() * rows as usize);
    for row in 0..u64::from(rows) {
        for &x in &xs {
            let at = (row * stride + u64::from(x) * u64::from(size)) as usize;
            samples.push(texel(format, bytes.get(at..at + size as usize)?)?);
        }
    }
    Some(samples)
}

/// The words of a buffer read as f32: the finite ones' statistics, NaNs and infinities, and zero words.
pub(crate) fn word_stats(bytes: &[u8]) -> Stats {
    let mut stats = Stats::default();
    for word in bytes.chunks_exact(4) {
        stats.add(&[f64::from(f32::from_le_bytes([word[0], word[1], word[2], word[3]]))]);
    }
    stats
}

/// Means of the two-channel samples `pairs` by the quarter of `values` (the one-channel samples at the same places)
/// they lie in: `[0,.25)`, `[.25,.5)`, `[.5,.75)`, `[.75,..)`.
pub(crate) fn bands(values: &[Vec<f64>], pairs: &[Vec<f64>]) -> [(u64, [f64; 2]); 4] {
    let mut out = [(0u64, [0f64; 2]); 4];
    for (v, p) in values.iter().zip(pairs) {
        let (Some(&v), [a, b, ..]) = (v.first(), p.as_slice()) else { continue };
        if !(v.is_finite() && a.is_finite() && b.is_finite()) {
            continue;
        }
        let band = ((v * 4.0).floor().max(0.0) as usize).min(3);
        out[band].0 += 1;
        out[band].1[0] += a;
        out[band].1[1] += b;
    }
    for band in &mut out {
        if band.0 > 0 {
            band.1 = [band.1[0] / band.0 as f64, band.1[1] / band.0 as f64];
        }
    }
    out
}

/// The bytes of a read's buffer, whose work completed.
fn bytes_of(buffer: &rt::Buffer, len: u64) -> Option<&[u8]> {
    let contents = buffer.contents()?;
    // SAFETY: a Shared buffer of at least `len` bytes (its room), alive while borrowed, its copies completed.
    Some(unsafe { std::slice::from_raw_parts(contents.as_ptr(), len.min(buffer.length()) as usize) })
}

impl Probe {
    fn lines(&self, head: &str) -> Vec<String> {
        let grid = config().map_or(64, |c| c.grid);
        let mut lines = Vec::new();
        // The one-channel texture's samples (the first such), for the bands of the two-channel ones.
        let mut luma: Option<(String, Vec<Vec<f64>>)> = None;
        let mut chroma: Vec<(String, Vec<Vec<f64>>)> = Vec::new();
        for entry in &self.entries {
            let mut line = format!("{head} #{} {}: {}", self.index, self.what, entry.tag);
            match &entry.read {
                Read::None(why) => {
                    let _ = write!(line, ": no read ({why})");
                }
                Read::Texels { buffer, format, bytes, columns, rows, stride } => {
                    let samples = bytes_of(buffer, u64::from(*rows) * stride)
                        .and_then(|b| texel_samples(b, *format, *bytes, *columns, *rows, *stride, grid));
                    match samples {
                        None => {
                            let _ = write!(line, " {}: not decoded", vk_name(*format));
                        }
                        Some(samples) => {
                            let mut stats = Stats::default();
                            samples.iter().for_each(|s| stats.add(s));
                            let points = sample_rows(*columns, grid).len();
                            let _ = write!(
                                line,
                                " {}: mean {} min {} max {} ({points}x{rows} points, NaN {}, inf {}, zero {})",
                                vk_name(*format),
                                list(&stats.means()),
                                list(&stats.min),
                                list(&stats.max),
                                stats.nan,
                                stats.inf,
                                stats.zero
                            );
                            let channels = samples.first().map_or(0, Vec::len);
                            let short = entry.tag.split(' ').take(3).collect::<Vec<_>>().join(" ");
                            if channels == 1
                                && luma.is_none()
                                && samples.len() as u64 == u64::from(*rows) * points as u64
                            {
                                luma = Some((short, samples));
                            } else if channels == 2 {
                                chroma.push((short, samples));
                            }
                        }
                    }
                }
                Read::Words { buffer, len } => match bytes_of(buffer, *len) {
                    None => {
                        let _ = write!(line, ": no contents");
                    }
                    Some(b) => {
                        let stats = word_stats(b);
                        let _ = write!(
                            line,
                            " ({len} bytes read): f32 mean {} min {} max {} (finite {}, NaN {}, inf {}), zero words {}",
                            list(&stats.means()),
                            list(&stats.min),
                            list(&stats.max),
                            stats.finite.first().copied().unwrap_or(0),
                            stats.nan,
                            stats.inf,
                            stats.zero
                        );
                    }
                },
            }
            lines.push(line);
        }
        if let Some((by, values)) = &luma {
            for (tag, pairs) in &chroma {
                if pairs.len() != values.len() {
                    continue;
                }
                let mut line = format!("{head} #{} {}: {tag} by {by}'s value:", self.index, self.what);
                for ((n, [a, b]), name) in
                    bands(values, pairs).iter().zip(["[0,.25)", "[.25,.5)", "[.5,.75)", "[.75,..)"])
                {
                    let _ = write!(line, " {name} {n} at {a:.3} {b:.3};");
                }
                lines.push(line);
            }
        }
        lines
    }
}

/// What an encoder keeps for the tool: its command buffer's part and, for a render pass, its colour attachments
/// and the functions of the pipelines it set.
pub(crate) struct EncoderStat {
    pub(crate) stat: Arc<CommandBufferStat>,
    pub(crate) device: DeviceRef,
    pub(crate) command_buffer: rt::CommandBuffer,
    pub(crate) attachments: Vec<(usize, rt::Texture, u32, u32)>,
    pub(crate) drawn: Vec<Arc<str>>,
}

/// The tag of a texture: its access, slot and Metal pixel format.
pub(crate) fn texture_tag(access: &str, kind: &str, slot: u32, texture: &rt::Texture) -> String {
    let name = texture.descriptor().pixel_format.name();
    format!("{access} {kind} {slot} {}", name.strip_prefix("MTLPixelFormat").unwrap_or(name))
}

fn access(reads: bool, writes: bool) -> &'static str {
    match (reads, writes) {
        (true, true) => "rw",
        (false, true) => "w",
        _ => "r",
    }
}

/// After a compute dispatch of `kernel` (`grid` its description): its reads, where the tool wants them.
pub(crate) fn after_dispatch(es: &EncoderStat, compute: &mut rt::ComputeCommandEncoder, kernel: &str, grid: String) {
    let Some(config) = config() else { return };
    if !es.stat.wants(config, std::iter::once(kernel)) {
        return;
    }
    let targets = compute
        .dispatch_resources()
        .into_iter()
        .map(|resource| match resource {
            rt::DispatchResource::Texture { slot, texture, reads, writes } => Target::Texture {
                tag: texture_tag(access(reads, writes), "tex", slot, &texture),
                texture,
                level: 0,
                slice: 0,
            },
            rt::DispatchResource::Buffer { slot, buffer, offset, reads, writes } => {
                Target::Buffer { tag: format!("{} buf {slot}", access(reads, writes)), buffer, offset }
            }
        })
        .collect();
    read_back(&es.stat, config, es.device, format!("compute {kernel} ({grid})"), targets, compute);
}

/// After a render pass ended: its colour attachments' reads, in a blit encoder of their own, where the tool wants them.
pub(crate) fn after_pass(es: &EncoderStat) {
    let Some(config) = config() else { return };
    if es.attachments.is_empty() || !es.stat.wants(config, es.drawn.iter().map(|name| &**name)) {
        return;
    }
    let names = if es.drawn.is_empty() { "no pipeline".to_string() } else { es.drawn.join(",") };
    let what = format!("render pass of {names}");
    let targets = (es.attachments.iter())
        .map(|(index, texture, level, slice)| Target::Texture {
            tag: texture_tag("w", "att", *index as u32, texture),
            texture: texture.clone(),
            level: *level,
            slice: *slice,
        })
        .collect();
    match es.command_buffer.blit_command_encoder() {
        Ok(mut blit) => {
            read_back(&es.stat, config, es.device, what, targets, &mut blit);
            blit.end_encoding();
        }
        Err(why) => es.stat.keep(what, vec![Entry { tag: "all".into(), read: Read::None(format!("no blit: {why}")) }]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_plane_line_names_the_format_the_surface_and_the_image() {
        assert_eq!(
            two_plane_line(546, 0x7034_3230, 1180, 2556, rt::PixelFormat::RGB10A2Unorm),
            "native-metal: two-plane texture: format 546 over a 'p420' surface, 1180x2556, held in RGB10A2Unorm"
        );
        assert!(two_plane_line(500, 1, 4, 4, rt::PixelFormat::RGBA16Float).contains("over a '????' surface"));
    }

    #[test]
    fn patterns_take_names_and_prefixes() {
        let p = patterns(Some(" LTM, Fuse*,,*"));
        assert_eq!(p, vec![Pattern::Name("LTM".into()), Pattern::Prefix("Fuse".into()), Pattern::Prefix("".into())]);
        assert!(p[0].matches("LTM") && !p[0].matches("LTM2"));
        assert!(p[1].matches("FuseChromaBand_Frag") && !p[1].matches("LTM"));
        assert!(p[2].matches("anything"));
        assert!(patterns(None).is_empty());
    }

    #[test]
    fn the_tool_is_off_without_a_list_and_bounded_with_one() {
        assert!(Config::of(None, Some(" , "), Some("3"), None, None, None, None).is_none());
        let c = Config::of(Some("LTM"), None, None, Some("10"), Some("1000"), None, None).expect("on");
        assert_eq!((c.label_count, c.max, c.grid), (1, 10, 256));
        let c = Config::of(None, Some("fusion*"), Some("x"), None, Some("2"), None, None).expect("on");
        assert_eq!((c.label_count, c.max, c.grid), (1, 256, 4));
    }

    #[test]
    fn from_alone_turns_the_tool_on_and_the_trail_is_bounded() {
        let c = Config::of(None, None, None, None, None, Some("FuseLuma*"), Some("40")).expect("on");
        assert!(c.kernels.is_empty() && c.from[0].matches("FuseLumaTopBand_Frag"));
        assert_eq!(c.trail, 40);
        let c = Config::of(Some("LTM"), None, None, None, None, None, Some("100000")).expect("on");
        assert_eq!((c.trail, c.from.len()), (TRAIL_MAX, 0));
        let lines = trail_lines(&["cb 7 Pyr_Down".into(), "cb 8 A,B".into()], 9, &["FuseLumaTopBand_Frag"]);
        assert_eq!(
            lines,
            vec!["gpu-stat: the 2 dispatches and passes before cb 9 FuseLumaTopBand_Frag (part 1/1): cb 7 Pyr_Down; cb 8 A,B"]
        );
        // 200 names: every line within LINE_MAX, none lost, in order
        let many: Vec<String> = (0..200).map(|i| format!("cb {i} VTMTSComputeFunction")).collect();
        let lines = trail_lines(&many, 300, &["FuseLumaTopBand_Frag"]);
        assert!(lines.len() > 1 && lines.iter().all(|l| l.len() <= LINE_MAX));
        let joined: Vec<String> =
            lines.iter().flat_map(|l| l.split_once("): ").expect("part").1.split("; ").map(String::from)).collect();
        assert_eq!(joined, many);
    }

    #[test]
    fn samples_spread_over_rows_and_buffers() {
        assert_eq!(sample_rows(8, 4), vec![1, 3, 5, 7]);
        assert_eq!(sample_rows(3, 64), vec![0, 1, 2]);
        assert_eq!(sample_rows(3024, 64).len(), 64);
        assert_eq!(*sample_rows(3024, 64).last().unwrap(), 3000);
        assert_eq!(sample_ranges(10, 64), vec![(0, 8)]);
        let spread = sample_ranges(4 << 20, 64);
        assert_eq!(spread.len(), 64);
        assert_eq!(spread[0], (0, 256));
        assert_eq!(spread[63], ((4 << 20) - 256, 256));
        assert!(spread.iter().all(|&(at, len)| at % 4 == 0 && at + len <= 4 << 20));
    }

    #[test]
    fn texels_decode_by_their_vulkan_format() {
        assert_eq!(texel(vk::Format::R8G8_UNORM, &[255, 0]), Some(vec![1.0, 0.0]));
        assert_eq!(texel(vk::Format::B8G8R8A8_UNORM, &[0, 0, 255, 255]), Some(vec![1.0, 0.0, 0.0, 1.0]));
        assert_eq!(texel(vk::Format::R16G16_SFLOAT, &[0x00, 0x38, 0x00, 0xbc]), Some(vec![0.5, -1.0]));
        assert_eq!(texel(vk::Format::R8_SNORM, &[0x81]), Some(vec![-1.0]));
        assert_eq!(texel(vk::Format::R16_UNORM, &[0xff, 0xff]), Some(vec![1.0]));
        assert_eq!(texel(vk::Format::R32_UINT, &7u32.to_le_bytes()), Some(vec![7.0]));
        // RGB10A2Unorm: R in the low bits.
        let v = 1023u32 | (3 << 30);
        assert_eq!(texel(vk::Format::A2B10G10R10_UNORM_PACK32, &v.to_le_bytes()), Some(vec![1.0, 0.0, 0.0, 1.0]));
        // RG11B10Float: 1.0 in each (exponent 15, no mantissa).
        let one = (15u32 << 6) | ((15u32 << 6) << 11) | ((15u32 << 5) << 22);
        assert_eq!(texel(vk::Format::B10G11R11_UFLOAT_PACK32, &one.to_le_bytes()), Some(vec![1.0, 1.0, 1.0]));
        assert_eq!(texel(vk::Format::R8_UNORM, &[]), None);
        assert_eq!(texel(vk::Format::BC1_RGB_UNORM_BLOCK, &[0; 8]), None);
    }

    #[test]
    fn statistics_keep_nans_apart_and_count_zero_texels() {
        let mut s = Stats::default();
        s.add(&[0.0, 0.0]);
        s.add(&[1.0, f64::NAN]);
        s.add(&[0.5, 0.25]);
        assert_eq!((s.count, s.nan, s.inf, s.zero), (3, 1, 0, 1));
        assert_eq!(s.means(), vec![0.5, 0.125]);
        assert_eq!((s.min.clone(), s.max.clone()), (vec![0.0, 0.0], vec![1.0, 0.25]));
        let w = word_stats(&[1.0f32.to_le_bytes(), 0f32.to_le_bytes(), f32::INFINITY.to_le_bytes()].concat());
        assert_eq!((w.zero, w.inf, w.means()), (1, 1, vec![0.5]));
    }

    #[test]
    fn rows_are_sampled_at_spread_points_and_chroma_banded_by_luma() {
        // Two rows of four RG8 texels; a grid of 2 takes x 1 and 3 of each row.
        let bytes = [0, 0, 10, 20, 0, 0, 30, 40, 0, 0, 50, 60, 0, 0, 70, 80];
        let s = texel_samples(&bytes, vk::Format::R8G8_UNORM, 2, 4, 2, 8, 2).expect("decoded");
        let codes: Vec<Vec<f64>> = s.iter().map(|t| t.iter().map(|v| (v * 255.0).round()).collect()).collect();
        assert_eq!(codes, vec![vec![10.0, 20.0], vec![30.0, 40.0], vec![50.0, 60.0], vec![70.0, 80.0]]);
        assert!(texel_samples(&bytes[..10], vk::Format::R8G8_UNORM, 2, 4, 2, 8, 2).is_none());
        let luma = vec![vec![0.1], vec![0.3], vec![0.35], vec![0.9]];
        let chroma = vec![vec![0.5, 0.5], vec![0.4, 0.3], vec![0.2, 0.1], vec![0.6, 0.7]];
        let b = bands(&luma, &chroma);
        assert_eq!(b[0], (1, [0.5, 0.5]));
        assert_eq!(b[1].0, 2);
        assert!((b[1].1[0] - 0.3).abs() < 1e-9 && (b[1].1[1] - 0.2).abs() < 1e-9);
        assert_eq!(b[2], (0, [0.0, 0.0]));
        assert_eq!(b[3], (1, [0.6, 0.7]));
    }
}
