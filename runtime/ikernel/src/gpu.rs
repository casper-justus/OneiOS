// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/gpu.cpp, kernel/gpu.h, kernel/gpu_link.h (`gpulink`), kernel/display_link.h (`display_link`). G6.
//!
//! The GPU: an accelerator service Metal finds (IOAcceleratorES) and the user clients of
//! reims-vgpu's guest Metal bundle on it (/System/Library/Extensions/reims-graphics.bundle,
//! class RgfxMetalDevice), with ikernel in the place of that project's guest kext.
//!
//! Apple's IOGPU base's two calls are answered here. The bundle's own client is one of two:
//!  - with a host (--gpu SOCKET), the process's client at the GPU's host process, which holds
//!    reims-vgpu's device and does the kext's part (`gpulink`): its calls go there as
//!    they are, and the blocks of the device's region it is given are mapped here, in its window;
//!  - with none (--gpu-record FILE), the open of a device recorded on a host (the registers a
//!    driver's start reads and the device info, as the host library gave them there): the
//!    features, device info, context and completion wait, and nothing the device would carry out.

use core::ffi::{c_char, c_int, c_void, CStr};
use core::mem::size_of;
use core::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::collections::BTreeMap;

use crate::global::{cbuf, copy_cstr, Global};
use crate::lock::{Hold, Lock};
use crate::log::{log_on, Log};
use crate::sys::errno;
use crate::{iosurface, shm, vm};

/// kernel/gpu_link.h: the link between ikernel and the GPU's host process (--gpu SOCKET): a guest process's calls
/// on reims-vgpu's accelerator client, carried as they are to the process that holds the device and does the
/// accelerator kext's part for it (the control ring, the region's blocks, the queues' wakes).
///
/// A SOCK_SEQPACKET unix socket, one request and one reply a packet, little-endian. A guest process holds as many
/// connections as it has calls in flight: its first opens its client (kOpen), the others join it (kAttach). The
/// client lives until one of its connections ends, which is the process's close of it, or its death.
pub mod gpulink {
    pub const kMagic: u32 = 0x4b4c4749; // "IGLK"
    pub const kScalars: u32 = 16;
    pub const kStructMax: u32 = 64 * 1024;

    /// enum Op.
    pub type Op = u32;
    /// The device, before any client: the reply's bytes are a device record (kernel/gpu.cpp).
    pub const kHello: Op = 1;
    /// A new client. The reply carries its number and key, and the region's file as SCM_RIGHTS.
    pub const kOpen: Op = 2;
    /// This connection is `client`'s too, where `key` is its key.
    pub const kAttach: Op = 3;
    /// A call of the client's: `selector`, the scalars in, the struct in after the request.
    pub const kMethod: Op = 4;
    // Shared events across processes, as reims-vgpu's kext carries them: a port of the kext's
    // (its 'RGSE' user client) that a process opens for an event of its own, which names the
    // event device-wide (Export) and of which any process that holds the port makes an event of
    // its own (Import). The port is ikernel's; its name is the host's.
    /// A new port: out[0] its name, which no other port has. Of no client.
    pub const kEventPort: Op = 5;
    /// The port's Export, a call of the client's: in[0] the port's name, then the context, the
    /// event's id and the listen queue's, as the kext's selector 10 takes them; out[0] the
    /// device's status.
    pub const kEventExport: Op = 6;
    /// The port's Import, a call of the client's: in as Export's (the kext's selector 11);
    /// out[0] the device's status, out[1] the event's value.
    pub const kEventImport: Op = 7;
    /// No process holds the port in[0] names. Of no client.
    pub const kEventUnname: Op = 8;
    // The display's part in a swap, which a phone's framebuffer driver does with the events its
    // swap names: it waits for one to reach a value before it shows the swap's surface, and
    // sets one once the surface is off the glass. Of no client; the host holds the events.
    /// Returns once the event of port in[0] is at least in[1], or after in[2] milliseconds
    /// (kIOReturnTimeout): out[0] its value.
    pub const kEventWait: Op = 9;
    /// Sets the event of port in[0] to in[1].
    pub const kEventSignal: Op = 10;
    /// Shows the surface in[0] names (an IOSurface's id, as the textures made of it name it) on
    /// the display, from the GPU's own picture of it, with no copy (kernel/display_link.h).
    /// kIOReturnUnsupported where nothing takes the host's pictures now: the caller shows the
    /// surface's pages itself. out[0] is 1 where the picture is in the display's own buffer as
    /// the call returns (the host's window drew it, a copy on the GPU, ordered before any work
    /// on the surface that comes after): the display reads the surface no more, so it may be
    /// drawn into again at once, while this picture is still on the screen. in[1], where nonzero,
    /// is when the compositor gave the swap (its SwapEnd, CLOCK_MONOTONIC nanoseconds) and in[2]
    /// the panel's refresh period in nanoseconds: the host times its part of the frame, the swap
    /// to the window's picture of it, against the refresh (gpu/host/frame_hint.hpp).
    pub const kPresent: Op = 11;
    // Surfaces in place: the GPU works on an IOSurface's own pages (reims-vgpu's surface blocks,
    // cached), which then are bytes of one file of the host's, the surface RAM, that ikernel
    // allocates every surface from. A surface block's call (kMethod, the kext's selector 0x109 in
    // its six-input form) then carries two inputs more: in[6] the offset of the surface's pixels
    // in the surface RAM and in[7] their length, both whole 16 KiB pages.
    /// The surface RAM: out[0] its size in bytes, the file as SCM_RIGHTS. kIOReturnUnsupported
    /// where the device uses no surface in place. Of no client.
    pub const kSurfaceRam: Op = 12;
    /// A CPU's lock of the surface in[0] (an IOSurface's id), in[1] nonzero for one that only
    /// reads: returns once the surface's pages hold what the GPU drew, and has the GPU read them
    /// again after a lock that writes. Of no client; at once for a surface with no block.
    pub const kSurfaceLock: Op = 13;
    /// The surface in[0] is gone from every process: returns once no block names its pages, so
    /// they may be another surface's. kIOReturnTimeout where one still does. Of no client.
    pub const kSurfaceGone: Op = 14;

    #[repr(C)]
    #[derive(Clone, Copy, Default, Debug)]
    pub struct Request {
        pub magic: u32,
        pub op: u32,
        pub client: u64,
        pub key: u64,
        pub selector: u32,
        pub scalars_in: u32,
        pub scalars_out: u32,    // how many the caller asks for
        pub struct_in_size: u32, // the bytes after this
        pub struct_out_max: u64,
        pub in_: [u64; kScalars as usize],
    }
    const _: () = assert!(core::mem::size_of::<Request>() == 176);

    #[repr(C)]
    #[derive(Clone, Copy, Default, Debug)]
    pub struct Reply {
        pub result: i32, // an IOReturn
        pub scalars_out: u32,
        pub struct_out_size: u32, // the bytes after this
        pub reserved: u32,
        pub client: u64,
        pub key: u64,
        // A block of the region the client now holds, to map at its window's base + the offset;
        // a size of 0 is none.
        pub map_offset: u64,
        pub map_size: u64,
        pub out: [u64; kScalars as usize],
    }
    const _: () = assert!(core::mem::size_of::<Reply>() == 176);
}

/// kernel/display_link.h: the display link: the panel's pictures as the buffers the GPU drew them into, handed to
/// the program that shows them with no copy. The GPU's host process draws each presented frame into
/// an AHardwareBuffer (a Vulkan swapchain image) and sends the buffer's handle; the Android app
/// gives it to SurfaceFlinger as its panel layer's buffer and says when it is off the screen, so
/// the swapchain takes it back.
///
/// A SOCK_SEQPACKET unix socket the app listens on, in the abstract namespace (IDROID_DISPLAY_LINK_NAME):
/// one message a packet, 32-bit little-endian words. An app and a host of different users (a
/// host run from adb's shell) cannot connect to each other; then a relay of the app's user
/// carries the packets and their file descriptors between them (tools/display-relay.c).
///
/// Host to app:
///   a buffer:  'IDBF', id low, id high, width, height. The next packet is the buffer's handle,
///              as AHardwareBuffer_sendHandleToUnixSocket writes it. Sent once a buffer, before
///              its first frame.
///   a frame:   'IDFR', id low, id high, sequence, flags. Bit 0 says the packet carries an
///              acquire fence. Bit 1 says this host accepts release fences and retains frames
///              until they are released even if the app's layer goes away.
/// App to host:
///   released:  'IDRL', sequence, flags. Bit 0 says exactly one release fence is attached.
///              With flags 0 the frame is already safe to reuse. A mismatched packet never
///              releases the frame.
///   showing:   'IDSH', 1 or 0, supports release fences (1 or 0). Sent at connection and at
///              each surface change. The next word is the protocol version. Version 1 apps
///              mark attached release fences and acknowledge only after release. A host that
///              requires version 1 uses the copied panel link with older apps.
pub mod display_link {
    pub const IDROID_DISPLAY_LINK_NAME: &core::ffi::CStr = c"idroid-display";

    pub const kDisplayBuffer: u32 = 0x46424449; // 'IDBF'
    pub const kDisplayFrame: u32 = 0x52464449; // 'IDFR'
    pub const kDisplayReleased: u32 = 0x4c524449; // 'IDRL'
    pub const kDisplayShowing: u32 = 0x48534449; // 'IDSH'

    pub const kDisplayAcquireFence: u32 = 1 << 0;
    pub const kDisplayReleaseFences: u32 = 1 << 1;
    pub const kDisplayReleaseFence: u32 = 1 << 0;

    pub const kDisplayVersion: u32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy, Default, Debug)]
    pub struct DisplayPacket {
        pub magic: u32,
        // as the message's kind says, in its order
        pub a: u32,
        pub b: u32,
        pub c: u32,
        pub d: u32,
    }
    const _: () = assert!(core::mem::size_of::<DisplayPacket>() == 20);
}

use crate::g_exe_path;

/// The class of the accelerator's registry entry Metal matches.
pub const kServiceClass: &CStr = c"IOAcceleratorES";
/// The connect type of the bundle's own client on it ('RGFX'): the one whose calls are many.
pub const kBundleClient: u32 = 0x52474658;

// ---- shared events across processes (with a host) ------------------------------------------------
//
// reims-vgpu's kext hands a process's shared event to another through a port: a connection of
// type 'RGSE' on the accelerator, which the process that opened it makes name its event
// (selector 10) and of which any process that holds it makes an event of its own (selector
// 11). Here the port is a kernel object every process reads the same, its datum
// kEventPortTag | the name the host gave it (gpulink).
pub const kEventClient: u32 = 0x52475345;
pub const kEventPortTag: u64 = 1u64 << 63;

const kIOReturnBadArgument: i32 = 0xE00002C2u32 as i32;
const kIOReturnUnsupported: i32 = 0xE00002C7u32 as i32;
const kIOReturnNoMemory: i32 = 0xE00002BDu32 as i32;
const kIOReturnNoResources: i32 = 0xE00002BEu32 as i32;
const kIOReturnNotOpen: i32 = 0xE00002CDu32 as i32;
const kIOReturnExclusiveAccess: i32 = 0xE00002C5u32 as i32;
const kIOReturnNotReady: i32 = 0xE00002D8u32 as i32;
const kIOReturnAborted: i32 = 0xE00002EBu32 as i32;

