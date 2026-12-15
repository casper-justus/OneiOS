// SPDX-License-Identifier: GPL-3.0-or-later

//! The plain headers of reims-vgpu's `guest/kext/src` that gpu-host.cpp builds (pinned commit in
//! external/ikernel-oneios/gpu/sources.lock, with iDroid's patches): RgfxContextSlots.hpp, RgfxIdChunks.hpp,
//! RgfxRegionSpans.hpp, RgfxSubmitGate.hpp, RgfxQueuePublish.hpp, RgfxSharedEventPorts.hpp and RgfxFeatures.hpp's
//! rgfxQueueFlagsGranted, ported one to one (snake_case names). The wire's structs are bytes here: each field is
//! read and written at its place and size as `wire.rs` (generated from the headers) gives them.

use crate::wire::*;

// ---- the wire's structs as bytes ------------------------------------------------------------------------------

/// The field `f` of the struct at the start of `b`, little-endian, widened to 64 bits.
pub fn get(b: &[u8], f: F) -> u64 {
    let s = &b[f.0..f.0 + f.1];
    match f.1 {
        1 => s[0] as u64,
        2 => u16::from_le_bytes(s.try_into().unwrap()) as u64,
        4 => u32::from_le_bytes(s.try_into().unwrap()) as u64,
        8 => u64::from_le_bytes(s.try_into().unwrap()),
        n => panic!("a field of {n} bytes is no scalar"),
    }
}

/// `get` as a u32 (a field of 4 bytes or fewer).
pub fn get32(b: &[u8], f: F) -> u32 {
    get(b, f) as u32
}

/// Writes `v` into the field `f` of the struct at the start of `b`, cut to the field's size.
pub fn set(b: &mut [u8], f: F, v: u64) {
    let s = &mut b[f.0..f.0 + f.1];
    match f.1 {
        1 => s[0] = v as u8,
        2 => s.copy_from_slice(&(v as u16).to_le_bytes()),
        4 => s.copy_from_slice(&(v as u32).to_le_bytes()),
        8 => s.copy_from_slice(&v.to_le_bytes()),
        n => panic!("a field of {n} bytes is no scalar"),
    }
}

/// The bytes of field `f` (a struct or array inside the struct).
pub fn bytes(b: &[u8], f: F) -> &[u8] {
    &b[f.0..f.0 + f.1]
}

/// The mutable bytes of field `f` (a struct or array inside the struct).
pub fn bytes_mut(b: &mut [u8], f: F) -> &mut [u8] {
    &mut b[f.0..f.0 + f.1]
}

/// A zeroed message of `size` bytes whose header's type is `type_` (its size and seqno are stamped as it is
/// posted).
pub fn message(type_: u32, size: usize) -> Vec<u8> {
    let mut m = vec![0u8; size];
    set(&mut m, RgfxMsgHeader_type, type_ as u64);
    m
}

/// `RgfxObjectDestroy` of `obj_id`.
pub fn object_destroy(obj_id: u64) -> Vec<u8> {
    let mut m = message(RGFX_CMD_OBJECT_DESTROY, SIZEOF_RgfxObjectDestroy);
    set(&mut m, RgfxObjectDestroy_obj_id, obj_id);
    m
}

/// `RgfxBlockGrant` (the grant, share and unshare messages share its layout).
pub fn block_grant(type_: u32, context: u32, offset: u64, size: u64) -> Vec<u8> {
    let mut m = message(type_, SIZEOF_RgfxBlockGrant);
    set(&mut m, RgfxBlockGrant_context, context as u64);
    set(&mut m, RgfxBlockGrant_offset, offset);
    set(&mut m, RgfxBlockGrant_size, size);
    m
}

/// `RgfxBlockRelease`.
pub fn block_release(context: u32, offset: u64, size: u64) -> Vec<u8> {
    let mut m = message(RGFX_CMD_BLOCK_RELEASE, SIZEOF_RgfxBlockRelease);
    set(&mut m, RgfxBlockRelease_context, context as u64);
    set(&mut m, RgfxBlockRelease_offset, offset);
    set(&mut m, RgfxBlockRelease_size, size);
    m
}

// ---- RgfxContextSlots.hpp --------------------------------------------------------------------------------------

