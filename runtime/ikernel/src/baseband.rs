// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest-side Cellular Baseband IOKit driver (`AppleBaseband`, `AppleBasebandPCIControl`,
//! `AppleBasebandPCIInterface`, `IODataQueue`, async Mach `sendAsyncResult64`, and QMUX1/QMUX2 + `pdp_ip0..9`)
//! for `ikernel`.
//!
//! Ports OneiOS's working hosted driver (`kernel/patches/oneios-hosted/baseband/OneiOSBaseband.cpp`) to `ikernel`'s
//! native Rust user-space kernel and connects over `<scratch>/baseband.sock` (`OBB1` framed stream, same-UID
//! `SO_PEERCRED` verified) to xnuhost's [`baseband_link::BasebandServer`] (`onebridges::baseband::backend::Backend`
//! Qualcomm QRTR/QMUX + `rmnet_data*`). Shared eUICC profile management remains outside this guest link.
//!
//! What iOS 27 (`24B156`, `iPhone18,2` / `V54AP`) `CommCenter` (`libIOABP.dylib`, `libPCITransport.dylib`,
//! `libTelephonyBasebandDynamic.dylib`) and `locationd` open:
//! - `IODeviceTree:/baseband` (`compatible = "baseband,n41"`, `device_type = "baseband"`, `class = 3`, `imeisv = 14`,
//!   `baseband-chipset`, `baseband-firmware-version`)
//! - `AppleBaseband` (`AppleBasebandUserClient`: power, state, `GetBasebandDeviceID`, general-interest events
//!   `0xe3ff8000 + n`)
//! - `AppleBasebandPCIControl` (`AppleBasebandPCIControlUserClient`: `bootstage`, control open/close/logs/tune,
//!   general-interest event `0xe3ff8100`)
//! - 14 operating `AppleBasebandPCIInterface` services (`qmux1`, `qmux2`, `diag`, `refs`, `ari`, `trace`, `at`, `dpl`,
//!   `mediactl`, `vcom`, `gnss`, `qdss`, `virtual_timesync`, `boot_logger`), matched by `ABPInterfaceProtocol` (and
//!   optional `ABPInterfaceUnit = 0`); firmware-download interfaces (`pbl`, `rom`, `sahara`, `boot`) are NEVER published.

use core::ffi::{c_char, c_int, c_void, CStr};
use core::mem::{offset_of, size_of, zeroed, MaybeUninit};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use sha2::{Digest, Sha384};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::darwin as d;
use crate::global::{cbuf, copy_cstr, Global};
use crate::ipc;
use crate::lock::{Hold, Lock};
use crate::path;
use crate::shm;
use crate::sys::errno;
use crate::trap::Sys;
#[cfg(not(test))]
use crate::{signals, vm};

// ---- Wire protocol constants (must stay identical to `runtime/xnuhost/src/ikernel_host/baseband_link.rs`) ----------

pub const WIRE_MAGIC: [u8; 4] = *b"OBB1";
pub const WIRE_HEADER_LEN: usize = 8;
/// Matches `OB_MAX_PAYLOAD = OB_MAX_MESSAGE - 8 = 4088`.
pub const WIRE_MAX_PAYLOAD: usize = 4088;
/// Maximum QMUX frame length (`OB_BB_MAX_FRAME = OB_MAX_PAYLOAD - 4 = 4084`).
pub const OB_BB_MAX_FRAME: usize = WIRE_MAX_PAYLOAD - 4;
pub const OB_BB_DATA_UNITS: u32 = 10;

pub const WIRE_BB_OPEN: u16 = 1;
pub const WIRE_BB_CLOSE: u16 = 2;
pub const WIRE_BB_DATA: u16 = 3;
pub const WIRE_BB_STATE: u16 = 4;
pub const WIRE_BB_QUERY: u16 = 5;
pub const WIRE_BB_PACKET: u16 = 6;

pub const WIRE_BB_INFO_REQ: u16 = 0x0010;
pub const WIRE_BB_INFO_RESP: u16 = 0x0011;
#[cfg(test)]
const WIRE_BB_EUICC_REQ: u16 = 0x0012;
pub const WIRE_BB_SET_POWER_REQ: u16 = 0x0014;
pub const WIRE_BB_SET_DATA_REQ: u16 = 0x0015;
pub const WIRE_BB_CTRL_RESP: u16 = 0x0016;

// Interface identifiers (matching `runtime/bridges/proto/bridge.rs` and `OneiOSBaseband.cpp`).
pub const OB_BB_IF_PBL: u32 = 0;
pub const OB_BB_IF_SAHARA: u32 = 1;
pub const OB_BB_IF_DIAG: u32 = 2;
pub const OB_BB_IF_REFS: u32 = 3;
pub const OB_BB_IF_QMUX1: u32 = 4;
pub const OB_BB_IF_QMUX2: u32 = 5;
pub const OB_BB_IF_ROM: u32 = 6;
pub const OB_BB_IF_BOOT: u32 = 7;
pub const OB_BB_IF_ARI: u32 = 8;
pub const OB_BB_IF_TRACE: u32 = 9;
pub const OB_BB_IF_AT: u32 = 10;
pub const OB_BB_IF_DPL: u32 = 11;
pub const OB_BB_IF_MEDIACTL: u32 = 12;
pub const OB_BB_IF_VCOM: u32 = 13;
pub const OB_BB_IF_GNSS: u32 = 14;
pub const OB_BB_IF_QDSS: u32 = 15;
pub const OB_BB_IF_TIMESYNC: u32 = 17;
pub const OB_BB_IF_BOOT_LOGGER: u32 = 22;

pub const OB_BB_LINK_DOWN: u32 = 0;
pub const OB_BB_LINK_UP: u32 = 1;
pub const OB_BB_STAGE_DOWN: u32 = 0;
pub const OB_BB_STAGE_AMSS: u32 = 3;

// ---- IOKit ABI constants (matching `OneiOSBaseband.cpp`, `iokit.rs`, and XNU `<IOKit/IOReturn.h>`) ------------------

pub const kIOReturnSuccess: i32 = 0;
pub const kIOReturnError: i32 = 0xe000_02bc_u32 as i32;
pub const kIOReturnNoMemory: i32 = 0xe000_02bd_u32 as i32;
pub const kIOReturnNoResources: i32 = 0xe000_02be_u32 as i32;
pub const kIOReturnIPCError: i32 = 0xe000_02bf_u32 as i32;
pub const kIOReturnNoDevice: i32 = 0xe000_02c0_u32 as i32;
pub const kIOReturnBadArgument: i32 = 0xe000_02c2_u32 as i32;
pub const kIOReturnExclusiveAccess: i32 = 0xe000_02c5_u32 as i32;
pub const kIOReturnUnsupported: i32 = 0xe000_02c7_u32 as i32;
pub const kIOReturnVMError: i32 = 0xe000_02c8_u32 as i32;
pub const kIOReturnNotReady: i32 = 0xe000_02d8_u32 as i32;
pub const kIOReturnNotAttached: i32 = 0xe000_02d9_u32 as i32;
pub const kIOReturnNoSpace: i32 = 0xe000_02db_u32 as i32;
pub const kIOReturnOverrun: i32 = 0xe000_02e8_u32 as i32;
pub const kIOReturnAborted: i32 = 0xe000_02eb_u32 as i32;
pub const kIOReturnMessageTooLarge: i32 = 0xe000_02e1_u32 as i32;

/// `libTelephonyBasebandDynamic`'s `_TelephonyBasebandEventCallback` base (`0xe3ff8000 + n`).
pub const kMessagePlatformEventBase: u32 = 0xe3ff_8000;
/// `libIOABP` control error notification. Its first word is an abpErrorType, never a link state.
pub const kMessageControlEvent: u32 = 0xe3ff_8100;
/// `libIOABP` `IOABPClass::notificationCallback` message type.
pub const kMessageInterfaceEvent: u32 = 0xe3ff_8101;
/// Mission-mode `bootstage` property value on `AppleBasebandPCIControl`.
pub const kStageAMSS: u32 = OB_BB_STAGE_AMSS;

/// 24B156 IONotificationPort dispatch uses the same message ID for interest and async callbacks.
pub const kOSNotificationMessageID: u32 = 53;
pub const kIOAsyncCompletionNotificationType: u32 = 150;
pub const kIOServiceMessageNotificationType: u32 = 160;
pub const kIOUCAsync64Flag: u64 = 1;
const kMachMsgTypeCopySend: u32 = 19;
const kMachMsgTypeMakeSend: u32 = 20;

/// Matches `OneiOSBaseband.cpp`: 512 queued frames (avoids overflow during initial NAS/CTL bursts) and 8 pending reads.
pub const kMaxQueue: usize = 512;
pub const kMaxPending: usize = 8;
pub const kMaxReadBufBytes: u64 = 1 << 20;

/// `IODataQueueMemory` mapping size (64 KiB total: 12-byte header + 65496-byte ring + 28-byte appendix).
pub const kBasebandQueueBytes: usize = 0x10000;
pub const kBasebandQueueHeaderBytes: usize = 12;
pub const kBasebandQueueAppendixBytes: usize = 28;
pub const kBasebandQueueSize: u32 =
    (kBasebandQueueBytes - kBasebandQueueHeaderBytes - kBasebandQueueAppendixBytes) as u32;

/// Optional character device paths for direct CLI/diagnostic testing inside the guest.
pub const kDevBaseband: &CStr = c"/dev/baseband";
pub const kDevQmux1: &CStr = c"/dev/qmux1";
pub const kDevQmux2: &CStr = c"/dev/qmux2";

/// OneiOS extension selectors on `AppleBasebandUserClient` (outside Apple's `0x00..=0x34` range).
pub const SEL_ONEIOS_QUERY_INFO: u32 = 0x40;
pub const SEL_ONEIOS_QUERY_EUICC: u32 = 0x41;
pub const SEL_ONEIOS_SET_RADIO_POWER: u32 = 0x42;
pub const SEL_ONEIOS_SET_CELL_DATA: u32 = 0x43;

/// The 14 operating interfaces published by `OneiOSBaseband.cpp` (firmware-download interfaces are never included).
pub const OPERATING_INTERFACES: &[(u32, &str)] = &[
    (OB_BB_IF_QMUX1, "qmux1"),
    (OB_BB_IF_QMUX2, "qmux2"),
    (OB_BB_IF_DIAG, "diag"),
    (OB_BB_IF_REFS, "refs"),
    (OB_BB_IF_ARI, "ari"),
    (OB_BB_IF_TRACE, "trace"),
    (OB_BB_IF_AT, "at"),
    (OB_BB_IF_DPL, "dpl"),
    (OB_BB_IF_MEDIACTL, "mediactl"),
    (OB_BB_IF_VCOM, "vcom"),
    (OB_BB_IF_GNSS, "gnss"),
    (OB_BB_IF_QDSS, "qdss"),
    (OB_BB_IF_TIMESYNC, "virtual_timesync"),
    (OB_BB_IF_BOOT_LOGGER, "boot_logger"),
];

pub fn interface_name(iface: u32) -> Option<&'static str> {
    OPERATING_INTERFACES.iter().find(|(id, _)| *id == iface).map(|(_, name)| *name)
}

pub fn interface_id_by_name(name: &[u8]) -> Option<u32> {
    let trimmed = match name.last() {
        Some(&0) => &name[..name.len() - 1],
        _ => name,
    };
    OPERATING_INTERFACES.iter().find(|(_, n)| n.as_bytes() == trimmed).map(|(id, _)| *id)
}

// ---- `OBB1` Wire Framing ----

pub fn encode_wire_frame(kind: u16, payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() > WIRE_MAX_PAYLOAD {
        return None;
    }
    let len = u16::try_from(payload.len()).ok()?;
    let mut out = Vec::with_capacity(WIRE_HEADER_LEN + payload.len());
    out.extend_from_slice(&WIRE_MAGIC);
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

#[derive(Debug, Default)]
pub struct WireFramer {
    buf: Vec<u8>,
}

impl WireFramer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<(u16, Vec<u8>)> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            if self.buf.len() < WIRE_HEADER_LEN {
                break;
            }
            if self.buf[0..4] != WIRE_MAGIC {
                if let Some(pos) = self.buf[1..].windows(4).position(|w| w == WIRE_MAGIC) {
                    self.buf.drain(..pos + 1);
                } else {
                    let keep = self.buf.len().min(3);
                    let drop_n = self.buf.len() - keep;
                    self.buf.drain(..drop_n);
                }
                continue;
            }
            let kind = u16::from_le_bytes([self.buf[4], self.buf[5]]);
            let len = u16::from_le_bytes([self.buf[6], self.buf[7]]) as usize;
            if len > WIRE_MAX_PAYLOAD {
                self.buf.drain(..4);
                continue;
            }
            if self.buf.len() < WIRE_HEADER_LEN + len {
                break;
            }
            let payload = self.buf[WIRE_HEADER_LEN..WIRE_HEADER_LEN + len].to_vec();
            self.buf.drain(..WIRE_HEADER_LEN + len);
            out.push((kind, payload));
        }
        out
    }
}

// ---- `IODataQueueMemory` Ring Buffer (XNU / IOKit ABI exact match) ----

/// XNU `IODataQueueMemory` shared ring buffer helpers matching `iokit.rs` (`hid_enqueue`) and
/// Apple's `IOSharedDataQueue` / `IODataQueueClient.c`.
///
/// Layout at `base` (`total_bytes >= 64`):
/// - `[0..4]`: `queueSize: u32` (`total_bytes - 12 - 28`)
/// - `[4..8]`: `head: AtomicU32` (consumer read offset)
/// - `[8..12]`: `tail: AtomicU32` (producer write offset)
/// - `[12..12 + queueSize]`: entries, each `[u32 size LE][size payload bytes]`
/// - `[12 + queueSize .. +28]`: `IODataQueueAppendix` (`u32 version`, `mach_msg_header_t`)
pub struct BasebandDataQueue;

impl BasebandDataQueue {
    /// Initializes an `IODataQueueMemory` region of `total_bytes` at `base`.
    ///
    /// # Safety
    /// `base` must point to at least `total_bytes` writable, 4-byte-aligned bytes.
    pub unsafe fn init_at(base: *mut u8, total_bytes: usize) -> Option<u32> {
        if base.is_null() || total_bytes <= kBasebandQueueHeaderBytes + kBasebandQueueAppendixBytes + 8 {
            return None;
        }
        let queue_size = (total_bytes - kBasebandQueueHeaderBytes - kBasebandQueueAppendixBytes) as u32;
        // SAFETY: caller guarantees `base..base+total_bytes` is writable and 4-byte aligned.
        unsafe {
            ptr::write_bytes(base, 0, total_bytes);
            ptr::write(base.cast::<u32>(), queue_size);
        }
        Some(queue_size)
    }

    /// Enqueues one payload into the `IODataQueueMemory` ring at `base`.
    /// Returns `Ok(was_empty)` so the caller sends the Mach wakeup notification on empty -> non-empty transitions,
    /// or `Err(kIOReturnNoSpace)` if the ring is full.
    ///
    /// # Safety
    /// `base` must point to an initialized `IODataQueueMemory` mapping whose `queueSize` fits inside the mapping.
    pub unsafe fn enqueue(base: *mut u8, data: &[u8]) -> Result<bool, i32> {
        if base.is_null() || data.is_empty() || data.len() > u32::MAX as usize - 4 {
            return Err(kIOReturnBadArgument);
        }
        let size = data.len() as u32;
        let entry = size.checked_add(4).ok_or(kIOReturnMessageTooLarge)?;
        // SAFETY: `base` points to an initialized IODataQueueMemory header (3 x u32) followed by `queue_size` bytes.
        let (queue_size, head_slot, tail_slot, entries) = unsafe {
            let hdr = base.cast::<u32>();
            (
                ptr::read(hdr),
                &*(hdr.add(1) as *const AtomicU32),
                &*(hdr.add(2) as *const AtomicU32),
                base.add(kBasebandQueueHeaderBytes),
            )
        };
        if entry >= queue_size {
            return Err(kIOReturnMessageTooLarge);
        }
        let head = head_slot.load(Ordering::Acquire);
        let tail = tail_slot.load(Ordering::Acquire);
        if head > queue_size || tail > queue_size {
            return Err(kIOReturnError);
        }
        let new_tail = if tail >= head {
            if tail + entry <= queue_size {
                // SAFETY: `tail + entry <= queue_size` fits contiguously inside `entries`.
                unsafe {
                    ptr::copy_nonoverlapping(size.to_le_bytes().as_ptr(), entries.add(tail as usize), 4);
                    ptr::copy_nonoverlapping(data.as_ptr(), entries.add(tail as usize + 4), size as usize);
                }
                tail + entry
            } else if head > entry {
                // Wrap to offset 0: write entry size at old tail (if >= 4 bytes remain) so IODataQueueDequeue
                // detects the wrap and resets `head` to 0, then place the actual entry at offset 0.
                // SAFETY: `entry < head <= queue_size`, and remaining tail room is checked before writing the marker.
                unsafe {
                    ptr::copy_nonoverlapping(size.to_le_bytes().as_ptr(), entries, 4);
                    if queue_size - tail >= 4 {
                        ptr::copy_nonoverlapping(size.to_le_bytes().as_ptr(), entries.add(tail as usize), 4);
                    }
                    ptr::copy_nonoverlapping(data.as_ptr(), entries.add(4), size as usize);
                }
                entry
            } else {
                return Err(kIOReturnNoSpace);
            }
        } else if head - tail > entry {
            // SAFETY: `tail + entry < head <= queue_size`.
            unsafe {
                ptr::copy_nonoverlapping(size.to_le_bytes().as_ptr(), entries.add(tail as usize), 4);
                ptr::copy_nonoverlapping(data.as_ptr(), entries.add(tail as usize + 4), size as usize);
            }
            tail + entry
        } else {
            return Err(kIOReturnNoSpace);
        };

        // Full Store-Load barrier (`dmb ish` on ARM64) matching `iokit.rs`: publish `tail`, then re-read `head`.
        tail_slot.store(new_tail, Ordering::SeqCst);
        let was_empty = tail == head_slot.load(Ordering::SeqCst);
        Ok(was_empty)
    }

    /// Dequeues the oldest entry from the `IODataQueueMemory` ring at `base` (matches XNU `IODataQueueDequeue`).
    /// Returns `Ok(Some(len))` when an entry was read into `out`, `Ok(None)` if empty, or `Err(kIOReturnNoSpace)`
    /// if `out` is smaller than the entry.
    ///
    /// # Safety
    /// `base` must point to an initialized `IODataQueueMemory` mapping.
    pub unsafe fn dequeue(base: *mut u8, out: &mut [u8]) -> Result<Option<usize>, i32> {
        if base.is_null() {
            return Err(kIOReturnBadArgument);
        }
        // SAFETY: `base` points to an initialized IODataQueueMemory header.
        let (queue_size, head_slot, tail_slot, entries) = unsafe {
            let hdr = base.cast::<u32>();
            (
                ptr::read(hdr),
                &*(hdr.add(1) as *const AtomicU32),
                &*(hdr.add(2) as *const AtomicU32),
                base.add(kBasebandQueueHeaderBytes),
            )
        };
        let mut head = head_slot.load(Ordering::Acquire);
        let tail = tail_slot.load(Ordering::Acquire);
        if head == tail {
            return Ok(None);
        }
        if head > queue_size || tail > queue_size {
            return Err(kIOReturnError);
        }
        let mut entry_size = if queue_size - head >= 4 {
            let mut raw = [0u8; 4];
            // SAFETY: `head + 4 <= queue_size`.
            unsafe { ptr::copy_nonoverlapping(entries.add(head as usize), raw.as_mut_ptr(), 4) };
            u32::from_le_bytes(raw)
        } else {
            // Fewer than 4 bytes left at end of ring -> producer wrapped to offset 0.
            head = 0;
            if tail < 4 {
                return Err(kIOReturnError);
            }
            let mut raw = [0u8; 4];
            // SAFETY: `tail >= 4 <= queue_size`.
            unsafe { ptr::copy_nonoverlapping(entries, raw.as_mut_ptr(), 4) };
            u32::from_le_bytes(raw)
        };

        let mut total = entry_size.checked_add(4).ok_or(kIOReturnError)?;
        if head + total > queue_size {
            // Entry didn't fit at old tail -> wrapped to offset 0.
            head = 0;
            if tail < 4 {
                return Err(kIOReturnError);
            }
            let mut raw = [0u8; 4];
            // SAFETY: `tail >= 4 <= queue_size`.
            unsafe { ptr::copy_nonoverlapping(entries, raw.as_mut_ptr(), 4) };
            entry_size = u32::from_le_bytes(raw);
            total = entry_size.checked_add(4).ok_or(kIOReturnError)?;
            if total > tail || total > queue_size {
                return Err(kIOReturnError);
            }
        }
        if (entry_size as usize) > out.len() {
            return Err(kIOReturnNoSpace);
        }
        // SAFETY: `head + 4 + entry_size <= queue_size` verified above.
        unsafe {
            ptr::copy_nonoverlapping(entries.add(head as usize + 4), out.as_mut_ptr(), entry_size as usize);
        }
        let next_head = head + total;
        head_slot.store(next_head, Ordering::Release);
        Ok(Some(entry_size as usize))
    }
}