// ---- the two interfaces, as their clients speak them ---------------------------------------------
//
// Apple's IOGPU device client (IOGPUDeviceCreateWithOptions in IOGPU.framework, iOS 27.2.1):
// opened with type 1 | options << 16; selector 2 is the device's info (0x218 bytes out),
// selector 0 its configuration (0x40 bytes out), each with no input and at its exact size,
// or there is no device; selector 4 (0x20 bytes out) may fail.
const kIOGPUDeviceClient: u32 = 1;
const kIOGPUSelConfig: u32 = 0;
const kIOGPUSelDeviceInfo: u32 = 2;
const kIOGPUConfigSize: u32 = 0x40;
const kIOGPUDeviceInfoSize: u32 = 0x218;
const kIOGPUConfigSharedMemory: usize = 0x20; // u64: the shared memory's size

// reims-vgpu's own client (its guest/kext/src/RgfxUserClientABI.hpp, selector map 1, and the
// wire's version 3 in crates/reims-vgpu-graphics/include/reims_graphics_wire.h).
const kRgfxClient: u32 = 0x52474658; // 'RGFX'
const kRgfxSelectorMap: u32 = 1;
const kRgfxSelFeatures: u32 = 3;
const kRgfxSelOpenContext: u32 = 0x100;
const kRgfxSelFree: u32 = 0x102;
const kRgfxSelWaitCompletions: u32 = 0x107;
const kRgfxSelSurfaceBlock: u32 = 0x109;
const kRgfxSelDeviceInfo: u32 = 0x10b;
const kRgfxWireVersion: u32 = 3;
const kRgfxAllocationsOffset: u64 = 4u64 << 20;
const kRgfxContextObjIdShift: u32 = 40;
const kRgfxContextVaBase: u64 = 1u64 << 46;
const kRgfxContextVaSpan: u64 = 1u64 << 41;
// The feature bits the host acts on as it offers them; from bit 3 a bit holds only where
// the guest's driver took it, and this one takes none.
const kRgfxFeaturesUnasked: u64 = 7;
// Contexts whose bundle takes no span from the kext hold kRgfxContextVaSpan each of the
// guest's GPU addresses, [1 << 46, 1 << 47): 32 of them.
const kContexts: u32 = 32;

// ---- the recorded device -------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Record {
    magic: u32, // "IGDV"
    wire_version: u32,
    region_size: u64,
    features: u64, // as the host offers them
    taken: u64,    // as it read back from a driver that took none
    features_ext: u32,
    device_info_size: u32,
    video_caps_size: u32,
    reserved: u32,
}
const _: () = assert!(size_of::<Record>() == 48);
const kRecordMagic: u32 = 0x56444749;

/// The C++'s plain globals: `g!(X)` is `&mut X`, used as the C++ uses X (set before the first fork, or under the
/// lock the C++ holds for it).
macro_rules! g {
    ($x:ident) => {{
        #[allow(unused_unsafe)]
        // SAFETY: as the C++ global: written before the first fork or under its lock.
        let r = unsafe { &mut *$x.get() };
        r
    }};
}

/// A C++ `std::mutex` global that a fork's child constructs again (`new (&m) std::mutex()`).
struct Mutex(Global<Lock>);

impl Mutex {
    const fn new() -> Self {
        Self(Global::new(Lock::new()))
    }
    fn hold(&self) -> Hold<'_> {
        // SAFETY: the lock is only replaced by renew, in a fork's child with one thread.
        Hold::new(unsafe { &*self.0.get() })
    }
    /// In a fork's child: a lock a thread of the parent's held is not held here.
    fn renew(&self) {
        // SAFETY: the child has one thread, which holds no lock.
        unsafe { self.0.get().write(Lock::new()) };
    }
}

// Set before the first fork, and so the same in every process.
static g_present: Global<bool> = Global::new(false);
// The programs that find no accelerator (--gpu-not), set before the first fork.
const kMaxKept: usize = 16;
static g_kept: Global<[[u8; 64]; kMaxKept]> = Global::new([[0; 64]; kMaxKept]);
static g_nkept: Global<usize> = Global::new(0);
static g_record: Global<Record> = Global::new(Record {
    magic: 0,
    wire_version: 0,
    region_size: 0,
    features: 0,
    taken: 0,
    features_ext: 0,
    device_info_size: 0,
    video_caps_size: 0,
    reserved: 0,
});
static g_info: Global<Vec<u8>> = Global::new(Vec::new()); // the device info, then the video caps

// IOSurface's own alignment of the bytes per row it works out, and the most a host may ask
// for: a page (reims-vgpu's guest/kext/src/RgfxSurfaceRows.hpp).
const kSurfaceRowsLeast: u32 = 64;
const kSurfaceRowsMost: u32 = 4096;
// RgfxDeviceInfo (reims_graphics_wire.h, device info version 3): its `version` word at 0, and its
// `linear_row_alignment` word at 0x454, which the host writes where it offers the surfaces'
// pages to every guest, else 0.
const kDeviceInfoVersion: u32 = 3;
const kDeviceInfoRowAlignmentAt: usize = 0x454;
// From the device info, at adopt (before the first fork).
static g_surface_rows: AtomicU32 = AtomicU32::new(kSurfaceRowsLeast);

// The alignment the device info asks IOSurface for, as the guest kext reads it.
fn row_alignment_of(info: &[u8], info_size: u32) -> u32 {
    if (info_size as usize) < kDeviceInfoRowAlignmentAt + size_of::<u32>() || info.len() < info_size as usize {
        return kSurfaceRowsLeast;
    }
    let version = u32::from_ne_bytes(info[0..4].try_into().unwrap());
    let host = u32::from_ne_bytes(info[kDeviceInfoRowAlignmentAt..kDeviceInfoRowAlignmentAt + 4].try_into().unwrap());
    let power = host != 0 && (host & (host - 1)) == 0;
    if version != kDeviceInfoVersion || !power || host <= kSurfaceRowsLeast || host > kSurfaceRowsMost {
        return kSurfaceRowsLeast;
    }
    host
}

// ---- contexts ------------------------------------------------------------------------------------

// Who holds each context, by host pid (0: free), in the arena: a number and a range of
// GPU addresses are one process's among all of them.
#[repr(C)]
struct Table {
    lock: shm::Lock,
    holder: [i32; kContexts as usize],
}
static g_table: Global<*mut Table> = Global::new(core::ptr::null_mut());

// This process's context: slot + 1 is its number.
// Lock ordering (strict DAG): g_mem_lock -> g_conn_lock.
// g_mem_lock guards guest VA window / block mappings (mmap/vm::allocate/vm::release) and open/close
// lifecycle. g_conn_lock guards only the host socket connection pool so fast submit / doorbell /
// completion-wait calls never stall behind mmap TLB shootdowns or vm::allocate.
static g_mem_lock: Mutex = Mutex::new();
static g_conn_lock: Mutex = Mutex::new();
static g_slot: Global<i32> = Global::new(-1);
static g_window: Global<u64> = Global::new(0);
// Bumped at the context's close, which lets its waiters go.
static g_closes: AtomicU32 = AtomicU32::new(0);

fn getpid() -> i32 {
    // SAFETY: getpid has no precondition.
    unsafe { libc::getpid() }
}

fn close_fd(fd: c_int) {
    // SAFETY: closes a descriptor this module owns.
    unsafe { libc::close(fd) };
}

fn give_back() {
    if *g!(g_slot) < 0 {
        return;
    }
    // SAFETY: g_table is set (an arena object) before a context can be taken.
    let table = unsafe { &mut **g!(g_table) };
    let _hold = shm::Hold::new(&table.lock);
    let slot = *g!(g_slot) as usize;
    if table.holder[slot] == getpid() {
        table.holder[slot] = 0;
    }
    *g!(g_slot) = -1;
}

/// Takes the device of a record's bytes. `from` names where they came from, for the log.
fn adopt(from: &CStr, bytes: &[u8]) -> bool {
    let mut r = Record::default();
    let mut ok = bytes.len() >= size_of::<Record>();
    if ok {
        // SAFETY: bytes holds at least a Record; Record is plain data.
        r = unsafe { bytes.as_ptr().cast::<Record>().read_unaligned() };
        ok = r.magic == kRecordMagic
            && r.device_info_size != 0
            && r.device_info_size <= (1u32 << 20)
            && r.video_caps_size <= (1u32 << 20)
            && bytes.len() == size_of::<Record>() + r.device_info_size as usize + r.video_caps_size as usize;
    }
    if !ok {
        logf!("ikernel: %s: not a device record", from.as_ptr());
        return false;
    }
    if r.wire_version != kRgfxWireVersion {
        logf!(
            "ikernel: %s: the device speaks wire version %u, this kernel %u",
            from.as_ptr(),
            r.wire_version,
            kRgfxWireVersion
        );
        return false;
    }
    if r.region_size < kRgfxAllocationsOffset
        || (r.region_size & (r.region_size.wrapping_sub(1))) != 0
        || r.region_size > (4u64 << 30)
    {
        logf!("ikernel: %s: a region of %llu bytes", from.as_ptr(), r.region_size as libc::c_ulonglong);
        return false;
    }
    *g!(g_record) = r;
    *g!(g_info) = bytes[size_of::<Record>()..].to_vec();
    *g!(g_present) = true;
    let rows = row_alignment_of(g!(g_info), r.device_info_size);
    g_surface_rows.store(rows, Ordering::Relaxed);
    if rows > kSurfaceRowsLeast {
        logf!(
            "ikernel: IOSurface aligns the bytes per row and plane offsets it works out to %u, as the GPU's host takes linear images in place",
            rows
        );
    }
    true
}

// ---- the host (--gpu SOCKET) ---------------------------------------------------------------------
//
// With a host, this process's client lives there (gpulink): its calls go as they
// are, each on a connection of its own while it is in flight, and what is done here is the
// client's window, the range of this process where the blocks it is given lie, each mapped
// out of the region's file at its region offset.

const kSunPath: usize = 108; // sizeof(sockaddr_un{}.sun_path)

// The host's socket, "" for none. Set before the first fork.
static g_host: Global<[u8; kSunPath]> = Global::new([0; kSunPath]);

fn host_empty() -> bool {
    // SAFETY: only use_host writes the path, before the first fork.
    unsafe { (*g_host.get())[0] == 0 }
}

fn host_cstr() -> &'static CStr {
    // SAFETY: the path is fixed before the first fork and shared by concurrent callers.
    cbuf(unsafe { &*g_host.get() })
}

// Connections of no client's, for the calls any thread makes (a surface's lock): one a call in
// flight, kept for the next. A fork's child has none of its parent's.
static g_plain_lock: Mutex = Mutex::new();
static g_plain: Global<Vec<c_int>> = Global::new(Vec::new());
static g_plain_pid: Global<i32> = Global::new(0);