/// The units held, a bit each, the unit the next search starts at, and how many are free.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgfxContextSlots {
    pub held: [u64; (kRgfxContextUnits / 64) as usize],
    pub next: u32,
    pub free_units: u32,
}

/// Every unit free.
pub const K_RGFX_CONTEXT_SLOTS_EMPTY: RgfxContextSlots =
    RgfxContextSlots { held: [0; (kRgfxContextUnits / 64) as usize], next: 0, free_units: kRgfxContextUnits };

/// The units a context holds where the device's maxBufferLength is `max_buffer_length` (0 where the device names
/// none): the least power of two, at most kRgfxContextOldSpanUnits, whose span holds twice it.
pub fn rgfx_context_units_for(max_buffer_length: u64) -> u32 {
    let mut units: u32 = 1;
    while units < kRgfxContextOldSpanUnits && units as u64 * RGFX_CONTEXT_VA_UNIT / 2 < max_buffer_length {
        units *= 2;
    }
    units
}

/// The GPU address unit `first` starts at.
pub fn rgfx_context_base(first: u32) -> u64 {
    RGFX_CONTEXT_VA_BASE + first as u64 * RGFX_CONTEXT_VA_UNIT
}

pub fn rgfx_context_unit_held(s: &RgfxContextSlots, unit: u32) -> bool {
    (s.held[(unit / 64) as usize] >> (unit % 64)) & 1 != 0
}

/// Whether every unit of the run of `units` from `first` is held (`held`) or every one free.
pub fn rgfx_context_run_is(s: &RgfxContextSlots, first: u32, units: u32, held: bool) -> bool {
    (first..first + units).all(|u| rgfx_context_unit_held(s, u) == held)
}

pub fn rgfx_context_run_mark(s: &mut RgfxContextSlots, first: u32, units: u32, held: bool) {
    for u in first..first + units {
        let bit = 1u64 << (u % 64);
        let w = &mut s.held[(u / 64) as usize];
        *w = if held { *w | bit } else { *w & !bit };
    }
}

/// Takes a free run of `units` units (a power of two, at most kRgfxContextUnits) whose first is a multiple of
/// `units`, the first such past the last run taken, and answers its first unit. None, taking nothing, where none
/// is free, or where it would leave fewer than kRgfxContextReservedUnits free and the context is not
/// WindowServer's (`may_reserve`).
pub fn rgfx_context_slots_take(s: &mut RgfxContextSlots, units: u32, may_reserve: bool) -> Option<u32> {
    if units == 0 || units > kRgfxContextUnits || (units & (units - 1)) != 0 {
        return None;
    }
    if s.free_units < units || (!may_reserve && s.free_units - units < kRgfxContextReservedUnits) {
        return None;
    }
    let runs = kRgfxContextUnits / units;
    let start = s.next.div_ceil(units) % runs;
    for i in 0..runs {
        let at = ((start + i) % runs) * units;
        if !rgfx_context_run_is(s, at, units, false) {
            continue;
        }
        rgfx_context_run_mark(s, at, units, true);
        s.free_units -= units;
        s.next = (at + units) % kRgfxContextUnits;
        return Some(at);
    }
    None
}

/// Gives back the run of `units` units from `first` a take answered. A run not held whole, or past the units'
/// end, is left as it is.
pub fn rgfx_context_slots_give(s: &mut RgfxContextSlots, first: u32, units: u32) {
    if units == 0
        || first >= kRgfxContextUnits
        || units > kRgfxContextUnits - first
        || !rgfx_context_run_is(s, first, units, true)
    {
        return;
    }
    rgfx_context_run_mark(s, first, units, false);
    s.free_units += units;
}

// ---- RgfxIdChunks.hpp ------------------------------------------------------------------------------------------

/// The owners' table: each unit's owner (a client's id), 0 where none holds it.
pub type IdOwners = [u64; RGFX_RESOURCE_ID_SMALL_CHUNKS as usize];

