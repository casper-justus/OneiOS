// SPDX-License-Identifier: MIT
//! Textures: rt's textures at the bridge's indices (given back through the retire gate), over buffers and surface planes, in
//! heaps, and views. Memoryless storage is a Private texture (rt builds none: Gap::MemorylessTexture), one per descriptor
//! shared by every memoryless texture of it with oneios-memoryless-shared=1 (`Lanes`; else one each). What rt keeps no
//! getter of (the options word, rotation, framebufferOnly, isDrawable, the purgeable state) the handle keeps.

use super::device::{device_of, DeviceRef, NmbDevice};
use super::memory::{next_root_key, purgeable, MemoryKey, NmbBuffer, NmbHeap};
use super::{boxed, e, get, get_mut, guard, raw, release, words, Options};
use metal2vulkan_runtime as rt;
use rt::{TextureSwizzle, TextureSwizzleChannels, TextureType, TextureUsage};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};

#[repr(C)]
pub struct NmbTextureDescriptor {
    pub kind: u64,
    pub format: u64,
    pub width: u64,
    pub height: u64,
    pub depth: u64,
    pub levels: u64,
    pub samples: u64,
    pub array_length: u64,
    pub usage: u64,
    pub options: u64,
    pub rotation: u64,
    pub framebuffer_only: u64,
    pub is_drawable: u64,
}

pub struct NmbTexture {
    /// rt's texture, or for a two-plane texture of the ring ([`Ringed`]) the way to it: every use takes it through
    /// [`NmbTexture::rt`].
    body: Body,
    /// rt's descriptor of the texture, as made (a ring texture's is the same at each making).
    described: rt::TextureDescriptor,
    /// Its `gpuResourceID`: its index and word, which a ring texture keeps at each making.
    resource_id: u64,
    /// Underlying memory identity (`Root`, `Host`/IOSurface range, or `Block` range), inherited across views and over-buffer textures.
    pub(crate) key: MemoryKey,
    /// The Metal pixel format asked for (0: the texture's own): rt holds some of Apple's in another (`super::stored`), and
    /// `nmb_texture_describe` answers this one.
    asked: u64,
    /// An extended-range texture over a buffer (`over_buffer_xr`): the buffer whose bytes are Apple's, where the CPU's
    /// `replaceRegion` and `getBytes` take and read them.
    xr_over: Option<XrOver>,
    pub(crate) device: DeviceRef,
    index: Option<u32>,
    options: u64,
    rotation: u64,
    framebuffer_only: bool,
    is_drawable: bool,
    purgeable: AtomicU64,
    /// A heap texture's heap and range, given back through the gate (automatic heaps).
    heap: Option<(Arc<super::memory::HeapInner>, Option<(u64, u64)>)>,
    /// A two-plane YCbCr texture over a surface, counted in [`CONVERTED_HANDLES`] while the frontend holds it.
    converted: bool,
    /// The kind it is counted in ([`KIND_COUNT`]) and its bytes there.
    kind: usize,
    kind_bytes: u64,
    /// A memoryless texture's shared backings ([`Lanes`]): every memoryless texture of its descriptor renders into them.
    pub(crate) memoryless: Option<Arc<Lanes>>,
}

/// The two-plane YCbCr textures over surfaces (`nmb_texture_new_on_surface_swizzle`) the frontend holds (made, not yet
/// released): against rt's converted textures (the census's word 16), whether a texture outlives its release in rt (a
/// command buffer still using it) or is still held by the process (word 20, the GY row's `h`).
pub(crate) static CONVERTED_HANDLES: AtomicU64 = AtomicU64::new(0);

/// The kinds the texture handles are counted in ([`KIND_COUNT`], [`KIND_BYTES`]; `m2v_texture_kinds`, the GK rows of
/// userland/metal/CommandPoolRow.inc). zm118: backboardd held `GH tex 194-196M` with no camera running and nothing said
/// whether they were render targets, layer contents or copies of surfaces.
pub(crate) const KINDS: usize = 7;
/// A texture of its own memory that is a render target.
const KIND_TARGET: usize = 0;
/// A texture of its own memory that is none.
const KIND_OWN: usize = 1;
/// A texture over a buffer or over one plane of a surface: in place, or an image of its own that rt copies in and back
/// (rt's `textures_copied_over` counts those).
const KIND_OVER: usize = 2;
/// A two-plane texture over a surface (its converted image is rt's, shared by a surface's textures).
const KIND_TWO_PLANE: usize = 3;
/// A texture placed in a heap.
const KIND_HEAP: usize = 4;
/// A view (no memory of its own).
const KIND_VIEW: usize = 5;
/// Of the textures of their own memory, those of [`KIND_BIG_BYTES`] and more.
const KIND_BIG: usize = 6;
const KIND_BIG_BYTES: u64 = 8 << 20;
/// The live texture handles of each kind, and their bytes by their descriptors (width x height x depth x layers x
/// samples x the texel's bytes, a third more with mipmaps; 0 for a view).
pub(crate) static KIND_COUNT: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
pub(crate) static KIND_BYTES: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];

/// The bytes of a texture of `d` whose texel is `texel` bytes (1 where the format is a block's), by its descriptor.
fn described_bytes(d: &rt::TextureDescriptor, texel: u64) -> u64 {
    let texels = [d.width, d.height, d.depth, d.array_length, d.sample_count]
        .iter()
        .fold(1u64, |all, &n| all.saturating_mul(u64::from(n.max(1))));
    let bytes = texels.saturating_mul(texel.max(1));
    match d.mipmap_level_count > 1 {
        true => bytes.saturating_add(bytes / 3),
        false => bytes,
    }
}

/// What a texture handle holds of rt.
enum Body {
    /// rt's texture, from the handle's making to its release.
    Fixed(rt::Texture),
    /// A two-plane texture over a surface whose converted image goes while it is not in use ([`Ringed`]).
    Ringed(Arc<Ringed>),
}

/// How many surfaces' two-plane textures keep their converted image in this process (the ring): the most recently used
/// ones. `METAL2VULKAN_YCBCR_RING=N` (boot word oneios-ycbcr-ring=N, which the galaxy-s25-ultra host row adds;
/// `userland/metal/rt/RtSwitches.inc` gives the render server 3 of a default 8), read once; 0, unset or no number: no
/// ring, every texture keeps its image from its making to its release, as before. zm115: cameracaptured held 23-24
/// images of 14.5 MiB over its pools' surfaces (265-385 MiB) and backboardd 8-15 of 21 MiB (169-324 MiB), each surface in
/// a frame once a pool's cycle.
pub(crate) fn ring_capacity() -> usize {
    static CAPACITY: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAPACITY.get_or_init(|| ring_capacity_of(std::env::var("METAL2VULKAN_YCBCR_RING").ok().as_deref()))
}

/// [`ring_capacity`] of the variable's value: a number from 1 to 256, else 0 (no ring).
pub(crate) fn ring_capacity_of(value: Option<&str>) -> usize {
    value.and_then(|v| v.parse::<usize>().ok()).filter(|n| (1..=256).contains(n)).unwrap_or(0)
}

/// The ring's textures the frontend holds.
static RING: Mutex<Vec<Weak<Ringed>>> = Mutex::new(Vec::new());
/// The ring's clock: a texture's last use.
static RING_CLOCK: AtomicU64 = AtomicU64::new(0);
/// Ring textures whose image was let go, made again at a later use, and taken back before their image went (the GY
/// row's `pk`, `rm` and `tb`).
pub(crate) static RING_PARKED: AtomicU64 = AtomicU64::new(0);
pub(crate) static RING_REMADE: AtomicU64 = AtomicU64::new(0);
pub(crate) static RING_TAKEN_BACK: AtomicU64 = AtomicU64::new(0);