// The surface RAM's file here: -1 before the first ask, -2 where the host explicitly answered
// kIOReturnUnsupported, >= 0 once opened. Atomic fast path avoids locking g_ram_lock per surface.
static g_ram_lock: Mutex = Mutex::new();
static g_ram_fd: AtomicI32 = AtomicI32::new(-1);
static g_ram_size: AtomicU64 = AtomicU64::new(0);

// This process's client at the host (g_conn_lock).
static g_client: Global<u64> = Global::new(0);
static g_key: Global<u64> = Global::new(0);
static g_region_fd: Global<c_int> = Global::new(-1);
static g_idle: Global<Vec<c_int>> = Global::new(Vec::new()); // its connections
static g_busy: Global<Vec<c_int>> = Global::new(Vec::new());
// Dedicated warm connection for kRgfxSelWaitCompletions (0x107): keeps completion delivery off
// g_idle/g_busy churn and avoids dialing a fresh socket under submit bursts.
static g_wait_fd: Global<c_int> = Global::new(-1);
static g_wait_in_use: Global<bool> = Global::new(false);
static g_generation: Global<u32> = Global::new(0); // bumped at the client's end: a connection of before is stale
                                                   // Window mappings (g_mem_lock): region offset -> bytes, mapped in the window.
static g_blocks: Global<BTreeMap<u64, u64>> = Global::new(BTreeMap::new());
// Number of open 'RGFX' user-client connections in this process; mutated under g_mem_lock,
// checked lock-free on the hot method/event entry paths.
static g_opens: AtomicI32 = AtomicI32::new(0);

// All guest processes use the same listener. After it disappears, even releasing a single
// client's resources can otherwise cause hundreds of socket/connect/close calls during return.
static g_retry_at_ms: AtomicPtr<AtomicU64> = AtomicPtr::new(core::ptr::null_mut());
const kRefusedRetryMs: u64 = 100;

/// None means another caller already saw the refusal. Only a new socket goes through here.
/// Healthy callers dial in parallel without reading the clock. The retry reservation expires
/// even if its process dies, and a late reply cannot clear a newer reservation.
fn dial_if_ready(
    retry_at: &AtomicU64,
    now_ms: impl Fn() -> u64,
    connect: impl FnOnce() -> Result<c_int, c_int>,
) -> Option<Result<c_int, c_int>> {
    let mut deadline = retry_at.load(Ordering::Relaxed);
    if deadline != 0 {
        let now = now_ms();
        if now < deadline {
            return None;
        }
        let next = now + kRefusedRetryMs;
        retry_at.compare_exchange(deadline, next, Ordering::Relaxed, Ordering::Relaxed).ok()?;
        deadline = next;
    }
    let result = connect();
    if result == Err(libc::ECONNREFUSED) {
        if deadline == 0 {
            // Calls already in flight when the listener vanished may fail together.
            retry_at.compare_exchange(0, now_ms() + kRefusedRetryMs, Ordering::Relaxed, Ordering::Relaxed).ok()?;
        }
    } else if deadline != 0 {
        let _ = retry_at.compare_exchange(deadline, 0, Ordering::Relaxed, Ordering::Relaxed);
    }
    Some(result)
}

// Report a refused listener whichever caller discovers it. As before, only client
// opens and attaches report process-local errors (e.g. a full descriptor table).
fn dial(report_local_error: bool) -> c_int {
    // SAFETY: use_host installs this zeroed arena word before forking. It lives for the session.
    let Some(retry_at) = (unsafe { g_retry_at_ms.load(Ordering::Acquire).as_ref() }) else { return -1 };
    let now_ms = || {
        let t = monotonic();
        t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000
    };
    match dial_if_ready(retry_at, now_ms, || dial_socket(host_cstr())) {
        Some(Ok(fd)) => fd,
        Some(Err(error)) if report_local_error || error == libc::ECONNREFUSED => {
            logf!("ikernel: the GPU's host at %s is gone (errno %d)", host_cstr().as_ptr(), error);
            -1
        }
        Some(Err(_)) | None => -1,
    }
}

fn dial_socket(path: &CStr) -> Result<c_int, c_int> {
    // SAFETY: plain socket calls on a local sockaddr_un.
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(errno());
        }
        let mut addr: libc::sockaddr_un = core::mem::zeroed();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let host = path.to_bytes();
        let len = host.len();
        for (i, &b) in host.iter().enumerate() {
            addr.sun_path[i] = b as c_char;
        }
        if host[0] == b'@' {
            addr.sun_path[0] = 0; // the abstract namespace
        }
        let path_off = core::mem::offset_of!(libc::sockaddr_un, sun_path);
        if libc::connect(fd, (&addr as *const libc::sockaddr_un).cast(), (path_off + len) as libc::socklen_t) != 0 {
            let error = errno();
            libc::close(fd);
            return Err(error);
        }
        Ok(fd)
    }
}

const SMALL_REPLY_MAX: usize = 4096;

#[repr(C, align(8))]
struct SmallBuf([u8; size_of::<gpulink::Reply>() + SMALL_REPLY_MAX]);

fn reply_recv_cap(op: gpulink::Op, struct_out_max: u64) -> usize {
    let rp_size = size_of::<gpulink::Reply>();
    if op == gpulink::kHello {
        rp_size + gpulink::kStructMax as usize
    } else {
        rp_size + (struct_out_max.min(gpulink::kStructMax as u64) as usize)
    }
}

/// One request and its reply. The reply's bytes past its header land in `bytes`, a file it
/// carries in *passed.
fn exchange(
    fd: c_int,
    rq: &gpulink::Request,
    struct_in: *const c_void,
    rp: &mut gpulink::Reply,
    bytes: &mut Vec<u8>,
    passed: Option<&mut c_int>,
) -> bool {
    let rq_size = size_of::<gpulink::Request>();
    let rp_size = size_of::<gpulink::Reply>();
    // SAFETY: sendmsg/recvmsg on buffers of the stated sizes; the cmsg walk stays in `control`.
    unsafe {
        let mut out = [
            libc::iovec { iov_base: (rq as *const gpulink::Request).cast_mut().cast(), iov_len: rq_size },
            libc::iovec { iov_base: struct_in.cast_mut(), iov_len: rq.struct_in_size as usize },
        ];
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = out.as_mut_ptr();
        msg.msg_iovlen = if rq.struct_in_size != 0 { 2 } else { 1 };
        let mut n;
        loop {
            n = libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL);
            if !(n < 0 && errno() == libc::EINTR) {
                break;
            }
        }
        if n != (rq_size + rq.struct_in_size as usize) as isize {
            return false;
        }
        let need_cap = reply_recv_cap(rq.op, rq.struct_out_max);
        let mut small_buf = core::mem::MaybeUninit::<SmallBuf>::uninit();
        let mut large_buf: Vec<u8> = Vec::new();
        let (recv_buf, recv_cap) = if need_cap <= size_of::<SmallBuf>() {
            (small_buf.as_mut_ptr().cast::<u8>(), size_of::<SmallBuf>())
        } else {
            large_buf.resize(need_cap, 0);
            (large_buf.as_mut_ptr(), large_buf.len())
        };
        let mut in_ = libc::iovec { iov_base: recv_buf.cast(), iov_len: recv_cap };
        let mut control = [0u64; 4];
        let mut reply: libc::msghdr = core::mem::zeroed();
        reply.msg_iov = &mut in_;
        reply.msg_iovlen = 1;
        reply.msg_control = control.as_mut_ptr().cast();
        reply.msg_controllen = libc::CMSG_SPACE(size_of::<c_int>() as u32) as _;
        loop {
            n = libc::recvmsg(fd, &mut reply, libc::MSG_CMSG_CLOEXEC);
            if !(n < 0 && errno() == libc::EINTR) {
                break;
            }
        }
        let mut got: c_int = -1;
        let mut cm = libc::CMSG_FIRSTHDR(&reply);
        while !cm.is_null() {
            if (*cm).cmsg_level == libc::SOL_SOCKET && (*cm).cmsg_type == libc::SCM_RIGHTS {
                got = libc::CMSG_DATA(cm).cast::<c_int>().read_unaligned();
            }
            cm = libc::CMSG_NXTHDR(&reply, cm);
        }
        let mut ok = n >= rp_size as isize && (reply.msg_flags & libc::MSG_TRUNC) == 0;
        if ok {
            *rp = recv_buf.cast::<gpulink::Reply>().read_unaligned();
            ok = rp_size + rp.struct_out_size as usize == n as usize && rp.scalars_out <= gpulink::kScalars;
        }
        if ok {
            if rp.struct_out_size != 0 {
                bytes.clear();
                bytes.extend_from_slice(core::slice::from_raw_parts(recv_buf.add(rp_size), n as usize - rp_size));
            } else {
                bytes.clear();
            }
        }
        match passed {
            Some(p) if ok => *p = got,
            _ => {
                if got >= 0 {
                    libc::close(got);
                }
            }
        }
        ok
    }
}

/// Whether `[offset, offset + size)` is already mapped identically in the guest GPU window.
fn block_is_mapped(blocks: &BTreeMap<u64, u64>, offset: u64, size: u64) -> bool {
    size != 0 && blocks.get(&offset) == Some(&size)
}

/// Removes any tracked entries whose half-open range `[k, k + v)` overlaps `[offset, offset + size)`.
/// Used before inserting a new mapping or after `PROT_NONE` unmap so stale surface-block entries
/// (released via selector 8 without unmapping) can never mask an unmapped or resized range.
fn blocks_prune_overlapping(blocks: &mut BTreeMap<u64, u64>, offset: u64, size: u64) {
    let end = offset.saturating_add(size);
    let mut drop_keys = [0u64; 16];
    loop {
        let mut n = 0usize;
        for (&k, &v) in blocks.range(..end).rev() {
            if k.saturating_add(v) <= offset {
                break;
            }
            if n < drop_keys.len() {
                drop_keys[n] = k;
                n += 1;
            } else {
                break;
            }
        }
        if n == 0 {
            break;
        }
        for &k in &drop_keys[..n] {
            blocks.remove(&k);
        }
    }
}

/// Records `[offset, offset + size)` as mapped in `blocks`, pruning any stale overlapping entries.
fn blocks_record_mapped(blocks: &mut BTreeMap<u64, u64>, offset: u64, size: u64) {
    blocks_prune_overlapping(blocks, offset, size);
    blocks.insert(offset, size);
}

/// Removes the block at `offset` before unmapping it to `PROT_NONE`, also pruning any stale entries
/// that fall inside `[offset, offset + size)`.
fn blocks_take_unmap(blocks: &mut BTreeMap<u64, u64>, offset: u64) -> Option<u64> {
    let size = blocks.remove(&offset)?;
    blocks_prune_overlapping(blocks, offset, size);
    Some(size)
}