/// The first free run of `run` units of `owners` that starts at a multiple of `run`, now `owner`'s: its first
/// unit, or -1 where no such run is free.
pub fn rgfx_id_chunk_take(owners: &mut [u64], owner: u64, run: u32) -> i32 {
    let count = owners.len() as u32;
    let mut i = 0;
    while run != 0 && i + run <= count {
        let free = (0..run).all(|n| owners[(i + n) as usize] == 0);
        if free {
            for n in 0..run {
                owners[(i + n) as usize] = owner;
            }
            return i as i32;
        }
        i += run;
    }
    -1
}

/// The `run` units of `owners` from `first` are free again.
pub fn rgfx_id_chunk_give(owners: &mut [u64], first: u32, run: u32) {
    for n in 0..run {
        owners[(first + n) as usize] = 0;
    }
}

/// A chunk an ask takes (rgfx_id_chunk_grant): the message that tells the device of it, RESOURCE_ID_SMALL_CHUNK or
/// RESOURCE_ID_CHUNK, and its `chunk` field; its first unit of the table, and how many it holds; and its first id.
/// `first` is -1 where none is free.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RgfxIdGrant {
    pub type_: u32,
    pub chunk: u32,
    pub first: i32,
    pub units: u32,
    pub first_id: u64,
}

/// Takes a chunk of `owners` for `owner`, as the guest's taken features `features` say: one unit, granted by
/// RESOURCE_ID_SMALL_CHUNK, where they hold RGFX_FEATURE_SMALL_ID_CHUNKS; else four aligned, granted by
/// RESOURCE_ID_CHUNK, which every host knows.
pub fn rgfx_id_chunk_grant(owners: &mut [u64], features: u64, owner: u64) -> RgfxIdGrant {
    let small = features & RGFX_FEATURE_SMALL_ID_CHUNKS != 0;
    let run = if small { 1 } else { (RGFX_RESOURCE_ID_CHUNK / RGFX_RESOURCE_ID_SMALL_CHUNK) as u32 };
    let mut g = RgfxIdGrant {
        type_: if small { RGFX_CMD_RESOURCE_ID_SMALL_CHUNK } else { RGFX_CMD_RESOURCE_ID_CHUNK },
        units: run,
        ..Default::default()
    };
    g.first = rgfx_id_chunk_take(owners, owner, run);
    if g.first < 0 {
        return g;
    }
    g.chunk = g.first as u32 / run;
    g.first_id = 1 + g.first as u64 * RGFX_RESOURCE_ID_SMALL_CHUNK;
    g
}

/// How many of the chunks are held.
pub fn rgfx_id_chunks_held(owners: &[u64]) -> u32 {
    owners.iter().filter(|&&o| o != 0).count() as u32
}

/// `from`'s chunks are `to`'s, or free where `to` is 0: how many.
pub fn rgfx_id_chunks_hand(owners: &mut [u64], from: u64, to: u64) -> u32 {
    let mut n = 0;
    for o in owners.iter_mut() {
        if from != 0 && *o == from {
            *o = to;
            n += 1;
        }
    }
    n
}

// ---- RgfxRegionSpans.hpp ---------------------------------------------------------------------------------------

/// One span of the region: `length` bytes at `offset`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RgfxRegionSpan {
    pub offset: u64,
    pub length: u64,
}

pub const K_RGFX_MAX_REGION_SPANS: usize = kRgfxMaxRegionSpans as usize;