/// A two-plane YCbCr texture over a surface in the ring: the frontend's handle lives as long as the process holds its
/// MTLTexture (CoreVideo's texture cache and CoreAnimation keep one a surface of a pool), but rt's texture, and with it
/// the surface's converted RGBA image, only while the surface is among the ring's most recently used. A use
/// ([`NmbTexture::rt`]) of one let go makes rt's texture again at the same index, so the `gpuResourceID` written into
/// argument buffers stays true, and its first use decodes the planes as a new texture's does.
///
/// Letting go: rt's texture moves to `limbo` until every command buffer made so far has retired (the retire gate),
/// where a use takes it back, as a command buffer made before may still bind it and one in flight reads its index; only
/// then is it dropped, and rt frees the image. A render target is safe to let go: by then its pass's copy back has
/// encoded the image into the surface's planes, which the next decode reads.
pub(crate) struct Ringed {
    buffer: rt::Buffer,
    descriptor: rt::TextureDescriptor,
    spec: rt::YcbcrSpec,
    index: Option<u32>,
    /// What the ring counts: the surface (textures over one share an image, rt 0049), or this texture alone where the
    /// frontend named none.
    group: u64,
    /// [`RING_CLOCK`] at its last use.
    stamp: AtomicU64,
    /// A view was made of it: the view keeps rt's texture and the image, so it is never let go.
    pinned: AtomicBool,
    slot: Mutex<RingSlot>,
}

#[derive(Default)]
struct RingSlot {
    live: Option<rt::Texture>,
    limbo: Option<rt::Texture>,
    /// Counts the moves between `live` and `limbo`: a gate's closure drops only the limbo of its own move.
    epoch: u64,
}

/// The ring's groups to let go: of `groups` (a group and its last use), all but the `capacity` most recently used, and
/// never `keep`, the one in use now.
fn ring_victims(groups: &[(u64, u64)], capacity: usize, keep: u64) -> Vec<u64> {
    let mut order: Vec<(u64, u64)> = groups.to_vec();
    order.sort_by(|a, b| b.1.cmp(&a.1));
    order.iter().skip(capacity).map(|g| g.0).filter(|g| *g != keep).collect()
}

impl Ringed {
    fn slot(&self) -> std::sync::MutexGuard<'_, RingSlot> {
        self.slot.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// rt's texture for a use: the live one, the one in limbo taken back, or a new one at the same index.
    fn get(self: &Arc<Self>, gate: &super::device::RetireGate) -> Result<rt::Texture, String> {
        self.stamp.store(RING_CLOCK.fetch_add(1, Relaxed) + 1, Relaxed);
        let texture = {
            let mut slot = self.slot();
            if let Some(texture) = &slot.live {
                return Ok(texture.clone());
            }
            let texture = match slot.limbo.take() {
                Some(texture) => {
                    RING_TAKEN_BACK.fetch_add(1, Relaxed);
                    texture
                }
                None => {
                    let made = (self.buffer.new_ycbcr_texture(&self.descriptor, self.index, self.spec))
                        .map_err(|w| format!("ycbcr texture over a surface, made again: {w}"))?;
                    RING_REMADE.fetch_add(1, Relaxed);
                    made
                }
            };
            slot.epoch += 1;
            slot.live = Some(texture.clone());
            texture
        };
        ring_enforce(gate, self.group);
        Ok(texture)
    }

    /// Lets rt's texture go once every command buffer made so far has retired, unless a use takes it back first.
    fn park(self: &Arc<Self>, gate: &super::device::RetireGate) {
        if self.pinned.load(Relaxed) {
            return;
        }
        let epoch = {
            let mut slot = self.slot();
            let Some(texture) = slot.live.take() else { return };
            slot.limbo = Some(texture);
            slot.epoch += 1;
            slot.epoch
        };
        RING_PARKED.fetch_add(1, Relaxed);
        let ringed = Arc::clone(self);
        gate.after_retire(move || {
            let gone = {
                let mut slot = ringed.slot();
                if slot.epoch == epoch {
                    slot.limbo.take()
                } else {
                    None
                }
            };
            // Dropped outside the lock: rt frees the image where nothing else holds it.
            drop(gone);
        });
    }
}

/// Lets go the ring's groups past its capacity, least recently used first; `keep` is the group in use now.
fn ring_enforce(gate: &super::device::RetireGate, keep: u64) {
    let capacity = ring_capacity();
    if capacity == 0 {
        return;
    }
    let members: Vec<Arc<Ringed>> = {
        let mut ring = RING.lock().unwrap_or_else(|p| p.into_inner());
        ring.retain(|member| member.strong_count() > 0);
        ring.iter().filter_map(Weak::upgrade).collect()
    };
    let mut groups: Vec<(u64, u64)> = Vec::new();
    for member in &members {
        if member.pinned.load(Relaxed) || member.slot().live.is_none() {
            continue;
        }
        let stamp = member.stamp.load(Relaxed);
        match groups.iter_mut().find(|g| g.0 == member.group) {
            Some(group) => group.1 = group.1.max(stamp),
            None => groups.push((member.group, stamp)),
        }
    }
    if groups.len() <= capacity {
        return;
    }
    let victims = ring_victims(&groups, capacity, keep);
    for member in members.iter().filter(|member| victims.contains(&member.group)) {
        member.park(gate);
    }
}

/// Where an extended-range texture over a buffer keeps Apple's bytes: its colour plane.
#[derive(Clone)]
struct XrOver {
    buffer: rt::Buffer,
    offset: u64,
    bytes_per_row: u64,
}

impl Drop for NmbTexture {
    fn drop(&mut self) {
        let d = device_of(self.device);
        if let Some(index) = self.index.take() {
            let indices = d.indices.clone();
            d.gate.after_retire(move || indices.give(rt::IndexClass::Texture, index));
        }
        if let Some((heap, range)) = self.heap.take() {
            d.gate.after_retire(move || heap.gone(range));
        }
        if self.converted {
            CONVERTED_HANDLES.fetch_sub(1, Relaxed);
        }
        self.memoryless_gone();
        self.uncount();
    }
}

fn u32_of(v: u64, what: &str) -> Result<u32, String> {
    u32::try_from(v).map_err(|_| format!("{what} {v} is past 32 bits"))
}

fn swizzle_channels(swizzle: u32) -> Result<TextureSwizzleChannels, String> {
    if swizzle == 0 {
        return Ok(TextureSwizzleChannels::DEFAULT);
    }
    let ch = |shift: u32| raw::<TextureSwizzle>(((swizzle >> shift) & 0xff) as u64, "texture swizzle");
    Ok(TextureSwizzleChannels { red: ch(0)?, green: ch(8)?, blue: ch(16)?, alpha: ch(24)? })
}

fn descriptor(
    d: *const NmbTextureDescriptor,
    swizzle: u32,
) -> Result<(rt::TextureDescriptor, &'static NmbTextureDescriptor), String> {
    let d: &'static NmbTextureDescriptor = get(d)?;
    let mut out = rt::TextureDescriptor::new(
        raw::<TextureType>(d.kind, "texture type")?,
        super::pixel_format(d.format, "pixel format")?,
        u32_of(d.width, "width")?,
        u32_of(d.height.max(1), "height")?,
    );
    out.depth = u32_of(d.depth.max(1), "depth")?;
    out.mipmap_level_count = u32_of(d.levels.max(1), "levels")?;
    out.sample_count = u32_of(d.samples.max(1), "samples")?;
    out.array_length = u32_of(d.array_length.max(1), "array length")?;
    out.usage = raw::<TextureUsage>(d.usage, "texture usage")?;
    out.storage_mode = Options(d.options).storage_mode();
    out.swizzle = swizzle_channels(swizzle)?;
    Ok((out, d))
}