// ---- Mach `sendAsyncResult64` & `IOServiceInterestContent64` Message Builders ----

/// Builds an `IOUserClient::_sendAsyncResult64` Mach message (64-bit task, `msgh_id = 53`, `type = 150`,
/// `OSAsyncReference64`, `IOReturn result`, and `args.len().min(4)` `u64` completion arguments).
pub fn build_async_result64_msg(
    port: u32,
    disposition: u32,
    async_ref: &[u64; 8],
    result: i32,
    args: &[u64],
) -> Vec<u8> {
    let nargs = args.len().min(4);
    let total = 24 + 4 + 4 + 64 + 4 + 8 * nargs;
    let mut m = Vec::with_capacity(total);
    m.extend_from_slice(&disposition.to_ne_bytes()); // msgh_bits
    m.extend_from_slice(&(total as u32).to_ne_bytes()); // msgh_size
    m.extend_from_slice(&port.to_ne_bytes()); // msgh_remote_port
    m.extend_from_slice(&0u32.to_ne_bytes()); // msgh_local_port
    m.extend_from_slice(&0u32.to_ne_bytes()); // msgh_voucher_port

    // IODispatchCalloutFromCFMessage drops ID 57 before it even reads the notification type.
    m.extend_from_slice(&kOSNotificationMessageID.to_ne_bytes());
    m.extend_from_slice(&((4 + 8 * nargs) as u32).to_ne_bytes()); // notifyHdr.size
    m.extend_from_slice(&kIOAsyncCompletionNotificationType.to_ne_bytes()); // notifyHdr.type = 150
    let mut r = *async_ref;
    r[0] = u64::from(port) | kIOUCAsync64Flag;
    for w in r {
        m.extend_from_slice(&w.to_ne_bytes());
    }
    m.extend_from_slice(&result.to_ne_bytes());
    for &a in args.iter().take(nargs) {
        m.extend_from_slice(&a.to_ne_bytes());
    }
    debug_assert_eq!(m.len(), total);
    m
}

// IPC supplies the notifier send right and the retained provider descriptor on copyout.
fn interest_body(refs: &[u64; 8], message_type: u32, arg_bytes: &[u8]) -> Vec<u8> {
    let payload_arg = if arg_bytes.is_empty() { &[0u8; 8][..] } else { arg_bytes };
    let content_size = (4 + payload_arg.len()) as u32;
    let total = 72 + content_size as usize;
    let mut m = Vec::with_capacity(total);
    m.extend_from_slice(&content_size.to_ne_bytes());
    m.extend_from_slice(&kIOServiceMessageNotificationType.to_ne_bytes());
    for &r in refs {
        m.extend_from_slice(&r.to_ne_bytes());
    }
    m.extend_from_slice(&message_type.to_ne_bytes());
    m.extend_from_slice(payload_arg);
    debug_assert_eq!(m.len(), total);
    m
}

#[cfg(test)]
type TestMachSink = Box<dyn Fn(u32, &[u8]) + Send + Sync>;
#[cfg(test)]
static TEST_MACH_SINK: Mutex<Option<TestMachSink>> = Mutex::new(None);

fn send_mach_to_port(port: u32, build: impl Fn(u32) -> Vec<u8>) -> bool {
    if port == 0 {
        return false;
    }
    #[cfg(test)]
    if let Some(ref sink) = *TEST_MACH_SINK.lock().unwrap_or_else(PoisonError::into_inner) {
        sink(port, &build(kMachMsgTypeMakeSend));
        return true;
    }
    for disposition in [kMachMsgTypeMakeSend, kMachMsgTypeCopySend] {
        let msg = build(disposition);
        let rc = ipc::kernel_send(port, disposition, &msg, 0);
        if rc == u64::from(ipc::MACH_MSG_SUCCESS) {
            return true;
        }
        if rc != u64::from(ipc::MACH_SEND_INVALID_DEST) {
            return false;
        }
    }
    false
}

fn send_async_result64(port: u32, async_ref: &[u64; 8], result: i32, args: &[u64]) -> bool {
    send_mach_to_port(port, |disp| build_async_result64_msg(port, disp, async_ref, result, args))
}

fn send_queue_wakeup(port: u32) -> bool {
    send_mach_to_port(port, |disp| {
        let mut msg = Vec::with_capacity(24);
        msg.extend_from_slice(&disp.to_ne_bytes());
        msg.extend_from_slice(&24u32.to_ne_bytes());
        msg.extend_from_slice(&port.to_ne_bytes());
        msg.extend_from_slice(&0u32.to_ne_bytes());
        msg.extend_from_slice(&0u32.to_ne_bytes());
        msg.extend_from_slice(&0u32.to_ne_bytes());
        msg
    })
}

// ---- Cross-Process Shared Memory State (`shm`) ----

// 24B156 ABMServerInternal::finishStop_sync writes 3. A new session has no
// running manager. Values 0..=2 mean a previous manager was interrupted and
// cause init to power off the modem before it starts the new manager.
const MANAGER_STOPPED: u64 = 3;

#[repr(C)]
struct SharedState {
    lock: shm::Lock,
    link: AtomicU32,
    /// `AppleBasebandPCIControl` `bootstage` property (`3` = AMSS mission mode, `0` = down).
    /// Starts at `kStageAMSS (3)` so `CommCenter` enters mission mode and opens `qmux1`/`qmux2`;
    /// only drops to `0` when a previously-up host modem (`host_stage != 0`) transitions down.
    stage: AtomicU32,
    /// Last stage reported by xnuhost (`0` until the first `qmux` open brings the modem up).
    host_stage: AtomicU32,
    manager_state: AtomicU64,
    baseband_state: AtomicU64,
    // Guest pid and task slot of the acknowledged PowerOnModem caller. Do
    // not replay a killed CommCenter's startup into its replacement.
    power_owner: AtomicU64,
    data_enabled: AtomicU32,
    /// Counters mirroring `oneios_baseband_counts[6]`: calls, tx_bytes, tx_frames, rx_frames, rx_bytes, dropped.
    counts: [AtomicU64; 6],
}

impl SharedState {
    const fn new() -> Self {
        Self {
            lock: shm::Lock::new(),
            link: AtomicU32::new(OB_BB_LINK_DOWN),
            stage: AtomicU32::new(kStageAMSS),
            host_stage: AtomicU32::new(OB_BB_STAGE_DOWN),
            manager_state: AtomicU64::new(MANAGER_STOPPED),
            baseband_state: AtomicU64::new(0),
            power_owner: AtomicU64::new(0),
            data_enabled: AtomicU32::new(1),
            counts: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
        }
    }
}

/// DeviceTree defaults for `IODeviceTree:/baseband` and `IODeviceTree:/product` matching stock
/// `DeviceTree.v54ap.im4p` (`iPhone18,2` / `V54AP`) with overrides from
/// `System/Library/Caches/idroid/identity` when present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DtBasebandProps {
    pub chipset: String,
    pub compatible: String,
    pub chip_id: u32,
    pub class: u32,
    pub imeisv: u32,
    pub smc_thermal_report_version: u32,
    pub backpowering_pin_count: u32,
    pub default_options: u32,
    pub firmware_version: Option<String>,
}

impl DtBasebandProps {
    pub fn default_v54ap() -> Self {
        Self {
            chipset: String::from("mav25"),
            compatible: String::from("baseband,n41"),
            chip_id: 0x0026_20e1,
            class: 3,
            imeisv: 14,
            smc_thermal_report_version: 2,
            backpowering_pin_count: 0,
            default_options: 4,
            firmware_version: None,
        }
    }
}

static DT_PROPS: Mutex<Option<DtBasebandProps>> = Mutex::new(None);

/// Returns `V54AP`-accurate `IODeviceTree:/baseband` & `/product` property defaults merged with
/// any keys present in `<root>/System/Library/Caches/idroid/identity`.
pub fn dt_baseband_defaults() -> DtBasebandProps {
    DT_PROPS.lock().unwrap_or_else(PoisonError::into_inner).clone().unwrap_or_else(DtBasebandProps::default_v54ap)
}

// 24B156 BootControllerLegacy::prepare stats personalizedFirmwarePath() before it
// can call PowerOnModem. MSU resolves data type 1 relative to the boot manifest.
// The Android modem boots its own firmware. Describe that binding in the native
// root, with no Apple ticket, downloader, or claim about the current link state.
pub(crate) fn prepare_preboot(root: &Path, registry: &[u8], props: &DtBasebandProps) -> io::Result<[u8; 48]> {
    // sync-v54 supplies gsm.version.baseband. Its fallback isn't a firmware observation.
    let version = props
        .firmware_version
        .as_deref()
        .filter(|s| !s.is_empty() && *s != "1.50.01" && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| io::Error::other("missing host modem version"))?;
    if registry.is_empty() || !props.chipset.eq_ignore_ascii_case("mav25") {
        return Err(io::Error::other("missing registry or unsupported modem"));
    }
    let manifest = format!(
        "OneiOS native boot v1\nguest=iPhone18,2/24B156\nregistry-sha384={:X}\ntransport=OBB1/QRTR\nfirmware-owner=Android\nbaseband-version={version}\n",
        Sha384::digest(registry),
    );
    let digest = Sha384::digest(manifest.as_bytes());
    let key = format!("{digest:X}");
    let mut dir = root.to_owned();
    // Single-threaded before the first fork. Never follow guest symlinks with
    // the host's path semantics, including ones left by a previous session.
    for part in ["private", "preboot", &key, "usr", "local", "standalone", "firmware", "Baseband", "Mav25"] {
        dir.push(part);
        match dir.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(io::Error::other("non-directory in native Preboot path")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::create_dir(&dir)?,
            Err(e) => return Err(e),
        }
    }
    let file = dir.join("oneios-boot.manifest");
    match std::fs::File::create_new(&file) {
        Ok(mut f) => {
            if let Err(e) = f.write_all(manifest.as_bytes()) {
                let _ = std::fs::remove_file(&file);
                return Err(e);
            }
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = file.symlink_metadata()?;
            if !meta.is_file() || meta.len() != manifest.len() as u64 || std::fs::read(&file)? != manifest.as_bytes() {
                return Err(io::Error::other("conflicting native boot manifest"));
            }
        }
        Err(e) => return Err(e),
    }
    Ok(digest.into())
}

fn parse_u32_auto(s: &str) -> Option<u32> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        t.parse::<u32>().ok()
    }
}

pub fn load_identity_baseband_props(root: &std::path::Path) -> DtBasebandProps {
    let mut props = DtBasebandProps::default_v54ap();
    let Ok(text) = std::fs::read_to_string(root.join("System/Library/Caches/idroid/identity")) else {
        return props;
    };
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        match k.trim() {
            "baseband_chipset" => props.chipset = v.to_owned(),
            "baseband_compatible" => props.compatible = v.to_owned(),
            "baseband_chip_id" => {
                if let Some(id) = parse_u32_auto(v) {
                    props.chip_id = id;
                }
            }
            "baseband_class" => {
                if let Some(c) = parse_u32_auto(v) {
                    props.class = c;
                }
            }
            "baseband_imeisv" => {
                if let Some(sv) = parse_u32_auto(v) {
                    props.imeisv = sv;
                }
            }
            "baseband_version" => props.firmware_version = Some(v.to_owned()),
            _ => {}
        }
    }
    props
}

pub const MOBILEGESTALT_CACHE_REL: &str =
    "private/var/containers/Shared/SystemGroup/systemgroup.com.apple.mobilegestaltcache/Library/Caches/com.apple.MobileGestalt.plist";
pub const MOBILEGESTALT_MARKER_REL: &str = "private/var/oneios/mobilegestalt-baseband-identity";
const LAUNCHD_DISABLED_PLIST_REL: &str = "private/var/db/com.apple.xpc.launchd/disabled.plist";
const RADIO_MANAGER_MARKER: &str = "private/var/oneios/wireless-radio-manager-no-baseband";
// Keep in step with fwprep's CELLULAR_DISABLED_LABELS. The launchd job
// definition still controls activation (CallKit listeners are on demand).
const COMMCENTER_LABELS: [&str; 3] =
    ["com.apple.CommCenter", "com.apple.CommCenterMobileHelper", "com.apple.telephonyutilities.callservicesd"];

fn file_stamp(path: &std::path::Path) -> (u64, u64) {
    let Ok(md) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let mtime =
        md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    (md.len(), mtime)
}

fn write_atomic_bytes(path: &std::path::Path, bytes: &[u8]) -> bool {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if std::fs::write(&tmp, bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// Invalidates stale `com.apple.MobileGestalt.plist` caches whenever baseband availability,
/// baseband DeviceTree identity, `registry.bin`, or `identity` changes (mirroring hosted XNU
/// patch `0084-mobilegestalt-cache-identity.patch`). Returns `true` if any stale cache file was
/// removed so `libMobileGestalt` re-queries `IODeviceTree:/baseband` cleanly on this boot.
pub fn sync_mobilegestalt_cache_in_root(
    root: &std::path::Path,
    baseband_available: bool,
    props: &DtBasebandProps,
) -> bool {
    let (reg_len, reg_mt) = file_stamp(&root.join("System/Library/Caches/idroid/registry.bin"));
    let (id_len, id_mt) = file_stamp(&root.join("System/Library/Caches/idroid/identity"));
    let fp = format!(
        "v1;bb={};chipset={};chipid={:#x};compat={};class={};reg={}:{};id={}:{}\n",
        u8::from(baseband_available),
        props.chipset,
        props.chip_id,
        props.compatible,
        props.class,
        reg_len,
        reg_mt,
        id_len,
        id_mt,
    );
    let marker = root.join(MOBILEGESTALT_MARKER_REL);
    if std::fs::read_to_string(&marker).is_ok_and(|cur| cur == fp) {
        return false;
    }

    let mut removed = false;
    let fixed = root.join(MOBILEGESTALT_CACHE_REL);
    if fixed.exists() && std::fs::remove_file(&fixed).is_ok() {
        removed = true;
    }
    // Also remove any UUID-named Shared/SystemGroup MobileGestalt cache file if present.
    let sg_root = root.join("private/var/containers/Shared/SystemGroup");
    if let Ok(entries) = std::fs::read_dir(&sg_root) {
        for entry in entries.flatten() {
            let candidate = entry.path().join("Library/Caches/com.apple.MobileGestalt.plist");
            if candidate.exists() && std::fs::remove_file(&candidate).is_ok() {
                removed = true;
            }
        }
    }
    let _ = write_atomic_bytes(&marker, fp.as_bytes());
    removed
}

/// WirelessRadioManagerd on V54AP 24B156 throws every 15 seconds without
/// AppleBaseband. Remember ownership outside the plist because sync-v54
/// reserializes it. Never claim a pre-existing launchctl override.
fn sync_radio_manager(root: &Path, text: &mut String, no_bridge: bool) -> bool {
    const KEY: &str = "<key>com.apple.WirelessRadioManager</key>";
    let marker = root.join(RADIO_MANAGER_MARKER);
    let owned = marker.is_file();
    if let Some(start) = text.find(KEY) {
        if !owned {
            return false;
        }
        let value = text[start + KEY.len()..].trim_start();
        if !value.starts_with("<true/>") {
            // The user re-enabled it since the last boot.
            let _ = std::fs::remove_file(marker);
            return false;
        }
        if no_bridge {
            return false;
        }
        let end = text.len() - value.len() + "<true/>".len();
        let start = text[..start].strip_suffix("\n\t").map_or(start, str::len);
        text.replace_range(start..end, "");
        return true;
    }
    if !no_bridge {
        return false;
    }
    let Some((_, tail)) = text.split_once("<dict>") else { return false };
    let Some((_, end)) = tail.split_once("</dict>") else { return false };
    if end.trim() != "</plist>" || tail.contains("<dict>") {
        return false;
    }
    let at = text.len() - tail.len();
    if !owned && !write_atomic_bytes(&marker, b"1\n") {
        return false;
    }
    text.insert_str(at, &format!("\n\t{KEY}\n\t<true/>"));
    true
}

/// Apply the cellular launch policy before launchd reads the XML overrides.
/// Leave binary plists alone. Restore only our own radio manager override.
fn sync_cellular_jobs(root: &Path, avail: bool, v54: bool) -> bool {
    let path = root.join(LAUNCHD_DISABLED_PLIST_REL);
    let Ok(bytes) = std::fs::read(&path) else {
        return false;
    };
    let trimmed = bytes.iter().skip_while(|b| b.is_ascii_whitespace()).copied().collect::<Vec<u8>>();
    if !(trimmed.starts_with(b"<?xml") || trimmed.starts_with(b"<plist")) {
        return false;
    }
    let Ok(mut text) = String::from_utf8(bytes) else {
        return false;
    };
    let marker = root.join(RADIO_MANAGER_MARKER);
    let previous_override = marker.is_file();
    let mut changed = sync_radio_manager(root, &mut text, v54 && !avail);
    for label in COMMCENTER_LABELS.into_iter().filter(|_| avail) {
        let needle = format!("<key>{label}</key>");
        let mut search_from = 0;
        while let Some(rel) = text[search_from..].find(&needle) {
            let key_end = search_from + rel + needle.len();
            let ws_len = text[key_end..].bytes().take_while(|b| b.is_ascii_whitespace()).count();
            let val_pos = key_end + ws_len;
            if text[val_pos..].starts_with("<true/>") {
                text.replace_range(val_pos..val_pos + "<true/>".len(), "<false/>");
                changed = true;
                search_from = val_pos + "<false/>".len();
            } else {
                search_from = key_end;
            }
        }
    }
    let written = changed && write_atomic_bytes(&path, text.as_bytes());
    if (previous_override && (avail || !v54) && (!changed || written))
        || (!previous_override && v54 && !avail && changed && !written)
    {
        let _ = std::fs::remove_file(marker);
    }
    written
}

static SHARED: AtomicPtr<SharedState> = AtomicPtr::new(ptr::null_mut());
static LOCAL_SHARED: Global<SharedState> = Global::new(SharedState::new());

fn shared() -> &'static SharedState {
    let p = SHARED.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: allocated once in `init()` from `shm` before the first fork and lives for the whole session.
        unsafe { &*p }
    } else {
        // SAFETY: static process-local fallback for unit tests where `init()` / `shm::init()` was not called.
        unsafe { &*LOCAL_SHARED.get() }
    }
}

/// Allocates cross-process shared baseband state in `shm`, loads `V54AP` baseband identity defaults,
/// invalidates stale `com.apple.MobileGestalt.plist` caches when baseband availability or identity
/// changes, and un-disables `CommCenter` in XML `disabled.plist` when `baseband.sock` is available.
/// Call once in `main()` after `path::set_root()` and before the first fork.
pub fn init() {
    let p = shm::alloc(size_of::<SharedState>()).cast::<SharedState>();
    if !p.is_null() {
        // SAFETY: freshly allocated `shm` block of `size_of::<SharedState>()` bytes.
        unsafe { p.write(SharedState::new()) };
        SHARED.store(p, Ordering::Release);
    }

    let root_bytes = path::root().to_bytes();
    if !root_bytes.is_empty() {
        if let Ok(root_str) = core::str::from_utf8(root_bytes) {
            let root = std::path::Path::new(root_str);
            let props = load_identity_baseband_props(root);
            let avail = is_available();
            let invalidated = sync_mobilegestalt_cache_in_root(root, avail, &props);
            let identity = crate::identity::get();
            let v54 = identity.machine() == c"iPhone18,2" && identity.os_build() == c"24B156";
            let updated_jobs = sync_cellular_jobs(root, avail, v54);
            *DT_PROPS.lock().unwrap_or_else(PoisonError::into_inner) = Some(props.clone());
            #[cfg(not(test))]
            {
                if invalidated {
                    logf!("ikernel: baseband: invalidated stale MobileGestalt cache (bb=%u)", u32::from(avail));
                }
                if updated_jobs {
                    logf!("ikernel: baseband: updated launchd cellular jobs (bb=%u)", u32::from(avail));
                }
            }
            #[cfg(test)]
            let _ = (invalidated, updated_jobs);
        }
    }
}

/// Current `AppleBasebandPCIControl` `bootstage` property (`3` = AMSS mission mode, `0` = down).
pub fn bootstage() -> u32 {
    shared().stage.load(Ordering::Acquire)
}

/// Current baseband link state (`0` = down, `1` = up).
pub fn link_up() -> bool {
    shared().link.load(Ordering::Acquire) != OB_BB_LINK_DOWN
}

/// Snapshot of the six monotonic baseband counters `[calls, tx_bytes, tx_frames, rx_frames, rx_bytes, dropped]`.
pub fn counters() -> [u64; 6] {
    let s = shared();
    std::array::from_fn(|i| s.counts[i].load(Ordering::Relaxed))
}

// ---- Socket Path Resolution ----

static SOCKET_LOCK: Lock = Lock::new();
static SOCKET_PATH: Global<[u8; path::kMax]> = Global::new([0; path::kMax]);