/// A connection of this process's client for one call, the client opened at the first.
/// `prefer_wait` requests the dedicated completion-wait connection when idle.
fn take_connection(prefer_wait: bool, generation: &mut u32) -> c_int {
    let (client, key, gen) = {
        let _hold = g_conn_lock.hold();
        *generation = *g!(g_generation);
        if prefer_wait && *g!(g_wait_fd) >= 0 && !*g!(g_wait_in_use) {
            *g!(g_wait_in_use) = true;
            return *g!(g_wait_fd);
        }
        if let Some(fd) = g!(g_idle).pop() {
            if prefer_wait && *g!(g_wait_fd) < 0 {
                *g!(g_wait_fd) = fd;
                *g!(g_wait_in_use) = true;
                return fd;
            }
            g!(g_busy).push(fd);
            return fd;
        }
        if *g!(g_client) == 0 {
            // Initial client open: keep g_conn_lock held so only one thread performs kOpen and
            // records g_client/g_key/g_region_fd.
            let fd = dial(true);
            if fd < 0 {
                return -1;
            }
            let rq = gpulink::Request { magic: gpulink::kMagic, op: gpulink::kOpen, ..Default::default() };
            let mut rp = gpulink::Reply::default();
            let mut bytes = Vec::new();
            let mut region: c_int = -1;
            if !exchange(fd, &rq, core::ptr::null(), &mut rp, &mut bytes, Some(&mut region))
                || rp.result != 0
                || region < 0
            {
                if region >= 0 {
                    close_fd(region);
                }
                close_fd(fd);
                return -1;
            }
            *g!(g_client) = rp.client;
            *g!(g_key) = rp.key;
            *g!(g_region_fd) = region;
            if prefer_wait && *g!(g_wait_fd) < 0 {
                *g!(g_wait_fd) = fd;
                *g!(g_wait_in_use) = true;
            } else {
                g!(g_busy).push(fd);
            }
            return fd;
        }
        (*g!(g_client), *g!(g_key), *generation)
    };

    // Additional concurrent connection for an already-open client: perform dial() + kAttach
    // outside g_conn_lock so parallel Metal submit/completion threads never stall behind socket I/O.
    let fd = dial(true);
    if fd < 0 {
        return -1;
    }
    let rq = gpulink::Request { magic: gpulink::kMagic, op: gpulink::kAttach, client, key, ..Default::default() };
    let mut rp = gpulink::Reply::default();
    let mut bytes = Vec::new();
    let mut region: c_int = -1;
    if !exchange(fd, &rq, core::ptr::null(), &mut rp, &mut bytes, Some(&mut region)) || rp.result != 0 {
        if region >= 0 {
            close_fd(region);
        }
        close_fd(fd);
        return -1;
    }
    if region >= 0 {
        close_fd(region);
    }
    let _hold = g_conn_lock.hold();
    if *g!(g_generation) != gen || *g!(g_client) != client {
        close_fd(fd);
        return -1;
    }
    *generation = gen;
    if prefer_wait && *g!(g_wait_fd) < 0 {
        *g!(g_wait_fd) = fd;
        *g!(g_wait_in_use) = true;
    } else {
        g!(g_busy).push(fd);
    }
    fd
}

fn give_connection(fd: c_int, prefer_wait: bool, generation: u32, good: bool) {
    let _hold = g_conn_lock.hold();
    if fd == *g!(g_wait_fd) {
        *g!(g_wait_in_use) = false;
        if !good || generation != *g!(g_generation) {
            *g!(g_wait_fd) = -1;
            close_fd(fd);
        }
        return;
    }
    let busy = g!(g_busy);
    if let Some(i) = busy.iter().position(|&b| b == fd) {
        busy.swap_remove(i);
    }
    // One of a client that has ended since, or that failed, is not used again. A failed one
    // ends the client at the host, as any of its connections' ends does.
    if good && generation == *g!(g_generation) {
        if prefer_wait && *g!(g_wait_fd) < 0 {
            *g!(g_wait_fd) = fd;
            *g!(g_wait_in_use) = false;
        } else {
            g!(g_idle).push(fd);
        }
    } else {
        close_fd(fd);
    }
}

/// The client's end here (g_mem_lock held by caller): its connections closed, which is its close
/// at the host, the calls in flight on them let go. The window's range is the caller's to drop.
fn end_client() {
    {
        let _conn = g_conn_lock.hold();
        for &fd in g!(g_idle).iter() {
            close_fd(fd);
        }
        g!(g_idle).clear();
        // A call in flight holds its connection, and closes it as it returns.
        for &fd in g!(g_busy).iter() {
            // SAFETY: shutdown of a descriptor this module owns.
            unsafe { libc::shutdown(fd, libc::SHUT_RDWR) };
        }
        if *g!(g_wait_fd) >= 0 {
            let wfd = *g!(g_wait_fd);
            if *g!(g_wait_in_use) {
                // SAFETY: shutdown of the in-flight completion-wait descriptor; the waiter closes it on return.
                unsafe { libc::shutdown(wfd, libc::SHUT_RDWR) };
            } else {
                close_fd(wfd);
            }
            *g!(g_wait_fd) = -1;
            *g!(g_wait_in_use) = false;
        }
        if *g!(g_region_fd) >= 0 {
            close_fd(*g!(g_region_fd));
        }
        *g!(g_region_fd) = -1;
        *g!(g_client) = 0;
        *g!(g_key) = 0;
        *g!(g_generation) = g!(g_generation).wrapping_add(1);
    }
    g!(g_blocks).clear();
}

// The shared events' ports no process holds any more, which the host has yet to hear of
// (in the arena: the process that let go of the last right may be one that is ending).
#[repr(C)]
struct GonePorts {
    lock: shm::Lock,
    count: u32,
    names: [u64; 512],
}
static g_gone: Global<*mut GonePorts> = Global::new(core::ptr::null_mut());

/// A request of no client's, on `fd`: the reply's result, kIOReturnNotReady where the host is
/// gone.
fn plain_call(fd: c_int, op: gpulink::Op, in_: &[u64], out0: Option<&mut u64>) -> i32 {
    let mut rq = gpulink::Request { magic: gpulink::kMagic, op, ..Default::default() };
    for &v in in_ {
        rq.in_[rq.scalars_in as usize] = v;
        rq.scalars_in += 1;
    }
    let mut rp = gpulink::Reply::default();
    let mut bytes = Vec::new();
    if !exchange(fd, &rq, core::ptr::null(), &mut rp, &mut bytes, None) {
        return kIOReturnNotReady;
    }
    if let Some(o) = out0 {
        *o = rp.out[0];
    }
    rp.result
}

const kGoneDrainNormal: usize = 8;
const kGoneDrainBurst: usize = 32;

/// Bounds how many dead shared-event ports one caller drains per call so a hot compositor frame
/// never stalls behind up to 512 sequential `kEventUnname` RPCs after an app exits.
fn gone_drain_budget(queued: usize, cap: usize) -> usize {
    if queued == 0 || cap == 0 {
        return 0;
    }
    let limit = if queued * 4 >= cap * 3 { kGoneDrainBurst } else { kGoneDrainNormal };
    queued.min(limit)
}

/// Tells the host of a bounded batch of ports that went since the last call.
fn tell_gone_ports() {
    let gone_ptr = *g!(g_gone);
    // SAFETY: g_gone is an arena object set before the first fork; count is read racily as the C++ does.
    if gone_ptr.is_null() || unsafe { core::ptr::read_volatile(&(*gone_ptr).count) } == 0 {
        return;
    }
    let mut batch = [0u64; kGoneDrainBurst];
    let mut n_batch = 0usize;
    {
        // SAFETY: as above; the arrays are touched under the shared lock.
        let gone = unsafe { &mut *gone_ptr };
        let _hold = shm::Hold::new(&gone.lock);
        let cur = (gone.count as usize).min(gone.names.len());
        let take = gone_drain_budget(cur, gone.names.len());
        if take > 0 {
            let start = cur - take;
            batch[..take].copy_from_slice(&gone.names[start..cur]);
            gone.count = start as u32;
            n_batch = take;
        }
    }
    if n_batch == 0 {
        return;
    }
    let fd = take_plain_fd();
    if fd < 0 {
        // Re-queue unsent names so they are not leaked when the socket transiently fails.
        let gone = unsafe { &mut *gone_ptr };
        let _hold = shm::Hold::new(&gone.lock);
        for &name in &batch[..n_batch] {
            if (gone.count as usize) < gone.names.len() {
                gone.names[gone.count as usize] = name;
                gone.count += 1;
            }
        }
        return;
    }
    let mut good = true;
    let mut sent = 0usize;
    while sent < n_batch {
        if plain_call(fd, gpulink::kEventUnname, &[batch[sent]], None) == kIOReturnNotReady {
            good = false;
            break;
        }
        sent += 1;
    }
    give_plain_fd(fd, good);
    if sent < n_batch {
        // SAFETY: g_gone is a live arena object; re-queue unsent entries under its shared lock.
        let gone = unsafe { &mut *gone_ptr };
        let _hold = shm::Hold::new(&gone.lock);
        for &name in &batch[sent..n_batch] {
            if (gone.count as usize) < gone.names.len() {
                gone.names[gone.count as usize] = name;
                gone.count += 1;
            }
        }
    }
}