/// Whether a shader may reach a texture of `pf` and `usage`, matching `metal2vulkan_runtime`'s `reached`: read or write, a
/// colour render target (a fragment function reads it through its attachment; depth/stencil targets without read/write take no
/// index), or Unknown (0), which Metal expands to every usage including read/write.
fn reached(pf: rt::PixelFormat, usage: TextureUsage) -> bool {
    usage.as_raw() == 0
        || usage.intersects(TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE)
        || (usage.contains(TextureUsage::RENDER_TARGET) && !metal2vulkan::metal::format::is_depth_stencil(pf))
}

impl NmbTexture {
    fn new(
        texture: rt::Texture,
        d: &NmbDevice,
        index: Option<u32>,
        source: &NmbTextureDescriptor,
        key: MemoryKey,
    ) -> NmbTexture {
        let described = *texture.descriptor();
        let info = d.device.pixel_format_info(described.pixel_format.as_raw() as u64);
        let texel = if info.flags & 0x400 == 0 { info.words[0] } else { 1 };
        let kind = match key {
            MemoryKey::Root(_) if described.usage.contains(TextureUsage::RENDER_TARGET) => KIND_TARGET,
            MemoryKey::Root(_) => KIND_OWN,
            _ => KIND_OVER,
        };
        let mut made = NmbTexture {
            described,
            resource_id: texture.gpu_resource_id().to_bits(),
            body: Body::Fixed(texture),
            key,
            asked: source.format,
            xr_over: None,
            device: d as *const NmbDevice,
            index,
            options: source.options,
            rotation: source.rotation,
            framebuffer_only: source.framebuffer_only != 0,
            is_drawable: source.is_drawable != 0,
            purgeable: AtomicU64::new(2),
            heap: None,
            converted: false,
            kind,
            kind_bytes: described_bytes(&described, texel),
            memoryless: None,
        };
        made.count();
        made
    }

    fn count(&mut self) {
        KIND_COUNT[self.kind].fetch_add(1, Relaxed);
        KIND_BYTES[self.kind].fetch_add(self.kind_bytes, Relaxed);
        if self.kind <= KIND_OWN && self.kind_bytes >= KIND_BIG_BYTES {
            KIND_COUNT[KIND_BIG].fetch_add(1, Relaxed);
            KIND_BYTES[KIND_BIG].fetch_add(self.kind_bytes, Relaxed);
        }
    }

    fn uncount(&mut self) {
        KIND_COUNT[self.kind].fetch_sub(1, Relaxed);
        KIND_BYTES[self.kind].fetch_sub(self.kind_bytes, Relaxed);
        if self.kind <= KIND_OWN && self.kind_bytes >= KIND_BIG_BYTES {
            KIND_COUNT[KIND_BIG].fetch_sub(1, Relaxed);
            KIND_BYTES[KIND_BIG].fetch_sub(self.kind_bytes, Relaxed);
        }
    }

    /// Counts the handle as `kind` from here on (a view, a heap's texture, a two-plane one: made as another kind).
    fn kind(&mut self, kind: usize) {
        self.uncount();
        self.kind = kind;
        if kind == KIND_VIEW {
            self.kind_bytes = 0;
        }
        self.count();
    }

    /// rt's texture, for a use of it (a bind, a copy, a read or write of its bytes, a view). A ring texture's use makes
    /// it the ring's most recent and, where its image was let go, makes it again ([`Ringed::get`]).
    pub(crate) fn rt(&self) -> Result<rt::Texture, String> {
        match &self.body {
            Body::Fixed(texture) => Ok(texture.clone()),
            Body::Ringed(ringed) => ringed.get(&device_of(self.device).gate),
        }
    }

    /// rt's descriptor of the texture, as made.
    pub(crate) fn described(&self) -> &rt::TextureDescriptor {
        &self.described
    }

    /// Its `gpuResourceID` as a word.
    pub(crate) fn resource_id(&self) -> u64 {
        self.resource_id
    }

    /// Puts a two-plane texture over a surface into the ring, where the process has one ([`ring_capacity`]).
    fn ring(&mut self, buffer: &rt::Buffer, descriptor: rt::TextureDescriptor, spec: rt::YcbcrSpec) {
        if ring_capacity() == 0 {
            return;
        }
        let Body::Fixed(texture) = &self.body else { return };
        let stamp = RING_CLOCK.fetch_add(1, Relaxed) + 1;
        // A surface the frontend named is the group (its id tagged in bit 63, or the address it is mapped at); else the
        // texture alone, a number of bit 62 no surface has.
        let group = match spec.surface {
            0 => (1 << 62) | stamp,
            surface => surface,
        };
        let ringed = Arc::new(Ringed {
            buffer: buffer.clone(),
            descriptor,
            spec,
            index: self.index,
            group,
            stamp: AtomicU64::new(stamp),
            pinned: AtomicBool::new(false),
            slot: Mutex::new(RingSlot { live: Some(texture.clone()), limbo: None, epoch: 0 }),
        });
        RING.lock().unwrap_or_else(|p| p.into_inner()).push(Arc::downgrade(&ringed));
        self.body = Body::Ringed(Arc::clone(&ringed));
        ring_enforce(&device_of(self.device).gate, group);
    }

    /// A view is made of the texture: a ring texture keeps rt's texture from here on.
    fn pin(&self) {
        if let Body::Ringed(ringed) = &self.body {
            ringed.pinned.store(true, Relaxed);
        }
    }
}