/// Sets the explicit host `<scratch>/baseband.sock` path (from `--baseband-socket PATH`).
pub fn set_socket(sock: &CStr) {
    let _hold = Hold::new(&SOCKET_LOCK);
    // SAFETY: guarded by SOCKET_LOCK.
    unsafe { copy_cstr(&mut *SOCKET_PATH.get(), sock.to_bytes()) };
}

/// Resolves `<scratch>/baseband.sock`: explicit `--baseband-socket`, else `<scratch>/baseband.sock`,
/// else `<root>/../baseband.sock`.
pub fn socket_path(out: &mut [u8; path::kMax]) -> bool {
    {
        let _hold = Hold::new(&SOCKET_LOCK);
        // SAFETY: guarded by SOCKET_LOCK.
        let explicit = unsafe { cbuf(&*SOCKET_PATH.get()) };
        if !explicit.to_bytes().is_empty() {
            copy_cstr(out, explicit.to_bytes());
            return true;
        }
    }
    let shm_dir = path::shm_dir().to_bytes();
    if let Some(slash) = shm_dir.iter().rposition(|&b| b == b'/') {
        let mut buf = Vec::with_capacity(slash + 20);
        buf.extend_from_slice(&shm_dir[..slash]);
        buf.extend_from_slice(b"/baseband.sock");
        if buf.len() < out.len() {
            copy_cstr(out, &buf);
            return true;
        }
    }
    let root = path::root().to_bytes();
    if let Some(slash) = root.iter().rposition(|&b| b == b'/') {
        let mut buf = Vec::with_capacity(slash + 20);
        buf.extend_from_slice(&root[..slash]);
        buf.extend_from_slice(b"/baseband.sock");
        if buf.len() < out.len() {
            copy_cstr(out, &buf);
            return true;
        }
    }
    false
}

/// True when xnuhost's `<scratch>/baseband.sock` is present on the filesystem.
pub fn is_available() -> bool {
    let mut sock = [0u8; path::kMax];
    if !socket_path(&mut sock) {
        return false;
    }
    // SAFETY: access(F_OK) on NUL-terminated path.
    unsafe { libc::access(cbuf(&sock).as_ptr(), libc::F_OK) == 0 }
}

// ---- IOKit Service Descriptors & Matching ----

/// Identifies the baseband IOKit service family a registry node or user client belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServiceKind {
    /// `AppleBaseband` (power, state, device ID, platform interest events `0xe3ff8000+n`).
    Platform,
    /// `AppleBasebandPCIControl` (`bootstage`, control open/close/logs/tune, event `0xe3ff8100`).
    Control,
    /// `AppleBasebandPCIInterface` for one operating interface (`qmux1`=4, `qmux2`=5, ...).
    Interface(u32),
    /// `AppleIPAppender` discovery and connection for CoreTelephony's PDP helper.
    IpAppender,
}

/// Declarative IOKit registry node specification returned by [`register_services`] for `iokit.rs` to publish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceSpec {
    pub name: &'static str,
    pub class: &'static str,
    pub chain: &'static [&'static str],
    pub planes: c_int,
    pub user_client_class: Option<&'static str>,
    pub service_kind: Option<ServiceKind>,
    pub protocol: Option<&'static str>,
    pub unit: Option<u32>,
    pub is_devicetree_baseband: bool,
}

const CHAIN_BASE: &[&str] = &["IOService", "IORegistryEntry", "OSObject"];
const CHAIN_PLATFORM: &[&str] = &["AppleBaseband", "IOService", "IORegistryEntry", "OSObject"];
const CHAIN_CONTROL: &[&str] = &["AppleBasebandPCIControl", "IOService", "IORegistryEntry", "OSObject"];
const CHAIN_INTERFACE: &[&str] = &["AppleBasebandPCIInterface", "IOService", "IORegistryEntry", "OSObject"];
const CHAIN_IP_APPENDER: &[&str] = &["AppleIPAppender", "IOService", "IORegistryEntry", "OSObject"];

/// Baseband IOKit and DeviceTree services. Publish the platform service after its control and data interfaces.
pub fn service_specs() -> Vec<ServiceSpec> {
    let mut specs = Vec::with_capacity(4 + OPERATING_INTERFACES.len());
    specs.push(ServiceSpec {
        name: "baseband",
        class: "IOService",
        chain: CHAIN_BASE,
        planes: 2, // IODeviceTree
        user_client_class: None,
        service_kind: None,
        protocol: None,
        unit: None,
        is_devicetree_baseband: true,
    });
    specs.push(ServiceSpec {
        name: "AppleBasebandPCIControl",
        class: "AppleBasebandPCIControl",
        chain: CHAIN_CONTROL,
        planes: 1, // IOService
        user_client_class: Some("AppleBasebandPCIControlUserClient"),
        service_kind: Some(ServiceKind::Control),
        protocol: None,
        unit: None,
        is_devicetree_baseband: false,
    });
    for &(iface, name) in OPERATING_INTERFACES {
        specs.push(ServiceSpec {
            name,
            class: "AppleBasebandPCIInterface",
            chain: CHAIN_INTERFACE,
            planes: 1,
            user_client_class: Some("AppleBasebandPCIUserClient"),
            service_kind: Some(ServiceKind::Interface(iface)),
            protocol: Some(name),
            unit: Some(0),
            is_devicetree_baseband: false,
        });
    }
    specs.push(ServiceSpec {
        name: "AppleIPAppender",
        class: "AppleIPAppender",
        chain: CHAIN_IP_APPENDER,
        planes: 1,
        user_client_class: Some("AppleIPAppenderUserClient"),
        service_kind: Some(ServiceKind::IpAppender),
        protocol: None,
        unit: None,
        is_devicetree_baseband: false,
    });
    specs.push(ServiceSpec {
        name: "AppleBaseband",
        class: "AppleBaseband",
        chain: CHAIN_PLATFORM,
        planes: 1,
        user_client_class: Some("AppleBasebandUserClient"),
        service_kind: Some(ServiceKind::Platform),
        protocol: None,
        unit: None,
        is_devicetree_baseband: false,
    });
    specs
}

/// Returns the baseband IOKit service specifications to publish when `<scratch>/baseband.sock` is available,
/// or an empty list when baseband bridging is disabled/absent.
pub fn register_services() -> Vec<ServiceSpec> {
    if !is_available() {
        return Vec::new();
    }
    service_specs()
}

/// True if `class_name` is one of our baseband IOKit service classes.
pub fn is_baseband_class(class_name: &[u8]) -> bool {
    matches!(
        class_name,
        b"AppleBaseband" | b"AppleBasebandPCIControl" | b"AppleBasebandPCIInterface" | b"AppleIPAppender"
    )
}

/// Matches an IOKit service class and optional `ABPInterfaceProtocol` / `ABPInterfaceUnit` properties
/// (matching `OneiOSBaseband.cpp`'s `AppleBasebandPCIInterface::matchPropertyTable` on both 24A446 and 24B156).
pub fn match_service(class_name: &[u8], protocol: Option<&[u8]>, unit: Option<u32>) -> Option<ServiceKind> {
    match class_name {
        b"AppleBaseband" => Some(ServiceKind::Platform),
        b"AppleBasebandPCIControl" => Some(ServiceKind::Control),
        b"AppleIPAppender" => Some(ServiceKind::IpAppender),
        b"AppleBasebandPCIInterface" => {
            if let Some(u) = unit {
                if u != 0 {
                    return None;
                }
            }
            let proto = protocol?;
            let iface = interface_id_by_name(proto)?;
            Some(ServiceKind::Interface(iface))
        }
        _ => None,
    }
}

// ---- User-Client External Method Types ----

/// Input parameters to [`external_method`] (mapped directly from `iokit.rs` MIG `2865`/`2866`).
#[derive(Clone, Debug, Default)]
pub struct MethodRequest<'a> {
    pub selector: u32,
    pub scalars: &'a [u64],
    pub struct_in: &'a [u8],
    pub scalar_out_count: usize,
    pub struct_out_cap: usize,
    pub async_port: u32,
    pub async_ref: [u64; 8],
    pub async_ref_count: u32,
}

impl<'a> MethodRequest<'a> {
    pub fn is_async(&self) -> bool {
        self.async_port != 0 && self.async_ref_count > 0 && self.async_ref_count <= 8
    }
}

/// Output buffers populated by [`external_method`].
#[derive(Clone, Debug, Default)]
pub struct MethodResponse {
    pub scalars: Vec<u64>,
    pub struct_out: Vec<u8>,
}

// ---- Per-Process User-Client, Pending-Read, Interest, and Host Proxy State ----

#[inline]
fn valid_guest_range(addr: u64, len: u64) -> bool {
    if addr == 0 {
        return false;
    }
    #[cfg(test)]
    {
        let _ = len;
        true
    }
    #[cfg(not(test))]
    {
        vm::range_in_guest(addr, len)
    }
}

#[derive(Clone, Copy)]
struct PendingRead {
    buf_addr: u64,
    buf_size: u64,
    async_port: u32,
    async_ref: [u64; 8],
}

impl PendingRead {
    // Copy while the channel lock still protects this request from close/abort.
    // Deliver the Mach completion after dropping the lock.
    fn fill(&self, frame: &[u8]) -> (i32, u64) {
        let n = (frame.len() as u64).min(self.buf_size);
        if n > 0 {
            if !valid_guest_range(self.buf_addr, n) {
                return (kIOReturnVMError, 0);
            }
            // SAFETY: the posted buffer covers the checked guest range.
            unsafe { ptr::copy_nonoverlapping(frame.as_ptr(), self.buf_addr as usize as *mut u8, n as usize) };
        }
        (if n < frame.len() as u64 { kIOReturnOverrun } else { kIOReturnSuccess }, n)
    }
}

#[derive(Default)]
struct InterfaceChannel {
    owner_handle: u64,
    rx_queue: VecDeque<Vec<u8>>,
    deepest: usize,
    pending: VecDeque<PendingRead>,
}

struct ClientRecord {
    handle: u64,
    service: ServiceKind,
    connect_type: u32,
    node_id: u64,
    open: bool,
    queue_addr: u64,
    queue_size: u64,
    queue_heap: Option<Box<[u8]>>,
    notify_port: u32,
}

struct SyncWait {
    done: bool,
    payload: Vec<u8>,
}

#[derive(PartialEq)]
enum ProxyPower {
    Unknown,
    Pending(u32),
    Online,
}

struct ProcessState {
    next_handle: u64,
    next_req_id: u32,
    clients: BTreeMap<u64, ClientRecord>,
    channels: BTreeMap<u32, InterfaceChannel>,
    pdp_rx: [VecDeque<Vec<u8>>; OB_BB_DATA_UNITS as usize],
    proxy_started: bool,
    proxy_stop: bool,
    proxy_power: ProxyPower,
    // Process-local. Other peers' shared bootstage, a cached state or a
    // successful SET_POWER response alone cannot establish QMI readiness.
    host_qmi: bool,
    proxy_wake_fd: c_int,
    tx_queue: VecDeque<Vec<u8>>,
    sync_replies: BTreeMap<u32, SyncWait>,
}

impl ProcessState {
    fn owned_channel(&mut self, handle: u64, iface: u32) -> Option<&mut InterfaceChannel> {
        self.channels.get_mut(&iface).filter(|ch| ch.owner_handle == handle)
    }

    // Ownership and the corresponding OBB1 enqueue must change under the same
    // lock. An old handle must never reopen a proxy to close or write a channel.
    fn enqueue(&mut self, kind: u16, payload: &[u8]) -> Result<(), i32> {
        if !self.proxy_started || self.proxy_stop || self.proxy_wake_fd < 0 {
            return Err(kIOReturnNotReady);
        }
        if self.tx_queue.len() >= kMaxQueue {
            return Err(kIOReturnNoResources);
        }
        self.tx_queue.push_back(encode_wire_frame(kind, payload).ok_or(kIOReturnMessageTooLarge)?);
        wake_eventfd(self.proxy_wake_fd);
        Ok(())
    }

    fn close_channel(&mut self, handle: u64, iface: u32) -> (i32, VecDeque<PendingRead>) {
        if self.owned_channel(handle, iface).is_none() {
            return (kIOReturnNotReady, VecDeque::new());
        }
        let ch = self.channels.remove(&iface).unwrap();
        if let Some(rec) = self.clients.get_mut(&handle) {
            rec.open = false;
        }
        let rc = self.enqueue(WIRE_BB_CLOSE, &iface.to_le_bytes()).err().unwrap_or(kIOReturnSuccess);
        (rc, ch.pending)
    }

    const fn new() -> Self {
        Self {
            next_handle: 1,
            next_req_id: 1,
            clients: BTreeMap::new(),
            channels: BTreeMap::new(),
            pdp_rx: [const { VecDeque::new() }; OB_BB_DATA_UNITS as usize],
            proxy_started: false,
            proxy_stop: false,
            proxy_power: ProxyPower::Unknown,
            host_qmi: false,
            proxy_wake_fd: -1,
            tx_queue: VecDeque::new(),
            sync_replies: BTreeMap::new(),
        }
    }
}

static STATE_LOCK: Global<Mutex<ProcessState>> = Global::new(Mutex::new(ProcessState::new()));
static SYNC_COND: Global<Condvar> = Global::new(Condvar::new());
static PROXY_RUNNING: AtomicBool = AtomicBool::new(false);

fn state_lock() -> std::sync::MutexGuard<'static, ProcessState> {
    // SAFETY: replaced only in `reset_after_fork()` inside a single-threaded forked child.
    unsafe { &*STATE_LOCK.get() }.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sync_cond() -> &'static Condvar {
    // SAFETY: replaced only in `reset_after_fork()` inside a single-threaded forked child.
    unsafe { &*SYNC_COND.get() }
}

fn wake_eventfd(fd: c_int) {
    if fd < 0 {
        return;
    }
    let one: u64 = 1;
    // SAFETY: writes 8 bytes to a valid eventfd.
    let _ = unsafe { libc::write(fd, (&raw const one).cast(), 8) };
}

fn drain_eventfd(fd: c_int) {
    if fd < 0 {
        return;
    }
    let mut val: u64 = 0;
    // SAFETY: drains a non-blocking eventfd.
    let _ = unsafe { libc::read(fd, (&raw mut val).cast(), 8) };
}

fn connect_baseband_sock(sock_path: &CStr) -> Result<c_int, c_int> {
    // SAFETY: standard AF_UNIX SOCK_STREAM connect + SO_PEERCRED same-UID verification.
    unsafe {
        let mut addr: libc::sockaddr_un = zeroed();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = sock_path.to_bytes_with_nul();
        if bytes.len() > addr.sun_path.len() {
            return Err(d::ENAMETOOLONG_);
        }
        for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
            *dst = src as c_char;
        }
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(d::err(errno()));
        }
        let addr_len = (offset_of!(libc::sockaddr_un, sun_path) + bytes.len()) as libc::socklen_t;
        if libc::connect(fd, ptr::from_ref(&addr).cast(), addr_len) != 0 {
            let e = d::err(errno());
            libc::close(fd);
            return Err(e);
        }
        let mut cred: libc::ucred = zeroed();
        let mut cred_len = size_of::<libc::ucred>() as libc::socklen_t;
        if libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, ptr::from_mut(&mut cred).cast(), &mut cred_len)
            != 0
            || cred.uid != libc::getuid()
        {
            libc::close(fd);
            return Err(d::EACCES_);
        }
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        Ok(fd)
    }
}

struct HostProxyArgs {
    host_fd: c_int,
    wake_fd: c_int,
}