/// The spans of the region the `message` of `type_` names. Writes them to `spans` and answers how many (0 for a
/// message that names none); -1 for a message of one of those types too short to hold its record.
pub fn rgfx_region_spans(type_: u32, message: &[u8], spans: &mut [RgfxRegionSpan; K_RGFX_MAX_REGION_SPANS]) -> i32 {
    let size = message.len();
    let span = |offset: F, length: F| RgfxRegionSpan { offset: get(message, offset), length: get(message, length) };
    match type_ {
        RGFX_CMD_HEAP_OVER_HOST_MEMORY => {
            if size < SIZEOF_RgfxHeapOverHostMemory {
                return -1;
            }
            spans[0] = span(RgfxHeapOverHostMemory_region_offset, RgfxHeapOverHostMemory_size_bytes);
            1
        }
        RGFX_CMD_BUFFER_OVER_HOST_MEMORY => {
            if size < SIZEOF_RgfxBufferOverHostMemory {
                return -1;
            }
            spans[0] = span(RgfxBufferOverHostMemory_region_offset, RgfxBufferOverHostMemory_length);
            1
        }
        RGFX_CMD_BUFFER_OVER_PAGES => {
            if size < SIZEOF_RgfxBufferOverPages {
                return -1;
            }
            spans[0] = span(RgfxBufferOverPages_block_offset, RgfxBufferOverPages_block_size);
            1
        }
        RGFX_CMD_HEAP_OVER_PAGES => {
            if size < SIZEOF_RgfxHeapOverPages {
                return -1;
            }
            spans[0] = span(RgfxHeapOverPages_block_offset, RgfxHeapOverPages_block_size);
            1
        }
        RGFX_CMD_LIBRARY_FROM_REGION => {
            if size < SIZEOF_RgfxLibraryFromRegion {
                return -1;
            }
            spans[0] = span(RgfxLibraryFromRegion_region_offset, RgfxLibraryFromRegion_byte_length);
            spans[1] = RgfxRegionSpan { offset: get(message, RgfxLibraryFromRegion_ack_offset), length: 8 };
            2
        }
        RGFX_CMD_ARGUMENT_LAYOUT => {
            if size < SIZEOF_RgfxArgumentLayoutQuery {
                return -1;
            }
            spans[0] = span(RgfxArgumentLayoutQuery_reply_offset, RgfxArgumentLayoutQuery_reply_length);
            1
        }
        _ => 0,
    }
}

// ---- RgfxSubmitGate.hpp ----------------------------------------------------------------------------------------

/// Whether submitMethod accepts a message of `type_`: an object create or destroy, strictly between QUEUE_CREATE
/// and CONTEXT_CLOSE, but a shared event's or a shared texture's name, import and unname, which are the kext's
/// alone.
pub fn rgfx_submit_admitted(type_: u32) -> bool {
    match type_ {
        RGFX_CMD_SHARED_EVENT_NAME
        | RGFX_CMD_SHARED_EVENT_IMPORT
        | RGFX_CMD_SHARED_EVENT_UNNAME
        | RGFX_CMD_SHARED_TEXTURE_NAME
        | RGFX_CMD_SHARED_TEXTURE_IMPORT
        | RGFX_CMD_SHARED_TEXTURE_UNNAME => false,
        _ => type_ > RGFX_CMD_QUEUE_CREATE && type_ < RGFX_CMD_CONTEXT_CLOSE,
    }
}

/// Whether an accepted `type_`, when its obj_id is one of the client's command queues, must be routed through the
/// queue-destroy path: only OBJECT_DESTROY.
pub fn rgfx_submit_routes_queue_destroy(type_: u32) -> bool {
    type_ == RGFX_CMD_OBJECT_DESTROY
}

/// The size of a message of `type_` kRgfxAccelMethodSubmitBatch takes, 0 for a type it does not take.
pub fn rgfx_submit_batch_size(type_: u32) -> u32 {
    (match type_ {
        RGFX_CMD_OBJECT_DESTROY => SIZEOF_RgfxObjectDestroy,
        RGFX_CMD_BUFFER_AT_OFFSET => SIZEOF_RgfxBufferAtOffset,
        RGFX_CMD_TEXTURE_CREATE => SIZEOF_RgfxTextureCreate,
        RGFX_CMD_TEXTURE_VIEW => SIZEOF_RgfxTextureView,
        RGFX_CMD_MANAGED_TEXTURE_CREATE => SIZEOF_RgfxManagedTextureCreate,
        RGFX_CMD_MANAGED_BUFFER_CREATE => RGFX_MANAGED_BUFFER_ZERO_OFFSET as usize + SIZEOF_RgfxManagedBufferZero,
        RGFX_CMD_BUFFER_DID_MODIFY_RANGE => SIZEOF_RgfxBufferDidModifyRange,
        RGFX_CMD_BUFFER_ESCAPED => SIZEOF_RgfxBufferEscaped,
        _ => 0,
    }) as u32
}

/// Whether an accepted `type_` is a pipeline create: a render, mesh render or compute pipeline's.
pub fn rgfx_submit_is_pipeline_create(type_: u32) -> bool {
    type_ == RGFX_CMD_RENDER_PIPELINE_CREATE
        || type_ == RGFX_CMD_MESH_RENDER_PIPELINE_CREATE
        || type_ == RGFX_CMD_COMPUTE_PIPELINE_CREATE
}