fn host_method(
    selector: u32,
    in_: &[u64],
    struct_in: &[u8],
    struct_out_max: u64,
    out: &mut [u64],
    struct_out: &mut Vec<u8>,
    op: gpulink::Op,
) -> i32 {
    if in_.len() > gpulink::kScalars as usize
        || out.len() > gpulink::kScalars as usize
        || struct_in.len() > gpulink::kStructMax as usize
    {
        return kIOReturnBadArgument;
    }
    if selector == kRgfxSelSurfaceBlock && in_.len() == 6 && op == gpulink::kMethod {
        // A surface's block in place (base, length, size, 1, IOSurfaceID, cacheable): the host
        // hears where the surface's pixels lie in the surface RAM. One that lies in none is copied.
        let mut at = 0u64;
        let mut length = 0u64;
        if !iosurface::pages_for_gpu(in_[4] as u32, in_[0], in_[1], &mut at, &mut length) {
            return kIOReturnUnsupported;
        }
        let more = [in_[0], in_[1], in_[2], in_[3], in_[4], in_[5], at, length];
        return host_method(selector, &more, struct_in, struct_out_max, out, struct_out, op);
    }
    if selector == kRgfxSelFree && in_.len() == 1 {
        // The block leaves the process before the host learns of its release. Held under g_mem_lock
        // only so fast submit/completion calls on g_conn_lock never stall behind mmap TLB shootdowns.
        let _hold = g_mem_lock.hold();
        if let Some(size) = blocks_take_unmap(g!(g_blocks), in_[0]) {
            if *g!(g_window) != 0 {
                // SAFETY: the block lies in this process's window, which it reserves.
                unsafe {
                    libc::mmap(
                        (*g!(g_window) + in_[0]) as *mut c_void,
                        size as usize,
                        libc::PROT_NONE,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
                        -1,
                        0,
                    )
                };
            }
        }
    }
    let prefer_wait = op == gpulink::kMethod && selector == kRgfxSelWaitCompletions;
    let mut generation = 0u32;
    let fd = take_connection(prefer_wait, &mut generation);
    if fd < 0 {
        return kIOReturnNotReady;
    }
    let mut rq = gpulink::Request { magic: gpulink::kMagic, op, ..Default::default() };
    rq.selector = selector;
    rq.scalars_in = in_.len() as u32;
    rq.scalars_out = out.len() as u32;
    rq.struct_in_size = struct_in.len() as u32;
    rq.struct_out_max = struct_out_max;
    rq.in_[..in_.len()].copy_from_slice(in_);
    let mut rp = gpulink::Reply::default();
    let answered = exchange(fd, &rq, struct_in.as_ptr().cast(), &mut rp, struct_out, None);
    give_connection(fd, prefer_wait, generation, answered);
    if !answered {
        // The client ended under the call (its close here, or the host's end).
        struct_out.clear();
        return if selector == kRgfxSelWaitCompletions { kIOReturnNotOpen } else { kIOReturnAborted };
    }
    let n = out.len();
    out.copy_from_slice(&rp.out[..n]);
    if struct_out.len() as u64 > struct_out_max {
        struct_out.truncate(struct_out_max as usize);
    }
    if rp.result != 0 {
        return rp.result;
    }
    if selector != kRgfxSelOpenContext && rp.map_size == 0 {
        return 0;
    }
    let _mem = g_mem_lock.hold();
    let (cur_gen, region_fd) = {
        let _conn = g_conn_lock.hold();
        (*g!(g_generation), *g!(g_region_fd))
    };
    if generation != cur_gen {
        return kIOReturnNotOpen;
    }
    let region_size = g!(g_record).region_size;
    if selector == kRgfxSelOpenContext {
        // The window: the region's size of this process's addresses, nothing of it mapped yet.
        if *g!(g_window) == 0 {
            *g!(g_window) = vm::allocate(region_size, vm::kAllocHint, vm::kPage);
        }
        if *g!(g_window) == 0 {
            return kIOReturnNoMemory;
        }
        if out.len() > 4 {
            out[3] = *g!(g_window);
            out[4] = region_size;
        }
    }
    if rp.map_size != 0 {
        let window = *g!(g_window);
        if window == 0 || rp.map_offset > region_size || rp.map_size > region_size - rp.map_offset || region_fd < 0 {
            logf!(
                "ikernel: no mapping of the GPU region's block at %#llx (%llu bytes, errno %d)",
                rp.map_offset as libc::c_ulonglong,
                rp.map_size as libc::c_ulonglong,
                errno()
            );
            return kIOReturnNoMemory;
        }
        // Skip redundant MAP_FIXED mmap (and its Linux mmap_lock + TLB shootdown) when the exact
        // same region block is already mapped in this client's window (common for reused IOSurface blocks).
        if !block_is_mapped(g!(g_blocks), rp.map_offset, rp.map_size) {
            // SAFETY: maps the region's block over this process's own window (checked to lie in it first).
            let mapped = unsafe {
                libc::mmap(
                    (window + rp.map_offset) as *mut c_void,
                    rp.map_size as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_FIXED,
                    region_fd,
                    rp.map_offset as libc::off_t,
                )
            } != libc::MAP_FAILED;
            if !mapped {
                logf!(
                    "ikernel: no mapping of the GPU region's block at %#llx (%llu bytes, errno %d)",
                    rp.map_offset as libc::c_ulonglong,
                    rp.map_size as libc::c_ulonglong,
                    errno()
                );
                return kIOReturnNoMemory;
            }
            blocks_record_mapped(g!(g_blocks), rp.map_offset, rp.map_size);
        }
    }
    0
}

/// --gpu-record FILE (a host path): the device the accelerator answers for. False, with
/// the reason logged, where the file is not a record this kernel reads.
pub fn use_record(host_path: &CStr) -> bool {
    // SAFETY: open/read/close on a buffer of the stated size.
    let bytes = unsafe {
        let fd = libc::open(host_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            logf!("ikernel: --gpu-record %s: errno %d", host_path.as_ptr(), errno());
            return false;
        }
        let mut bytes = vec![0u8; (2usize << 20) + size_of::<Record>() + 1];
        let n = libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len());
        libc::close(fd);
        bytes.truncate(if n > 0 { n as usize } else { 0 });
        bytes
    };
    if !adopt(host_path, &bytes) {
        return false;
    }
    *g!(g_table) = shm::make::<Table>(1);
    true
}

/// --gpu SOCKET: the GPU's host process, at a unix socket's path ("@name": the abstract
/// namespace). False, with the reason logged, where no host answers there with a device.
pub fn use_host(socket_path: &CStr) -> bool {
    let path = socket_path.to_bytes();
    if path.is_empty() || path.len() >= kSunPath {
        logf!("ikernel: --gpu %s: not a socket's name", socket_path.as_ptr());
        g!(g_host)[0] = 0;
        return false;
    }
    let fd = match dial_socket(socket_path) {
        Ok(fd) => fd,
        Err(error) => {
            logf!("ikernel: --gpu %s: no host there (errno %d)", socket_path.as_ptr(), error);
            g!(g_host)[0] = 0;
            return false;
        }
    };
    let rq = gpulink::Request { magic: gpulink::kMagic, op: gpulink::kHello, ..Default::default() };
    let mut rp = gpulink::Reply::default();
    let mut bytes = Vec::new();
    let ok =
        exchange(fd, &rq, core::ptr::null(), &mut rp, &mut bytes, None) && rp.result == 0 && adopt(socket_path, &bytes);
    close_fd(fd);
    if ok {
        copy_cstr(&mut g!(g_host)[..], path);
        g_retry_at_ms.store(shm::make::<AtomicU64>(1), Ordering::Release);
        *g!(g_gone) = shm::make::<GonePorts>(1);
    } else {
        logf!("ikernel: --gpu %s: the host gave no device", socket_path.as_ptr());
        g!(g_host)[0] = 0;
    }
    ok
}

/// Whether there is a device: the registry has the accelerator only then.
pub fn present() -> bool {
    *g!(g_present)
}

/// The bytes IOSurface aligns the bytes per row and the plane offsets it works out to, so that the
/// host's GPU can lie a linear image over a surface's pages in place (kernel/iosurface.cpp). It is
/// the device info's linear_row_alignment, read as reims-vgpu's guest kext reads it: a power of two
/// past 64 and at most a page, else IOSurface's own 64. It is 64 without a device. Set before the
/// first fork, and so the same in every process.
pub fn surface_row_alignment() -> u32 {
    g_surface_rows.load(Ordering::Relaxed)
}

/// CoreVideo's own buffer pools use this domain, independently of the
/// IOSurfaceRoot limits. Seed only a missing domain, before cfprefsd starts.
/// Adapted from tiann/iDroid 237c649e (#1559), kernel/gpu.cpp.
pub fn seed_corevideo_alignment(root: &CStr) {
    let rows = surface_row_alignment();
    match install_corevideo_default(root, rows) {
        Ok(true) => logf!("ikernel: CoreVideo default row alignment %u bytes", rows),
        Ok(false) => {}
        Err(e) => logf!("ikernel: could not seed CoreVideo alignment (errno %d)", e.raw_os_error().unwrap_or(0)),
    }
}