fn flush_host_tx(host_fd: c_int, tx_buf: &mut Vec<u8>, tx_off: &mut usize) -> bool {
    loop {
        if *tx_off >= tx_buf.len() {
            tx_buf.clear();
            *tx_off = 0;
            let next = state_lock().tx_queue.pop_front();
            let Some(frame) = next else { return true };
            *tx_buf = frame;
        }
        let slice = &tx_buf[*tx_off..];
        // SAFETY: non-blocking send on valid host Unix socket.
        let n =
            unsafe { libc::send(host_fd, slice.as_ptr().cast(), slice.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
        if n < 0 {
            let e = errno();
            if e == libc::EINTR {
                continue;
            }
            if e == libc::EAGAIN || e == libc::EWOULDBLOCK {
                return true;
            }
            return false;
        }
        if n == 0 {
            return false;
        }
        *tx_off += n as usize;
    }
}

fn deliver_host_frame(iface: u32, frame: Vec<u8>) {
    let s = shared();
    let rx_n = s.counts[3].fetch_add(1, Ordering::Relaxed) + 1;
    s.counts[4].fetch_add(frame.len() as u64, Ordering::Relaxed);
    #[cfg(not(test))]
    if rx_n.is_power_of_two() && rx_n <= 4096 {
        logf!("ikernel: baseband: rx iface=%u frames=%llu bytes=%zu", iface, rx_n, frame.len());
    }
    #[cfg(test)]
    let _ = rx_n;

    enum Action {
        CompleteRead(PendingRead, i32, u64),
        WakeQueue(u32),
        None,
    }

    let action = {
        let mut st = state_lock();
        let Some(ch) = st.channels.get_mut(&iface) else {
            // A reply in flight at close must not seed a future client's queue.
            s.counts[5].fetch_add(1, Ordering::Relaxed);
            return;
        };
        let owner_handle = ch.owner_handle;
        if let Some(pending) = ch.pending.pop_front() {
            let (status, n) = pending.fill(&frame);
            Action::CompleteRead(pending, status, n)
        } else {
            // If the owning user client mapped an IODataQueue, push into it first.
            let mut queued_in_ring = None;
            if let Some(client) = st.clients.get(&owner_handle) {
                if client.queue_addr != 0 {
                    // SAFETY: `queue_addr` was allocated and initialized by `map_memory`.
                    if let Ok(was_empty) =
                        unsafe { BasebandDataQueue::enqueue(client.queue_addr as usize as *mut u8, &frame) }
                    {
                        queued_in_ring = Some(if was_empty { client.notify_port } else { 0 });
                    }
                }
            }
            if let Some(port) = queued_in_ring {
                if port != 0 {
                    Action::WakeQueue(port)
                } else {
                    Action::None
                }
            } else {
                let ch = st.channels.get_mut(&iface).unwrap();
                if ch.rx_queue.len() < kMaxQueue {
                    ch.rx_queue.push_back(frame);
                    if ch.rx_queue.len() > ch.deepest {
                        ch.deepest = ch.rx_queue.len();
                    }
                } else {
                    s.counts[5].fetch_add(1, Ordering::Relaxed);
                }
                Action::None
            }
        }
    };

    match action {
        Action::CompleteRead(p, status, n) => {
            if !send_async_result64(p.async_port, &p.async_ref, status, &[n]) {
                s.counts[5].fetch_add(1, Ordering::Relaxed);
            }
        }
        Action::WakeQueue(port) => {
            let _ = send_queue_wakeup(port);
        }
        Action::None => {}
    }
}

#[cfg(test)]
fn dispatch_interest(service: ServiceKind, message_type: u32, arg_bytes: &[u8]) {
    ipc::modem_event(service, None, kOSNotificationMessageID, |refs| interest_body(refs, message_type, arg_bytes));
}

// All startup transitions and snapshots are serialized by SharedState::lock.
// A task slot can be reused after jetsam, so validate the guest pid too.
fn power_acknowledged(s: &SharedState) -> bool {
    let owner = s.power_owner.load(Ordering::Acquire);
    owner != 0 && ipc::pid_of_task(owner as i32) == (owner >> 32) as i32
}

fn transport_ready(s: &SharedState) -> bool {
    s.link.load(Ordering::Acquire) == OB_BB_LINK_UP && s.host_stage.load(Ordering::Acquire) == kStageAMSS
}

// Boot 34 retried through fresh platform handles on the same live NAS link.
// Reuse only this task's confirmed power request on this proxy connection.
fn power_already_on(s: &SharedState) -> bool {
    let _hold = shm::Hold::new(&s.lock);
    if !transport_ready(s)
        || !power_acknowledged(s)
        || s.power_owner.load(Ordering::Acquire) as i32 != ipc::current_task()
    {
        return false;
    }
    let st = state_lock();
    st.proxy_started && !st.proxy_stop && st.proxy_power == ProxyPower::Online
}

fn acknowledge_power(s: &SharedState) {
    let _hold = shm::Hold::new(&s.lock);
    let task = ipc::current_task();
    let pid = ipc::pid_of_task(task);
    let was_on = power_acknowledged(s);
    s.power_owner.store((pid as u64) << 32 | task as u64, Ordering::Release);
    if !was_on && transport_ready(s) {
        send_power_sequence(None);
    }
}

// A late registration gets the same ordered snapshot
// privately, without repeating the host request or waking existing subscribers.
fn send_power_sequence(only: Option<u64>) {
    let mut queued = 0;
    for event in [3, 5, 1] {
        queued += ipc::modem_event(ServiceKind::Platform, only, kOSNotificationMessageID, |refs| {
            interest_body(refs, kMessagePlatformEventBase + event, &[])
        });
    }
    #[cfg(not(test))]
    logf!("ikernel: baseband: platform startup callbacks=%zu late=%u", queued, u32::from(only.is_some()));
    #[cfg(test)]
    let _ = queued;
}

fn handle_host_message(kind: u16, payload: &[u8]) {
    match kind {
        WIRE_BB_DATA => {
            if payload.len() >= 4 {
                let iface = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                deliver_host_frame(iface, payload[4..].to_vec());
            }
        }
        WIRE_BB_STATE => {
            if payload.len() >= 8 {
                let link = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                let stage = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                let s = shared();
                // Every host peer gets the same report. Publish it once, and
                // order it with power acknowledgements and new registrations.
                let _hold = shm::Hold::new(&s.lock);
                let was_ready = transport_ready(s);
                let prev_host_stage = s.host_stage.swap(stage, Ordering::AcqRel);
                let _prev_link = s.link.swap(link, Ordering::AcqRel);
                {
                    let mut st = state_lock();
                    st.host_qmi = transport_ready(s) && &payload[8..] == b"QMI1";
                    if st.host_qmi {
                        sync_cond().notify_all();
                    }
                }
                // The initial down snapshot leaves the published AMSS stage intact. First bring-up
                // and recovery both have host_stage 0 -> 3, but only recovery changes bootstage.
                if stage != OB_BB_STAGE_DOWN || prev_host_stage != OB_BB_STAGE_DOWN {
                    s.stage.store(stage, Ordering::Release);
                }
                #[cfg(not(test))]
                if stage != prev_host_stage || link != _prev_link {
                    logf!(
                        "ikernel: baseband: host state link=%u stage=%u (prev_host=%u bootstage=%u)",
                        link,
                        stage,
                        prev_host_stage,
                        s.stage.load(Ordering::Acquire),
                    );
                }
                // WIRE_BB_STATE carries NAS availability, not a PCI error. In 24B156
                // IOABPControlClass reports event kind 0 as kABPCompletionUnaligned.
                if !was_ready && transport_ready(s) && power_acknowledged(s) {
                    send_power_sequence(None);
                }
            }
        }
        WIRE_BB_PACKET => {
            if payload.len() > 4 {
                let unit = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
                if unit < OB_BB_DATA_UNITS as usize {
                    let mut st = state_lock();
                    let q = &mut st.pdp_rx[unit];
                    if q.len() >= kMaxQueue {
                        q.pop_front();
                    }
                    q.push_back(payload[4..].to_vec());
                }
            }
        }
        WIRE_BB_INFO_RESP | WIRE_BB_CTRL_RESP if payload.len() >= 4 => {
            let req_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
            let mut st = state_lock();
            if let Some(waiter) = st.sync_replies.get_mut(&req_id) {
                waiter.payload = payload.to_vec();
                waiter.done = true;
                sync_cond().notify_all();
            }
        }
        _ => {}
    }
}

fn host_proxy_loop(host_fd: c_int, wake_fd: c_int) {
    let mut framer = WireFramer::new();
    let mut rx_buf = [0u8; 8192];
    let mut tx_buf: Vec<u8> = Vec::new();
    let mut tx_off: usize = 0;

    loop {
        if state_lock().proxy_stop {
            break;
        }
        if !flush_host_tx(host_fd, &mut tx_buf, &mut tx_off) {
            break;
        }
        let want_out = tx_off < tx_buf.len() || !state_lock().tx_queue.is_empty();
        let mut fds = [
            libc::pollfd { fd: host_fd, events: libc::POLLIN | if want_out { libc::POLLOUT } else { 0 }, revents: 0 },
            libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: blocks in poll(2) until host delivers a frame, guest enqueues TX, or stop fires.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if r < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            break;
        }
        if fds[1].revents != 0 {
            drain_eventfd(wake_fd);
            if state_lock().proxy_stop {
                break;
            }
            if !flush_host_tx(host_fd, &mut tx_buf, &mut tx_off) {
                break;
            }
        }
        if fds[0].revents & libc::POLLOUT != 0 && !flush_host_tx(host_fd, &mut tx_buf, &mut tx_off) {
            break;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            // SAFETY: non-blocking read from valid host Unix socket into stack buffer.
            let n = unsafe { libc::read(host_fd, rx_buf.as_mut_ptr().cast(), rx_buf.len()) };
            if n > 0 {
                for (kind, payload) in framer.feed(&rx_buf[..n as usize]) {
                    handle_host_message(kind, &payload);
                }
            } else if n == 0 {
                break;
            } else {
                let e = errno();
                if e != libc::EAGAIN && e != libc::EWOULDBLOCK && e != libc::EINTR {
                    break;
                }
            }
        } else if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }
    }

    // A disconnected socket loses its host ownership. Do not replay unsent
    // traffic or leave reads waiting for a replacement socket's replies.
    let s = shared();
    let hold = shm::Hold::new(&s.lock);
    let mut st = state_lock();
    if s.power_owner.load(Ordering::Acquire) as i32 == ipc::current_task() {
        s.power_owner.store(0, Ordering::Release);
    }
    // SAFETY: closes both proxy descriptors owned exclusively by this proxy thread.
    unsafe {
        libc::close(host_fd);
        libc::close(wake_fd);
    }
    st.proxy_started = false;
    st.proxy_stop = false;
    st.proxy_power = ProxyPower::Unknown;
    st.host_qmi = false;
    st.proxy_wake_fd = -1;
    st.tx_queue.clear();
    let channels = std::mem::take(&mut st.channels);
    for ch in channels.values() {
        if let Some(rec) = st.clients.get_mut(&ch.owner_handle) {
            rec.open = false;
        }
    }
    // Wake any blocked sync callers so they never hang if the host disconnects.
    for w in st.sync_replies.values_mut() {
        w.done = true;
    }
    sync_cond().notify_all();
    PROXY_RUNNING.store(false, Ordering::Release);
    drop(st);
    drop(hold);
    for ch in channels.into_values() {
        fail_reads(ch.pending, kIOReturnIPCError);
    }
}

extern "C" fn host_proxy_entry(arg: *mut c_void) -> *mut c_void {
    // SAFETY: `arg` was allocated via `Box::into_raw(Box::new(HostProxyArgs { .. }))`.
    let args = unsafe { Box::from_raw(arg.cast::<HostProxyArgs>()) };
    host_proxy_loop(args.host_fd, args.wake_fd);
    ptr::null_mut()
}

fn ensure_host_proxy() -> Result<(), i32> {
    {
        let st = state_lock();
        if st.proxy_started && st.proxy_wake_fd >= 0 {
            return Ok(());
        }
    }
    let mut sock = [0u8; path::kMax];
    if !socket_path(&mut sock) {
        return Err(kIOReturnNoDevice);
    }
    let host_fd = connect_baseband_sock(cbuf(&sock)).map_err(|_| kIOReturnNoDevice)?;
    // SAFETY: creates a fresh non-blocking CLOEXEC eventfd for TX/stop wakeup.
    let wake_fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if wake_fd < 0 {
        // SAFETY: closes `host_fd` on eventfd failure.
        unsafe { libc::close(host_fd) };
        return Err(kIOReturnNoResources);
    }
    {
        let mut st = state_lock();
        if st.proxy_started && st.proxy_wake_fd >= 0 {
            // Another thread connected concurrently.
            // SAFETY: closes unused duplicate fds.
            unsafe {
                libc::close(host_fd);
                libc::close(wake_fd);
            }
            return Ok(());
        }
        st.proxy_started = true;
        st.proxy_stop = false;
        st.proxy_wake_fd = wake_fd;
        if let Some(q) = encode_wire_frame(WIRE_BB_QUERY, &[]) {
            st.tx_queue.push_back(q);
        }
    }
    PROXY_RUNNING.store(true, Ordering::Release);
    let raw = Box::into_raw(Box::new(HostProxyArgs { host_fd, wake_fd })).cast::<c_void>();
    // SAFETY: spawns a detached host thread (signals::create_host_thread masks guest SIGSYS).
    let spawned = unsafe {
        let mut attr = MaybeUninit::<libc::pthread_attr_t>::uninit();
        if libc::pthread_attr_init(attr.as_mut_ptr()) != 0 {
            drop(Box::from_raw(raw.cast::<HostProxyArgs>()));
            false
        } else {
            let mut ok = libc::pthread_attr_setdetachstate(attr.as_mut_ptr(), libc::PTHREAD_CREATE_DETACHED) == 0;
            if ok {
                let mut tid = MaybeUninit::<libc::pthread_t>::uninit();
                #[cfg(not(test))]
                let rc = signals::create_host_thread(tid.as_mut_ptr(), attr.as_ptr(), host_proxy_entry, raw);
                #[cfg(test)]
                let rc = libc::pthread_create(tid.as_mut_ptr(), attr.as_ptr(), host_proxy_entry, raw);
                ok = rc == 0;
            }
            libc::pthread_attr_destroy(attr.as_mut_ptr());
            if !ok {
                drop(Box::from_raw(raw.cast::<HostProxyArgs>()));
            }
            ok
        }
    };
    if !spawned {
        // SAFETY: thread never started, so close both fds here.
        unsafe {
            libc::close(host_fd);
            libc::close(wake_fd);
        }
        let mut st = state_lock();
        st.proxy_started = false;
        st.proxy_wake_fd = -1;
        PROXY_RUNNING.store(false, Ordering::Release);
        return Err(kIOReturnNoResources);
    }
    wake_eventfd(wake_fd);
    Ok(())
}

fn send_host_frame(kind: u16, payload: &[u8]) -> Result<(), i32> {
    ensure_host_proxy()?;
    state_lock().enqueue(kind, payload)
}

fn host_rpc(kind: u16, build_payload: impl FnOnce(u32) -> Vec<u8>, timeout: Duration) -> Result<Vec<u8>, i32> {
    ensure_host_proxy()?;
    let (req_id, wake_fd) = {
        let mut st = state_lock();
        if !st.proxy_started || st.proxy_wake_fd < 0 {
            return Err(kIOReturnNotReady);
        }
        let id = st.next_req_id;
        st.next_req_id = st.next_req_id.wrapping_add(1).max(1);
        let payload = build_payload(id);
        let frame = encode_wire_frame(kind, &payload).ok_or(kIOReturnMessageTooLarge)?;
        if kind == WIRE_BB_SET_POWER_REQ {
            // An error, timeout or newer request invalidates any previous confirmation.
            st.proxy_power = ProxyPower::Pending(id);
            st.host_qmi = false;
        }
        st.sync_replies.insert(id, SyncWait { done: false, payload: Vec::new() });
        st.tx_queue.push_back(frame);
        (id, st.proxy_wake_fd)
    };
    wake_eventfd(wake_fd);

    let deadline = Instant::now() + timeout;
    let mut st = state_lock();
    loop {
        if st.sync_replies.get(&req_id).is_some_and(|w| w.done) {
            let w = st.sync_replies.remove(&req_id).unwrap();
            return if w.payload.is_empty() { Err(kIOReturnIPCError) } else { Ok(w.payload) };
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            st.sync_replies.remove(&req_id);
            return Err(kIOReturnNotReady);
        };
        let (guard, wait_res) = sync_cond().wait_timeout(st, rem).unwrap_or_else(PoisonError::into_inner);
        st = guard;
        if wait_res.timed_out() && !st.sync_replies.get(&req_id).is_some_and(|w| w.done) {
            st.sync_replies.remove(&req_id);
            return Err(kIOReturnNotReady);
        }
    }
}

// ---- Public IOKit User-Client Hooks (`open_user_client`, `external_method`, `map_memory`, ...) ----

/// Opens a baseband user client and returns its unique handle.
pub fn open_user_client(service: ServiceKind, connect_type: u32, node_id: u64) -> Result<u64, i32> {
    if service == ServiceKind::IpAppender && connect_type != 0 {
        return Err(kIOReturnUnsupported);
    }
    let mut st = state_lock();
    let handle = st.next_handle;
    st.next_handle = st.next_handle.wrapping_add(1).max(1);
    st.clients.insert(
        handle,
        ClientRecord {
            handle,
            service,
            connect_type,
            node_id,
            open: false,
            queue_addr: 0,
            queue_size: 0,
            queue_heap: None,
            notify_port: 0,
        },
    );
    #[cfg(not(test))]
    {
        let (kind_tag, iface_id) = match service {
            ServiceKind::Platform => (0u32, 0u32),
            ServiceKind::Control => (1u32, 0u32),
            ServiceKind::Interface(i) => (2u32, i),
            ServiceKind::IpAppender => (3u32, 0u32),
        };
        logf!("ikernel: baseband: open_user_client kind=%u iface=%u handle=%llu", kind_tag, iface_id, handle);
    }
    Ok(handle)
}

fn fail_reads(pending: VecDeque<PendingRead>, why: i32) {
    for p in pending {
        let _ = send_async_result64(p.async_port, &p.async_ref, why, &[0]);
    }
}

/// Closes a previously opened baseband user client, releasing any open QMUX channel, aborting pending reads,
/// and unmapping any `IODataQueue` mapping.
pub fn close_user_client(handle: u64) -> i32 {
    let (removed, rc, pending) = {
        let mut st = state_lock();
        let Some(rec) = st.clients.remove(&handle) else {
            return kIOReturnBadArgument;
        };
        let (rc, pending) = match rec.service {
            ServiceKind::Interface(iface) if rec.open => st.close_channel(handle, iface),
            _ => (kIOReturnSuccess, VecDeque::new()),
        };
        (rec, rc, pending)
    };
    fail_reads(pending, kIOReturnAborted);
    if removed.queue_addr != 0 && removed.queue_heap.is_none() {
        #[cfg(not(test))]
        vm::deallocate(removed.queue_addr, removed.queue_size);
    }
    rc
}

/// Maps an `IODataQueueMemory` ring buffer (`memory_type == 0`, 64 KiB) for a baseband user client
/// (`AppleBasebandPCIInterface` or `AppleBasebandPCIControl`).
pub fn map_memory(handle: u64, memory_type: u32) -> Result<(u64, u64), i32> {
    if memory_type != 0 {
        return Err(kIOReturnUnsupported);
    }
    let mut st = state_lock();
    let Some(rec) = st.clients.get_mut(&handle) else {
        return Err(kIOReturnBadArgument);
    };
    if !matches!(rec.service, ServiceKind::Interface(_) | ServiceKind::Control) {
        return Err(kIOReturnUnsupported);
    }
    if rec.queue_addr != 0 {
        return Ok((rec.queue_addr, rec.queue_size));
    }
    #[cfg(not(test))]
    {
        let mut addr: u64 = 0;
        if vm::map_anon(
            &mut addr,
            kBasebandQueueBytes as u64,
            0,
            1, /* ANYWHERE */
            libc::PROT_READ | libc::PROT_WRITE,
        ) != 0
        {
            return Err(kIOReturnNoMemory);
        }
        // SAFETY: `addr` is a fresh anonymous writable guest mapping of `kBasebandQueueBytes` bytes.
        let ok = unsafe { BasebandDataQueue::init_at(addr as usize as *mut u8, kBasebandQueueBytes) }.is_some();
        if !ok {
            vm::deallocate(addr, kBasebandQueueBytes as u64);
            return Err(kIOReturnNoMemory);
        }
        rec.queue_addr = addr;
        rec.queue_size = kBasebandQueueBytes as u64;
        Ok((rec.queue_addr, rec.queue_size))
    }
    #[cfg(test)]
    {
        let mut backing = vec![0u8; kBasebandQueueBytes].into_boxed_slice();
        let addr = backing.as_mut_ptr() as usize as u64;
        // SAFETY: `backing` is a heap-allocated writable buffer of `kBasebandQueueBytes` bytes kept alive in `rec`.
        unsafe { BasebandDataQueue::init_at(backing.as_mut_ptr(), kBasebandQueueBytes) };
        rec.queue_addr = addr;
        rec.queue_size = kBasebandQueueBytes as u64;
        rec.queue_heap = Some(backing);
        Ok((rec.queue_addr, rec.queue_size))
    }
}

/// Unmaps a previously mapped `IODataQueueMemory` region on `handle`.
pub fn unmap_memory(handle: u64, memory_type: u32) -> i32 {
    if memory_type != 0 {
        return kIOReturnUnsupported;
    }
    let mut st = state_lock();
    let Some(rec) = st.clients.get_mut(&handle) else {
        return kIOReturnBadArgument;
    };
    #[cfg(not(test))]
    if rec.queue_addr != 0 && rec.queue_heap.is_none() {
        vm::deallocate(rec.queue_addr, rec.queue_size);
    }
    rec.queue_addr = 0;
    rec.queue_size = 0;
    rec.queue_heap = None;
    kIOReturnSuccess
}

/// Registers a Mach notification port (`io_connect_set_notification_port(_64)`) for `IODataQueue` wakeups.
pub fn register_notification_port(handle: u64, _notify_type: u32, port: u32) -> i32 {
    let mut st = state_lock();
    let Some(rec) = st.clients.get_mut(&handle) else {
        return kIOReturnBadArgument;
    };
    rec.notify_port = port;
    kIOReturnSuccess
}

/// Registers an `IOGeneralInterest` listener and returns its kernel notifier handle.
pub fn add_interest(service: ServiceKind, service_node: u64, wake_port: u32, refs: &[u64; 8]) -> u64 {
    if wake_port == 0 {
        return 0;
    }
    let s = shared();
    let _hold = shm::Hold::new(&s.lock);
    let key = ipc::add_modem_interest(service, service_node, wake_port, *refs);
    // Only the platform has a startup snapshot. PCI control reads the bootstage property.
    if key != 0 && service == ServiceKind::Platform && transport_ready(s) && power_acknowledged(s) {
        send_power_sequence(Some(key));
    }
    key
}

/// Dispatches an `io_connect_method` / `io_connect_async_method` call on a baseband user client.
pub fn external_method(handle: u64, req: &MethodRequest<'_>, resp: &mut MethodResponse) -> i32 {
    shared().counts[0].fetch_add(1, Ordering::Relaxed);
    let service = {
        let st = state_lock();
        let Some(rec) = st.clients.get(&handle) else {
            return kIOReturnNotAttached;
        };
        rec.service
    };
    match service {
        ServiceKind::Platform => platform_external_method(req, resp),
        ServiceKind::Control => control_external_method(handle, req),
        ServiceKind::Interface(iface) => interface_external_method(handle, iface, req, resp),
        // The 24B156 PDP helper needs the provider and type-0 connection at startup.
        // Qualcomm packet traffic uses the host rmnet path. Apple link-layer filter
        // requests (including async selector 20) cannot configure that path.
        ServiceKind::IpAppender => kIOReturnUnsupported,
    }
}

fn request_radio_power(on: bool, timeout: Duration) -> Result<bool, i32> {
    let raw = host_rpc(
        WIRE_BB_SET_POWER_REQ,
        |id| {
            let mut b = [0u8; 8];
            b[0..4].copy_from_slice(&id.to_le_bytes());
            b[4] = u8::from(on);
            b.to_vec()
        },
        timeout,
    )?;
    if raw.len() != 12 || raw[4..8] != [0; 4] {
        return Err(kIOReturnError);
    }
    match u32::from_le_bytes(raw[8..12].try_into().unwrap()) {
        0 => {
            let s = shared();
            let _hold = shm::Hold::new(&s.lock);
            s.power_owner.store(0, Ordering::Release);
            Ok(false)
        }
        1 => {
            let id = u32::from_le_bytes(raw[..4].try_into().unwrap());
            let mut st = state_lock();
            if on && st.proxy_power == ProxyPower::Pending(id) {
                st.proxy_power = ProxyPower::Online;
            }
            Ok(true)
        }
        _ => Err(kIOReturnError),
    }
}

/// Called only while preparing the native CommCenter child. The host opens
/// the transport without claiming the operating channel for any guest task.
pub(crate) fn prepare_managed_radio() -> bool {
    if request_radio_power(true, Duration::from_millis(500)) != Ok(true) {
        return false;
    }
    let (st, _) = sync_cond()
        .wait_timeout_while(state_lock(), Duration::from_millis(1000), |st| {
            st.proxy_started && !st.proxy_stop && !st.host_qmi
        })
        .unwrap_or_else(PoisonError::into_inner);
    if !st.proxy_started || st.proxy_stop || st.proxy_power != ProxyPower::Online || !st.host_qmi {
        return false;
    }
    drop(st);
    let s = shared();
    if !transport_ready(s) {
        return false;
    }
    acknowledge_power(s);
    power_already_on(s)
}

fn platform_external_method(req: &MethodRequest<'_>, resp: &mut MethodResponse) -> i32 {
    resp.scalars.resize(req.scalar_out_count, 0);
    resp.struct_out.resize(req.struct_out_cap, 0);
    let in0 = req.scalars.first().copied().unwrap_or(0);
    let s = shared();

    match req.selector {
        // OBB1 cannot reset the Android-owned modem. A prior power reply
        // and continuing NAS availability are not a reset/alive transition.
        0x00 => {
            #[cfg(not(test))]
            logf!("ikernel: baseband: platform ResetModem unsupported (bootstage=%u)", bootstage());
            kIOReturnUnsupported
        }
        // TelephonyBasebandControllerPowerOnModem takes one scalar for BOTH
        // BootController::powerOffModem(0) and BootControllerLegacy::bootModem(1).
        0x01 => {
            let on = match req.scalars {
                [0] => false,
                [1] => true,
                _ => return kIOReturnBadArgument,
            };
            #[cfg(not(test))]
            logf!("ikernel: baseband: platform PowerOnModem on=%u (bootstage=%u)", u32::from(on), bootstage());
            if on && power_already_on(s) {
                return kIOReturnSuccess;
            }
            match request_radio_power(on, Duration::from_millis(500)) {
                Err(rc) => return rc,
                Ok(actual) if actual != on => return kIOReturnNotReady,
                Ok(true) => acknowledge_power(s),
                Ok(false) => {}
            }
            kIOReturnSuccess
        }
        // Neither the reset line (GetReset) nor PowercycleModem is available.
        0x03 | 0x06 => kIOReturnUnsupported,
        // 0x16 / 0x17 SetManagerState / GetManagerState.
        0x16 => {
            let [next] = req.scalars else { return kIOReturnBadArgument };
            let previous = s.manager_state.swap(*next, Ordering::AcqRel);
            if previous != *next {
                #[cfg(not(test))]
                logf!("ikernel: baseband: manager state %llu -> %llu", previous, *next);
            }
            kIOReturnSuccess
        }
        0x17 => {
            if let Some(slot) = resp.scalars.first_mut() {
                *slot = s.manager_state.load(Ordering::Acquire);
            }
            kIOReturnSuccess
        }
        // 0x1a / 0x1b GetBasebandState / SetBasebandState.
        0x1a => {
            if let Some(slot) = resp.scalars.first_mut() {
                *slot = s.baseband_state.load(Ordering::Acquire);
            }
            kIOReturnSuccess
        }
        0x1b => {
            s.baseband_state.store(in0, Ordering::Release);
            kIOReturnSuccess
        }
        // 0x34 GetBasebandDeviceID -> 1.
        0x34 => {
            if let Some(slot) = resp.scalars.first_mut() {
                *slot = 1;
            }
            kIOReturnSuccess
        }
        // OneiOS extension: 0x40 query live host ModemInfo payload.
        SEL_ONEIOS_QUERY_INFO => {
            match host_rpc(
                WIRE_BB_INFO_REQ,
                |id| {
                    let mut b = [0u8; 8];
                    b[0..4].copy_from_slice(&id.to_le_bytes());
                    b.to_vec()
                },
                Duration::from_millis(1500),
            ) {
                Ok(raw) if raw.len() >= 8 => {
                    let st = i32::from_le_bytes(raw[4..8].try_into().unwrap());
                    if st != 0 {
                        return kIOReturnError;
                    }
                    let body = &raw[8..];
                    let take = body.len().min(req.struct_out_cap);
                    resp.struct_out.truncate(take);
                    resp.struct_out.copy_from_slice(&body[..take]);
                    kIOReturnSuccess
                }
                Ok(_) => kIOReturnError,
                Err(e) => e,
            }
        }
        // Legacy OneiOS profile query must not inspect the host's shared eUICC.
        SEL_ONEIOS_QUERY_EUICC => kIOReturnUnsupported,
        // OneiOS extension: 0x42 set radio power (scalars[0]: 0=low-power, 1=online).
        SEL_ONEIOS_SET_RADIO_POWER => {
            let on = in0 != 0;
            match request_radio_power(on, Duration::from_millis(1500)) {
                Ok(actual) => {
                    if let Some(slot) = resp.scalars.first_mut() {
                        *slot = u64::from(actual);
                    }
                    kIOReturnSuccess
                }
                Err(rc) => rc,
            }
        }
        // OneiOS extension: 0x43 set cellular data (scalars[0]: 0/1, scalars[1]: optional slot 0..2).
        SEL_ONEIOS_SET_CELL_DATA => {
            let enable = in0 != 0;
            let slot = req.scalars.get(1).copied().and_then(|v| u8::try_from(v).ok()).unwrap_or(0);
            match host_rpc(
                WIRE_BB_SET_DATA_REQ,
                |id| {
                    let mut b = [0u8; 8];
                    b[0..4].copy_from_slice(&id.to_le_bytes());
                    b[4] = u8::from(enable);
                    b[5] = slot;
                    b.to_vec()
                },
                Duration::from_millis(1500),
            ) {
                Ok(raw) if raw.len() == 12 => {
                    let st = i32::from_le_bytes(raw[4..8].try_into().unwrap());
                    let actual = u32::from_le_bytes(raw[8..12].try_into().unwrap());
                    if st != 0 {
                        return kIOReturnBadArgument;
                    }
                    s.data_enabled.store(actual, Ordering::Release);
                    if let Some(slot) = resp.scalars.first_mut() {
                        *slot = u64::from(actual);
                    }
                    kIOReturnSuccess
                }
                Ok(_) => kIOReturnError,
                Err(e) => e,
            }
        }
        // Other AppleBaseband selectors (0x02..0x33: EnableModemMux, SelfIdentify, SPMI, etc.):
        // succeed cleanly with zeroed outputs (matching `OneiOSBaseband.cpp`).
        0x02..=0x33 => kIOReturnSuccess,
        _ => kIOReturnUnsupported,
    }
}

fn control_external_method(handle: u64, req: &MethodRequest<'_>) -> i32 {
    match req.selector {
        0 => {
            if let Some(rec) = state_lock().clients.get_mut(&handle) {
                rec.open = true;
            }
            kIOReturnSuccess
        }
        1 => {
            if let Some(rec) = state_lock().clients.get_mut(&handle) {
                rec.open = false;
            }
            kIOReturnSuccess
        }
        // 2 readLogsAsync: requires async port, held without completing (matching `OneiOSBaseband.cpp:446`).
        2 => {
            if req.async_port == 0 {
                kIOReturnNotReady
            } else {
                kIOReturnSuccess
            }
        }
        // 3 loggerTune: ignored.
        3 => kIOReturnSuccess,
        _ => kIOReturnUnsupported,
    }
}

fn interface_external_method(handle: u64, iface: u32, req: &MethodRequest<'_>, resp: &mut MethodResponse) -> i32 {
    let is_async = req.is_async();
    // IOABP supplies [reserved, callback, refcon]. Never dispatch a partial callback.
    if matches!(req.selector, 2 | 3 | 6 | 7)
        && req.async_ref_count != 0
        && (!is_async || req.async_ref_count < 3 || req.async_ref[1] == 0)
    {
        return kIOReturnBadArgument;
    }
    match req.selector {
        // 0 open
        0 => {
            if let Err(rc) = ensure_host_proxy() {
                return rc;
            }
            {
                let mut st = state_lock();
                if !st.clients.contains_key(&handle) {
                    return kIOReturnNotAttached;
                }
                if st.channels.contains_key(&iface) {
                    return kIOReturnExclusiveAccess;
                }
                if let Err(rc) = st.enqueue(WIRE_BB_OPEN, &iface.to_le_bytes()) {
                    return rc;
                }
                st.clients.get_mut(&handle).unwrap().open = true;
                st.channels.insert(iface, InterfaceChannel { owner_handle: handle, ..Default::default() });
            }
            #[cfg(not(test))]
            if iface == OB_BB_IF_QMUX1 || iface == OB_BB_IF_QMUX2 {
                logf!("ikernel: baseband: interface open iface=%u", iface);
            }
            kIOReturnSuccess
        }
        // 1 close
        1 => {
            let (rc, pending) = state_lock().close_channel(handle, iface);
            fail_reads(pending, kIOReturnAborted);
            #[cfg(not(test))]
            if rc == kIOReturnSuccess && matches!(iface, OB_BB_IF_QMUX1 | OB_BB_IF_QMUX2) {
                logf!("ikernel: baseband: interface close iface=%u", iface);
            }
            rc
        }
        // 2 write / writeAsync
        2 => {
            let mut st = state_lock();
            if st.owned_channel(handle, iface).is_none() {
                return kIOReturnNotReady;
            }
            let payload_bytes = if is_async {
                if req.scalars.len() < 2 || req.scalars[1] == 0 || req.scalars[1] > OB_BB_MAX_FRAME as u64 {
                    return kIOReturnBadArgument;
                }
                let addr = req.scalars[0];
                let size = req.scalars[1] as usize;
                if !valid_guest_range(addr, size as u64) {
                    return kIOReturnVMError;
                }
                // SAFETY: `valid_guest_range` verified `[addr, addr + size)`.
                unsafe { std::slice::from_raw_parts(addr as usize as *const u8, size) }
            } else {
                if req.struct_in.is_empty() {
                    return kIOReturnBadArgument;
                }
                if req.struct_in.len() > OB_BB_MAX_FRAME {
                    return kIOReturnMessageTooLarge;
                }
                req.struct_in
            };
            let size = payload_bytes.len();
            let mut msg = Vec::with_capacity(4 + size);
            msg.extend_from_slice(&iface.to_le_bytes());
            msg.extend_from_slice(payload_bytes);
            if let Err(rc) = st.enqueue(WIRE_BB_DATA, &msg) {
                return rc;
            }
            drop(st);
            let s = shared();
            s.counts[1].fetch_add(size as u64, Ordering::Relaxed);
            let tx_n = s.counts[2].fetch_add(1, Ordering::Relaxed) + 1;
            #[cfg(not(test))]
            if tx_n.is_power_of_two() && tx_n <= 4096 {
                logf!("ikernel: baseband: tx iface=%u frames=%llu bytes=%zu", iface, tx_n, size);
            }
            #[cfg(test)]
            let _ = tx_n;
            if is_async && !send_async_result64(req.async_port, &req.async_ref, kIOReturnSuccess, &[size as u64]) {
                return kIOReturnIPCError;
            }
            kIOReturnSuccess
        }
        // 3 read / readAsync
        3 => {
            if is_async {
                if req.scalars.len() < 2 || req.scalars[1] == 0 || req.scalars[1] > kMaxReadBufBytes {
                    return kIOReturnBadArgument;
                }
                let buf_addr = req.scalars[0];
                let buf_size = req.scalars[1];
                if !valid_guest_range(buf_addr, buf_size) {
                    return kIOReturnVMError;
                }
                let pending = PendingRead { buf_addr, buf_size, async_port: req.async_port, async_ref: req.async_ref };
                let immediate = {
                    let mut st = state_lock();
                    let Some(ch) = st.owned_channel(handle, iface) else { return kIOReturnNotReady };
                    if let Some(frame) = ch.rx_queue.pop_front() {
                        Some(pending.fill(&frame))
                    } else {
                        if ch.pending.len() >= kMaxPending {
                            return kIOReturnNoResources;
                        }
                        ch.pending.push_back(pending);
                        None
                    }
                };
                if let Some((status, n)) = immediate {
                    if !send_async_result64(req.async_port, &req.async_ref, status, &[n]) {
                        return kIOReturnIPCError;
                    }
                }
                return kIOReturnSuccess;
            }
            // A sync read must take a whole frame. A malformed async repost with just
            // a wake port must not fall through and consume an outstanding response.
            let mut st = state_lock();
            let Some(ch) = st.owned_channel(handle, iface) else { return kIOReturnNotReady };
            if req.async_port != 0 {
                return kIOReturnBadArgument;
            }
            let Some(frame) = ch.rx_queue.front() else {
                return kIOReturnNotReady;
            };
            if frame.len() > req.struct_out_cap {
                return kIOReturnNoSpace;
            }
            resp.struct_out = ch.rx_queue.pop_front().unwrap();
            kIOReturnSuccess
        }
        // 24B156 abpKernel converts PCI directions 1/2 to ABP 0/1. Both commands use
        // bh::cmdCompletion(refcon, result), with no byte-count argument.
        6 | 7 => {
            if !is_async || !matches!(req.scalars, [0] | [1]) {
                return kIOReturnBadArgument;
            }
            let pending = {
                let mut st = state_lock();
                if !st.proxy_started || st.proxy_stop {
                    return kIOReturnNotReady;
                }
                let Some(ch) = st.owned_channel(handle, iface) else { return kIOReturnNotReady };
                // OBB1 opens both directions together. Abort cancels queued reads on IN only.
                if req.selector == 6 && req.scalars[0] == 0 {
                    std::mem::take(&mut ch.pending)
                } else {
                    VecDeque::new()
                }
            };
            fail_reads(pending, kIOReturnAborted);
            if !send_async_result64(req.async_port, &req.async_ref, kIOReturnSuccess, &[]) {
                return kIOReturnIPCError;
            }
            kIOReturnSuccess
        }
        // OBB1 provides no image transfer, register, time event or memory mapping operation.
        // Never deliver a successful completion for work the host did not perform.
        _ => kIOReturnUnsupported,
    }
}

// ---- `pdp_ip0..pdp_ip9` Raw-IP Data Path Hooks ----

/// Sends one raw IPv4/IPv6 packet for `pdp_ip<unit>` (`0..10`) to xnuhost (`OB_BB_PACKET` -> `rmnet_data<7+unit>`).
pub fn send_pdp_packet(unit: u32, packet: &[u8]) -> Result<(), i32> {
    if unit >= OB_BB_DATA_UNITS || packet.is_empty() || packet.len() > OB_BB_MAX_FRAME {
        return Err(kIOReturnBadArgument);
    }
    let mut msg = Vec::with_capacity(4 + packet.len());
    msg.extend_from_slice(&unit.to_le_bytes());
    msg.extend_from_slice(packet);
    send_host_frame(WIRE_BB_PACKET, &msg)
}

/// Pops one received raw IPv4/IPv6 packet from xnuhost for `pdp_ip<unit>` (`0..10`), if any is queued.
pub fn recv_pdp_packet(unit: u32) -> Option<Vec<u8>> {
    if unit >= OB_BB_DATA_UNITS {
        return None;
    }
    state_lock().pdp_rx[unit as usize].pop_front()
}

// ---- Fork Safety (`before_fork` / `after_fork` / `reset_after_fork`) ----

/// Prepares process-local baseband locks before `fork(2)`.
pub fn before_fork() {
    SOCKET_LOCK.lock();
    DEV_FDS_LOCK.lock();
}

/// Restores process-local baseband locks after `fork(2)` and resets child state.
pub fn after_fork(child: bool) {
    if child {
        // SAFETY: DEV_FDS_LOCK is held and child is single-threaded.
        unsafe { (*DEV_FDS.get()).clear() };
        DEV_FD_COUNT.store(0, Ordering::Release);
    }
    DEV_FDS_LOCK.unlock();
    SOCKET_LOCK.unlock();
    if child {
        reset_after_fork();
    }
}

/// Resets per-process user clients, pending reads and host proxy state in a forked child
/// (the parent's host proxy thread and socket fd do not exist in the child).
pub fn reset_after_fork() {
    // SAFETY: called in a forked child with one thread; old Mutex/Condvar are forgotten, not dropped (matching `iokit.rs`).
    unsafe {
        ptr::write(STATE_LOCK.get(), Mutex::new(ProcessState::new()));
        ptr::write(SYNC_COND.get(), Condvar::new());
    }
    PROXY_RUNNING.store(false, Ordering::Release);
}

// ---- Optional `/dev/baseband`, `/dev/qmux1`, `/dev/qmux2` Character Device Support ----

static DEV_FDS_LOCK: Lock = Lock::new();
static DEV_FDS: Global<Vec<c_int>> = Global::new(Vec::new());
static DEV_FD_COUNT: AtomicUsize = AtomicUsize::new(0);

/// True when `host_path` names one of our optional virtual baseband device nodes.
pub fn is_device_path(host_path: &CStr) -> bool {
    matches!(host_path.to_bytes(), b"/dev/baseband" | b"/dev/qmux1" | b"/dev/qmux2")
}

/// Populates a character-device `stat` for `/dev/baseband`, `/dev/qmux1`, or `/dev/qmux2`.
pub fn stat_device(host_path: &CStr, st: &mut libc::stat) -> bool {
    let minor: u64 = match host_path.to_bytes() {
        b"/dev/baseband" => 0,
        b"/dev/qmux1" => 1,
        b"/dev/qmux2" => 2,
        _ => return false,
    };
    // SAFETY: `libc::stat` is POD and zero-initialized before populating fields.
    *st = unsafe { zeroed() };
    st.st_mode = libc::S_IFCHR | 0o660;
    st.st_nlink = 1;
    st.st_ino = 0x440 + minor;
    st.st_rdev = (0x12 << 8) | minor;
    st.st_blksize = 4096;
    true
}

struct DevProxyArgs {
    guest_side: c_int,
    host_side: c_int,
    iface: Option<u32>,
}

fn write_all_raw(fd: c_int, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        // SAFETY: send(MSG_NOSIGNAL) on an open stream socket.
        let n = unsafe { libc::send(fd, data.as_ptr().cast(), data.len(), libc::MSG_NOSIGNAL) };
        if n < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            return false;
        }
        if n == 0 {
            return false;
        }
        data = &data[n as usize..];
    }
    true
}