/// Whether a message of an accepted `type_` makes a host object under its obj_id, which an OBJECT_DESTROY of that
/// id drops.
pub fn rgfx_submit_makes(type_: u32) -> bool {
    matches!(
        type_,
        RGFX_CMD_HEAP_CREATE
            | RGFX_CMD_HEAP_OVER_HOST_MEMORY
            | RGFX_CMD_BUFFER_CREATE
            | RGFX_CMD_BUFFER_OVER_HOST_MEMORY
            | RGFX_CMD_BUFFER_AT_OFFSET
            | RGFX_CMD_BUFFER_MANAGED_AT_OFFSET
            | RGFX_CMD_HEAP_OVER_PAGES
            | RGFX_CMD_HEAP_OVER_POOL
            | RGFX_CMD_TEXTURE_CREATE
            | RGFX_CMD_TEXTURE_FROM_BUFFER
            | RGFX_CMD_TEXTURE_FROM_IOSURFACE
            | RGFX_CMD_SAMPLER_CREATE
            | RGFX_CMD_DEPTH_STENCIL_CREATE
            | RGFX_CMD_LIBRARY_CREATE
            | RGFX_CMD_RENDER_PIPELINE_CREATE
            | RGFX_CMD_MESH_RENDER_PIPELINE_CREATE
            | RGFX_CMD_COMPUTE_PIPELINE_CREATE
            | RGFX_CMD_EVENT_CREATE
            | RGFX_CMD_SHARED_EVENT_CREATE
            | RGFX_CMD_FENCE_CREATE
            | RGFX_CMD_LIBRARY_FROM_REGION
            | RGFX_CMD_LIBRARY_LOOKUP
            | RGFX_CMD_MANAGED_TEXTURE_CREATE
            | RGFX_CMD_MANAGED_BUFFER_CREATE
            | RGFX_CMD_TEXTURE_VIEW
            | RGFX_CMD_LINEAR_TEXTURE_FROM_BUFFER
            | RGFX_CMD_BUFFER_OVER_SURFACE_PAGES
            | RGFX_CMD_VIDEO_SESSION_CREATE
            | RGFX_CMD_BUFFER_OVER_PAGES
            | RGFX_CMD_ICB_CREATE
            | RGFX_CMD_RATE_MAP_CREATE
            | RGFX_CMD_FUNCTION_HANDLE_CREATE
            | RGFX_CMD_FUNCTION_TABLE_CREATE
            | RGFX_CMD_DYNAMIC_LIBRARY_CREATE
            | RGFX_CMD_SHARED_TEXTURE_CREATE
    )
}

/// Whether a submitted message of `type_`, `posted` on the control ring, must be followed by an OBJECT_DESTROY of
/// its obj_id: where it makes an object and either its answer's wait ended without it (`unanswered`) or the
/// client's context closed since (`closed_since`).
pub fn rgfx_submit_destroys_behind(type_: u32, posted: bool, unanswered: bool, closed_since: bool) -> bool {
    posted && rgfx_submit_makes(type_) && (unanswered || closed_since)
}

// ---- RgfxQueuePublish.hpp --------------------------------------------------------------------------------------

/// Whether a ring whose consumer_idle reads `idle` is rung after a publish: asleep, or walking for a buffer it
/// answers at the doorbell.
pub fn rgfx_queue_doorbell_wanted(idle: u32, answered: bool) -> bool {
    idle == RGFX_CONSUMER_ASLEEP || (idle == RGFX_CONSUMER_WALKING && answered)
}

/// A submission ring's header as rgfx_queue_publish writes it.
pub trait PublishRing {
    /// A release store of the ring header's producer.
    fn store_producer(&mut self, producer: u64);
    fn full_fence(&mut self);
    /// An acquire load of the ring header's consumer_idle.
    fn consumer_idle(&mut self) -> u32;
}