fn install_corevideo_default(root: &CStr, rows: u32) -> std::io::Result<bool> {
    use std::fs::{File, Permissions};
    use std::io::{self, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::PermissionsExt;

    if rows <= kSurfaceRowsLeast
        || rows > kSurfaceRowsMost
        || !rows.is_power_of_two()
        || !root.to_bytes().starts_with(b"/")
        || root == c"/"
    {
        return Ok(false);
    }

    // path::root() is canonical. Stay beneath it even if the writable guest
    // tree contains a symlink. fwprep creates these directories in advance.
    let mut dir: Option<File> = None;
    for name in [root, c"private", c"var", c"preferences"] {
        let parent = dir.as_ref().map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
        // SAFETY: parent stays open and name is a NUL-terminated directory component.
        let fd = unsafe { libc::openat(parent, name.as_ptr(), libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned an owned descriptor.
        dir = Some(unsafe { File::from_raw_fd(fd) });
    }
    let dir = dir.unwrap();
    let d = dir.as_raw_fd();
    let target = c"com.apple.corevideo.plist";
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: d is live, target is a C string and st has room for one stat.
    if unsafe { libc::fstatat(d, target.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) } == 0 {
        return Ok(false);
    }
    let err = io::Error::last_os_error();
    if err.kind() != io::ErrorKind::NotFound {
        return Err(err);
    }
    let tmp = std::ffi::CString::new(format!(".oneios-corevideo-{}.tmp", std::process::id()))?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: d stays open. O_EXCL prevents truncating or following an existing entry.
    let fd = unsafe { libc::openat(d, tmp.as_ptr(), flags, 0o600u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a newly created, owned file.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let result = (|| {
        writeln!(
            file,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>corevideo_minimum_alignment</key><integer>{rows}</integer>
</dict></plist>"#
        )?;
        file.set_permissions(Permissions::from_mode(0o644))?;
        file.sync_all()?;
        // SAFETY: both names are relative to our open directory. RENAME_NOREPLACE
        // also preserves an existing preference created between stat and rename.
        let rc = unsafe { libc::syscall(libc::SYS_renameat2, d, tmp.as_ptr(), d, target.as_ptr(), 1u32) };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::AlreadyExists {
            Ok(false)
        } else {
            Err(err)
        }
    })();
    if !matches!(result, Ok(true)) {
        // SAFETY: remove only our newly created temporary entry.
        unsafe { libc::unlinkat(d, tmp.as_ptr(), 0) };
    }
    result
}

#[cfg(test)]
pub(crate) fn set_surface_row_alignment_for_test(rows: u32) {
    g_surface_rows.store(rows, Ordering::Relaxed);
}

/// --gpu-not NAME: a program (its file's name) that finds no accelerator, so Metal gives it no
/// device, as in a boot without a GPU. For one whose use of it the host's driver cannot take.
pub fn keep_from(program: &CStr) {
    let n = g!(g_nkept);
    if *n < kMaxKept {
        copy_cstr(&mut g!(g_kept)[*n], program.to_bytes());
        *n += 1;
    }
}

/// Whether the program of that name is one of them.
pub fn kept_from(program: &CStr) -> bool {
    let kept = g!(g_kept);
    (0..*g!(g_nkept)).any(|i| cbuf(&kept[i]) == program)
}

/// Whether this process's program is one of those.
pub fn kept_from_here() -> bool {
    let path = cbuf(&g!(g_exe_path)[..]);
    let bytes = path.to_bytes_with_nul();
    match bytes.iter().rposition(|&b| b == b'/') {
        // SAFETY: the bytes after the last '/' end with the path's NUL.
        Some(i) => kept_from(unsafe { CStr::from_bytes_with_nul_unchecked(&bytes[i + 1..]) }),
        None => kept_from(path),
    }
}

/// IOServiceOpen on the accelerator with this connect type. Returns an IOReturn.
pub fn open(type_: u32) -> i32 {
    if !*g!(g_present) {
        return kIOReturnUnsupported;
    }
    if type_ == kRgfxClient {
        let _hold = g_mem_lock.hold();
        g_opens.fetch_add(1, Ordering::AcqRel);
        return 0;
    }
    if (type_ & 0xffff) == kIOGPUDeviceClient || (type_ & 0xffff) == 5 {
        return 0;
    }
    kIOReturnUnsupported
}

/// IOServiceClose of such a connection.
pub fn close(type_: u32) {
    if type_ != kRgfxClient {
        return;
    }
    let _hold = g_mem_lock.hold();
    let cur = g_opens.load(Ordering::Acquire);
    let left = if cur > 0 {
        let next = cur - 1;
        g_opens.store(next, Ordering::Release);
        next
    } else {
        0
    };
    let region_size = g!(g_record).region_size;
    if !host_empty() {
        // The process's connections share its one client at the host, which the last ends.
        if left > 0 {
            return;
        }
        end_client();
        if *g!(g_window) != 0 {
            vm::release(*g!(g_window), region_size);
        }
        *g!(g_window) = 0;
        return;
    }
    if *g!(g_slot) < 0 {
        return;
    }
    give_back();
    if *g!(g_window) != 0 {
        vm::release(*g!(g_window), region_size);
    }
    *g!(g_window) = 0;
    g_closes.fetch_add(1, Ordering::SeqCst);
    shm::wake_all(&g_closes);
}

/// Forgets this process's context (exec: the address space is gone).
pub fn reset() {
    let _hold = g_mem_lock.hold();
    g_opens.store(0, Ordering::Release);
    *g!(g_window) = 0; // vm::reset dropped it
    if !host_empty() {
        end_client();
        return;
    }
    give_back();
}

/// In a fork's child: the parent's client and context are not its own.
pub fn reset_after_fork() {
    // The parent's client is the parent's: its connections are only closed here, which ends
    // nothing while the parent holds them, and its window's range is free again.
    g_mem_lock.renew();
    g_conn_lock.renew();
    g_plain_lock.renew();
    g_ram_lock.renew();
    note_lock.renew();
    if host_empty() {
        *g!(g_slot) = -1; // the parent's, by its pid in the table
    } else {
        for &fd in g!(g_idle).iter() {
            close_fd(fd);
        }
        for &fd in g!(g_busy).iter() {
            close_fd(fd);
        }
        g!(g_idle).clear();
        g!(g_busy).clear();
        if *g!(g_wait_fd) >= 0 {
            close_fd(*g!(g_wait_fd));
        }
        *g!(g_wait_fd) = -1;
        *g!(g_wait_in_use) = false;
        if *g!(g_region_fd) >= 0 {
            close_fd(*g!(g_region_fd));
        }
        *g!(g_region_fd) = -1;
        *g!(g_client) = 0;
        *g!(g_key) = 0;
        g!(g_blocks).clear();
        for &fd in g!(g_plain).iter() {
            close_fd(fd);
        }
        g!(g_plain).clear();
        *g!(g_plain_pid) = 0;
        if *g!(g_display_fd) >= 0 {
            close_fd(*g!(g_display_fd));
        }
        *g!(g_display_fd) = -1;
        *g!(g_display_pid) = 0;
    }
    if *g!(g_window) != 0 {
        vm::release(*g!(g_window), g!(g_record).region_size);
    }
    *g!(g_window) = 0;
    g_opens.store(0, Ordering::Release);
}

// --log frames: the per-second note of the bundle's calls to the host.
struct CallNote {
    since_us: u64,
    calls: u64,
    calls_us: u64,
    submits: u64,
    submits_us: u64,
    longest_us: u64,
}
static note_lock: Mutex = Mutex::new();
static note: Global<CallNote> =
    Global::new(CallNote { since_us: 0, calls: 0, calls_us: 0, submits: 0, submits_us: 0, longest_us: 0 });

fn monotonic() -> libc::timespec {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime writes t.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t
}

/// A user-client method on a connection of `type`. struct_out_max is the size the caller
/// gave for its struct output. Returns an IOReturn; out keeps the count asked for,
/// struct_out is resized to the bytes produced.
pub fn method(
    type_: u32,
    selector: u32,
    in_: &[u64],
    struct_in: &[u8],
    struct_out_max: u64,
    out: &mut [u64],
    struct_out: &mut Vec<u8>,
) -> i32 {
    struct_out.clear();
    if !*g!(g_present) {
        return kIOReturnUnsupported;
    }

    if type_ != kRgfxClient {
        // The IOGPU base's device client.
        if !in_.is_empty() || !out.is_empty() || !struct_in.is_empty() {
            return kIOReturnUnsupported;
        }
        if selector == kIOGPUSelDeviceInfo && struct_out_max == kIOGPUDeviceInfoSize as u64 {
            // All zero: its u32 at 0x14 counts a table the base reads, and this device has none.
            struct_out.resize(kIOGPUDeviceInfoSize as usize, 0);
            return 0;
        }
        if selector == kIOGPUSelConfig && struct_out_max == kIOGPUConfigSize as u64 {
            // No memory of the GPU's own (0x10); the shared memory is the region's.
            struct_out.resize(kIOGPUConfigSize as usize, 0);
            struct_out[kIOGPUConfigSharedMemory..kIOGPUConfigSharedMemory + 8]
                .copy_from_slice(&g!(g_record).region_size.to_ne_bytes());
            return 0;
        }
        return kIOReturnUnsupported;
    }

    if !host_empty() {
        if g_opens.load(Ordering::Acquire) == 0 {
            return kIOReturnNotOpen;
        }
        if !log_on(Log::kFrames) {
            return host_method(selector, in_, struct_in, struct_out_max, out, struct_out, gpulink::kMethod);
        }
        // --log frames: once a second while this process calls, how many calls of the bundle's
        // went to the host and how long they took from here (the wait for completions apart: it
        // is a thread's sleep), with the object creates and destroys (selector 0x105) named.
        let t0 = monotonic();
        let r = host_method(selector, in_, struct_in, struct_out_max, out, struct_out, gpulink::kMethod);
        let t1 = monotonic();
        let us = ((t1.tv_sec - t0.tv_sec) as i64 * 1000000 + (t1.tv_nsec - t0.tv_nsec) as i64 / 1000) as u64;
        let _hold = note_lock.hold();
        let n = g!(note);
        let now_us = t1.tv_sec as u64 * 1000000 + t1.tv_nsec as u64 / 1000;
        if selector != 0x107 {
            if n.since_us == 0 {
                n.since_us = now_us;
            }
            n.calls += 1;
            n.calls_us += us;
            if selector == 0x105 {
                n.submits += 1;
                n.submits_us += us;
            }
            if us > n.longest_us {
                n.longest_us = us;
            }
            if now_us - n.since_us >= 1000000 {
                logf!(
                    "gpu calls: %llu in %llu ms took %.1f ms (longest %.1f); of them %llu creates and destroys, %.1f ms",
                    n.calls as libc::c_ulonglong,
                    ((now_us - n.since_us) / 1000) as libc::c_ulonglong,
                    n.calls_us as f64 / 1e3,
                    n.longest_us as f64 / 1e3,
                    n.submits as libc::c_ulonglong,
                    n.submits_us as f64 / 1e3
                );
                n.since_us = now_us;
                n.calls = 0;
                n.calls_us = 0;
                n.submits = 0;
                n.submits_us = 0;
                n.longest_us = 0;
            }
        }
        return r;
    }

    let record = *g!(g_record);
    match selector {
        kRgfxSelFeatures => {
            // The device's feature word, the kext's own (none of its optional calls are here),
            // and the selector map these numbers are of.
            if !in_.is_empty() || out.len() != 3 {
                return kIOReturnBadArgument;
            }
            out[0] = (record.features & kRgfxFeaturesUnasked) | (record.taken & !kRgfxFeaturesUnasked);
            out[1] = 0;
            out[2] = kRgfxSelectorMap as u64;
            0
        }
        kRgfxSelDeviceInfo => {
            // The device info alone, or with the video caps after it, at its exact size.
            if !in_.is_empty() || !struct_in.is_empty() {
                return kIOReturnBadArgument;
            }
            let info = g!(g_info);
            if struct_out_max != record.device_info_size as u64 && struct_out_max != info.len() as u64 {
                return kIOReturnBadArgument;
            }
            struct_out.extend_from_slice(&info[..struct_out_max as usize]);
            0
        }
        kRgfxSelOpenContext => {
            // The context's number, its object-id and GPU-address bases, and its window: the
            // range of this process where its parts of the region lie, nothing of it mapped yet.
            // Five outputs: a client that asks for the span or a doorbell page reads a kext
            // feature this one does not offer.
            if !in_.is_empty() || out.len() != 5 {
                return kIOReturnBadArgument;
            }
            let _hold = g_mem_lock.hold();
            if *g!(g_slot) >= 0 {
                return kIOReturnExclusiveAccess;
            }
            let mut slot: i32 = -1;
            {
                // SAFETY: g_table is the arena's, made by use_record before the first fork.
                let table = unsafe { &mut **g!(g_table) };
                let _table = shm::Hold::new(&table.lock);
                let mut i = 0;
                while i < kContexts && slot < 0 {
                    let pid = table.holder[i as usize];
                    // A holder that is gone (killed, or ended without a close) left its slot.
                    // SAFETY: kill with signal 0 only checks the pid.
                    if pid == 0 || (unsafe { libc::kill(pid, 0) } != 0 && errno() == libc::ESRCH) {
                        slot = i as i32;
                    }
                    i += 1;
                }
                if slot >= 0 {
                    table.holder[slot as usize] = getpid();
                }
            }
            if slot < 0 {
                return kIOReturnNoResources;
            }
            *g!(g_slot) = slot;
            *g!(g_window) = vm::allocate(record.region_size, vm::kAllocHint, vm::kPage);
            if *g!(g_window) == 0 {
                give_back();
                return kIOReturnNoMemory;
            }
            let number = slot as u64 + 1;
            out[0] = number;
            out[1] = number << kRgfxContextObjIdShift;
            out[2] = kRgfxContextVaBase + slot as u64 * kRgfxContextVaSpan;
            out[3] = *g!(g_window);
            out[4] = record.region_size;
            0
        }
        kRgfxSelWaitCompletions => {
            // Returns when the count of completions is no longer the one given. With no host
            // nothing completes, so only the context's close ends the wait.
            if in_.is_empty() || out.len() != 1 {
                return kIOReturnBadArgument;
            }
            let closes;
            {
                let _hold = g_mem_lock.hold();
                if *g!(g_slot) < 0 {
                    return kIOReturnNotOpen;
                }
                closes = g_closes.load(Ordering::SeqCst);
            }
            while g_closes.load(Ordering::SeqCst) == closes {
                shm::wait(&g_closes, closes, -1, None);
            }
            kIOReturnNotOpen
        }
        _ => kIOReturnUnsupported,
    }
}

// ---- shared events' ports ------------------------------------------------------------------------

/// A new port's name, 0 where the device makes none.
pub fn event_port_open() -> u64 {
    if host_empty() {
        return 0;
    }
    let fd = take_plain_fd();
    if fd < 0 {
        return 0;
    }
    let mut name = 0u64;
    let r = plain_call(fd, gpulink::kEventPort, &[], Some(&mut name));
    if r != 0 {
        name = 0;
    }
    give_plain_fd(fd, r != kIOReturnNotReady);
    tell_gone_ports();
    name
}

/// A call on the port `name`. Returns an IOReturn; out keeps the count asked for.
pub fn event_method(name: u64, selector: u32, in_: &[u64], out: &mut [u64]) -> i32 {
    // reims-vgpu's kRgfxSharedEventMethodExport and kRgfxSharedEventMethodImport: the context,
    // the event's id and its listen queue's in; the device's status out, and the value for an
    // import.
    const kExport: u32 = 10;
    const kImport: u32 = 11;
    if host_empty() {
        return kIOReturnUnsupported;
    }
    let exporting = selector == kExport;
    if (!exporting && selector != kImport) || in_.len() != 3 || out.len() != (if exporting { 1 } else { 2 }) {
        return kIOReturnUnsupported;
    }
    if g_opens.load(Ordering::Acquire) == 0 {
        return kIOReturnBadArgument;
    }
    let mut none = Vec::new();
    let r = host_method(
        0,
        &[name, in_[0], in_[1], in_[2]],
        &[],
        0,
        out,
        &mut none,
        if exporting { gpulink::kEventExport } else { gpulink::kEventImport },
    );
    // Drain a small bounded batch after the caller's export/import completes so dead ports from
    // exiting apps never add latency before the compositor's own fence setup.
    tell_gone_ports();
    r
}

/// The port's last send right is gone. Called with the IPC tables locked: the host hears of
/// it at this or another process's next call.
pub fn event_port_gone(name: u64) {
    let gone = *g!(g_gone);
    if gone.is_null() {
        return;
    }
    // SAFETY: an arena object made before the first fork; touched under its shared lock.
    let gone = unsafe { &mut *gone };
    let _hold = shm::Hold::new(&gone.lock);
    if (gone.count as usize) < gone.names.len() {
        gone.names[gone.count as usize] = name;
        gone.count += 1;
    }
}

// The display's connection to the host: the thread that shows swaps is its only user.
static g_display_fd: Global<c_int> = Global::new(-1);
static g_display_pid: Global<i32> = Global::new(0);

fn display_call(op: gpulink::Op, in_: &[u64], out0: Option<&mut u64>) -> i32 {
    if host_empty() {
        return kIOReturnUnsupported;
    }
    if *g!(g_display_pid) != getpid() {
        // a fork's child: the parent's connection is not its own
        if *g!(g_display_fd) >= 0 {
            close_fd(*g!(g_display_fd));
        }
        *g!(g_display_fd) = -1;
        *g!(g_display_pid) = getpid();
    }
    if *g!(g_display_fd) < 0 {
        *g!(g_display_fd) = dial(false);
    }
    if *g!(g_display_fd) < 0 {
        return kIOReturnNotReady;
    }
    let r = plain_call(*g!(g_display_fd), op, in_, out0);
    if r == kIOReturnNotReady {
        // no answer, or the port names no event
        close_fd(*g!(g_display_fd));
        *g!(g_display_fd) = -1;
    }
    r
}

/// The display's part in a swap (kernel/iokit.cpp), on the thread that shows swaps. Waits
/// until the event of port `name` is at least `value`: false where it is not after
/// `timeout_ms`.
pub fn event_wait(name: u64, value: u64, timeout_ms: u32) -> bool {
    display_call(gpulink::kEventWait, &[name, value, timeout_ms as u64], None) == 0
}

/// Sets the event of port `name` to `value`.
pub fn event_signal(name: u64, value: u64) {
    display_call(gpulink::kEventSignal, &[name, value], None);
}

/// Shows surface `surface` on the display from the GPU's own picture of it (the host's display
/// link, `display_link`). False where the host shows nothing now. `*copied` (where
/// asked for): the picture is in the display's own buffer, and the surface may be drawn into
/// again though it is what the screen shows. `since_ns` (CLOCK_MONOTONIC), where nonzero, is when
/// the compositor gave the swap, and `period_ns` the panel's refresh period, which the host times
/// its part of the frame against (gpulink's kPresent). C++ defaults: None, 0, 0.
pub fn present_surface(surface: u32, copied: Option<&mut bool>, since_ns: u64, period_ns: u64) -> bool {
    present_rgb(surface, copied, since_ns, period_ns, 0)
}

/// Optional fourth scalar is the final surface's BT.2020 transfer (2 PQ, 4 HLG).
pub fn present_rgb(surface: u32, copied: Option<&mut bool>, since_ns: u64, period_ns: u64, transfer: u32) -> bool {
    let mut out = 0u64;
    let args = [surface as u64, since_ns, period_ns, u64::from(transfer)];
    let shown = display_call(gpulink::kPresent, &args[..if transfer == 0 { 3 } else { 4 }], Some(&mut out)) == 0;
    if let Some(c) = copied {
        *c = shown && out == 1;
    }
    shown
}

fn take_plain_fd() -> c_int {
    let mut fd: c_int = -1;
    {
        let _hold = g_plain_lock.hold();
        if *g!(g_plain_pid) != getpid() {
            for &old in g!(g_plain).iter() {
                close_fd(old);
            }
            g!(g_plain).clear();
            *g!(g_plain_pid) = getpid();
        }
        if let Some(f) = g!(g_plain).pop() {
            fd = f;
        }
    }
    if fd < 0 {
        fd = dial(false);
    }
    fd
}

fn give_plain_fd(fd: c_int, good: bool) {
    if !good {
        close_fd(fd);
        return;
    }
    let _hold = g_plain_lock.hold();
    if *g!(g_plain_pid) == getpid() && g!(g_plain).len() < 8 {
        g!(g_plain).push(fd);
    } else {
        close_fd(fd);
    }
}

fn any_call(op: gpulink::Op, in_: &[u64]) -> i32 {
    if host_empty() {
        return kIOReturnUnsupported;
    }
    let fd = take_plain_fd();
    if fd < 0 {
        return kIOReturnNotReady;
    }
    let r = plain_call(fd, op, in_, None);
    give_plain_fd(fd, r != kIOReturnNotReady);
    r
}

// ---- surfaces in place (with a host) -------------------------------------------------------------
//
// The GPU works on an IOSurface's own pages where they are bytes of the host's surface RAM, one
// file every surface is then allocated from (kernel/iosurface.cpp, gpulink): the
// bundle's ask for the surface's block in place carries where the surface lies in it, and the
// host's device keeps a copy of the surface in the GPU's memory, which meets the pages at a
// CPU's lock of the surface.

/// The surface RAM's file, open in this process, and its size: false where the host has none.
pub fn surface_ram(fd: &mut c_int, size: &mut u64) -> bool {
    if host_empty() {
        return false;
    }
    // Lock-free fast path after the one-time kSurfaceRam handshake.
    let cached = g_ram_fd.load(Ordering::Acquire);
    if cached >= 0 {
        *fd = cached;
        *size = g_ram_size.load(Ordering::Relaxed);
        return true;
    }
    if cached == -2 {
        return false;
    }
    let _hold = g_ram_lock.hold();
    let cur = g_ram_fd.load(Ordering::Acquire);
    if cur >= 0 {
        *fd = cur;
        *size = g_ram_size.load(Ordering::Relaxed);
        return true;
    }
    if cur == -2 {
        return false;
    }
    let link = dial(false);
    if link >= 0 {
        let rq = gpulink::Request { magic: gpulink::kMagic, op: gpulink::kSurfaceRam, ..Default::default() };
        let mut rp = gpulink::Reply::default();
        let mut bytes = Vec::new();
        let mut file: c_int = -1;
        let answered = exchange(link, &rq, core::ptr::null(), &mut rp, &mut bytes, Some(&mut file));
        close_fd(link);
        if answered && rp.result == 0 && file >= 0 && rp.out[0] != 0 {
            g_ram_size.store(rp.out[0], Ordering::Relaxed);
            g_ram_fd.store(file, Ordering::Release);
            *fd = file;
            *size = rp.out[0];
            return true;
        }
        if file >= 0 {
            close_fd(file);
        }
        // Only cache -2 when the host explicitly answered unsupported; transient dial/socket
        // failures leave -1 so a subsequent IOSurface can retry instead of falling back to files forever.
        if answered && rp.result == kIOReturnUnsupported {
            g_ram_fd.store(-2, Ordering::Release);
        }
    }
    false
}

/// A CPU's lock of surface `id`, one a block in place was asked for: returns once its pages
/// hold what the GPU drew; a lock that writes has the GPU read them again.
pub fn surface_lock(id: u32, read_only: bool) -> i32 {
    any_call(gpulink::kSurfaceLock, &[id as u64, if read_only { 1 } else { 0 }])
}

/// Surface `id` is gone from every process. False where the host still uses its pages, which
/// then are no other surface's.
pub fn surface_gone(id: u32) -> bool {
    any_call(gpulink::kSurfaceGone, &[id as u64]) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_gpu_listener_skips_new_sockets_then_recovers() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        // A bound but not yet listening abstract socket gives a real ECONNREFUSED.
        let path = std::ffi::CString::new(format!("@ikernel-gpu-test-{}", getpid())).unwrap();
        // SAFETY: a fresh AF_UNIX socket and its bounded, process-local abstract name.
        let listener = unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
            assert!(fd >= 0);
            let listener = OwnedFd::from_raw_fd(fd);
            let mut addr: libc::sockaddr_un = core::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            for (byte, &b) in addr.sun_path[1..].iter_mut().zip(&path.as_bytes()[1..]) {
                *byte = b as c_char;
            }
            let len = core::mem::offset_of!(libc::sockaddr_un, sun_path) + path.as_bytes().len();
            assert_eq!(libc::bind(fd, (&raw const addr).cast(), len as libc::socklen_t), 0);
            listener
        };
        let retry_at = AtomicU64::new(0);
        let attempt = || dial_socket(&path);
        assert_eq!(dial_if_ready(&retry_at, || 10, attempt), Some(Err(libc::ECONNREFUSED)));
        // SAFETY: listener owns a bound socket. No accept is needed for two connections.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 2) }, 0);
        let deadline = 10 + kRefusedRetryMs;
        assert_eq!(dial_if_ready(&retry_at, || deadline - 1, || panic!("early dial")), None);
        close_fd(dial_if_ready(&retry_at, || deadline, attempt).unwrap().unwrap());
        close_fd(dial_if_ready(&retry_at, || panic!("healthy dial read the clock"), attempt).unwrap().unwrap());
    }

    #[test]
    fn refused_gpu_retry_is_shared_and_survives_a_late_completion() {
        let retry_at = AtomicU64::new(0);
        let refused = || Err(libc::ECONNREFUSED);
        // Two dials already in flight fail together. Only the first refusal sets the deadline.
        let late = dial_if_ready(
            &retry_at,
            || 20,
            || {
                assert_eq!(dial_if_ready(&retry_at, || 10, refused), Some(Err(libc::ECONNREFUSED)));
                refused()
            },
        );
        assert_eq!(late, None);
        let due = 10 + kRefusedRetryMs;
        let result = dial_if_ready(
            &retry_at,
            || due,
            || {
                assert_eq!(dial_if_ready(&retry_at, || due, || panic!("second retry")), None);
                // The retrying process may stall or exit. Its reservation must expire.
                assert_eq!(dial_if_ready(&retry_at, || due + kRefusedRetryMs, refused), Some(Err(libc::ECONNREFUSED)));
                Ok(42)
            },
        );
        assert_eq!(result, Some(Ok(42)));
        assert_eq!(retry_at.load(Ordering::Relaxed), due + 2 * kRefusedRetryMs);
    }

    #[test]
    fn local_gpu_socket_errors_never_block_other_clients() {
        let retry_at = AtomicU64::new(0);
        let local_error = || Err(libc::EMFILE);
        assert_eq!(dial_if_ready(&retry_at, || panic!("clock"), local_error), Some(Err(libc::EMFILE)));
        assert_eq!(retry_at.load(Ordering::Relaxed), 0);
        retry_at.store(100, Ordering::Relaxed);
        assert_eq!(dial_if_ready(&retry_at, || 100, local_error), Some(Err(libc::EMFILE)));
        assert_eq!(retry_at.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn corevideo_seed_uses_real_alignment_and_preserves_existing_preferences() {
        use std::fs;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{symlink, MetadataExt};
        let root = std::env::temp_dir().join(format!(
            "oneios-corevideo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let dir = root.join("private/var/preferences");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("com.apple.corevideo.plist");
        let raw = std::ffi::CString::new(root.as_os_str().as_bytes()).unwrap();
        for rows in [0, 64, 192, 8192] {
            assert!(!install_corevideo_default(&raw, rows).unwrap());
        }
        assert!(!path.exists());
        assert!(install_corevideo_default(&raw, 256).unwrap());
        let expected = fs::read_to_string(&path).unwrap();
        assert!(expected.contains("<key>corevideo_minimum_alignment</key><integer>256</integer>"));
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o644);
        let ino = path.metadata().unwrap().ino();
        assert!(!install_corevideo_default(&raw, 256).unwrap());
        assert_eq!(path.metadata().unwrap().ino(), ino);
        fs::write(&path, b"bplist00-existing-user-domain").unwrap();
        assert!(!install_corevideo_default(&raw, 512).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"bplist00-existing-user-domain");
        fs::remove_file(&path).unwrap();
        symlink(root.join("outside"), &path).unwrap();
        assert!(!install_corevideo_default(&raw, 256).unwrap());
        assert!(path.is_symlink());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&dir).unwrap();
        symlink(&root, &dir).unwrap();
        assert!(install_corevideo_default(&raw, 256).is_err());
        assert!(!root.join("com.apple.corevideo.plist").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn wire_layouts() {
        assert_eq!(core::mem::offset_of!(gpulink::Request, in_), 48);
        assert_eq!(core::mem::offset_of!(gpulink::Reply, map_offset), 32);
        assert_eq!(core::mem::offset_of!(gpulink::Reply, out), 48);
        assert_eq!(core::mem::offset_of!(Record, device_info_size), 36);
    }

    #[test]
    fn device_info_row_alignment() {
        let make = |version: u32, align: u32, size: usize| {
            let mut buf = vec![0u8; size];
            if size >= 4 {
                buf[0..4].copy_from_slice(&version.to_ne_bytes());
            }
            if size >= kDeviceInfoRowAlignmentAt + 4 {
                buf[kDeviceInfoRowAlignmentAt..kDeviceInfoRowAlignmentAt + 4].copy_from_slice(&align.to_ne_bytes());
            }
            buf
        };
        let sz = kDeviceInfoRowAlignmentAt + 4;
        assert_eq!(row_alignment_of(&make(3, 256, sz), sz as u32), 256);
        assert_eq!(row_alignment_of(&make(3, 128, sz), sz as u32), 128);
        assert_eq!(row_alignment_of(&make(3, 4096, sz), sz as u32), 4096);
        assert_eq!(row_alignment_of(&make(3, 64, sz), sz as u32), 64);
        assert_eq!(row_alignment_of(&make(3, 32, sz), sz as u32), 64);
        assert_eq!(row_alignment_of(&make(3, 0, sz), sz as u32), 64);
        assert_eq!(row_alignment_of(&make(3, 300, sz), sz as u32), 64);
        assert_eq!(row_alignment_of(&make(3, 8192, sz), sz as u32), 64);
        assert_eq!(row_alignment_of(&make(2, 256, sz), sz as u32), 64);
        assert_eq!(row_alignment_of(&make(3, 256, sz - 1), (sz - 1) as u32), 64);
        assert_eq!(row_alignment_of(&make(3, 256, sz - 1), sz as u32), 64);
    }

    #[test]
    fn reply_recv_cap_uses_small_stack_buf_and_exact_large_cap() {
        let rp_size = size_of::<gpulink::Reply>();
        assert_eq!(reply_recv_cap(gpulink::kMethod, 0), rp_size);
        assert_eq!(reply_recv_cap(gpulink::kMethod, 256), rp_size + 256);
        assert_eq!(reply_recv_cap(gpulink::kMethod, 4096), rp_size + 4096);
        assert!(reply_recv_cap(gpulink::kMethod, 4096) <= size_of::<SmallBuf>());
        assert_eq!(reply_recv_cap(gpulink::kMethod, 5000), rp_size + 5000);
        assert_eq!(reply_recv_cap(gpulink::kMethod, u64::MAX), rp_size + gpulink::kStructMax as usize);
        assert_eq!(reply_recv_cap(gpulink::kHello, 0), rp_size + gpulink::kStructMax as usize);
    }

    #[test]
    fn block_map_skips_identical_and_prunes_overlaps() {
        let mut blocks = BTreeMap::new();
        assert!(!block_is_mapped(&blocks, 0x40000, 0x4000));
        blocks_record_mapped(&mut blocks, 0x40000, 0x4000);
        blocks_record_mapped(&mut blocks, 0x44000, 0x4000);
        assert!(block_is_mapped(&blocks, 0x40000, 0x4000));
        assert!(block_is_mapped(&blocks, 0x44000, 0x4000));
        assert!(!block_is_mapped(&blocks, 0x40000, 0x8000));

        // Larger allocation overlapping released surface blocks prunes stale sub-ranges without touching neighbors.
        blocks_record_mapped(&mut blocks, 0x3c000, 0x8000);
        assert!(block_is_mapped(&blocks, 0x3c000, 0x8000));
        assert!(!block_is_mapped(&blocks, 0x40000, 0x4000));
        assert!(block_is_mapped(&blocks, 0x44000, 0x4000));

        // Free removes the target range and any stale entries inside it, keeping adjacent blocks intact.
        blocks.insert(0x40000, 0x4000); // simulate stale entry inside [0x3c000, 0x44000)
        assert_eq!(blocks_take_unmap(&mut blocks, 0x3c000), Some(0x8000));
        assert!(!block_is_mapped(&blocks, 0x3c000, 0x8000));
        assert!(!block_is_mapped(&blocks, 0x40000, 0x4000));
        assert!(block_is_mapped(&blocks, 0x44000, 0x4000));
    }

    #[test]
    fn gone_port_drain_budget_bounds_hot_call_stall() {
        assert_eq!(gone_drain_budget(0, 512), 0);
        assert_eq!(gone_drain_budget(3, 512), 3);
        assert_eq!(gone_drain_budget(8, 512), 8);
        assert_eq!(gone_drain_budget(100, 512), kGoneDrainNormal);
        assert_eq!(gone_drain_budget(383, 512), kGoneDrainNormal);
        assert_eq!(gone_drain_budget(384, 512), kGoneDrainBurst);
        assert_eq!(gone_drain_budget(512, 512), kGoneDrainBurst);
    }

    #[test]
    fn wait_connection_does_not_contend_with_mem_lock() {
        // Holding g_mem_lock (as during mmap / vm::allocate / kRgfxSelFree) must not block g_conn_lock.
        let _mem = g_mem_lock.hold();
        let _conn = g_conn_lock.hold();
        assert_eq!(g_opens.load(Ordering::Acquire), 0);
    }

    #[test]
    fn dedicated_wait_connection_stays_isolated_from_idle_pool() {
        // Exercise dedicated g_wait_fd take/give and end_client cleanup with real pipe fds.
        let mut p1 = [-1 as c_int; 2];
        let mut p2 = [-1 as c_int; 2];
        assert_eq!(unsafe { libc::pipe(p1.as_mut_ptr()) }, 0);
        assert_eq!(unsafe { libc::pipe(p2.as_mut_ptr()) }, 0);
        let wait_fd = p1[0];
        let pool_fd = p2[0];
        // Close write ends cleanly at test end.
        let gen = {
            let _conn = g_conn_lock.hold();
            let gen = *g!(g_generation);
            *g!(g_client) = 1;
            *g!(g_key) = 1;
            g!(g_idle).push(pool_fd);
            g!(g_idle).push(wait_fd);
            gen
        };

        // First WaitCompletions pops top idle fd and promotes it into g_wait_fd.
        let mut got_gen = 0;
        let taken_wait = take_connection(true, &mut got_gen);
        assert_eq!(taken_wait, wait_fd);
        assert_eq!(got_gen, gen);

        // Concurrent non-wait call gets pool_fd without touching g_wait_fd.
        let mut got_gen2 = 0;
        let taken_pool = take_connection(false, &mut got_gen2);
        assert_eq!(taken_pool, pool_fd);
        assert_eq!(got_gen2, gen);

        // Returning both keeps wait_fd dedicated (not in g_idle) and pool_fd in g_idle.
        give_connection(taken_wait, true, got_gen, true);
        give_connection(taken_pool, false, got_gen2, true);
        {
            let _conn = g_conn_lock.hold();
            assert_eq!(*g!(g_wait_fd), wait_fd);
            assert!(!*g!(g_wait_in_use));
            assert_eq!(g!(g_idle).as_slice(), &[pool_fd]);
            assert!(g!(g_busy).is_empty());
        }

        // Next WaitCompletions reuses wait_fd directly without touching g_idle.
        let taken_wait2 = take_connection(true, &mut got_gen);
        assert_eq!(taken_wait2, wait_fd);
        give_connection(taken_wait2, true, got_gen, true);

        // end_client closes both wait_fd and pool_fd and bumps generation.
        {
            let _mem = g_mem_lock.hold();
            end_client();
        }
        {
            let _conn = g_conn_lock.hold();
            assert_eq!(*g!(g_wait_fd), -1);
            assert!(!*g!(g_wait_in_use));
            assert!(g!(g_idle).is_empty());
            assert_eq!(*g!(g_generation), gen.wrapping_add(1));
        }
        close_fd(p1[1]);
        close_fd(p2[1]);
    }
}