/// Makes a texture at a new index where a shader may reach it; the index goes back where the make fails.
fn at_index(
    d: &NmbDevice,
    pf: rt::PixelFormat,
    usage: TextureUsage,
    make: impl FnOnce(Option<u32>) -> Result<rt::Texture, rt::Error>,
) -> Result<(rt::Texture, Option<u32>), String> {
    let index = if reached(pf, usage) {
        Some(d.indices.take(rt::IndexClass::Texture).ok_or("no texture index is free")?)
    } else {
        None
    };
    match make(index) {
        Ok(t) => Ok((t, index)),
        Err(why) => {
            if let Some(i) = index {
                d.indices.give(rt::IndexClass::Texture, i);
            }
            Err(format!("{why}"))
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_swizzle(
    device: *mut NmbDevice,
    descriptor_: *const NmbTextureDescriptor,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || {
        let d = get(device)?;
        let (desc, source) = descriptor(descriptor_, swizzle)?;
        if Options(source.options).storage() == 3 && memoryless_shared() {
            return Ok(boxed(memoryless_texture(d, device as usize, desc, source, swizzle)?));
        }
        let (t, index) = at_index(d, desc.pixel_format, desc.usage, |i| d.device.new_texture(&desc, i))
            .map_err(|w| format!("texture: {w}"))?;
        Ok(boxed(NmbTexture::new(t, d, index, source, next_root_key())))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new(device: *mut NmbDevice, descriptor_: *const NmbTextureDescriptor) -> *mut NmbTexture {
    nmb_texture_new_swizzle(device, descriptor_, 0)
}

fn over_buffer(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    swizzle: u32,
) -> Result<*mut NmbTexture, String> {
    let asked = raw::<rt::PixelFormat>(get(descriptor_)?.format, "pixel format")?;
    if rt::XrEncoding::of(asked).is_some() {
        return over_buffer_xr(buffer, descriptor_, asked, offset, bytes_per_row, None, swizzle);
    }
    let b = get(buffer)?;
    let d = device_of(b.device);
    let (desc, source) = descriptor(descriptor_, swizzle)?;
    let (t, index) =
        at_index(d, desc.pixel_format, desc.usage, |i| b.buffer.new_texture(&desc, i, offset, bytes_per_row))
            .map_err(|w| format!("texture over a buffer: {w}"))?;
    Ok(boxed(NmbTexture::new(t, d, index, source, b.key)))
}

/// One of Apple's extended-range forms over a buffer or a surface (`BGR10_XR`, `BGRA10_XR`, the two-plane
/// `RGB10A8_2P_XR10` with its alpha plane in `planes`, and their `_sRGB` twins): rt patch 0012's texture
/// (`Buffer::new_xr_texture`), whose float image the submissions decode Apple's bytes into and encode back, so the CPU,
/// CoreGraphics and every other process read and write the surface in Apple's encoding. It takes the index of a texture
/// shaders write: the conversion reaches its image through its storage element.
fn over_buffer_xr(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    asked: rt::PixelFormat,
    offset: u64,
    bytes_per_row: u64,
    planes: Option<rt::XrPlanes>,
    swizzle: u32,
) -> Result<*mut NmbTexture, String> {
    let b = get(buffer)?;
    let d = device_of(b.device);
    let (mut desc, source) = descriptor(descriptor_, swizzle)?;
    desc.pixel_format = asked;
    let usage = desc.usage | TextureUsage::SHADER_WRITE;
    let (t, index) =
        at_index(d, super::stored(asked), usage, |i| b.buffer.new_xr_texture(&desc, i, offset, bytes_per_row, planes))
            .map_err(|w| format!("extended-range texture over a buffer: {w}"))?;
    let mut texture = NmbTexture::new(t, d, index, source, b.key);
    // (the two-plane form's CPU access is refused: `xr_rows`)
    texture.xr_over = Some(XrOver { buffer: b.buffer.clone(), offset, bytes_per_row });
    Ok(boxed(texture))
}

/// rt 0054's plane part and its off switch: `METAL2VULKAN_SURFACE_PLANES_KEPT=0` (the boot word
/// `oneios-camera-plane-copies=0`, `userland/metal/rt/RtSwitches.inc`) leaves the textures over one plane of a surface and
/// its extended-range forms copying in at every submission, as before the patch; anything else names each surface's import
/// to rt (`Buffer::surface_import`, which does nothing without `METAL2VULKAN_SURFACE_COPIES_KEPT=1`).
fn surface_planes_kept() -> bool {
    static KEPT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *KEPT.get_or_init(|| surface_planes_kept_of(std::env::var("METAL2VULKAN_SURFACE_PLANES_KEPT").ok().as_deref()))
}

/// [`surface_planes_kept`]'s reading of the variable: only `0` is off.
pub(crate) fn surface_planes_kept_of(value: Option<&str>) -> bool {
    value != Some("0")
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_on_buffer_swizzle(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    iosurface: bool,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || {
        if iosurface && surface_planes_kept() {
            // rt 0054: a one-plane surface's import (BGRA, RGBA), as `nmb_texture_new_on_surface_swizzle` names a planar one's.
            get(buffer)?.buffer.surface_import();
        }
        over_buffer(buffer, descriptor_, offset, bytes_per_row, swizzle)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_on_buffer(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    iosurface: bool,
) -> *mut NmbTexture {
    nmb_texture_new_on_buffer_swizzle(buffer, descriptor_, offset, bytes_per_row, iosurface, 0)
}

/// `newTextureWithDescriptor:iosurface:plane:`: two-plane YCbCr/RGB formats (`YCBCR8_420_2P`, `YCBCR8_420_2P_sRGB`,
/// `RGB8_420_2P`, 10-bit unpacked/packed, 4:2:2/4:4:4) use rt patch 0011's GPU compute conversion (`Buffer::new_ycbcr_texture`);
/// single-plane views of a multi-plane surface (such as plane 0 `R8Unorm` / plane 1 `RG8Unorm` of NV12 video) go straight to
/// `over_buffer`.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_on_surface_swizzle(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    pixel_format: u32,
    _plane: u64,
    _width: u64,
    _height: u64,
    chroma_offset: u64,
    chroma_bytes_per_row: u64,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || {
        let asked = raw::<rt::PixelFormat>(get(descriptor_)?.format, "pixel format")?;
        // rt 0054: the buffer is a surface's import, whose host writes the frontend announces at each commit for every
        // texture over it (oneiosAnnounceSurfaceWrites): a plane or extended-range texture made over it keeps its copy in
        // until an event changes its bytes, as a two-plane one does (rt 0053; only with METAL2VULKAN_SURFACE_COPIES_KEPT=1).
        if surface_planes_kept() {
            get(buffer)?.buffer.surface_import();
        }
        if chroma_bytes_per_row != 0
            && matches!(asked, rt::PixelFormat::RGB10A82PXR10 | rt::PixelFormat::RGB10A82PXR10SRGB)
        {
            // Plane 0 of BGR10_XR words, plane 1 of alpha bytes (the frontend's b3a8Planes).
            let planes = rt::XrPlanes { alpha_offset: chroma_offset, alpha_bytes_per_row: chroma_bytes_per_row };
            return over_buffer_xr(buffer, descriptor_, asked, offset, bytes_per_row, Some(planes), swizzle);
        }
        if chroma_bytes_per_row != 0 && metal2vulkan::metal::format::ycbcr_format(asked).is_some() {
            let b = get(buffer)?;
            let d = device_of(b.device);
            let (mut desc, source) = descriptor(descriptor_, swizzle)?;
            desc.pixel_format = asked;
            let spec = rt::YcbcrSpec {
                luma_offset: offset,
                luma_bytes_per_row: bytes_per_row,
                chroma_offset,
                chroma_bytes_per_row,
                fourcc: pixel_format,
                // Textures over one surface share rt's converted image (rt patch 0049), counted by surface (rt 0050):
                // its identity is its IOSurface ID where the frontend named the import (`nmb_buffer_set_surface_id`,
                // tagged in bit 63 apart from addresses), else the address it is mapped at in this process, which a
                // live import keeps.
                surface: match (b.surface_id.load(Relaxed), b.key) {
                    (id @ 1.., _) => (1 << 63) | u64::from(id),
                    (0, MemoryKey::Host { start, .. }) => start,
                    _ => 0,
                },
            };
            let (t, index) = at_index(d, desc.pixel_format, desc.usage, |i| b.buffer.new_ycbcr_texture(&desc, i, spec))
                .map_err(|w| format!("ycbcr texture over a surface: {w}"))?;
            let held = t.descriptor().pixel_format;
            let mut texture = NmbTexture::new(t, d, index, source, b.key);
            texture.converted = true;
            texture.kind(KIND_TWO_PLANE);
            CONVERTED_HANDLES.fetch_add(1, Relaxed);
            crate::stat::two_plane_made(source.format, pixel_format, desc.width, desc.height, held);
            texture.ring(&b.buffer, desc, spec);
            return Ok(boxed(texture));
        }
        over_buffer(buffer, descriptor_, offset, bytes_per_row, swizzle)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_on_surface(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    pixel_format: u32,
    plane: u64,
    width: u64,
    height: u64,
    chroma_offset: u64,
    chroma_bytes_per_row: u64,
) -> *mut NmbTexture {
    nmb_texture_new_on_surface_swizzle(
        buffer,
        descriptor_,
        offset,
        bytes_per_row,
        pixel_format,
        plane,
        width,
        height,
        chroma_offset,
        chroma_bytes_per_row,
        0,
    )
}

/// `newLinearTextureWithDescriptor:offset:bytesPerRow:bytesPerImage:` (Apple SPI): as over a buffer, of one image.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_linear_swizzle(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    _bytes_per_image: u64,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || over_buffer(buffer, descriptor_, offset, bytes_per_row, swizzle))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_linear(
    buffer: *mut NmbBuffer,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    bytes_per_row: u64,
    bytes_per_image: u64,
) -> *mut NmbTexture {
    nmb_texture_new_linear_swizzle(buffer, descriptor_, offset, bytes_per_row, bytes_per_image, 0)
}

fn view(
    texture: *mut NmbTexture,
    format: u64,
    kind: Option<u64>,
    levels: *const u64,
    slices: *const u64,
    swizzle: Option<u32>,
) -> Result<*mut NmbTexture, String> {
    let t = get(texture)?;
    let d = device_of(t.device);
    // A view keeps rt's texture: a ring texture is pinned before it is taken.
    t.pin();
    let base = t.rt()?;
    let parent = *t.described();
    let asked = format;
    let raw_fmt = raw::<rt::PixelFormat>(format, "pixel format")?;
    let is_ycbcr = metal2vulkan::metal::format::ycbcr_format(raw_fmt).is_some();
    let is_xr = rt::XrEncoding::of(raw_fmt).is_some();
    let format = if is_ycbcr { rt::PixelFormat::RGBA16Float } else { super::stored(raw_fmt) };
    let (kind, l, s) = match kind {
        None => {
            let slices = match parent.texture_type {
                TextureType::Cube | TextureType::CubeArray => parent.array_length * 6,
                _ => parent.array_length,
            };
            (parent.texture_type, 0..parent.mipmap_level_count, 0..slices)
        }
        Some(kind) => {
            let (l, s) = (words(levels, 2, "levels")?, words(slices, 2, "slices")?);
            let l = u32_of(l[0], "level")?..u32_of(l[0].checked_add(l[1]).ok_or("levels overflow")?, "level")?;
            let s = u32_of(s[0], "slice")?..u32_of(s[0].checked_add(s[1]).ok_or("slices overflow")?, "slice")?;
            (raw::<TextureType>(kind, "texture type")?, l, s)
        }
    };
    let swizzle_channels = swizzle.map(|w| {
        let channel =
            |shift: u32| raw::<TextureSwizzle>(((w >> shift) & 0xff) as u64, "texture swizzle").expect("a swizzle");
        TextureSwizzleChannels { red: channel(0), green: channel(8), blue: channel(16), alpha: channel(24) }
    });
    let (v, index) = at_index(d, format, parent.usage, |i| {
        if is_ycbcr {
            base.new_ycbcr_texture_view(raw_fmt, kind, l, s, swizzle_channels, i)
        } else if is_xr {
            base.new_xr_texture_view(raw_fmt, kind, l, s, swizzle_channels, i)
        } else {
            match swizzle_channels {
                None => base.new_texture_view(format, kind, l, s, i),
                Some(channels) => base.new_texture_view_with_swizzle(format, kind, l, s, channels, i),
            }
        }
    })
    .map_err(|w| format!("texture view: {w}"))?;
    let mut out = NmbTexture::new(
        v,
        d,
        index,
        &NmbTextureDescriptor {
            kind: 0,
            format: 0,
            width: 0,
            height: 0,
            depth: 0,
            levels: 0,
            samples: 0,
            array_length: 0,
            usage: 0,
            options: t.options,
            rotation: t.rotation,
            framebuffer_only: t.framebuffer_only as u64,
            is_drawable: 0,
        },
        t.key,
    );
    out.framebuffer_only = t.framebuffer_only;
    out.asked = asked;
    out.kind(KIND_VIEW);
    if is_xr {
        out.xr_over = t.xr_over.clone();
    }
    Ok(boxed(out))
}

/// A view of `texture`: of the whole texture as `format` where `whole`, else of `levels` and `slices` (start, count) as `format`
/// and `kind`.
#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_view(
    texture: *mut NmbTexture,
    format: u64,
    kind: u64,
    levels: *const u64,
    slices: *const u64,
    whole: bool,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || view(texture, format, (!whole).then_some(kind), levels, slices, None))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_new_view_swizzle(
    texture: *mut NmbTexture,
    format: u64,
    kind: u64,
    levels: *const u64,
    slices: *const u64,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || {
        for shift in [0, 8, 16, 24] {
            raw::<TextureSwizzle>(((swizzle >> shift) & 0xff) as u64, "texture swizzle")?;
        }
        view(texture, format, Some(kind), levels, slices, Some(swizzle))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_set_purgeable_state(texture: *const NmbTexture, state: u64) -> u64 {
    guard(0, || Ok(purgeable(&get(texture)?.purgeable, state)))
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_release(texture: *mut NmbTexture) {
    release(texture)
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_describe(texture: *const NmbTexture, out: *mut NmbTextureDescriptor) {
    guard((), || {
        let t = get(texture)?;
        let d = t.described();
        let out = get_mut(out)?;
        *out = NmbTextureDescriptor {
            kind: d.texture_type.as_raw() as u64,
            format: if t.asked != 0 { t.asked } else { d.pixel_format.as_raw() as u64 },
            width: d.width as u64,
            height: d.height as u64,
            depth: d.depth as u64,
            levels: d.mipmap_level_count as u64,
            samples: d.sample_count as u64,
            array_length: d.array_length as u64,
            usage: d.usage.as_raw() as u64,
            options: t.options,
            rotation: t.rotation,
            framebuffer_only: t.framebuffer_only as u64,
            is_drawable: t.is_drawable as u64,
        };
        Ok(())
    })
}

fn region(r: *const u64) -> Result<rt::Region, String> {
    let r = words(r, 6, "region")?;
    Ok(rt::Region {
        origin: [u32_of(r[0], "x")?, u32_of(r[1], "y")?, u32_of(r[2], "z")?],
        size: [u32_of(r[3], "width")?, u32_of(r[4], "height")?, u32_of(r[5], "depth")?],
    })
}

/// Whether a texture's asked pixel format is any extended-range form (including two-plane).
fn is_xr_asked(t: &NmbTexture) -> bool {
    raw::<rt::PixelFormat>(t.asked, "pixel format").ok().and_then(rt::XrEncoding::of).is_some()
}

/// The extended-range form a texture's CPU bytes are in, where rt holds them otherwise: Apple's `BGR10_XR` and
/// `BGRA10_XR` (and `_sRGB`) in `RGBA16Float` (`super::stored`). The two-plane form is not converted here.
fn xr_form(t: &NmbTexture) -> Option<rt::XrEncoding> {
    let asked = raw::<rt::PixelFormat>(t.asked, "pixel format").ok()?;
    rt::XrEncoding::of(asked).filter(|e| e.form != rt::XrForm::Planes)
}

/// The rows of a CPU access to an extended-range texture: `(width, rows, height)` of `region` (its depth's images one
/// after another), where `level` and `slice` are 0 for one over a buffer.
fn xr_rows(t: &NmbTexture, r: &rt::Region, level: u64, slice: u64) -> Result<(usize, usize, usize), String> {
    if t.xr_over.is_some() && (level != 0 || slice != 0 || r.size[2] != 1 || r.origin[2] != 0) {
        return Err("an extended-range texture over a buffer has one level and slice".into());
    }
    if xr_form(t).is_none() {
        return Err("a two-plane extended-range texture takes no CPU bytes".into());
    }
    Ok((r.size[0] as usize, (r.size[1] * r.size[2]) as usize, r.size[1] as usize))
}

/// Where row `row` (of `height` a depth image) of a CPU access starts in the caller's bytes.
fn xr_at(row: usize, height: usize, bytes_per_row: u64, bytes_per_image: u64) -> usize {
    (row / height) * bytes_per_image as usize + (row % height) * bytes_per_row as usize
}

/// `replaceRegion` of Apple's extended-range bytes: over a buffer, into the buffer itself (its image is decoded from it at
/// its next use); else decoded into the `RGBA16Float` rt holds the texture in.
fn xr_replace(
    t: &NmbTexture,
    r: rt::Region,
    level: u64,
    slice: u64,
    src: &[u8],
    bytes_per_row: u64,
    bytes_per_image: u64,
) -> Result<(), String> {
    let (w, rows, height) = xr_rows(t, &r, level, slice)?;
    let enc = xr_form(t).ok_or("not an extended-range form")?;
    let texel = enc.texel_bytes() as usize;
    let row_of = |row: usize| -> Result<&[u8], String> {
        let at = xr_at(row, height, bytes_per_row, bytes_per_image);
        src.get(at..at + w * texel).ok_or_else(|| "the bytes are shorter than the region".to_string())
    };
    if let Some(over) = &t.xr_over {
        let host = over.buffer.contents().ok_or("the buffer has no contents")?;
        let start = over.offset + u64::from(r.origin[1]) * over.bytes_per_row + u64::from(r.origin[0]) * texel as u64;
        let span = (rows as u64 - 1) * over.bytes_per_row + (w * texel) as u64;
        if start + span > over.buffer.length() {
            return Err("the region is outside the buffer".into());
        }
        for row in 0..rows {
            let from = row_of(row)?;
            // SAFETY: the row lies in the buffer (checked above), whose contents live while it does.
            unsafe {
                let to = host.as_ptr().add((start + row as u64 * over.bytes_per_row) as usize);
                std::ptr::copy_nonoverlapping(from.as_ptr(), to, from.len());
            }
        }
        return over.buffer.did_modify_range(start, span).map_err(e("replace region"));
    }
    let mut halves = Vec::with_capacity(w * rows * 8);
    for row in 0..rows {
        for texel_bytes in row_of(row)?.chunks_exact(texel) {
            for v in enc.decode_texel(texel_bytes, 0) {
                halves.extend_from_slice(&rt::half_bits(v).to_le_bytes());
            }
        }
    }
    // SAFETY: `halves` lives across the call.
    let host = unsafe { rt::HostBytes::from_raw(halves.as_ptr(), halves.len()) };
    let row = (w * 8) as u64;
    t.rt()?
        .replace_region(r, u32_of(level, "level")?, u32_of(slice, "slice")?, host, row, row * height as u64)
        .map_err(e("replace region"))
}

/// `getBytes` of an extended-range texture in Apple's bytes: over a buffer, from the buffer (the copy back of each command
/// that wrote its image encodes into it); else encoded from the `RGBA16Float` rt holds.
fn xr_get(
    t: &NmbTexture,
    r: rt::Region,
    level: u64,
    slice: u64,
    out: &mut [u8],
    bytes_per_row: u64,
    bytes_per_image: u64,
) -> Result<(), String> {
    let (w, rows, height) = xr_rows(t, &r, level, slice)?;
    let enc = xr_form(t).ok_or("not an extended-range form")?;
    let texel = enc.texel_bytes() as usize;
    let mut row_out = |row: usize, bytes: &[u8]| -> Result<(), String> {
        let at = xr_at(row, height, bytes_per_row, bytes_per_image);
        out.get_mut(at..at + bytes.len()).ok_or("the bytes are shorter than the region")?.copy_from_slice(bytes);
        Ok(())
    };
    if let Some(over) = &t.xr_over {
        let host = over.buffer.contents().ok_or("the buffer has no contents")?;
        let start = over.offset + u64::from(r.origin[1]) * over.bytes_per_row + u64::from(r.origin[0]) * texel as u64;
        if start + (rows as u64 - 1) * over.bytes_per_row + (w * texel) as u64 > over.buffer.length() {
            return Err("the region is outside the buffer".into());
        }
        for row in 0..rows {
            // SAFETY: the row lies in the buffer (checked above), whose contents live while it does.
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    host.as_ptr().add((start + row as u64 * over.bytes_per_row) as usize),
                    w * texel,
                )
            };
            row_out(row, bytes)?;
        }
        return Ok(());
    }
    let mut halves = vec![0u8; w * rows * 8];
    let row = (w * 8) as u64;
    t.rt()?
        .get_bytes(&mut halves, row, row * height as u64, r, u32_of(level, "level")?, u32_of(slice, "slice")?)
        .map_err(e("get bytes"))?;
    let mut bytes = vec![0u8; w * texel];
    for (n, src) in halves.chunks_exact(w * 8).enumerate() {
        for (x, h) in src.chunks_exact(8).enumerate() {
            let v = [0, 2, 4, 6].map(|i| rt::half_value(u16::from_le_bytes([h[i], h[i + 1]])));
            enc.encode_texel(v, &mut bytes[x * texel..(x + 1) * texel]);
        }
        row_out(n, &bytes)?;
    }
    Ok(())
}

/// For 1D `replaceRegion`/`getBytes` with `bytesPerRow == 0`, the frontend's `row * rows` length is 0; compute the exact
/// tightly packed `width * texel_bytes` span so 1D textures work without over-reading past the caller's buffer.
fn effective_length(t: &NmbTexture, r: &rt::Region, bytes_per_row: u64, length: u64) -> u64 {
    if length != 0 || bytes_per_row != 0 || r.size[1] > 1 || r.size[2] > 1 {
        return length;
    }
    let pf = t.described().pixel_format;
    let info = device_of(t.device).device.pixel_format_info(pf.as_raw() as u64);
    let texel = if let Some(enc) = xr_form(t) {
        u64::from(enc.texel_bytes())
    } else if info.flags & 0x400 == 0 {
        info.words[0]
    } else {
        0
    };
    u64::from(r.size[0]).saturating_mul(texel)
}

/// # Safety
/// `bytes` holds `length` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_texture_replace(
    texture: *mut NmbTexture,
    region_words: *const u64,
    level: u64,
    slice: u64,
    bytes: *const c_void,
    bytes_per_row: u64,
    bytes_per_image: u64,
    length: u64,
) -> bool {
    guard(false, || {
        if bytes.is_null() {
            return Err("null bytes".into());
        }
        let t = get(texture)?;
        let r = region(region_words)?;
        let len = effective_length(t, &r, bytes_per_row, length);
        if t.xr_over.is_some() || is_xr_asked(t) {
            // SAFETY: the caller's contract.
            let src = unsafe { std::slice::from_raw_parts(bytes as *const u8, len as usize) };
            xr_replace(t, r, level, slice, src, bytes_per_row, bytes_per_image)?;
            return Ok(true);
        }
        // SAFETY: the caller's contract.
        let host = unsafe { rt::HostBytes::from_raw(bytes as *const u8, len as usize) };
        t.rt()?
            .replace_region(r, u32_of(level, "level")?, u32_of(slice, "slice")?, host, bytes_per_row, bytes_per_image)
            .map_err(e("replace region"))?;
        Ok(true)
    })
}

/// # Safety
/// `bytes` holds `length` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmb_texture_get_bytes(
    texture: *const NmbTexture,
    bytes: *mut c_void,
    bytes_per_row: u64,
    bytes_per_image: u64,
    length: u64,
    region_words: *const u64,
    level: u64,
    slice: u64,
) -> bool {
    guard(false, || {
        if bytes.is_null() {
            return Err("null bytes".into());
        }
        let t = get(texture)?;
        let r = region(region_words)?;
        let len = effective_length(t, &r, bytes_per_row, length);
        // SAFETY: the caller's contract.
        let out = unsafe { std::slice::from_raw_parts_mut(bytes as *mut u8, len as usize) };
        if t.xr_over.is_some() || is_xr_asked(t) {
            xr_get(t, r, level, slice, out, bytes_per_row, bytes_per_image)?;
            return Ok(true);
        }
        t.rt()?
            .get_bytes(out, bytes_per_row, bytes_per_image, r, u32_of(level, "level")?, u32_of(slice, "slice")?)
            .map_err(e("get bytes"))?;
        Ok(true)
    })
}

/// A texture in the heap, placed as `nmb_heap_new_buffer` places a buffer (`u64::MAX`: the heap places it).
#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_new_texture_swizzle(
    heap: *const NmbHeap,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
    swizzle: u32,
) -> *mut NmbTexture {
    guard(std::ptr::null_mut(), || {
        let h = get(heap)?;
        let d = device_of(h.device);
        let (mut desc, source) = descriptor(descriptor_, swizzle)?;
        desc.storage_mode = Options(h.options).storage_mode();
        let (at, placed) = if offset == u64::MAX {
            let sa = d.device.heap_texture_size_and_align(&desc).map_err(e("heap texture size"))?;
            let size = sa.size.div_ceil(sa.align.max(1)) * sa.align.max(1);
            let at = h.inner.place(size, sa.align).ok_or("the heap has no room")?;
            (at, Some((at, size)))
        } else {
            (offset, None)
        };
        // The heap's block, taken here where a lazy heap holds none (`HeapInner::enter`).
        let range = match h.inner.enter(&d.device) {
            Ok(range) => range,
            Err(why) => {
                h.inner.unplace(placed);
                return Err(why);
            }
        };
        match at_index(d, desc.pixel_format, desc.usage, |i| d.device.new_heap_texture(&desc, i, range, at)) {
            Ok((t, index)) => {
                let end = placed.map_or(h.inner.size, |(_, size)| at.saturating_add(size));
                let key = MemoryKey::Block { block: range.block.get() as u64, start: at, end };
                let mut out = NmbTexture::new(t, d, index, source, key);
                out.options = h.options;
                out.heap = Some((h.inner.clone(), placed));
                out.kind(KIND_HEAP);
                // At an offset of the program's, its bytes by its descriptor.
                h.inner.reached(at.saturating_add(placed.map_or(out.kind_bytes, |(_, size)| size)));
                Ok(boxed(out))
            }
            Err(why) => {
                h.inner.gone(placed);
                Err(format!("heap texture: {why}"))
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_heap_new_texture(
    heap: *const NmbHeap,
    descriptor_: *const NmbTextureDescriptor,
    offset: u64,
) -> *mut NmbTexture {
    nmb_heap_new_texture_swizzle(heap, descriptor_, offset, 0)
}

/// `heapTextureSizeAndAlignWithDescriptor:`: the size rounded up to a multiple of the alignment, as Metal's answers are (a heap
/// sized as the sum of its textures' answers then holds them; NativeMetal 0017).
#[unsafe(no_mangle)]
pub extern "C" fn nmb_device_heap_texture_size_and_align(
    device: *const NmbDevice,
    descriptor_: *const NmbTextureDescriptor,
    out: *mut u64,
) -> bool {
    guard(false, || {
        let (desc, _) = descriptor(descriptor_, 0)?;
        let sa = get(device)?.device.heap_texture_size_and_align(&desc).map_err(e("heap texture size"))?;
        let align = sa.align.max(1);
        let out = words(out as *const u64, 2, "answer")?.as_ptr() as *mut u64;
        // SAFETY: the header's two words.
        unsafe { (*out, *out.add(1)) = (sa.size.div_ceil(align) * align, align) };
        Ok(true)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn nmb_texture_resource_id(texture: *const NmbTexture) -> u64 {
    guard(0, || Ok(get(texture)?.resource_id()))
}

/// Whether memoryless textures of one descriptor share their backings ([`Lanes`]): only with
/// `METAL2VULKAN_MEMORYLESS_SHARED=1` (boot word `oneios-memoryless-shared=1`, `userland/metal/rt/RtSwitches.inc`);
/// otherwise each is a Private texture of its own, as before, on every device. spike1: backboardd's GPU memory went
/// from 485 to 965 MiB for 10 s windows at app switches, some 26 more full-screen textures, Core Animation's
/// memoryless attachments each a Private texture.
pub(crate) fn memoryless_shared() -> bool {
    static SHARED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SHARED.get_or_init(|| memoryless_shared_of(std::env::var("METAL2VULKAN_MEMORYLESS_SHARED").ok().as_deref()))
}

/// [`memoryless_shared`]'s reading of the variable: only `1` is on.
pub(crate) fn memoryless_shared_of(value: Option<&str>) -> bool {
    value == Some("1")
}

/// What makes two memoryless textures share: the device and every word of the descriptor rt makes the image of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LanesKey {
    device: usize,
    words: [u64; 10],
}

impl LanesKey {
    fn of(device: usize, d: &NmbTextureDescriptor, swizzle: u32) -> LanesKey {
        let words = [
            d.kind,
            d.format,
            d.width,
            d.height,
            d.depth,
            d.levels,
            d.samples,
            d.array_length,
            d.usage,
            swizzle as u64,
        ];
        LanesKey { device, words }
    }
}

/// The backings of the memoryless textures of one descriptor. A memoryless texture keeps nothing outside its render
/// pass (Metal allows it no load and no store), and rt runs every pass of a process on its one queue after every earlier
/// command (`render_encoder.rs`: each pass's first barrier, each command buffer's end barrier), so the textures of a
/// descriptor render into one image, lane 0. Only within one pass do two of them need two images: the nth distinct
/// texture of the descriptor that a pass names renders into lane n ([`PassLanes`]), made at its first such pass and
/// kept with the rest. The handles hold the lanes; the last one's release lets them go.
pub(crate) struct Lanes {
    key: LanesKey,
    device: usize,
    described: rt::TextureDescriptor,
    /// The memory key every handle of the lanes takes: one memory.
    root: MemoryKey,
    /// The bytes of one lane, by its descriptor.
    bytes: u64,
    lanes: Mutex<Vec<(rt::Texture, Option<u32>)>>,
}

/// The lanes by descriptor, while a handle holds them.
static LANES: Mutex<Vec<(LanesKey, Weak<Lanes>)>> = Mutex::new(Vec::new());
/// The memoryless texture handles made, those of them that took lanes already there, the lanes made beyond lane 0 for a
/// pass naming two textures of one descriptor, and the attachments that load or store one (Metal allows neither: such an
/// attachment keeps only what its lane keeps); then the gauges: the live handles, their bytes by their
/// descriptors, the live lanes and their bytes. `m2v_memoryless_counts`, the GL row.
pub(crate) static ML_MADE: AtomicU64 = AtomicU64::new(0);
pub(crate) static ML_SHARED: AtomicU64 = AtomicU64::new(0);
pub(crate) static ML_EXTRA_LANES: AtomicU64 = AtomicU64::new(0);
pub(crate) static ML_KEPT: AtomicU64 = AtomicU64::new(0);
pub(crate) static ML_LIVE: AtomicU64 = AtomicU64::new(0);
pub(crate) static ML_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static ML_BACKINGS: AtomicU64 = AtomicU64::new(0);
pub(crate) static ML_BACKING_BYTES: AtomicU64 = AtomicU64::new(0);

impl Lanes {
    /// Lane `n`'s texture, made where the lanes have no lane `n` yet (lanes before it too).
    pub(crate) fn lane(&self, n: usize) -> Result<rt::Texture, String> {
        let mut lanes = self.lanes.lock().unwrap_or_else(|p| p.into_inner());
        while lanes.len() <= n {
            let d = device_of(self.device as DeviceRef);
            let desc = self.described;
            let made = at_index(d, desc.pixel_format, desc.usage, |i| d.device.new_texture(&desc, i))
                .map_err(|w| format!("memoryless texture: {w}"))?;
            if !lanes.is_empty() {
                ML_EXTRA_LANES.fetch_add(1, Relaxed);
            }
            ML_BACKINGS.fetch_add(1, Relaxed);
            ML_BACKING_BYTES.fetch_add(self.bytes, Relaxed);
            lanes.push(made);
        }
        Ok(lanes[n].0.clone())
    }
}

impl Drop for Lanes {
    fn drop(&mut self) {
        let d = device_of(self.device as DeviceRef);
        let lanes = std::mem::take(self.lanes.get_mut().unwrap_or_else(|p| p.into_inner()));
        for (_, index) in &lanes {
            ML_BACKINGS.fetch_sub(1, Relaxed);
            ML_BACKING_BYTES.fetch_sub(self.bytes, Relaxed);
            if let Some(index) = *index {
                let indices = d.indices.clone();
                d.gate.after_retire(move || indices.give(rt::IndexClass::Texture, index));
            }
        }
        let mut all = LANES.lock().unwrap_or_else(|p| p.into_inner());
        all.retain(|(key, weak)| *key != self.key || weak.strong_count() != 0);
    }
}

/// A memoryless texture: a handle on the lanes of its descriptor (made with it where none are held), rendering into lane 0
/// outside passes that name two of its descriptor. Counted in the kinds with no bytes: the lanes' bytes are the GL row's.
fn memoryless_texture(
    d: &NmbDevice,
    device: usize,
    desc: rt::TextureDescriptor,
    source: &NmbTextureDescriptor,
    swizzle: u32,
) -> Result<NmbTexture, String> {
    let key = LanesKey::of(device, source, swizzle);
    let info = d.device.pixel_format_info(desc.pixel_format.as_raw() as u64);
    let texel = if info.flags & 0x400 == 0 { info.words[0] } else { 1 };
    let bytes = described_bytes(&desc, texel);
    let lanes = {
        let mut all = LANES.lock().unwrap_or_else(|p| p.into_inner());
        match all.iter().find(|(k, _)| *k == key).and_then(|(_, w)| w.upgrade()) {
            Some(lanes) => {
                ML_SHARED.fetch_add(1, Relaxed);
                lanes
            }
            None => {
                let lanes = Arc::new(Lanes {
                    key,
                    device,
                    described: desc,
                    root: next_root_key(),
                    bytes,
                    lanes: Mutex::new(Vec::new()),
                });
                all.retain(|(_, w)| w.strong_count() != 0);
                all.push((key, Arc::downgrade(&lanes)));
                lanes
            }
        }
    };
    let t = lanes.lane(0)?;
    let mut made = NmbTexture::new(t, d, None, source, lanes.root);
    made.uncount();
    made.kind_bytes = 0;
    made.count();
    made.memoryless = Some(lanes);
    ML_MADE.fetch_add(1, Relaxed);
    ML_LIVE.fetch_add(1, Relaxed);
    ML_LIVE_BYTES.fetch_add(bytes, Relaxed);
    Ok(made)
}

/// The memoryless textures a render pass names, and the lane each renders into: the first of a descriptor lane 0, the next
/// distinct one lane 1, ...; the same texture again (a depth and stencil texture, a resolve) its lane again.
#[derive(Default)]
pub(crate) struct PassLanes(Vec<(usize, usize, usize)>);

impl PassLanes {
    /// rt's texture of `t` for this pass: its own, or its lane's for a memoryless one. `kept`: the pass loads or stores
    /// it, which Metal allows no memoryless texture (counted).
    pub(crate) fn texture(&mut self, t: *mut NmbTexture, kept: bool) -> Result<Option<rt::Texture>, String> {
        if t.is_null() {
            return Ok(None);
        }
        let h = get(t)?;
        let Some(lanes) = &h.memoryless else { return Ok(Some(h.rt()?)) };
        if kept {
            ML_KEPT.fetch_add(1, Relaxed);
        }
        let (l, me) = (Arc::as_ptr(lanes) as usize, t as usize);
        let lane = match self.0.iter().find(|&&(l2, h2, _)| l2 == l && h2 == me) {
            Some(&(_, _, n)) => n,
            None => {
                let n = self.0.iter().filter(|&&(l2, _, _)| l2 == l).count();
                self.0.push((l, me, n));
                n
            }
        };
        Ok(Some(lanes.lane(lane)?))
    }
}

impl NmbTexture {
    /// A memoryless texture's release: the gauges (its lanes go with the last handle).
    fn memoryless_gone(&mut self) {
        if let Some(lanes) = self.memoryless.take() {
            ML_LIVE.fetch_sub(1, Relaxed);
            ML_LIVE_BYTES.fetch_sub(lanes.bytes, Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::reached;
    use metal2vulkan_runtime::{PixelFormat as P, TextureUsage as U};

    /// METAL2VULKAN_YCBCR_RING: a count from 1 to 256, else no ring.
    #[test]
    fn the_ring_has_a_capacity_only_where_one_is_given() {
        use super::ring_capacity_of;
        for (value, capacity) in
            [(None, 0), (Some(""), 0), (Some("0"), 0), (Some("x"), 0), (Some("257"), 0), (Some("3"), 3), (Some("8"), 8)]
        {
            assert_eq!(ring_capacity_of(value), capacity, "{value:?}");
        }
    }

    /// METAL2VULKAN_MEMORYLESS_SHARED: on only with 1; memoryless textures share by device and every descriptor word.
    #[test]
    fn memoryless_textures_share_unless_switched_off() {
        use super::{memoryless_shared_of, LanesKey, NmbTextureDescriptor};
        for (value, on) in [(None, false), (Some(""), false), (Some("1"), true), (Some("0"), false)] {
            assert_eq!(memoryless_shared_of(value), on, "{value:?}");
        }
        let d = |width| NmbTextureDescriptor {
            kind: 2,
            format: 80,
            width,
            height: 8,
            depth: 1,
            levels: 1,
            samples: 4,
            array_length: 1,
            usage: 4,
            options: 3 << 4,
            rotation: 0,
            framebuffer_only: 0,
            is_drawable: 0,
        };
        assert_eq!(LanesKey::of(1, &d(8), 0), LanesKey::of(1, &d(8), 0));
        assert_ne!(LanesKey::of(1, &d(8), 0), LanesKey::of(1, &d(16), 0), "another size");
        assert_ne!(LanesKey::of(1, &d(8), 0), LanesKey::of(2, &d(8), 0), "another device");
        assert_ne!(LanesKey::of(1, &d(8), 0), LanesKey::of(1, &d(8), 0x05040302), "another swizzle");
    }

    /// The ring lets go every group but its `capacity` most recently used, and never the one in use now.
    #[test]
    fn the_ring_lets_the_least_recently_used_surfaces_go() {
        use super::ring_victims;
        let groups = [(10, 5), (11, 9), (12, 1), (13, 7), (14, 3)];
        assert_eq!(ring_victims(&groups, 5, 10), Vec::<u64>::new());
        assert_eq!(ring_victims(&groups, 3, 11), vec![14, 12]);
        // The group in use stays even as the oldest: one more than the capacity for that moment.
        assert_eq!(ring_victims(&groups, 3, 12), vec![14]);
        assert_eq!(ring_victims(&groups, 1, 11), vec![13, 10, 14, 12]);
    }

    #[test]
    fn depth_stencil_render_target_is_not_reached() {
        assert!(!reached(P::Depth32FloatStencil8, U::RENDER_TARGET));
        assert!(!reached(P::Depth16Unorm, U::RENDER_TARGET));
        assert!(!reached(P::Depth32Float, U::RENDER_TARGET));
        assert!(!reached(P::Stencil8, U::RENDER_TARGET));
        assert!(reached(P::Depth32FloatStencil8, U::RENDER_TARGET | U::SHADER_READ));
        assert!(reached(P::Depth32FloatStencil8, U::empty()));
        assert!(reached(P::BGRA8Unorm, U::RENDER_TARGET));
    }
}