/// The publish of `producer` on a queue's ring, `ring` its doorbell id: the producer stored, a full fence,
/// consumer_idle read. Where its doorbell is wanted, the word the doorbell register is written.
pub fn rgfx_queue_publish(r: &mut impl PublishRing, ring: u32, producer: u64, flags: u64) -> Option<u32> {
    r.store_producer(producer);
    r.full_fence();
    let idle = r.consumer_idle();
    let answered = flags & kRgfxPublishAnswered != 0;
    if !rgfx_queue_doorbell_wanted(idle, answered) {
        return None;
    }
    Some(if answered && flags & kRgfxPublishAsks != 0 { ring | RGFX_DOORBELL_ASKS } else { ring })
}

// ---- RgfxFeatures.hpp ------------------------------------------------------------------------------------------

/// `FEATURES_LO` bit 11: guest command buffers emit `RGFX_OP_SURFACE_ORDER` (RAW/WAR/WAW GPU timeline waits across
/// queues and processes sharing an IOSurface). Requires nothing of the kext/host beyond zeroed surface blocks.
pub const RGFX_FEATURE_SURFACE_ORDER: u64 = 1 << 11;
/// `FEATURES_LO` bit 13: compositor/display queues carry `RGFX_QUEUE_UNSHARED` in `RGFX_CMD_QUEUE_CREATE` so the
/// host routes them to a high-priority/unshared platform queue.
pub const RGFX_FEATURE_UNSHARED_QUEUES: u64 = 1 << 13;
/// `FEATURES_LO` bit 18: guest command buffers emit `RGFX_OP_COMMIT_ORDER` so multi-queue processes preserve Metal's
/// cross-queue commit order across host queue service threads. Requires nothing of the kext/host.
pub const RGFX_FEATURE_COMMIT_ORDER: u64 = 1 << 18;
/// `RgfxQueueCreateFlags` bit 3 (`RGFX_QUEUE_UNSHARED`), set only by the host for compositor/display queues.
pub const RGFX_QUEUE_UNSHARED: u32 = 1 << 3;

/// The flags of a queue's create its process `wanted` that the feature word `word` allows.
pub fn rgfx_queue_flags_granted(wanted: u32, word: u64) -> u32 {
    let mut allowed = 0;
    if word & RGFX_FEATURE_QUIET_SCHEDULED != 0 {
        allowed |= RGFX_QUEUE_QUIET_SCHEDULED;
    }
    if word & RGFX_FEATURE_CONSUMED_DOORBELL != 0 {
        allowed |= RGFX_QUEUE_CONSUMED_DOORBELL;
    }
    wanted & allowed
}

/// The flags `RGFX_CMD_QUEUE_CREATE` carries (`RgfxFeatures.hpp::rgfxQueueFlagsSent`): `granted` plus
/// `RGFX_QUEUE_UNSHARED` for compositor/display queues when the negotiated feature word holds `UNSHARED_QUEUES`.
pub fn rgfx_queue_flags_sent(granted: u32, unshared_client: bool, word: u64) -> u32 {
    if unshared_client && (word & RGFX_FEATURE_UNSHARED_QUEUES) != 0 {
        granted | RGFX_QUEUE_UNSHARED
    } else {
        granted
    }
}

// ---- RgfxSharedEventPorts.hpp ----------------------------------------------------------------------------------

/// Whether an Export's or an Import's ids lie in the caller's context `ctx`: the shared event's and the listen
/// queue's, neither the context's base, 0 within it.
pub fn rgfx_port_ids_in_context(ctx: u64, event_id: u64, listen_queue: u64) -> bool {
    let within = (1u64 << RGFX_CONTEXT_OBJ_ID_SHIFT) - 1;
    ctx != 0
        && (event_id >> RGFX_CONTEXT_OBJ_ID_SHIFT) == ctx
        && (listen_queue >> RGFX_CONTEXT_OBJ_ID_SHIFT) == ctx
        && (event_id & within) != 0
        && (listen_queue & within) != 0
}

pub fn rgfx_shared_event_name_message(event_id: u64, name: u64, listen_queue: u64) -> Vec<u8> {
    let mut m = message(RGFX_CMD_SHARED_EVENT_NAME, SIZEOF_RgfxSharedEventName);
    set(&mut m, RgfxSharedEventName_obj_id, event_id);
    set(&mut m, RgfxSharedEventName_name, name);
    set(&mut m, RgfxSharedEventName_listen_queue_obj_id, listen_queue);
    m
}