fn dev_proxy_loop(guest_side: c_int, host_side: c_int, iface: Option<u32>) {
    if let Some(if_id) = iface {
        if let Some(open_frame) = encode_wire_frame(WIRE_BB_OPEN, &if_id.to_le_bytes()) {
            if !write_all_raw(host_side, &open_frame) {
                // SAFETY: closes both proxy descriptors on failure.
                unsafe {
                    libc::close(guest_side);
                    libc::close(host_side);
                }
                return;
            }
        }
    }
    let mut h2g = WireFramer::new();
    let mut buf = [0u8; 4096];
    'outer: loop {
        let mut fds = [
            libc::pollfd { fd: guest_side, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: host_side, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: event-driven poll(2) over guest socketpair and host baseband.sock.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if r < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            break;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            // SAFETY: reads guest bytes from socketpair into stack buffer.
            let n = unsafe { libc::read(guest_side, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                if n < 0 && errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            let slice = &buf[..n as usize];
            let ok = if let Some(if_id) = iface {
                let mut body = Vec::with_capacity(4 + slice.len());
                body.extend_from_slice(&if_id.to_le_bytes());
                body.extend_from_slice(slice);
                encode_wire_frame(WIRE_BB_DATA, &body).is_some_and(|f| write_all_raw(host_side, &f))
            } else {
                write_all_raw(host_side, slice)
            };
            if !ok {
                break;
            }
        } else if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }

        if fds[1].revents & libc::POLLIN != 0 {
            // SAFETY: reads host frames from baseband.sock into stack buffer.
            let n = unsafe { libc::read(host_side, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                if n < 0 && errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            let slice = &buf[..n as usize];
            if let Some(if_id) = iface {
                for (kind, payload) in h2g.feed(slice) {
                    if kind == WIRE_BB_DATA && payload.len() >= 4 {
                        let got_if = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                        if got_if == if_id && !write_all_raw(guest_side, &payload[4..]) {
                            break 'outer;
                        }
                    }
                }
            } else if !write_all_raw(guest_side, slice) {
                break;
            }
        } else if fds[1].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }
    }
    if let Some(if_id) = iface {
        if let Some(close_frame) = encode_wire_frame(WIRE_BB_CLOSE, &if_id.to_le_bytes()) {
            let _ = write_all_raw(host_side, &close_frame);
        }
    }
    // SAFETY: closes both proxy descriptors cleanly.
    unsafe {
        libc::close(guest_side);
        libc::close(host_side);
    }
}

extern "C" fn dev_proxy_entry(arg: *mut c_void) -> *mut c_void {
    // SAFETY: `arg` was allocated via `Box::into_raw(Box::new(DevProxyArgs { .. }))`.
    let args = unsafe { Box::from_raw(arg.cast::<DevProxyArgs>()) };
    dev_proxy_loop(args.guest_side, args.host_side, args.iface);
    ptr::null_mut()
}

/// Opens `/dev/baseband`, `/dev/qmux1`, or `/dev/qmux2`, connecting to `<scratch>/baseband.sock`.
pub fn handle_device_open(host_path: &CStr, lflags: c_int) -> Sys {
    let iface = match host_path.to_bytes() {
        b"/dev/baseband" => None,
        b"/dev/qmux1" => Some(OB_BB_IF_QMUX1),
        b"/dev/qmux2" => Some(OB_BB_IF_QMUX2),
        _ => return Sys::fail(d::ENOENT_),
    };
    let mut sock = [0u8; path::kMax];
    if !socket_path(&mut sock) {
        return Sys::fail(d::ENOENT_);
    }
    let host_fd = match connect_baseband_sock(cbuf(&sock)) {
        Ok(fd) => fd,
        Err(e) => return Sys::fail(e),
    };
    // Clear O_NONBLOCK on the dedicated device proxy's host fd (poll guards reads; writes use blocking send).
    // SAFETY: fcntl on valid open socket fd.
    unsafe {
        let fl = libc::fcntl(host_fd, libc::F_GETFL);
        if fl >= 0 {
            let _ = libc::fcntl(host_fd, libc::F_SETFL, fl & !libc::O_NONBLOCK);
        }
    }
    let mut sv = [-1 as c_int; 2];
    let stype = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    // SAFETY: creates a connected AF_UNIX socketpair.
    if unsafe { libc::socketpair(libc::AF_UNIX, stype, 0, sv.as_mut_ptr()) } != 0 {
        let e = d::err(errno());
        // SAFETY: closes `host_fd` on error.
        unsafe { libc::close(host_fd) };
        return Sys::fail(e);
    }
    if (lflags & libc::O_NONBLOCK) != 0 {
        // SAFETY: sets O_NONBLOCK on guest-facing fd when requested.
        unsafe {
            let fl = libc::fcntl(sv[0], libc::F_GETFL);
            if fl >= 0 {
                let _ = libc::fcntl(sv[0], libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
        }
    }
    let raw = Box::into_raw(Box::new(DevProxyArgs { guest_side: sv[1], host_side: host_fd, iface })).cast::<c_void>();
    // SAFETY: spawns a detached host proxy thread for this device fd.
    let ok = unsafe {
        let mut attr = MaybeUninit::<libc::pthread_attr_t>::uninit();
        if libc::pthread_attr_init(attr.as_mut_ptr()) != 0 {
            drop(Box::from_raw(raw.cast::<DevProxyArgs>()));
            false
        } else {
            let mut ok = libc::pthread_attr_setdetachstate(attr.as_mut_ptr(), libc::PTHREAD_CREATE_DETACHED) == 0;
            if ok {
                let mut tid = MaybeUninit::<libc::pthread_t>::uninit();
                #[cfg(not(test))]
                let rc = signals::create_host_thread(tid.as_mut_ptr(), attr.as_ptr(), dev_proxy_entry, raw);
                #[cfg(test)]
                let rc = libc::pthread_create(tid.as_mut_ptr(), attr.as_ptr(), dev_proxy_entry, raw);
                ok = rc == 0;
            }
            libc::pthread_attr_destroy(attr.as_mut_ptr());
            if !ok {
                drop(Box::from_raw(raw.cast::<DevProxyArgs>()));
            }
            ok
        }
    };
    if !ok {
        // SAFETY: closes all three descriptors if thread creation failed.
        unsafe {
            libc::close(sv[0]);
            libc::close(sv[1]);
            libc::close(host_fd);
        }
        return Sys::fail(d::EAGAIN_);
    }
    {
        let _hold = Hold::new(&DEV_FDS_LOCK);
        // SAFETY: guarded by DEV_FDS_LOCK.
        unsafe {
            let v = &mut *DEV_FDS.get();
            v.retain(|&x| x != sv[0]);
            v.push(sv[0]);
            DEV_FD_COUNT.store(v.len(), Ordering::Release);
        }
    }
    logf!("ikernel: baseband: opened %s (fd=%d)", host_path.as_ptr(), sv[0]);
    Sys::ok(sv[0] as u64)
}

/// Unregisters a tracked virtual baseband device fd on close.
pub fn close_device_fd(fd: c_int) {
    if DEV_FD_COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let _hold = Hold::new(&DEV_FDS_LOCK);
    // SAFETY: guarded by DEV_FDS_LOCK.
    unsafe {
        let v = &mut *DEV_FDS.get();
        v.retain(|&x| x != fd);
        DEV_FD_COUNT.store(v.len(), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_sock(tag: &str) -> String {
        static SEQ: AtomicU32 = AtomicU32::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        format!("/tmp/oneios-ik-bb-test-{}-{}-{}-{}.sock", tag, std::process::id(), ts, n)
    }

    // Callers hold TEST_SERIAL for the lifetime of the mock host. Clear the
    // explicit override before another test acquires the process-wide state.
    fn test_socket(name: &str) -> impl Drop {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                set_socket(c"");
            }
        }
        set_socket(&CString::new(name).unwrap());
        Reset
    }

    fn stop_test_proxy() {
        let wake = {
            let mut st = state_lock();
            st.proxy_stop = true;
            st.proxy_wake_fd
        };
        wake_eventfd(wake);
        // Wait cleanly for proxy thread exit via Condvar or reset_after_fork after peer closes.
    }

    #[test]
    fn service_registration_and_matching_excludes_boot_interfaces() {
        let specs = service_specs();
        // DT /baseband, control, 14 operating interfaces, IP appender and platform.
        assert_eq!(specs.len(), 18);
        assert!(specs[0].is_devicetree_baseband);
        assert_eq!(specs[1].class, "AppleBasebandPCIControl");
        assert_eq!(specs.last().unwrap().class, "AppleBaseband");

        // Boot / firmware download interfaces must NEVER be published or matched.
        for forbidden in ["pbl", "rom", "sahara", "boot"] {
            assert!(!specs.iter().any(|s| s.name == forbidden), "must not publish {forbidden}");
            assert_eq!(match_service(b"AppleBasebandPCIInterface", Some(forbidden.as_bytes()), None), None);
        }

        // Exact matching for 24B156 (no ABPInterfaceUnit) and 24A446 (ABPInterfaceUnit = 0).
        assert_eq!(match_service(b"AppleBaseband", None, None), Some(ServiceKind::Platform));
        assert_eq!(match_service(b"AppleBasebandPCIControl", None, None), Some(ServiceKind::Control));
        assert_eq!(match_service(b"AppleIPAppender", None, None), Some(ServiceKind::IpAppender));
        assert_eq!(
            match_service(b"AppleBasebandPCIInterface", Some(b"qmux1"), None),
            Some(ServiceKind::Interface(OB_BB_IF_QMUX1))
        );
        assert_eq!(
            match_service(b"AppleBasebandPCIInterface", Some(b"qmux2\0"), Some(0)),
            Some(ServiceKind::Interface(OB_BB_IF_QMUX2))
        );
        assert_eq!(match_service(b"AppleBasebandPCIInterface", Some(b"qmux1"), Some(1)), None);
        assert_eq!(match_service(b"AppleBasebandPCIInterface", None, Some(0)), None);
        assert!(is_baseband_class(b"AppleBaseband"));
        assert!(is_baseband_class(b"AppleBasebandPCIControl"));
        assert!(is_baseband_class(b"AppleBasebandPCIInterface"));
        assert!(!is_baseband_class(b"IOHIDEventService"));
    }

    #[test]
    fn ip_appender_opens_without_claiming_filter_offload() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let specs = service_specs();
        let spec = specs.iter().find(|s| s.class == "AppleIPAppender").unwrap();
        assert_eq!(spec.planes, 1);
        assert_eq!(spec.service_kind, Some(ServiceKind::IpAppender));
        assert_eq!(open_user_client(ServiceKind::IpAppender, 1, 41), Err(kIOReturnUnsupported));

        let handle = open_user_client(ServiceKind::IpAppender, 0, 41).unwrap();
        let req = MethodRequest { selector: 20, async_port: 1, ..Default::default() };
        let mut response = MethodResponse::default();
        assert_eq!(external_method(handle, &req, &mut response), kIOReturnUnsupported);
        assert!(response.scalars.is_empty() && response.struct_out.is_empty());
        assert_eq!(close_user_client(handle), kIOReturnSuccess);
    }

    #[test]
    fn iodataqueue_ring_enqueue_dequeue_wrap_and_full() {
        let mut backing = vec![0u8; 128];
        let base = backing.as_mut_ptr();
        // SAFETY: `backing` is 128 writable bytes.
        let qsize = unsafe { BasebandDataQueue::init_at(base, backing.len()) }.unwrap();
        assert_eq!(qsize, (128 - kBasebandQueueHeaderBytes - kBasebandQueueAppendixBytes) as u32);
        assert_eq!(qsize, 88);
        // IOKit oversized message, not an isochronous transfer timing error.
        assert_eq!(unsafe { BasebandDataQueue::enqueue(base, &[1; 88]) }, Err(0xe000_02e1_u32 as i32));

        // First enqueue transitions empty -> non-empty (`was_empty == true`).
        // SAFETY: initialized ring above.
        assert_eq!(unsafe { BasebandDataQueue::enqueue(base, b"qmux1-frame-A") }, Ok(true));
        // Second enqueue sees non-empty ring (`was_empty == false`).
        assert_eq!(unsafe { BasebandDataQueue::enqueue(base, b"qmux1-frame-B") }, Ok(false));

        let mut out = [0u8; 64];
        assert_eq!(unsafe { BasebandDataQueue::dequeue(base, &mut out) }, Ok(Some(13)));
        assert_eq!(&out[..13], b"qmux1-frame-A");
        assert_eq!(unsafe { BasebandDataQueue::dequeue(base, &mut out) }, Ok(Some(13)));
        assert_eq!(&out[..13], b"qmux1-frame-B");
        assert_eq!(unsafe { BasebandDataQueue::dequeue(base, &mut out) }, Ok(None));

        // Now head == tail == 34; enqueue a 60-byte frame (entry 64 > remaining 54 bytes) to force wrap to offset 0!
        // `head = 34` is too small for entry 64 -> must return kIOReturnNoSpace cleanly.
        let big = [0x5au8; 60];
        assert_eq!(unsafe { BasebandDataQueue::enqueue(base, &big) }, Err(kIOReturnNoSpace));

        // A 24-byte frame (entry 28 < head 34) after moving tail near end forces a clean wrap to offset 0.
        let mid = [0x33u8; 40]; // entry 44 -> tail becomes 34 + 44 = 78 (10 bytes left < 28)
        assert_eq!(unsafe { BasebandDataQueue::enqueue(base, &mid) }, Ok(true));
        assert_eq!(unsafe { BasebandDataQueue::dequeue(base, &mut out) }, Ok(Some(40)));
        assert_eq!(&out[..40], &mid); // head == tail == 78

        let wrapped = [0x77u8; 24]; // entry 28 -> wraps cleanly to offset 0 (since 78 + 28 > 88 and head 78 > 28)
        assert_eq!(unsafe { BasebandDataQueue::enqueue(base, &wrapped) }, Ok(true));
        assert_eq!(unsafe { BasebandDataQueue::dequeue(base, &mut out) }, Ok(Some(24)));
        assert_eq!(&out[..24], &wrapped);
        assert_eq!(unsafe { BasebandDataQueue::dequeue(base, &mut out) }, Ok(None));
    }

    #[test]
    fn mach_async_result64_and_interest_message_layouts() {
        let refs = [0u64, 0x1000_2000, 0xdead_beef, 3, 4, 5, 6, 7];
        let msg = build_async_result64_msg(0x1234, kMachMsgTypeMakeSend, &refs, kIOReturnSuccess, &[42]);
        assert_eq!(msg.len(), 108); // 24 + 4 + 4 + 64 + 4 + 8
        let u32_at = |o: usize| u32::from_ne_bytes(msg[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_ne_bytes(msg[o..o + 8].try_into().unwrap());
        assert_eq!(u32_at(0), kMachMsgTypeMakeSend);
        assert_eq!(u32_at(4), 108);
        assert_eq!(u32_at(8), 0x1234);
        assert_eq!(u32_at(20), 53); // IODispatchCalloutFromCFMessage's literal gate
        assert_eq!(u32_at(24), 12); // 4 (result) + 8 (1 arg)
        assert_eq!(u32_at(28), kIOAsyncCompletionNotificationType); // 150
        assert_eq!(u64_at(32), 0x1234 | kIOUCAsync64Flag);
        assert_eq!(u64_at(40), 0x1000_2000);
        assert_eq!(u64_at(48), 0xdead_beef);
        assert_eq!(u32_at(96), 0); // kIOReturnSuccess
        assert_eq!(u64_at(100), 42);

        let mut ctrl_arg = [0u8; 24];
        ctrl_arg[8..16].copy_from_slice(&3u64.to_le_bytes());
        ctrl_arg[16..24].copy_from_slice(&1u64.to_le_bytes());
        let body = interest_body(&refs, kMessageControlEvent, &ctrl_arg);
        assert_eq!(&body[76..], &ctrl_arg);
    }

    fn receive_interest(wake: u32, registration: u32) -> Vec<u8> {
        let mut msg = vec![0u8; 256];
        let mut size = 0;
        assert_eq!(ipc::receive_into(wake, 0, msg.as_mut_ptr() as u64, 256, &mut size), 0);
        msg.truncate(size as usize);
        let word = |o: usize| u32::from_ne_bytes(msg[o..o + 4].try_into().unwrap());
        assert_eq!(word(8), registration);
        assert_eq!(word(12), wake);
        assert_eq!(word(20), kOSNotificationMessageID);
        assert_eq!(word(24), 1);
        assert_ne!(word(28), 0);
        assert_eq!(word(40), size - 112);
        assert_eq!(word(44), kIOServiceMessageNotificationType);
        assert_eq!(ipc::port_deallocate(word(28)), 0);
        assert_eq!(ipc::port_deallocate(registration), 0);
        msg
    }

    static TEST_SERIAL: Mutex<()> = Mutex::new(());
    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(1);

    fn init_test_session() {
        // A new IPC namespace also needs a new modem snapshot. Fork reset
        // intentionally preserves it between tasks of the same session.
        let s = shared();
        s.stage.store(kStageAMSS, Ordering::Release);
        s.host_stage.store(OB_BB_STAGE_DOWN, Ordering::Release);
        s.link.store(OB_BB_LINK_DOWN, Ordering::Release);
        s.power_owner.store(0, Ordering::Release);
        s.manager_state.store(MANAGER_STOPPED, Ordering::Release);
        shm::init();
        ipc::init(1);
    }

    #[test]
    fn fresh_manager_is_stopped_but_task_replacement_preserves_interrupted_start() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        init_test_session();
        assert_eq!(SharedState::new().manager_state.into_inner(), 3);
        let mut resp = MethodResponse::default();
        let get_manager = MethodRequest { selector: 0x17, scalar_out_count: 1, ..Default::default() };
        assert_eq!(platform_external_method(&get_manager, &mut resp), kIOReturnSuccess);
        assert_eq!(resp.scalars, vec![3]);
        let start = MethodRequest { selector: 0x16, scalars: &[0], ..Default::default() };
        assert_eq!(platform_external_method(&start, &mut resp), kIOReturnSuccess);
        reset_after_fork();
        assert_eq!(platform_external_method(&get_manager, &mut resp), kIOReturnSuccess);
        assert_eq!(resp.scalars, vec![0]);
    }

    #[test]
    fn host_managed_evidence_requires_exact_live_report_and_dies_with_proxy() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        init_test_session();
        reset_after_fork();
        let mut up = vec![1, 0, 0, 0, 3, 0, 0, 0];
        handle_host_message(WIRE_BB_STATE, &up);
        assert!(!state_lock().host_qmi);
        up.extend_from_slice(b"QMI1");
        handle_host_message(WIRE_BB_STATE, &up);
        assert!(state_lock().host_qmi);
        assert!(!power_acknowledged(shared()));
        handle_host_message(WIRE_BB_STATE, &[0; 8]);
        assert!(!state_lock().host_qmi);
        up.push(0);
        handle_host_message(WIRE_BB_STATE, &up);
        assert!(!state_lock().host_qmi);
        up.pop();
        handle_host_message(WIRE_BB_STATE, &up);
        assert!(state_lock().host_qmi);
        reset_after_fork();
        assert!(!state_lock().host_qmi);
    }

    #[test]
    fn startup_handshake_uses_a_real_reply_without_claiming_the_interface() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        reset_after_fork();
        init_test_session();
        let name = unique_sock("managed");
        let listener = UnixListener::bind(&name).unwrap();
        let _socket = test_socket(&name);
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut framer = WireFramer::new();
            let mut packet = [0u8; 256];
            let mut requests = Vec::new();
            while let Ok(n) = stream.read(&mut packet) {
                if n == 0 {
                    break;
                }
                for (kind, body) in framer.feed(&packet[..n]) {
                    requests.push(kind);
                    if kind == WIRE_BB_SET_POWER_REQ {
                        assert_eq!(body[4], 1);
                        let mut response = [0u8; 12];
                        response[..4].copy_from_slice(&body[..4]);
                        response[8] = 1;
                        stream.write_all(&encode_wire_frame(WIRE_BB_CTRL_RESP, &response).unwrap()).unwrap();
                        let state = [1, 0, 0, 0, 3, 0, 0, 0, b'Q', b'M', b'I', b'1'];
                        stream.write_all(&encode_wire_frame(WIRE_BB_STATE, &state).unwrap()).unwrap();
                    }
                }
            }
            requests
        });
        let ready = prepare_managed_radio();
        let powered = power_already_on(shared());
        stop_test_proxy();
        let requests = peer.join().unwrap();
        let (st, _) =
            sync_cond().wait_timeout_while(state_lock(), Duration::from_secs(2), |s| s.proxy_started).unwrap();
        assert!(!st.proxy_started && !st.host_qmi);
        drop(st);
        let _ = std::fs::remove_file(&name);
        assert_eq!(requests, [WIRE_BB_QUERY, WIRE_BB_SET_POWER_REQ]);
        assert!(ready && powered);
    }

    #[test]
    fn power_ack_waits_for_nas_and_does_not_survive_the_requesting_task() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        init_test_session();
        let listener = ipc::current_task();
        let producer = ipc::task_create_for_spawn(45, listener);
        assert!(producer >= 0);
        let wake = ipc::port_allocate(1);
        let platform = ipc::test_register_interest(add_interest(ServiceKind::Platform, 10, wake, &[1; 8]));
        let empty = || {
            let mut buf = [0u8; 256];
            assert_eq!(
                ipc::receive_into(wake, 0, buf.as_mut_ptr() as u64, 256, &mut 0),
                ipc::MACH_RCV_TIMED_OUT as u64
            );
        };
        ipc::become_task(producer);
        acknowledge_power(shared());
        ipc::become_task(listener);
        handle_host_message(WIRE_BB_STATE, &[0; 8]);
        empty();
        let up = [1, 0, 0, 0, 3, 0, 0, 0];
        handle_host_message(WIRE_BB_STATE, &up);
        handle_host_message(WIRE_BB_STATE, &up);
        for event in [3, 5, 1] {
            let msg = receive_interest(wake, platform);
            assert_eq!(u32::from_ne_bytes(msg[112..116].try_into().unwrap()), kMessagePlatformEventBase + event);
        }
        empty();
        ipc::task_destroy(producer, 45);
        let replacement = ipc::task_create_for_spawn(99, listener);
        assert!(replacement >= 0);
        for service in [ServiceKind::Platform, ServiceKind::Control] {
            let late = ipc::test_register_interest(add_interest(service, 10, wake, &[2; 8]));
            empty();
            assert_eq!(ipc::port_deallocate(late), 0);
        }
        assert_eq!(ipc::port_deallocate(platform), 0);
        ipc::task_destroy(replacement, 99);
    }

    #[test]
    fn ordered_modem_events_survive_registration_and_shared_wake_cancellation() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        reset_after_fork();
        init_test_session();
        let wake = ipc::port_allocate(1);
        let first = add_interest(ServiceKind::Platform, 10, wake, &[1; 8]);
        let second = add_interest(ServiceKind::Platform, 10, wake, &[2; 8]);
        let cancelled = ipc::test_register_interest(first);
        for event in [3, 5, 1] {
            dispatch_interest(ServiceKind::Platform, kMessagePlatformEventBase + event, &[]);
        }
        // The first registration has unread events. The second still awaits reply copyout.
        assert_eq!(ipc::port_deallocate(cancelled), 0);
        let mut buf = [0u8; 256];
        assert_eq!(ipc::receive_into(wake, 0, buf.as_mut_ptr() as u64, 256, &mut 0), ipc::MACH_RCV_TIMED_OUT as u64);
        let active = ipc::test_register_interest(second);
        dispatch_interest(ServiceKind::Platform, kMessagePlatformEventBase, &[]);
        for event in [3, 5, 1, 0] {
            let msg = receive_interest(wake, active);
            assert_eq!(u64::from_ne_bytes(msg[48..56].try_into().unwrap()), 2);
            assert_eq!(u32::from_ne_bytes(msg[112..116].try_into().unwrap()), kMessagePlatformEventBase + event);
        }
        assert_eq!(ipc::port_deallocate(active), 0);
        reset_after_fork();
    }

    #[test]
    fn modem_events_reach_the_registering_task_after_another_task_opens_the_link() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        init_test_session();
        let listener = ipc::current_task();
        let producer = ipc::task_create_for_spawn(2, listener);
        assert!(producer >= 0);
        let wake = ipc::port_allocate(1);
        let platform = ipc::test_register_interest(add_interest(ServiceKind::Platform, 10, wake, &[11; 8]));
        let control = ipc::test_register_interest(add_interest(ServiceKind::Control, 11, wake, &[22; 8]));
        ipc::become_task(producer);
        reset_after_fork();
        dispatch_interest(ServiceKind::Platform, kMessagePlatformEventBase + 5, &[]);
        dispatch_interest(ServiceKind::Control, kMessageControlEvent, &[3; 24]);
        ipc::become_task(listener);
        let msg = receive_interest(wake, platform);
        assert_eq!(u64::from_ne_bytes(msg[48..56].try_into().unwrap()), 11);
        let msg = receive_interest(wake, control);
        assert_eq!(u64::from_ne_bytes(msg[48..56].try_into().unwrap()), 22);
        assert_eq!(&msg[116..140], &[3; 24]);
        assert_eq!(ipc::port_deallocate(platform), 0);
        assert_eq!(ipc::port_deallocate(control), 0);
        dispatch_interest(ServiceKind::Control, kMessageControlEvent, &[0; 24]);
        let mut buf = [0u8; 256];
        assert_eq!(ipc::receive_into(wake, 0, buf.as_mut_ptr() as u64, 256, &mut 0), ipc::MACH_RCV_TIMED_OUT as u64);
    }

    #[test]
    fn reset_requests_cannot_turn_an_unchanged_nas_link_into_modem_events() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        reset_after_fork();
        init_test_session();
        let wake = ipc::port_allocate(1);
        let platform = ipc::test_register_interest(add_interest(ServiceKind::Platform, 10, wake, &[1; 8]));
        let up = [1, 0, 0, 0, 3, 0, 0, 0];
        handle_host_message(WIRE_BB_STATE, &up);
        acknowledge_power(shared());
        let startup = || {
            for event in [3, 5, 1] {
                let msg = receive_interest(wake, platform);
                assert_eq!(u32::from_ne_bytes(msg[112..116].try_into().unwrap()), kMessagePlatformEventBase + event);
            }
        };
        startup();
        for selector in [0, 0, 3, 6] {
            let req = MethodRequest { selector, scalar_out_count: 1, ..Default::default() };
            assert_eq!(platform_external_method(&req, &mut MethodResponse::default()), kIOReturnUnsupported);
        }
        handle_host_message(WIRE_BB_STATE, &up);
        let mut buf = [0u8; 256];
        assert_eq!(ipc::receive_into(wake, 0, buf.as_mut_ptr() as u64, 256, &mut 0), ipc::MACH_RCV_TIMED_OUT as u64);
        assert!(power_acknowledged(shared()) && transport_ready(shared()));
        handle_host_message(WIRE_BB_STATE, &[0; 8]);
        handle_host_message(WIRE_BB_STATE, &up);
        startup();
        assert_eq!(ipc::port_deallocate(platform), 0);
    }

    #[test]
    fn qmux_reads_belong_to_one_open_and_end_on_close_or_proxy_loss() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        reset_after_fork();
        init_test_session();
        let sock = unique_sock("owner");
        let listener = UnixListener::bind(&sock).unwrap();
        let _socket = test_socket(&sock);
        let iface = OB_BB_IF_QMUX1;
        let client = || open_user_client(ServiceKind::Interface(iface), 0, 12).unwrap();
        let owner = client();
        let other = client();
        let mut resp = MethodResponse::default();
        let open = MethodRequest { selector: 0, scalars: &[0], ..Default::default() };
        let close = MethodRequest { selector: 1, ..Default::default() };
        let write = MethodRequest { selector: 2, struct_in: &[1], ..Default::default() };
        let mut buf = [0u8; 64];
        let read = MethodRequest {
            selector: 3,
            scalars: &[buf.as_mut_ptr() as u64, 64],
            async_port: 0x7010,
            async_ref: [0, 0x1234, 0x5678, 0, 0, 0, 0, 0],
            async_ref_count: 3,
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        *TEST_MACH_SINK.lock().unwrap() = Some(Box::new(move |port, msg| {
            tx.send((port, i32::from_ne_bytes(msg[96..100].try_into().unwrap()), msg[100..].to_vec())).unwrap();
        }));
        assert_eq!(external_method(owner, &open, &mut resp), kIOReturnSuccess);
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(external_method(owner, &read, &mut resp), kIOReturnSuccess);
        assert_eq!(external_method(other, &open, &mut resp), kIOReturnExclusiveAccess);
        for req in [&read, &write, &close] {
            assert_eq!(external_method(other, req, &mut resp), kIOReturnNotReady);
        }
        assert_eq!(close_user_client(other), kIOReturnSuccess);
        assert!(rx.try_recv().is_err());
        assert_eq!(external_method(owner, &close, &mut resp), kIOReturnSuccess);
        assert_eq!(rx.try_recv().unwrap(), (read.async_port, kIOReturnAborted, vec![0; 8]));
        deliver_host_frame(iface, vec![9]);
        assert!(!state_lock().channels.contains_key(&iface));
        assert_eq!(external_method(owner, &open, &mut resp), kIOReturnSuccess);
        assert_eq!(external_method(owner, &read, &mut resp), kIOReturnSuccess);
        let mut wire = [0u8; WIRE_HEADER_LEN * 4 + 12];
        peer.read_exact(&mut wire).unwrap();
        let kinds: Vec<_> = WireFramer::new().feed(&wire).into_iter().map(|(kind, _)| kind).collect();
        assert_eq!(kinds, [WIRE_BB_QUERY, WIRE_BB_OPEN, WIRE_BB_CLOSE, WIRE_BB_OPEN]);
        acknowledge_power(shared());
        drop(peer);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), (read.async_port, kIOReturnIPCError, vec![0; 8]));
        *TEST_MACH_SINK.lock().unwrap() = None;
        assert!(!power_acknowledged(shared()));
        assert!(!state_lock().clients[&owner].open);
        assert_eq!(external_method(owner, &write, &mut resp), kIOReturnNotReady);
        assert!(!state_lock().proxy_started);
        assert_eq!(close_user_client(owner), kIOReturnSuccess);
        assert_eq!(buf, [0; 64]);
        std::fs::remove_file(sock).unwrap();
    }

    #[test]
    fn pci_read_completions_survive_bad_reposts_and_cancel_once() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        reset_after_fork();
        init_test_session();
        crate::proc::init_first(1);
        let wake = ipc::port_allocate(1);
        let iface = OB_BB_IF_QMUX1;
        let owner = open_user_client(ServiceKind::Interface(iface), 0, 12).unwrap();
        {
            let mut st = state_lock();
            st.proxy_started = true;
            st.channels.insert(iface, InterfaceChannel { owner_handle: owner, ..Default::default() });
        }
        let call = |selector, scalars: &[u64], refcon, async_ref_count| {
            let req = MethodRequest {
                selector,
                scalars,
                async_port: wake,
                async_ref: [0, 0x1234, refcon, 0, 0, 0, 0, 0],
                async_ref_count,
                ..Default::default()
            };
            external_method(owner, &req, &mut MethodResponse::default())
        };
        let completion = |refcon: u64, result: i32, count: Option<u64>| {
            let mut msg = [0u8; 128];
            let mut size = 0;
            assert_eq!(ipc::receive_into(wake, 0, msg.as_mut_ptr() as u64, 128, &mut size), 0);
            assert_eq!(size, if count.is_some() { 108 } else { 100 });
            assert_eq!(&msg[48..56], &refcon.to_ne_bytes());
            assert_eq!(&msg[96..100], &result.to_ne_bytes());
            if let Some(n) = count {
                assert_eq!(&msg[100..108], &n.to_ne_bytes());
            }
        };
        let mut buf = [0u8; 4];
        let read = [buf.as_mut_ptr() as u64, 4];
        deliver_host_frame(iface, vec![1, 2]);
        // A wake port with no callback is malformed. Never consume the queued frame as a sync read.
        assert_eq!(call(3, &read, 1, 0), kIOReturnBadArgument);
        let short = MethodRequest { selector: 3, scalars: &[0, 0], struct_out_cap: 1, ..Default::default() };
        assert_eq!(external_method(owner, &short, &mut MethodResponse::default()), kIOReturnNoSpace);
        assert_eq!(call(3, &read, 2, 3), kIOReturnSuccess);
        completion(2, kIOReturnSuccess, Some(2));
        assert_eq!(buf, [1, 2, 0, 0]);

        let mut other = [0u8; 4];
        assert_eq!(call(3, &read, 3, 3), kIOReturnSuccess);
        assert_eq!(call(3, &[other.as_mut_ptr() as u64, 4], 4, 3), kIOReturnSuccess);
        assert_eq!(call(6, &[1], 5, 3), kIOReturnSuccess);
        completion(5, kIOReturnSuccess, None);
        deliver_host_frame(iface, vec![3, 4, 5, 6, 7]);
        completion(3, kIOReturnOverrun, Some(4));
        assert_eq!(buf, [3, 4, 5, 6]);
        assert_eq!(call(6, &[0], 6, 3), kIOReturnSuccess);
        completion(4, kIOReturnAborted, Some(0));
        completion(6, kIOReturnSuccess, None);
        deliver_host_frame(iface, vec![8]);
        assert_eq!(other, [0; 4]);
        let mut msg = [0u8; 128];
        assert_eq!(ipc::receive_into(wake, 0, msg.as_mut_ptr() as u64, 128, &mut 0), ipc::MACH_RCV_TIMED_OUT as u64);
        reset_after_fork();
    }

    #[test]
    fn pci_channel_rejects_failed_open_and_malformed_start_without_completion() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        reset_after_fork();
        init_test_session();
        let _socket = test_socket(&unique_sock("missing"));
        let client = open_user_client(ServiceKind::Interface(OB_BB_IF_QMUX1), 0, 12).unwrap();
        let mut resp = MethodResponse::default();
        let open = MethodRequest { selector: 0, scalars: &[0], ..Default::default() };
        assert_eq!(external_method(client, &open, &mut resp), kIOReturnNoDevice);
        assert!(!state_lock().clients[&client].open);
        let wake = ipc::port_allocate(1);
        let start = MethodRequest {
            selector: 7,
            scalars: &[0],
            async_port: wake,
            async_ref: [0, 0x1000, 0x2000, 0, 0, 0, 0, 0],
            async_ref_count: 3,
            ..Default::default()
        };
        assert_eq!(external_method(client, &start, &mut resp), kIOReturnNotReady);
        let short = MethodRequest { async_ref_count: 2, ..start.clone() };
        assert_eq!(external_method(client, &short, &mut resp), kIOReturnBadArgument);
        let bad_direction = MethodRequest { scalars: &[2], ..start.clone() };
        assert_eq!(external_method(client, &bad_direction, &mut resp), kIOReturnBadArgument);
        for selector in [4, 5, 8, 9, 10, 11, 12] {
            let unsupported = MethodRequest { selector, ..start.clone() };
            assert_eq!(external_method(client, &unsupported, &mut resp), kIOReturnUnsupported);
        }
        let mut buf = [0u8; 256];
        assert_eq!(ipc::receive_into(wake, 0, buf.as_mut_ptr() as u64, 256, &mut 0), ipc::MACH_RCV_TIMED_OUT as u64);
        assert_eq!(close_user_client(client), kIOReturnSuccess);
    }

    #[test]
    fn user_client_lifecycle_qmux1_qmux2_roundtrip_and_async_reads() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        reset_after_fork();
        let sock_str = unique_sock("uc");
        let _ = std::fs::remove_file(&sock_str);
        let listener = UnixListener::bind(&sock_str).expect("bind mock host baseband.sock");

        // Spawn mock host server that echoes QMUX1/QMUX2 with service flag 0x80 and handles state/PDP/eUICC.
        let srv_handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept guest proxy");
            let mut framer = WireFramer::new();
            let mut buf = [0u8; 4096];
            let mut opened = Vec::new();
            let mut power_requests = Vec::new();
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                for (kind, payload) in framer.feed(&buf[..n]) {
                    match kind {
                        WIRE_BB_QUERY => {
                            let mut st = [0u8; 8];
                            st[0..4].copy_from_slice(&OB_BB_LINK_UP.to_le_bytes());
                            st[4..8].copy_from_slice(&OB_BB_STAGE_AMSS.to_le_bytes());
                            let _ = stream.write_all(&encode_wire_frame(WIRE_BB_STATE, &st).unwrap());
                        }
                        WIRE_BB_OPEN => {
                            let iface = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                            opened.push(iface);
                            let mut st = [0u8; 8];
                            st[0..4].copy_from_slice(&OB_BB_LINK_UP.to_le_bytes());
                            st[4..8].copy_from_slice(&OB_BB_STAGE_AMSS.to_le_bytes());
                            let _ = stream.write_all(&encode_wire_frame(WIRE_BB_STATE, &st).unwrap());
                        }
                        WIRE_BB_DATA => {
                            let mut reply = payload.clone();
                            if reply.len() >= 10 {
                                reply[7] |= 0x80; // set QMUX service response flag
                            }
                            let _ = stream.write_all(&encode_wire_frame(WIRE_BB_DATA, &reply).unwrap());
                        }
                        WIRE_BB_PACKET => {
                            let _ = stream.write_all(&encode_wire_frame(WIRE_BB_PACKET, &payload).unwrap());
                        }
                        WIRE_BB_EUICC_REQ => panic!("profile queries must stay local to the host"),
                        WIRE_BB_SET_POWER_REQ => {
                            let req_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                            let on = u32::from(payload[4] != 0);
                            power_requests.push(on);
                            let mut resp = [0u8; 12];
                            resp[0..4].copy_from_slice(&req_id.to_le_bytes());
                            resp[8..12].copy_from_slice(&on.to_le_bytes());
                            let _ = stream.write_all(&encode_wire_frame(WIRE_BB_CTRL_RESP, &resp).unwrap());
                        }
                        _ => {}
                    }
                }
            }
            (opened, power_requests)
        });

        let _socket = test_socket(&sock_str);
        assert!(is_available());

        // 1. Platform AppleBaseband user client + interest notifications.
        let plat = open_user_client(ServiceKind::Platform, 0, 10).unwrap();
        let interest_refs = [0u64, 0xaa, 0xbb, 0, 0, 0, 0, 0];
        let _ipc_guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        init_test_session();
        let wake = ipc::port_allocate(1);
        let key = add_interest(ServiceKind::Platform, 10, wake, &interest_refs);
        assert_ne!(key, 0);
        let registration = ipc::test_register_interest(key);

        let mut resp = MethodResponse::default();
        assert_eq!(
            external_method(
                plat,
                &MethodRequest { selector: 0x34, scalar_out_count: 1, ..Default::default() },
                &mut resp
            ),
            kIOReturnSuccess
        );
        assert_eq!(resp.scalars, vec![1]); // GetBasebandDeviceID == 1

        // Recovery power-off must not turn a live NAS snapshot into a
        // platform startup or let late observers inherit an acknowledgement.
        let power = |scalars| MethodRequest { selector: 1, scalars, ..Default::default() };
        for invalid in [&[][..], &[2], &[0, 1]] {
            assert_eq!(external_method(plat, &power(invalid), &mut resp), kIOReturnBadArgument);
        }
        assert_eq!(external_method(plat, &power(&[0]), &mut resp), kIOReturnSuccess);
        assert!(transport_ready(shared()));
        assert!(!power_acknowledged(shared()));
        let mut empty = [0u8; 256];
        assert_eq!(ipc::receive_into(wake, 0, empty.as_mut_ptr() as u64, 256, &mut 0), ipc::MACH_RCV_TIMED_OUT as u64);

        // Only an explicit on request may complete the startup sequence.
        assert_eq!(external_method(plat, &power(&[1]), &mut resp), kIOReturnSuccess);
        let mut seen_events = Vec::new();
        for _ in 0..3 {
            let msg = receive_interest(wake, registration);
            let mtype = u32::from_ne_bytes(msg[112..116].try_into().unwrap());
            seen_events.push(mtype - kMessagePlatformEventBase);
        }
        assert_eq!(seen_events, vec![3, 5, 1]);

        // Boot 24 opened further platform clients after the power reply. Register
        // another observer on the same wake port and check only it gets the snapshot.
        let late = add_interest(ServiceKind::Platform, 10, wake, &[0xab; 8]);
        let late_registration = ipc::test_register_interest(late);
        for event in [3, 5, 1] {
            let msg = receive_interest(wake, late_registration);
            assert_eq!(u64::from_ne_bytes(msg[48..56].try_into().unwrap()), 0xab);
            assert_eq!(u32::from_ne_bytes(msg[112..116].try_into().unwrap()), kMessagePlatformEventBase + event);
        }
        assert_eq!(ipc::port_deallocate(late_registration), 0);
        assert!(power_already_on(shared()));
        let retry = open_user_client(ServiceKind::Platform, 0, 10).unwrap();
        assert_eq!(external_method(retry, &power(&[1]), &mut resp), kIOReturnSuccess);
        assert_eq!(close_user_client(retry), kIOReturnSuccess);
        assert_eq!(external_method(plat, &power(&[1]), &mut resp), kIOReturnSuccess);
        assert_eq!(ipc::receive_into(wake, 0, empty.as_mut_ptr() as u64, 256, &mut 0), ipc::MACH_RCV_TIMED_OUT as u64);

        // A different task cannot reuse the result. If NAS drops, even the
        // original task must reach the worker before the next link report.
        let owner = ipc::current_task();
        let peer = ipc::task_create_for_spawn(45, owner);
        assert!(peer >= 0);
        ipc::become_task(peer);
        assert!(!power_already_on(shared()));
        ipc::become_task(owner);
        ipc::task_destroy(peer, 45);
        handle_host_message(WIRE_BB_STATE, &[0; 8]);
        assert_eq!(external_method(plat, &power(&[1]), &mut resp), kIOReturnSuccess);
        assert!(!power_already_on(shared()));
        handle_host_message(WIRE_BB_STATE, &[1, 0, 0, 0, 3, 0, 0, 0]);
        for event in [3, 5, 1] {
            let msg = receive_interest(wake, registration);
            assert_eq!(u32::from_ne_bytes(msg[112..116].try_into().unwrap()), kMessagePlatformEventBase + event);
        }

        // Older callers receive an explicit refusal without any request reaching the modem bridge.
        assert_eq!(
            external_method(
                plat,
                &MethodRequest {
                    selector: SEL_ONEIOS_QUERY_EUICC,
                    scalars: &[1],
                    scalar_out_count: 3,
                    ..Default::default()
                },
                &mut resp
            ),
            kIOReturnUnsupported
        );

        // 2. Control client open/close/readLogsAsync.
        let ctrl = open_user_client(ServiceKind::Control, 0, 11).unwrap();
        assert_eq!(
            external_method(ctrl, &MethodRequest { selector: 0, ..Default::default() }, &mut resp),
            kIOReturnSuccess
        );
        assert_eq!(
            external_method(ctrl, &MethodRequest { selector: 2, ..Default::default() }, &mut resp),
            kIOReturnNotReady
        );
        assert_eq!(
            external_method(ctrl, &MethodRequest { selector: 2, async_port: 0x7002, ..Default::default() }, &mut resp),
            kIOReturnSuccess
        );

        // 3. QMUX1 async read queued BEFORE write -> host echoes -> guest buffer filled & Mach completion delivered!
        let q1 = open_user_client(ServiceKind::Interface(OB_BB_IF_QMUX1), 0, 12).unwrap();
        assert_eq!(
            external_method(q1, &MethodRequest { selector: 0, scalars: &[0], ..Default::default() }, &mut resp),
            kIOReturnSuccess
        );

        // PCITransport waits for both direction callbacks before posting reads. Exercise
        // kernel_send and copyout, including the ID and size gates in the 24B156 dispatcher.
        crate::proc::init_first(1);
        let port = ipc::port_allocate(1);
        for direction in [0, 1] {
            let start = MethodRequest {
                selector: 7,
                scalars: &[direction],
                async_port: port,
                async_ref: [0, 0x1_1234_5678, 0x2_0000_0000 + direction, 0, 0, 0, 0, 0],
                async_ref_count: 3,
                ..Default::default()
            };
            let invalid = MethodRequest { async_port: 0x7fff_ffff, ..start.clone() };
            assert_eq!(external_method(q1, &invalid, &mut resp), kIOReturnIPCError);
            assert_eq!(external_method(q1, &start, &mut resp), kIOReturnSuccess);
            let mut msg = [0u8; 256];
            let mut size = 0;
            assert_eq!(ipc::receive_into(port, 0, msg.as_mut_ptr() as u64, 256, &mut size), 0);
            let word = |off: usize| u32::from_ne_bytes(msg[off..off + 4].try_into().unwrap());
            assert_eq!((size, word(4), word(8), word(12)), (100, 100, 0, port));
            assert_eq!((word(20), word(24), word(28)), (53, 4, 150));
            assert_eq!(&msg[40..48], &start.async_ref[1].to_ne_bytes());
            assert_eq!(&msg[48..56], &start.async_ref[2].to_ne_bytes());
            assert_eq!(word(96), 0);
        }

        // Capture data completions from the caller and the proxy thread, in either order.
        let (mach_tx, mach_rx) = mpsc::channel::<(u32, Vec<u8>)>();
        *TEST_MACH_SINK.lock().unwrap() = Some(Box::new(move |port, msg| {
            let _ = mach_tx.send((port, msg.to_vec()));
        }));
        let mut rx_guest_buf = [0u8; 64];
        let mut read_req = MethodRequest {
            selector: 3,
            scalars: &[rx_guest_buf.as_mut_ptr() as usize as u64, rx_guest_buf.len() as u64],
            async_port: 0x7010,
            async_ref: [0, 0x1111, 0x2222, 0, 0, 0, 0, 0],
            async_ref_count: 3,
            ..Default::default()
        };
        assert_eq!(external_method(q1, &read_req, &mut resp), kIOReturnSuccess);

        let qmux1_frame = [0x01u8, 11, 0, 0x00, 0x00, 0x00, 0x00, 0x01, 0x21, 0x00, 0x00, 0x00];
        let write_req = MethodRequest {
            selector: 2,
            scalars: &[qmux1_frame.as_ptr() as usize as u64, qmux1_frame.len() as u64],
            async_port: 0x7011,
            async_ref: [0, 0x3333, 0x4444, 0, 0, 0, 0, 0],
            async_ref_count: 3,
            ..Default::default()
        };
        assert_eq!(external_method(q1, &write_req, &mut resp), kIOReturnSuccess);

        // Receive both async completions (write completion on 0x7011 and read completion on 0x7010).
        let mut got_write = false;
        let mut got_read = false;
        for _ in 0..2 {
            let (port, msg) = mach_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(msg.len(), 108);
            assert_eq!(&msg[20..24], &53u32.to_ne_bytes());
            let arg0 = u64::from_ne_bytes(msg[100..108].try_into().unwrap());
            let status = i32::from_ne_bytes(msg[96..100].try_into().unwrap());
            assert_eq!(status, kIOReturnSuccess);
            assert_eq!(arg0, qmux1_frame.len() as u64);
            if port == 0x7011 {
                got_write = true;
            } else if port == 0x7010 {
                got_read = true;
            }
        }
        assert!(got_write && got_read);
        assert_eq!(rx_guest_buf[0], 0x01);
        assert_eq!(rx_guest_buf[3], 0x80); // echoed with service flag set
        assert_eq!(&rx_guest_buf[4..12], &qmux1_frame[4..12]);

        // 4. QMUX2 with mapped IODataQueue + notification port!
        let q2 = open_user_client(ServiceKind::Interface(OB_BB_IF_QMUX2), 0, 13).unwrap();
        let (q_addr, q_sz) = map_memory(q2, 0).unwrap();
        assert_eq!(q_sz, kBasebandQueueBytes as u64);
        assert_eq!(register_notification_port(q2, 0, 0x7020), kIOReturnSuccess);
        assert_eq!(
            external_method(q2, &MethodRequest { selector: 0, ..Default::default() }, &mut resp),
            kIOReturnSuccess
        );

        let qmux2_frame = [0x01u8, 12, 0, 0x00, 0x02, 0x01, 0x00, 0x03, 0x00, 0x23, 0x00, 0x00, 0x00];
        assert_eq!(
            external_method(
                q2,
                &MethodRequest { selector: 2, struct_in: &qmux2_frame, ..Default::default() },
                &mut resp
            ),
            kIOReturnSuccess
        );
        // Host reply is enqueued into QMUX2's IODataQueue and wakes port 0x7020!
        let (wake_port, wake_msg) = mach_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(wake_port, 0x7020);
        assert_eq!(wake_msg.len(), 24);
        let mut ring_out = [0u8; 64];
        // SAFETY: `q_addr` is live until `close_user_client(q2)`.
        let rlen = unsafe { BasebandDataQueue::dequeue(q_addr as usize as *mut u8, &mut ring_out) }.unwrap().unwrap();
        assert_eq!(rlen, qmux2_frame.len());
        assert_eq!(ring_out[3], 0x80);
        assert_eq!(ring_out[4], 0x02); // DMS service

        // 5. AbortChannelAsync cancels pending reads on QMUX1 with kIOReturnAborted.
        read_req.async_port = 0x7012;
        assert_eq!(external_method(q1, &read_req, &mut resp), kIOReturnSuccess);
        assert_eq!(
            external_method(
                q1,
                &MethodRequest {
                    selector: 6,
                    scalars: &[0],
                    async_port: 0x7013,
                    async_ref: [0, 0x5555, 0x6666, 0, 0, 0, 0, 0],
                    async_ref_count: 3,
                    ..Default::default()
                },
                &mut resp
            ),
            kIOReturnSuccess
        );
        let (p_aborted, m_aborted) = mach_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(p_aborted, 0x7012);
        assert_eq!(i32::from_ne_bytes(m_aborted[96..100].try_into().unwrap()), kIOReturnAborted);
        let (p_done, m_done) = mach_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(p_done, 0x7013);
        assert_eq!(i32::from_ne_bytes(m_done[96..100].try_into().unwrap()), kIOReturnSuccess);

        // 6. PDP IPv4 packet round-trip over OB_BB_PACKET (pdp_ip0, unit 0).
        let mut ipv4 = [0u8; 20];
        ipv4[0] = 0x45;
        ipv4[3] = 20;
        assert_eq!(send_pdp_packet(0, &ipv4), Ok(()));
        // Send an RPC barrier right after so the proxy has processed the echoed packet without any sleep.
        let mut barrier_resp = MethodResponse::default();
        assert_eq!(
            external_method(
                plat,
                &MethodRequest {
                    selector: SEL_ONEIOS_SET_RADIO_POWER,
                    scalars: &[1],
                    scalar_out_count: 1,
                    ..Default::default()
                },
                &mut barrier_resp
            ),
            kIOReturnSuccess
        );
        assert_eq!(recv_pdp_packet(0).as_deref(), Some(&ipv4[..]));

        // Power-off retires the acknowledgement even while a QMUX owner
        // keeps NAS up. NAS recovery alone cannot restart the platform.
        assert_eq!(external_method(plat, &power(&[0]), &mut resp), kIOReturnSuccess);
        assert!(!power_acknowledged(shared()));
        assert!(!power_already_on(shared()));
        handle_host_message(WIRE_BB_STATE, &[0; 8]);
        handle_host_message(WIRE_BB_STATE, &[1, 0, 0, 0, 3, 0, 0, 0]);
        assert_eq!(
            external_method(plat, &MethodRequest { selector: 0, ..Default::default() }, &mut resp),
            kIOReturnUnsupported
        );
        assert_eq!(ipc::receive_into(wake, 0, empty.as_mut_ptr() as u64, 256, &mut 0), ipc::MACH_RCV_TIMED_OUT as u64);

        // 7. Clean close & proxy shutdown.
        assert_eq!(
            external_method(
                plat,
                &MethodRequest { selector: SEL_ONEIOS_SET_RADIO_POWER, scalars: &[0], ..Default::default() },
                &mut resp
            ),
            kIOReturnSuccess
        );
        let powered_down = ipc::test_register_interest(add_interest(ServiceKind::Platform, 10, wake, &interest_refs));
        assert_eq!(ipc::receive_into(wake, 0, empty.as_mut_ptr() as u64, 256, &mut 0), ipc::MACH_RCV_TIMED_OUT as u64);
        assert_eq!(ipc::port_deallocate(powered_down), 0);
        assert_eq!(ipc::port_deallocate(registration), 0);
        assert_eq!(close_user_client(q1), kIOReturnSuccess);
        assert_eq!(close_user_client(q2), kIOReturnSuccess);
        assert_eq!(close_user_client(ctrl), kIOReturnSuccess);
        assert_eq!(close_user_client(plat), kIOReturnSuccess);

        stop_test_proxy();
        let (opened, power_requests) = srv_handle.join().unwrap();
        // Original off/on, NAS recovery, explicit extension barrier, then both off calls.
        assert_eq!(power_requests, [0, 1, 1, 1, 0, 0]);
        assert!(opened.contains(&OB_BB_IF_QMUX1));
        assert!(opened.contains(&OB_BB_IF_QMUX2));
        *TEST_MACH_SINK.lock().unwrap() = None;
        let _ = std::fs::remove_file(&sock_str);
    }

    #[test]
    fn device_node_stat_and_qmux1_open_roundtrip() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(is_device_path(kDevBaseband));
        assert!(is_device_path(kDevQmux1));
        assert!(is_device_path(kDevQmux2));
        assert!(!is_device_path(c"/dev/null"));

        // SAFETY: POD zeroed stat populated by stat_device.
        let mut st: libc::stat = unsafe { zeroed() };
        assert!(stat_device(kDevQmux1, &mut st));
        assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFCHR);

        let sock_str = unique_sock("dev");
        let _ = std::fs::remove_file(&sock_str);
        let listener = UnixListener::bind(&sock_str).unwrap();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut framer = WireFramer::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 {
                    break;
                }
                for (kind, payload) in framer.feed(&buf[..n]) {
                    if kind == WIRE_BB_DATA {
                        let mut reply = payload;
                        if reply.len() >= 8 {
                            reply[7] |= 0x80;
                        }
                        let _ = s.write_all(&encode_wire_frame(WIRE_BB_DATA, &reply).unwrap());
                    }
                }
            }
        });

        let _socket = test_socket(&sock_str);
        let open_res = handle_device_open(kDevQmux1, 0);
        assert_eq!(open_res.err, 0);
        let fd = open_res.v0 as c_int;
        assert!(fd >= 0);

        let frame = [0x01u8, 11, 0, 0x00, 0x00, 0x00, 0x00, 0x01, 0x21, 0x00, 0x00, 0x00];
        // SAFETY: valid open socketpair fd returned by handle_device_open.
        let wn = unsafe { libc::write(fd, frame.as_ptr().cast(), frame.len()) };
        assert_eq!(wn, frame.len() as isize);

        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: poll(2) with 3-second timeout on valid open fd.
        assert_eq!(unsafe { libc::poll(&raw mut pfd, 1, 3000) }, 1);
        let mut rx = [0u8; 64];
        // SAFETY: reads echoed QMUX1 frame from valid open fd.
        let rn = unsafe { libc::read(fd, rx.as_mut_ptr().cast(), rx.len()) };
        assert_eq!(rn, frame.len() as isize);
        assert_eq!(rx[3], 0x80);

        close_device_fd(fd);
        // SAFETY: closes guest end of socketpair so dev_proxy_loop exits cleanly.
        unsafe { libc::close(fd) };
        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock_str);
    }

    #[test]
    fn nas_updates_bootstage_without_reporting_pci_completion_errors() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        reset_after_fork();

        let _ipc_guard = shm::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        init_test_session();
        let wake = ipc::port_allocate(1);
        let key = add_interest(ServiceKind::Control, 42, wake, &[0; 8]);
        assert_ne!(key, 0);
        let registration = ipc::test_register_interest(key);
        let empty = || {
            let mut buf = [0u8; 256];
            assert_eq!(
                ipc::receive_into(wake, 0, buf.as_mut_ptr() as u64, 256, &mut 0),
                ipc::MACH_RCV_TIMED_OUT as u64
            );
        };

        let wire_state = |link: u32, stage: u32| -> [u8; 8] {
            let mut b = [0u8; 8];
            b[0..4].copy_from_slice(&link.to_le_bytes());
            b[4..8].copy_from_slice(&stage.to_le_bytes());
            b
        };

        // 1. Real xnuhost initial connect sends `{ link: 0, stage: 0 }` before `qmux1` opens.
        // `bootstage()` MUST remain `kStageAMSS (3)` and emit NO spurious control event.
        handle_host_message(WIRE_BB_STATE, &wire_state(OB_BB_LINK_DOWN, OB_BB_STAGE_DOWN));
        assert_eq!(bootstage(), kStageAMSS);
        assert!(!link_up());
        empty();

        // 2. Host opens `qmux1` and reports `{ link: 1, stage: 3 }` (AMSS mission mode).
        handle_host_message(WIRE_BB_STATE, &wire_state(OB_BB_LINK_UP, OB_BB_STAGE_AMSS));
        assert_eq!(bootstage(), kStageAMSS);
        assert!(link_up());
        empty();
        // Boot 37 matched PCI control after NAS was already up and power acknowledged.
        acknowledge_power(shared());
        let late = ipc::test_register_interest(add_interest(ServiceKind::Control, 42, wake, &[9; 8]));
        empty();
        assert_eq!(ipc::port_deallocate(late), 0);
        handle_host_message(WIRE_BB_STATE, &wire_state(OB_BB_LINK_UP, OB_BB_STAGE_AMSS));
        empty();

        // 3. A real post-up modem drop clears bootstage without inventing an ABP error.
        handle_host_message(WIRE_BB_STATE, &wire_state(OB_BB_LINK_DOWN, OB_BB_STAGE_DOWN));
        assert_eq!(bootstage(), OB_BB_STAGE_DOWN);
        assert!(!link_up());
        empty();

        handle_host_message(WIRE_BB_STATE, &wire_state(OB_BB_LINK_DOWN, OB_BB_STAGE_DOWN));
        empty();

        // 4. Modem comes back `{ link: 1, stage: 3 }` -> restores `bootstage`.
        handle_host_message(WIRE_BB_STATE, &wire_state(OB_BB_LINK_UP, OB_BB_STAGE_AMSS));
        assert_eq!(bootstage(), kStageAMSS);
        assert!(link_up());
        empty();
        handle_host_message(WIRE_BB_STATE, &wire_state(OB_BB_LINK_UP, OB_BB_STAGE_AMSS));
        empty();

        // The registration remains live. An explicitly supplied error of kind zero must pass through.
        let mut error = [0u8; 24];
        error[8..16].copy_from_slice(&0x1234u64.to_le_bytes());
        dispatch_interest(ServiceKind::Control, kMessageControlEvent, &error);
        let msg = receive_interest(wake, registration);
        assert_eq!(u32::from_ne_bytes(msg[112..116].try_into().unwrap()), 0xe3ff_8100);
        assert_eq!(&msg[116..], &error);
        empty();
        assert_eq!(ipc::port_deallocate(registration), 0);
    }

    #[test]
    fn mobilegestalt_cache_sync_invalidates_once_and_reinvalidates_on_change() {
        let root = std::env::temp_dir().join(format!(
            "oneios-bb-mg-{}-{}",
            std::process::id(),
            NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let fixed_cache = root.join(MOBILEGESTALT_CACHE_REL);
        let uuid_cache = root.join(
            "private/var/containers/Shared/SystemGroup/11111111-2222-3333-4444-555555555555/Library/Caches/com.apple.MobileGestalt.plist",
        );
        std::fs::create_dir_all(fixed_cache.parent().unwrap()).unwrap();
        std::fs::create_dir_all(uuid_cache.parent().unwrap()).unwrap();
        std::fs::write(&fixed_cache, b"stale-fixed").unwrap();
        std::fs::write(&uuid_cache, b"stale-uuid").unwrap();

        let props = DtBasebandProps::default_v54ap();
        assert!(sync_mobilegestalt_cache_in_root(&root, true, &props));
        assert!(!fixed_cache.exists());
        assert!(!uuid_cache.exists());
        assert!(root.join(MOBILEGESTALT_MARKER_REL).exists());

        // Subsequent boot with unchanged baseband state/identity keeps the newly built cache.
        std::fs::write(&fixed_cache, b"fresh-cellular").unwrap();
        assert!(!sync_mobilegestalt_cache_in_root(&root, true, &props));
        assert!(fixed_cache.exists());

        // Toggling baseband availability invalidates again.
        assert!(sync_mobilegestalt_cache_in_root(&root, false, &props));
        assert!(!fixed_cache.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cellular_jobs_follow_bridge_availability_and_preserve_explicit_overrides() {
        let root = std::env::temp_dir().join(format!(
            "oneios-bb-cc-{}-{}",
            std::process::id(),
            NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let plist = root.join(LAUNCHD_DISABLED_PLIST_REL);
        std::fs::create_dir_all(plist.parent().unwrap()).unwrap();
        let xml = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<plist version=\"1.0\">\n<dict>\n",
            "\t<key>com.apple.CommCenter</key>\n\t<true/>\n",
            "\t<key>com.apple.CommCenterMobileHelper</key>\n\t<true/>\n",
            "\t<key>com.apple.telephonyutilities.callservicesd</key>\n\t<true/>\n",
            "\t<key>com.apple.nfcd</key>\n\t<true/>\n",
            "</dict>\n</plist>\n",
        );
        std::fs::write(&plist, xml).unwrap();
        assert!(!sync_cellular_jobs(&root, false, false));
        assert!(sync_cellular_jobs(&root, false, true));
        let offline = std::fs::read_to_string(&plist).unwrap();
        assert!(offline.contains("<key>com.apple.WirelessRadioManager</key>\n\t<true/>"));
        assert!(offline.contains("<key>com.apple.CommCenter</key>\n\t<true/>"));
        assert!(!sync_cellular_jobs(&root, false, true));
        assert!(sync_cellular_jobs(&root, true, true));
        let updated = std::fs::read_to_string(&plist).unwrap();
        assert!(!updated.contains("WirelessRadioManager"));
        assert!(!root.join(RADIO_MANAGER_MARKER).exists());
        assert!(updated.contains("<key>com.apple.CommCenter</key>\n\t<false/>"));
        assert!(updated.contains("<key>com.apple.CommCenterMobileHelper</key>\n\t<false/>"));
        assert!(updated.contains("<key>com.apple.telephonyutilities.callservicesd</key>\n\t<false/>"));
        assert!(updated.contains("<key>com.apple.nfcd</key>\n\t<true/>"));
        // Idempotent second call.
        assert!(!sync_cellular_jobs(&root, true, true));
        assert!(sync_cellular_jobs(&root, false, true));
        assert!(sync_cellular_jobs(&root, false, false));
        assert_eq!(std::fs::read_to_string(&plist).unwrap(), updated);
        for value in ["<true/>", "<false/>"] {
            let explicit =
                updated.replace("</dict>", &format!("<key>com.apple.WirelessRadioManager</key>{value}</dict>"));
            std::fs::write(&plist, &explicit).unwrap();
            assert!(!sync_cellular_jobs(&root, false, true));
            assert!(!sync_cellular_jobs(&root, true, true));
            assert_eq!(std::fs::read_to_string(&plist).unwrap(), explicit);
        }

        // Binary plist must never be corrupted.
        let bplist = b"bplist00\x01\x02com.apple.CommCenter";
        std::fs::write(&plist, bplist).unwrap();
        assert!(!sync_cellular_jobs(&root, false, true));
        assert!(!sync_cellular_jobs(&root, true, true));
        assert_eq!(std::fs::read(&plist).unwrap(), bplist);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn preboot_tracks_registry_and_real_host_version_and_preserves_other_files() {
        let root = std::env::temp_dir().join(format!(
            "oneios-preboot-{}-{}",
            std::process::id(),
            NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let mut props = DtBasebandProps::default_v54ap();
        let registry = b"registry for first boot";
        assert!(prepare_preboot(&root, registry, &props).is_err());
        props.firmware_version = Some("1.50.01".into());
        assert!(prepare_preboot(&root, registry, &props).is_err());
        assert!(!root.join("private").exists());
        props.firmware_version = Some("S928BXXU4AYB1".into());
        let digest = prepare_preboot(&root, registry, &props).unwrap();
        // MSUDataAccessor uses %02X per byte. BootControllerLegacy checks the directory.
        let key = digest.iter().map(|byte| format!("{byte:02X}")).collect::<String>();
        let dir = root.join("private/preboot").join(key).join("usr/local/standalone/firmware/Baseband/Mav25");
        let file = dir.join("oneios-boot.manifest");
        let manifest = std::fs::read_to_string(&file).unwrap();
        assert_eq!(Sha384::digest(&manifest)[..], digest);
        assert!(manifest.contains("firmware-owner=Android\nbaseband-version=S928BXXU4AYB1\n"));
        assert!(manifest.contains(&format!("registry-sha384={:X}", Sha384::digest(registry))));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(prepare_preboot(&root, registry, &props).unwrap(), digest);
        assert_ne!(prepare_preboot(&root, b"updated registry", &props).unwrap(), digest);
        props.firmware_version = Some("S928BXXS6EZJ1".into());
        assert_ne!(prepare_preboot(&root, registry, &props).unwrap(), digest);
        props.firmware_version = Some("S928BXXU4AYB1".into());
        std::fs::write(&file, b"other content").unwrap();
        assert!(prepare_preboot(&root, registry, &props).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"other content");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn preboot_does_not_follow_guest_symlinks() {
        let root = std::env::temp_dir().join(format!(
            "oneios-preboot-link-{}-{}",
            std::process::id(),
            NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(root.join("private")).unwrap();
        let outside = root.join("other");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("private/preboot")).unwrap();
        let mut props = DtBasebandProps::default_v54ap();
        props.firmware_version = Some("S928BXXU4AYB1".into());
        assert!(prepare_preboot(&root, b"registry", &props).is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn identity_baseband_props_v54ap_defaults_and_overrides() {
        let root = std::env::temp_dir().join(format!(
            "oneios-bb-id-{}-{}",
            std::process::id(),
            NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let defs = load_identity_baseband_props(&root);
        assert_eq!(defs.chipset, "mav25");
        assert_eq!(defs.compatible, "baseband,n41");
        assert_eq!(defs.chip_id, 0x0026_20e1);
        assert_eq!(defs.class, 3);
        assert_eq!(defs.imeisv, 14);
        assert_eq!(defs.smc_thermal_report_version, 2);
        assert_eq!(defs.backpowering_pin_count, 0);
        assert_eq!(defs.default_options, 4);
        assert_eq!(defs.firmware_version, None);

        let id_path = root.join("System/Library/Caches/idroid/identity");
        std::fs::create_dir_all(id_path.parent().unwrap()).unwrap();
        std::fs::write(
            &id_path,
            "product=iPhone18,2\nbaseband_chipset=mav25\nbaseband_chip_id=0x002620e1\nbaseband_version=S928BXXU4AYB1\n",
        )
        .unwrap();
        let loaded = load_identity_baseband_props(&root);
        assert_eq!(loaded.chipset, "mav25");
        assert_eq!(loaded.chip_id, 0x0026_20e1);
        assert_eq!(loaded.firmware_version.as_deref(), Some("S928BXXU4AYB1"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