pub fn rgfx_shared_event_import_message(event_id: u64, name: u64, listen_queue: u64) -> Vec<u8> {
    let mut m = message(RGFX_CMD_SHARED_EVENT_IMPORT, SIZEOF_RgfxSharedEventImport);
    set(&mut m, RgfxSharedEventImport_obj_id, event_id);
    set(&mut m, RgfxSharedEventImport_name, name);
    set(&mut m, RgfxSharedEventImport_listen_queue_obj_id, listen_queue);
    m
}

/// Context 0's, which no process is: the unname waits for no process's messages.
pub fn rgfx_shared_event_unname_message(name: u64) -> Vec<u8> {
    let mut m = message(RGFX_CMD_SHARED_EVENT_UNNAME, SIZEOF_RgfxSharedEventUnname);
    set(&mut m, RgfxSharedEventUnname_name, name);
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_read_back() {
        let mut m = message(RGFX_CMD_QUEUE_CREATE, SIZEOF_RgfxQueueCreate);
        set(&mut m, RgfxQueueCreate_obj_id, 0x0100_0000_0001);
        set(&mut m, RgfxQueueCreate_submit_data_size, 0x4000);
        assert_eq!(get32(&m, RgfxMsgHeader_type), RGFX_CMD_QUEUE_CREATE);
        assert_eq!(get(&m, RgfxQueueCreate_obj_id), 0x0100_0000_0001);
        assert_eq!(get(&m, RgfxQueueCreate_submit_data_size), 0x4000);
    }

    #[test]
    fn context_units_and_slots() {
        assert_eq!(rgfx_context_units_for(0), 1);
        assert_eq!(rgfx_context_units_for(RGFX_CONTEXT_VA_UNIT / 2), 1);
        assert_eq!(rgfx_context_units_for(RGFX_CONTEXT_VA_UNIT / 2 + 1), 2);
        assert_eq!(rgfx_context_units_for(u64::MAX), kRgfxContextOldSpanUnits);
        let mut s = K_RGFX_CONTEXT_SLOTS_EMPTY;
        assert_eq!(rgfx_context_slots_take(&mut s, 1, false), Some(0));
        // Round robin: past the last run taken, aligned.
        assert_eq!(rgfx_context_slots_take(&mut s, 2, false), Some(2));
        assert_eq!(rgfx_context_slots_take(&mut s, 3, false), None);
        rgfx_context_slots_give(&mut s, 0, 1);
        assert_eq!(s.free_units, kRgfxContextUnits - 2);
        // The reserve: only WindowServer's take leaves fewer than kRgfxContextReservedUnits.
        let mut s = K_RGFX_CONTEXT_SLOTS_EMPTY;
        s.free_units = kRgfxContextReservedUnits;
        assert_eq!(rgfx_context_slots_take(&mut s, 1, false), None);
        assert!(rgfx_context_slots_take(&mut s, 1, true).is_some());
    }

    #[test]
    fn id_chunks() {
        let mut owners: IdOwners = [0; RGFX_RESOURCE_ID_SMALL_CHUNKS as usize];
        let g = rgfx_id_chunk_grant(&mut owners, 0, 7);
        assert_eq!((g.type_, g.first, g.units, g.chunk, g.first_id), (RGFX_CMD_RESOURCE_ID_CHUNK, 0, 4, 0, 1));
        let g = rgfx_id_chunk_grant(&mut owners, RGFX_FEATURE_SMALL_ID_CHUNKS, 8);
        assert_eq!((g.type_, g.first, g.chunk, g.first_id), (RGFX_CMD_RESOURCE_ID_SMALL_CHUNK, 4, 4, 65));
        assert_eq!(rgfx_id_chunks_held(&owners), 5);
        assert_eq!(rgfx_id_chunks_hand(&mut owners, 7, 0), 4);
        assert_eq!(rgfx_id_chunks_held(&owners), 1);
    }

    #[test]
    fn submit_gate() {
        assert!(!rgfx_submit_admitted(RGFX_CMD_QUEUE_CREATE));
        assert!(rgfx_submit_admitted(RGFX_CMD_OBJECT_DESTROY));
        assert!(!rgfx_submit_admitted(RGFX_CMD_SHARED_EVENT_NAME));
        assert!(!rgfx_submit_admitted(RGFX_CMD_CONTEXT_CLOSE));
        assert_eq!(rgfx_submit_batch_size(RGFX_CMD_OBJECT_DESTROY), 24);
        assert_eq!(rgfx_submit_batch_size(RGFX_CMD_TEXTURE_FROM_IOSURFACE), 0);
        assert!(rgfx_submit_destroys_behind(RGFX_CMD_TEXTURE_CREATE, true, false, true));
        assert!(!rgfx_submit_destroys_behind(RGFX_CMD_OBJECT_DESTROY, true, true, true));
    }

    #[test]
    fn region_spans() {
        let mut m = message(RGFX_CMD_LIBRARY_FROM_REGION, SIZEOF_RgfxLibraryFromRegion);
        set(&mut m, RgfxLibraryFromRegion_region_offset, 0x8000);
        set(&mut m, RgfxLibraryFromRegion_byte_length, 100);
        set(&mut m, RgfxLibraryFromRegion_ack_offset, 0x9000);
        let mut spans = [RgfxRegionSpan::default(); K_RGFX_MAX_REGION_SPANS];
        assert_eq!(rgfx_region_spans(RGFX_CMD_LIBRARY_FROM_REGION, &m, &mut spans), 2);
        assert_eq!(
            spans,
            [RgfxRegionSpan { offset: 0x8000, length: 100 }, RgfxRegionSpan { offset: 0x9000, length: 8 }]
        );
        assert_eq!(rgfx_region_spans(RGFX_CMD_LIBRARY_FROM_REGION, &m[..20], &mut spans), -1);
        assert_eq!(rgfx_region_spans(RGFX_CMD_OBJECT_DESTROY, &m, &mut spans), 0);
    }

    struct R(u32, u64);
    impl PublishRing for R {
        fn store_producer(&mut self, p: u64) {
            self.1 = p;
        }
        fn full_fence(&mut self) {}
        fn consumer_idle(&mut self) -> u32 {
            self.0
        }
    }

    #[test]
    fn queue_publish() {
        let mut r = R(RGFX_CONSUMER_ASLEEP, 0);
        assert_eq!(rgfx_queue_publish(&mut r, 0x40, 9, 0), Some(0x40));
        assert_eq!(r.1, 9);
        let mut r = R(RGFX_CONSUMER_WALKING, 0);
        assert_eq!(rgfx_queue_publish(&mut r, 0x40, 9, 0), None);
        assert_eq!(rgfx_queue_publish(&mut r, 0x40, 9, kRgfxPublishFlags), Some(0x40 | RGFX_DOORBELL_ASKS));
    }

    #[test]
    fn port_ids() {
        let c = 3u64 << RGFX_CONTEXT_OBJ_ID_SHIFT;
        assert!(rgfx_port_ids_in_context(3, c | 1, c | 2));
        assert!(!rgfx_port_ids_in_context(3, c, c | 2));
        assert!(!rgfx_port_ids_in_context(0, 1, 2));
    }

    #[test]
    fn queue_flags_sent_sets_unshared_only_for_compositor_when_negotiated() {
        assert_eq!(rgfx_queue_flags_granted(RGFX_QUEUE_UNSHARED, RGFX_FEATURE_UNSHARED_QUEUES), 0);
        assert_eq!(rgfx_queue_flags_sent(0, true, 0), 0);
        assert_eq!(rgfx_queue_flags_sent(0, false, RGFX_FEATURE_UNSHARED_QUEUES), 0);
        assert_eq!(rgfx_queue_flags_sent(0, true, RGFX_FEATURE_UNSHARED_QUEUES), RGFX_QUEUE_UNSHARED);
        assert_eq!(
            rgfx_queue_flags_sent(RGFX_QUEUE_QUIET_SCHEDULED, true, RGFX_FEATURE_UNSHARED_QUEUES),
            RGFX_QUEUE_QUIET_SCHEDULED | RGFX_QUEUE_UNSHARED
        );
    }
}
