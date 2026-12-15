// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest-side Bluetooth H4 HCI transport for `ikernel`.
//!
//! Supports BOTH:
//! 1. iOS 27 `bluetoothd` (`BM3UART`) Skywalk kernel-pipe transport:
//!    - `/dev/btwake`
//!    - `socket(PF_SYSTEM, SOCK_STREAM|SOCK_DGRAM, SYSPROTO_CONTROL)`
//!    - `ioctl(CTLIOCGINFO, "com.apple.uart.sk.bluetooth")` -> [`kCtlSkId`]
//!    - `connect(sockaddr_ctl { sc_family = AF_SYSTEM, sc_id = kCtlSkId })`
//!    - `setsockopt`/`getsockopt` (and `ioctl` fallback) for `IOAOSSKYSETCHANNELSPEC` (`0x800c5414`),
//!      `SK_GET_SPEC` (`0x400c5413`), `IOAOSSKYGETCHANNELUUID` (`0x40105412`), `TIOCSETA` (`0x80487414`),
//!      `TIOCGETA` (`0x40487413`)
//!    - Darwin Skywalk syscalls `__channel_open` (`510`), `__channel_get_info` (`511`), `__channel_sync` (`512`),
//!      `__channel_get_opt` (`513`), `__channel_set_opt` (`514`) with exact XNU `xnu-12377`/`24B156`
//!      `__user_channel_schema` (`CSM_CURRENT_VERSION = 19`), `__user_channel_ring`, `__slot_desc`, and
//!      `__user_packet` / `__user_buflet` shared-memory layout (both non-UPP slot mode and UPP packet-pool mode).
//! 2. Legacy serial H4 device nodes (`/dev/cu.bluetooth`, `/dev/uart.bluetooth`, `/dev/bt-hci`) and
//!    `com.apple.uart.bluetooth`.
//!
//! Both transports talk to xnuhost's `<scratch>/bt.sock` H4 HCI server
//! (`runtime/xnuhost/src/ikernel_host/bt_link.rs`, which lazily opens Android's native Bluetooth HIDL/AIDL HAL and
//! cleanly closes it on client disconnect so One UI always regains Bluetooth).
//!
//! The HCI shim mirrors `drivers/bluetooth/oneios_bt_h4.c`: Apple/Broadcom vendor-specific commands (`OGF 0x3f`)
//! are answered locally with `Command Complete (status 0)` so they never reach Qualcomm WCN785x; Broadcom
//! `0xfce2` sub-op `0x1e` (AirDrop/Continuity duplicate-filter bypass) clears `Filter_Duplicates` on
//! `0x200c`/`0x2042`; `0x0c6d` clears `Simultaneous_LE_Host`; `0x1002` / `0x0c6d` / `0x2007` events are normalized.

use core::ffi::{c_char, c_int, c_void, CStr};
use core::mem::{offset_of, size_of, zeroed, MaybeUninit};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::darwin as d;
use crate::global::{cbuf, copy_cstr, Global};
use crate::lock::{Hold, Lock};
use crate::path;
use crate::sys::errno;
use crate::trap::Sys;
use crate::vm;

/// Primary POSIX serial H4 device node checked by `bluetoothd`.
pub const kCuDevice: &CStr = c"/dev/cu.bluetooth";
/// Alternate UART H4 device node.
pub const kUartDevice: &CStr = c"/dev/uart.bluetooth";
/// Wake GPIO stub node opened by `bluetoothd`'s POSIX UART driver.
pub const kWakeDevice: &CStr = c"/dev/btwake";
/// Direct H4 alias node.
pub const kHciDevice: &CStr = c"/dev/bt-hci";

/// Kernel control names used by iOS `bluetoothd`.
pub const kCtlUartName: &[u8] = b"com.apple.uart.bluetooth";
pub const kCtlSkName: &[u8] = b"com.apple.uart.sk.bluetooth";
/// Fixed `CTLIOCGINFO` control id assigned to `com.apple.uart.bluetooth`.
pub const kCtlUartId: u32 = 0x4254_0001;
/// Fixed `CTLIOCGINFO` control id assigned to `com.apple.uart.sk.bluetooth`.
pub const kCtlSkId: u32 = 0x4254_0002;

/// Environment override injected into `/usr/sbin/bluetoothd` (matching `0087-bluetoothd-hci-transport.patch`)
/// so VM power init (`transport-encoding = 10`) passes while HCI traffic routes over H4/POSIX
/// (`/dev/btwake` + `com.apple.uart.sk.bluetooth` Skywalk kernel pipe) instead of internal BTVC simulation.
pub const kBtEnv: &CStr = c"BT_HCI_TRANSPORT=H4:POSIX";

/// Reported UART line speed (3 Mbps, matching `OBT_LINE_SPEED`).
pub const kLineSpeed: u64 = 3_000_000;
/// `transport-encoding` published in `IODeviceTree:/bluetooth` so `bluetoothd` passes VM power init.
pub const kTransportEncodingVm: u32 = 10;
/// Locally-administered fallback BD_ADDR when `<scratch>/bt.mac` is absent.
pub const kFallbackMac: [u8; 6] = [0x02, 0xd2, 0x7a, 0x00, 0x00, 0x02];

// H4 packet indicators.
pub const H4_COMMAND: u8 = 0x01;
pub const H4_ACL: u8 = 0x02;
pub const H4_SCO: u8 = 0x03;
pub const H4_EVENT: u8 = 0x04;
pub const H4_ISO: u8 = 0x05;

// Qualcomm in-band sleep bytes (ignored between H4 packets).
const IBS_WAKE_ACK: u8 = 0xfa;
const IBS_SLEEP_IND: u8 = 0xfe;

pub const H4_MAX_FRAME: usize = 4096;

// Darwin arm64 ioctl numbers for TTY / serial HCI devices.
pub const TIOCGETA: u32 = 0x4048_7413;
pub const TIOCSETA: u32 = 0x8048_7414;
pub const TIOCSETAW: u32 = 0x8048_7415;
pub const TIOCSETAF: u32 = 0x8048_7416;
pub const TIOCEXCL: u32 = 0x2000_740d;
pub const TIOCNXCL: u32 = 0x2000_740e;
pub const TIOCFLUSH: u32 = 0x8004_7410;
pub const TIOCMGET: u32 = 0x4004_746a;
pub const TIOCMSET: u32 = 0x8004_746d;
pub const TIOCSDTR: u32 = 0x2000_7479;
pub const TIOCCDTR: u32 = 0x2000_7478;
pub const FIONBIO: u32 = 0x8004_667e;
pub const FIOASYNC: u32 = 0x8004_667d;
pub const FIONREAD: u32 = 0x4004_667f;

// `com.apple.uart.sk.bluetooth` kernel-control options (matching `drivers/bluetooth/oneios_bt_sk.c`).
pub const SK_SET_SPEC: u32 = 0x800c_5414; // IOAOSSKYSETCHANNELSPEC: [buf_size, tx_slots, rx_slots]
pub const SK_GET_SPEC: u32 = 0x400c_5413;
pub const SK_GET_UUID: u32 = 0x4010_5412; // IOAOSSKYGETCHANNELUUID: uuid_t (16 bytes)
pub const SK_SET_TERMIOS: u32 = TIOCSETA;
pub const SK_GET_TERMIOS: u32 = TIOCGETA;

const DARWIN_AF_SYSTEM: u8 = 32;
const DARWIN_SYSPROTO_CONTROL: c_int = 2;
const SK_INTERNAL_FD_MIN: c_int = 900;
const SK_RX_QUEUE_MAX: usize = 512;
const SK_TX_QUEUE_MAX: usize = 512;
const SK_INIT_TRACE_MAX: usize = 20;

// Darwin TIOCM_* bits (DTR | RTS | CTS | CD | DSR).
const TIOCM_ONLINE: u32 = 0x0002 | 0x0004 | 0x0020 | 0x0040 | 0x0100;

// ---- Darwin Skywalk ABI constants & structs (verified against XNU 12377 & iOS 27.2.1 24B156 libsystem_kernel) -------

pub const CSM_CURRENT_VERSION: u32 = 19;
pub const CSM_ACTIVE: u32 = 1u32 << 31;

pub const CR_KIND_RX: u16 = 0;
pub const CR_KIND_TX: u16 = 1;
pub const CR_KIND_ALLOC: u16 = 2;
pub const CR_KIND_FREE: u16 = 3;

pub const SD_IDX_VALID: u16 = 0x0001;
pub const OBJ_IDX_NONE: u32 = u32::MAX;
pub const QUM_F_FINALIZED: u16 = 0x0001;

pub const NEXUS_TYPE_KERNEL_PIPE: u32 = 1;
pub const NEXUS_META_TYPE_PACKET: u32 = 2;
pub const NEXUS_META_SUBTYPE_RAW: u32 = 2;
pub const NEXUS_PORT_KERNEL_PIPE_CLIENT: u16 = 0;

pub const NXPF_USER_CHANNEL: u32 = 0x0002;
pub const NXPCAP_USER_PACKET_POOL: u32 = 0x0002;
pub const NXPCAP_USER_CHANNEL: u32 = 0x0004;

pub const CHANNEL_INIT_CURRENT_VERSION: u32 = 1;
pub const CHANNEL_RING_ID_ANY: u32 = u32::MAX;

pub const CHMODE_USER_PACKET_POOL: u32 = 0x0000_0008;
pub const CHMODE_DEFUNCT_OK: u32 = 0x0000_0010;
pub const CHMODE_FILTER: u32 = 0x0000_0020;
pub const CHMODE_EVENT_RING: u32 = 0x0000_0040;
pub const CHMODE_LOW_LATENCY: u32 = 0x0000_0080;
pub const CHMODE_EXCLUSIVE: u32 = 0x0000_0200;

pub const CHANNEL_SYNC_TX: u32 = 0;
pub const CHANNEL_SYNC_RX: u32 = 1;
pub const CHANNEL_SYNC_UPP: u32 = 2;

pub const CHANNEL_SYNCF_ALLOC: u32 = 0x01;
pub const CHANNEL_SYNCF_FREE: u32 = 0x02;
pub const CHANNEL_SYNCF_PURGE: u32 = 0x04;
pub const CHANNEL_SYNCF_ALLOC_BUF: u32 = 0x08;
pub const CHANNEL_SYNCF_LARGE_ALLOC: u32 = 0x10;

pub const CHOPT_TX_LOWAT_THRESH: u32 = 1;
pub const CHOPT_RX_LOWAT_THRESH: u32 = 2;
pub const CHOPT_IF_ADV_CONF: u32 = 3;

/// Fixed non-zero per-process metadata redzone cookie (matching XNU's `sk_md_redzone_cookie`, cached once in
/// `libsystem_kernel.dylib`'s static `__os_ch_md_redzone_cookie`).
pub const SK_MD_REDZONE_COOKIE: u64 = 0x534b_574b_4254_4348;
/// Metadata stride per packet object (`16`-byte preamble + `160`-byte `__user_packet` rounded to 64-byte alignment).
pub const SK_MD_OBJ_SIZE: u16 = 256;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChEvThresh {
    pub cet_unit: u32,
    pub cet_value: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ChInit {
    pub ci_version: u32,
    pub ci_ch_mode: u32,
    pub ci_ch_ring_id: u32,
    pub ci_nx_port: u16,
    pub ci_nx_uuid: [u8; 16],
    pub ci_key: u64,
    pub ci_key_len: u32,
    pub ci_align: u32,
    pub ci_tx_lowat: ChEvThresh,
    pub ci_rx_lowat: ChEvThresh,
    pub ci_guard: u64,
}

#[repr(C, align(64))]
#[derive(Clone, Copy, Debug)]
pub struct NxprovParams {
    pub nxp_name: [u8; 64],
    pub nxp_namelen: u32,
    pub nxp_type: u32,
    pub nxp_md_type: u32,
    pub nxp_md_subtype: u32,
    pub nxp_flags: u32,
    pub nxp_format: u32,
    pub nxp_tx_rings: u32,
    pub nxp_rx_rings: u32,
    pub nxp_tx_slots: u32,
    pub nxp_rx_slots: u32,
    pub nxp_buf_size: u32,
    pub nxp_meta_size: u32,
    pub nxp_stats_size: u32,
    pub nxp_pipes: u32,
    pub nxp_extensions: u32,
    pub nxp_mhints: u32,
    pub nxp_ifindex: u32,
    pub nxp_flowadv_max: u32,
    pub nxp_qmap: u32,
    pub nxp_capabilities: u32,
    pub nxp_nexusadv_size: u32,
    pub nxp_max_frags: u32,
    pub nxp_reject_on_close: u32,
    pub nxp_large_buf_size: u32,
}

#[repr(C, align(64))]
#[derive(Clone, Copy, Debug)]
pub struct ChInfo {
    pub cinfo_ch_id: [u8; 16],
    pub cinfo_ch_mode: u32,
    pub cinfo_ch_ring_id: u32,
    pub cinfo_nxprov_params: NxprovParams,
    pub cinfo_nx_uuid: [u8; 16],
    pub cinfo_nx_port: u16,
    pub cinfo_num_bufs: u32,
    pub cinfo_mem_map_size: u64,
    pub cinfo_mem_base: u64,
    pub cinfo_schema_offset: u64,
    pub cinfo_first_tx_ring: u32,
    pub cinfo_last_tx_ring: u32,
    pub cinfo_first_rx_ring: u32,
    pub cinfo_last_rx_ring: u32,
    pub cinfo_tx_lowat: ChEvThresh,
    pub cinfo_rx_lowat: ChEvThresh,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UserChannelSchemaHdr {
    pub csm_ver: u32,
    pub csm_flags: u32,
    pub csm_kern_name: [u8; 256],
    pub csm_kern_uuid: [u8; 16],
    pub csm_upp_buf_inuse: u64,
    pub csm_upp_buf_total: u64,
    pub csm_tx_rings: u32,
    pub csm_rx_rings: u32,
    pub csm_allocator_ring_pairs: u32,
    pub csm_num_event_rings: u32,
    pub csm_large_buf_alloc_rings: u32,
    pub csm_flowadv_max: u32,
    pub csm_flowadv_ofs: u64,
    pub csm_md_redzone_cookie: u64,
    pub csm_md_type: u32,
    pub csm_md_subtype: u32,
    pub csm_stats_ofs: u64,
    pub csm_stats_type: u32,
    pub _pad_stats: u32,
    pub csm_nexusadv_ofs: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RingOfs {
    pub ring_off: u64,
    pub sd_off: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UserChannelRing {
    pub ring_head: u32,
    pub ring_tail: u32,
    pub ring_khead: u32,
    pub ring_num_slots: u32,
    pub ring_def_buf_size: u32,
    pub ring_large_buf_size: u32,
    pub ring_md_size: u16,
    pub ring_bft_size: u16,
    pub ring_id: u16,
    pub ring_kind: u16,
    pub ring_def_buf_base: u64,
    pub ring_large_buf_base: u64,
    pub ring_md_base: u64,
    pub ring_sd_base: u64,
    pub ring_bft_base: u64,
    pub ring_sync_time: u64,
    pub ring_notify_time: u64,
    pub ring_alloc_ws: u32,
    pub ring_alloc_buf_ws: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UserSlotDesc {
    pub sd_md_idx: u32,
    pub sd_flags: u16,
    pub sd_len: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MetadataPreamble {
    pub mdp_redzone: u64,
    pub mdp_idx: u32,
    pub mdp_type: u16,
    pub mdp_subtype: u16,
}

#[repr(C, packed)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UserBuflet {
    pub nbft_addr: u64,
    pub baddr: u64,
    pub bft_idx: u32,
    pub bidx: u32,
    pub nbft_idx: u32,
    pub dlim: u32,
    pub doff: u32,
    pub dlen: u32,
    pub flag: u16,
}

#[repr(C, align(8))]
#[derive(Clone, Copy, Debug)]
pub struct UserQuantum {
    pub flow_id: [u8; 16],
    pub qum_len: u32,
    pub qum_svc_class: u32,
    pub qum_qflags: u16,
    pub qum_pad: [u16; 3],
    pub qum_buf: UserBuflet,
    pub qum_usecnt: u16,
    pub _pad: [u8; 4],
}

#[repr(C, align(8))]
#[derive(Clone, Copy, Debug)]
pub struct UserPacket {
    pub pkt_qum: UserQuantum,
    pub pkt_link_flags: u16,
    pub pkt_headroom: u8,
    pub pkt_l2_len: u8,
    pub pkt_csum_flags: u32,
    pub pkt_csum_data: u32,
    pub pkt_comp_gencnt: u32,
    pub pkt_trace_id: u32,
    pub pkt_aggr_type: u8,
    pub pkt_seg_cnt: u8,
    pub pkt_proto_seg_sz: u16,
    pub pkt_pflags: u64,
    pub pkt_opt_token: [u8; 16],
    pub pkt_opt_expire_ts: u64,
    pub pkt_opt_tx_time: u64,
    pub pkt_opt_vlan_tag: u16,
    pub pkt_opt_token_len: u16,
    pub pkt_opt_token_type: u8,
    pub pkt_opt_expiry_action: u8,
    pub pkt_opt_app_type: u8,
    pub pkt_opt_app_metadata: u8,
    pub pkt_bufs_max: u16,
    pub pkt_bufs_cnt: u16,
    pub _pad: [u8; 4],
}

// Compile-time ABI layout assertions verified against XNU 12377 headers & iOS 27.2.1 (24B156) libsystem_kernel.dylib.
const _: () = {
    assert!(size_of::<ChEvThresh>() == 8);
    assert!(size_of::<ChInit>() == 72);
    assert!(offset_of!(ChInit, ci_nx_port) == 12);
    assert!(offset_of!(ChInit, ci_nx_uuid) == 14);
    assert!(offset_of!(ChInit, ci_key) == 32);
    assert!(offset_of!(ChInit, ci_guard) == 64);

    assert!(size_of::<NxprovParams>() == 192);
    assert!(offset_of!(NxprovParams, nxp_max_frags) == 148);
    assert!(size_of::<ChInfo>() == 384);
    assert!(offset_of!(ChInfo, cinfo_nxprov_params) == 64);
    assert!(offset_of!(ChInfo, cinfo_nxprov_params) + offset_of!(NxprovParams, nxp_max_frags) == 212);
    assert!(offset_of!(ChInfo, cinfo_nx_uuid) == 256);
    assert!(offset_of!(ChInfo, cinfo_mem_map_size) == 280);
    assert!(offset_of!(ChInfo, cinfo_mem_base) == 288);
    assert!(offset_of!(ChInfo, cinfo_schema_offset) == 296);
    assert!(offset_of!(ChInfo, cinfo_first_tx_ring) == 304);
    assert!(offset_of!(ChInfo, cinfo_last_rx_ring) == 316);

    assert!(size_of::<UserChannelSchemaHdr>() == 368);
    assert!(offset_of!(UserChannelSchemaHdr, csm_ver) == 0);
    assert!(offset_of!(UserChannelSchemaHdr, csm_flags) == 4);
    assert!(offset_of!(UserChannelSchemaHdr, csm_tx_rings) == 296);
    assert!(offset_of!(UserChannelSchemaHdr, csm_md_redzone_cookie) == 328);
    assert!(offset_of!(UserChannelSchemaHdr, csm_md_type) == 336);
    assert!(offset_of!(UserChannelSchemaHdr, csm_md_subtype) == 340);
    assert!(offset_of!(UserChannelSchemaHdr, csm_nexusadv_ofs) == 360);
    assert!(size_of::<RingOfs>() == 16);

    assert!(size_of::<UserChannelRing>() == 96);
    assert!(offset_of!(UserChannelRing, ring_def_buf_base) == 32);
    assert!(offset_of!(UserChannelRing, ring_large_buf_base) == 40);
    assert!(offset_of!(UserChannelRing, ring_md_base) == 48);
    assert!(offset_of!(UserChannelRing, ring_sd_base) == 56);
    assert!(offset_of!(UserChannelRing, ring_bft_base) == 64);

    assert!(size_of::<UserSlotDesc>() == 8);
    assert!(size_of::<MetadataPreamble>() == 16);
    assert!(size_of::<UserBuflet>() == 42);
    assert!(size_of::<UserQuantum>() == 80);
    assert!(offset_of!(UserQuantum, qum_len) == 16);
    assert!(offset_of!(UserQuantum, qum_qflags) == 24);
    assert!(offset_of!(UserQuantum, qum_buf) == 32);
    assert!(size_of::<UserPacket>() == 160);
    assert!(offset_of!(UserPacket, pkt_headroom) == 82);
    assert!(offset_of!(UserPacket, pkt_l2_len) == 83);
    assert!(offset_of!(UserPacket, pkt_pflags) == 104);
    assert!(offset_of!(UserPacket, pkt_opt_expire_ts) == 128);
    assert!(offset_of!(UserPacket, pkt_opt_token_len) == 146);
    assert!(offset_of!(UserPacket, pkt_bufs_max) == 152);
    assert!(offset_of!(UserPacket, pkt_bufs_cnt) == 154);
    assert!(size_of::<MetadataPreamble>() + size_of::<UserPacket>() <= SK_MD_OBJ_SIZE as usize);
};

/// Darwin arm64 `struct termios` (72 bytes, matching `bsd.rs` `DarwinTermios`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DarwinBtTermios {
    pub iflag: u64,
    pub oflag: u64,
    pub cflag: u64,
    pub lflag: u64,
    pub cc: [u8; 20],
    pub pad: [u8; 4],
    pub ispeed: u64,
    pub ospeed: u64,
}

const _: () = assert!(size_of::<DarwinBtTermios>() == 72);

impl Default for DarwinBtTermios {
    fn default() -> Self {
        let mut cc = [0xffu8; 20];
        cc[16] = 1; // VMIN = 1
        cc[17] = 0; // VTIME = 0
        Self {
            iflag: 0,
            oflag: 0,
            // CS8 (0x300) | CREAD (0x800) | CLOCAL (0x8000) | CRTS_IFLOW (0x10000) | CCTS_OFLOW (0x20000)
            cflag: 0x0003_8b00,
            lflag: 0,
            cc,
            pad: [0; 4],
            ispeed: kLineSpeed,
            ospeed: kLineSpeed,
        }
    }
}

// ---- H4 stream framer & iOS 27 HCI shim (pure, unit-tested) ---------------------------------------------------------

pub const fn h4_header_len(kind: u8) -> usize {
    match kind {
        H4_COMMAND | H4_SCO => 4,
        H4_ACL | H4_ISO => 5,
        H4_EVENT => 3,
        _ => 0,
    }
}

fn h4_payload_len(hdr: &[u8]) -> Option<usize> {
    let kind = *hdr.first()?;
    let need = h4_header_len(kind);
    if need == 0 || hdr.len() < need {
        return None;
    }
    let len = match kind {
        H4_COMMAND | H4_SCO => usize::from(hdr[3]),
        H4_EVENT => usize::from(hdr[2]),
        H4_ACL => usize::from(u16::from_le_bytes([hdr[3], hdr[4]])),
        H4_ISO => usize::from(u16::from_le_bytes([hdr[3], hdr[4]]) & 0x3fff),
        _ => return None,
    };
    Some(len)
}

/// Incremental H4 byte-stream framer.
#[derive(Debug, Default)]
pub struct H4Framer {
    buf: Vec<u8>,
    header_len: usize,
    total_len: usize,
}

impl H4Framer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.header_len = 0;
        self.total_len = 0;
    }

    /// Pushes one byte into the framer. Returns `Some(complete_h4_frame)` (including the leading H4 indicator)
    /// when a full frame finishes.
    pub fn push(&mut self, byte: u8) -> Option<Vec<u8>> {
        if self.buf.is_empty() {
            if (IBS_WAKE_ACK..=IBS_SLEEP_IND).contains(&byte) {
                return None;
            }
            let hlen = h4_header_len(byte);
            if hlen == 0 {
                return None;
            }
            self.header_len = hlen;
            self.total_len = hlen;
        }
        self.buf.push(byte);
        if self.buf.len() == self.header_len {
            let Some(plen) = h4_payload_len(&self.buf) else {
                self.reset();
                return None;
            };
            let total = self.header_len.saturating_add(plen);
            if total > H4_MAX_FRAME {
                self.reset();
                return None;
            }
            self.total_len = total;
        }
        if self.buf.len() == self.total_len {
            let frame = core::mem::take(&mut self.buf);
            self.header_len = 0;
            self.total_len = 0;
            return Some(frame);
        }
        None
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for &b in bytes {
            if let Some(frame) = self.push(b) {
                out.push(frame);
            }
        }
        out
    }
}

/// Broadcom VSCs answered with status 0 in legacy (non-BTVC) mode.
const LEGACY_OK_VSC: &[u16] = &[
    0xfc01, 0xfc18, 0xfc1c, 0xfc1e, 0xfc27, 0xfc2e, 0xfc45, 0xfc4c, 0xfc4e, 0xfc6d, 0xfd3c, 0xfce9, 0xfce2, 0xfd48,
    0xfd47,
];

/// Per-connection HCI shim mirroring `drivers/bluetooth/oneios_bt_h4.c`.
#[derive(Debug)]
pub struct HciShim {
    /// Answer every OGF `0x3f` VSC with a 7-byte `Command Complete (status 0)` (BTVC/VM mode for iOS 27).
    pub vsc_empty: bool,
    pub mask_known: bool,
    pub err_rd: bool,
    pub err_wr: bool,
    /// Set by Broadcom VSC `0xfce2` sub-op `0x1e` (AirDrop/Continuity duplicate-filter bypass); cleared by `0x0c03`.
    pub dup_bypass: bool,
}

impl Default for HciShim {
    fn default() -> Self {
        Self { vsc_empty: true, mask_known: false, err_rd: false, err_wr: false, dup_bypass: false }
    }
}

impl HciShim {
    /// Returns a synthetic H4 Event frame (`0x04 0x0e ...`) if `cmd` must be answered locally instead of forwarded
    /// to the phone's Qualcomm/Exynos Bluetooth HAL.
    pub fn local_answer(&mut self, cmd: &[u8]) -> Option<Vec<u8>> {
        if cmd.len() < 4 || cmd[0] != H4_COMMAND || usize::from(cmd[3]) + 4 != cmd.len() {
            return None;
        }
        let op = u16::from_le_bytes([cmd[1], cmd[2]]);
        if op == 0x0c03 {
            self.dup_bypass = false;
            return None;
        }
        if op == 0xfce2 && cmd.len() >= 12 && cmd[4] == 0x1e {
            self.dup_bypass = (cmd[8] | cmd[9] | cmd[10] | cmd[11]) != 0;
        }

        let mut status = 0u8;
        let len = if (op >> 10) == 0x3f && self.vsc_empty {
            7usize
        } else if (op >> 10) == 0x3f {
            status = if LEGACY_OK_VSC.contains(&op) { 0x00 } else { 0x01 };
            15usize
        } else if op == 0x204a {
            8usize
        } else if self.mask_known && ((op == 0x0c5a && !self.err_rd) || (op == 0x0c5b && !self.err_wr)) {
            if op == 0x0c5a {
                8usize
            } else {
                7usize
            }
        } else {
            return None;
        };

        let mut ev = vec![0u8; len];
        ev[0] = H4_EVENT;
        ev[1] = 0x0e;
        ev[2] = (len - 3) as u8;
        ev[3] = 1;
        ev[4] = cmd[1];
        ev[5] = cmd[2];
        ev[6] = status;
        if len == 15 && cmd.len() > 4 {
            ev[7] = cmd[4];
        }
        Some(ev)
    }

    /// Applies host->controller HCI command fixes in place before forwarding to `<scratch>/bt.sock`.
    pub fn fix_command(&self, cmd: &mut [u8]) -> bool {
        if cmd.len() < 4 || cmd[0] != H4_COMMAND {
            return false;
        }
        let op = u16::from_le_bytes([cmd[1], cmd[2]]);
        // 0x0c6d Write_LE_Host_Support: Simultaneous_LE_Host must be 0x00 since BT Core 4.1.
        if op == 0x0c6d && cmd.len() >= 6 && cmd[3] >= 2 && cmd[5] != 0 {
            cmd[5] = 0;
            return true;
        }
        // Clear Filter_Duplicates on LE Set [Extended] Scan Enable while AirDrop dup-bypass is active.
        if self.dup_bypass && (op == 0x200c || op == 0x2042) && cmd.len() >= 6 && cmd[3] >= 2 && cmd[5] != 0 {
            cmd[5] = 0;
            return true;
        }
        false
    }

    /// Applies controller->host HCI event fixes in place before delivering to `bluetoothd`.
    pub fn fix_event(&mut self, ev: &mut [u8]) -> bool {
        let mut changed = false;
        if ev.len() < 7 || ev[0] != H4_EVENT || ev[1] != 0x0e || usize::from(ev[2]) + 3 != ev.len() {
            return false;
        }
        let op = u16::from_le_bytes([ev[4], ev[5]]);
        // 0x1002 Read_Local_Supported_Commands (7 + 64 bytes): expose Erroneous Data Reporting bits (handled locally).
        if op == 0x1002 && ev.len() == 7 + 64 && ev[6] == 0 {
            self.err_rd = (ev[7 + 18] & 0x04) != 0;
            self.err_wr = (ev[7 + 18] & 0x08) != 0;
            self.mask_known = true;
            ev[7 + 18] |= 0x0c;
            changed = true;
        }
        // Normalize non-fatal init command rejections that otherwise abort bluetoothd startup.
        if ev[6] != 0 && (op == 0x0c6d || (op == 0x2007 && ev[6] == 0x0c)) {
            ev[6] = 0;
            if op == 0x2007 && ev.len() >= 8 {
                ev[7] = 0;
            }
            changed = true;
        }
        changed
    }
}

// ---- Guest pointer & mapping helpers --------------------------------------------------------------------------------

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

unsafe fn map_skywalk_region(size: u64) -> Option<(u64, u64)> {
    let map_size = vm::round_up(size);
    #[cfg(not(test))]
    {
        let mut addr: u64 = 0;
        let kr =
            vm::map_anon(&mut addr, map_size, 0, 1 /* VM_FLAGS_ANYWHERE */, libc::PROT_READ | libc::PROT_WRITE);
        if kr == 0 && addr != 0 {
            Some((addr, map_size))
        } else {
            None
        }
    }
    #[cfg(test)]
    {
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                map_size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED || p.is_null() {
            None
        } else {
            Some((p as usize as u64, map_size))
        }
    }
}

unsafe fn unmap_skywalk_region(addr: u64, map_size: u64) {
    if addr == 0 || map_size == 0 {
        return;
    }
    #[cfg(not(test))]
    {
        vm::release(addr, map_size);
    }
    #[cfg(test)]
    {
        unsafe {
            libc::munmap(addr as usize as *mut c_void, map_size as usize);
        }
    }
}

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime writes into stack timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec as u64)
}

fn move_fd_high(fd: c_int) -> c_int {
    if fd < 0 {
        return -1;
    }
    // SAFETY: duplicates fd above guest low-fd space and closes the original.
    unsafe {
        let hi = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, SK_INTERNAL_FD_MIN);
        if hi >= 0 {
            libc::close(fd);
            hi
        } else {
            fd
        }
    }
}

fn make_high_eventfd() -> c_int {
    // SAFETY: creates a fresh non-blocking CLOEXEC eventfd.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return -1;
    }
    move_fd_high(fd)
}

fn wake_eventfd(fd: c_int) {
    if fd < 0 {
        return;
    }
    let one: u64 = 1;
    // SAFETY: writes 8 bytes to a valid eventfd.
    let _ = unsafe { libc::write(fd, ptr::from_ref(&one).cast(), 8) };
}

fn drain_eventfd(fd: c_int) {
    if fd < 0 {
        return;
    }
    let mut val: u64 = 0;
    // SAFETY: reads 8 bytes from a non-blocking eventfd.
    let _ = unsafe { libc::read(fd, ptr::from_mut(&mut val).cast(), 8) };
}

fn format_uuid_cstr(u: &[u8; 16]) -> [u8; 37] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 37];
    let mut p = 0usize;
    for (i, &b) in u.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out[p] = b'-';
            p += 1;
        }
        out[p] = HEX[(b >> 4) as usize];
        out[p + 1] = HEX[(b & 0x0f) as usize];
        p += 2;
    }
    out[36] = 0;
    out
}

const fn align64(v: u64) -> u64 {
    (v + 63) & !63
}

// ---- Socket path, MAC file, and tracked serial BT fd state ----------------------------------------------------------

static G_SOCKET_LOCK: Lock = Lock::new();
static G_SOCKET_PATH: Global<[u8; path::kMax]> = Global::new([0; path::kMax]);

/// Sets the host `bt.sock` path explicitly (from `--bt-socket PATH`).
pub fn set_socket(sock: &CStr) {
    let _hold = Hold::new(&G_SOCKET_LOCK);
    // SAFETY: guarded by G_SOCKET_LOCK.
    unsafe { copy_cstr(&mut *G_SOCKET_PATH.get(), sock.to_bytes()) };
}

/// Resolves the host `bt.sock` path into `out`: explicit `--bt-socket`, else `<scratch>/bt.sock`, else `<root>/../bt.sock`.
pub fn socket_path(out: &mut [u8; path::kMax]) -> bool {
    {
        let _hold = Hold::new(&G_SOCKET_LOCK);
        // SAFETY: guarded by G_SOCKET_LOCK.
        let explicit = unsafe { cbuf(&*G_SOCKET_PATH.get()) };
        if !explicit.to_bytes().is_empty() {
            copy_cstr(out, explicit.to_bytes());
            return true;
        }
    }
    // `path::shm_dir()` is `<scratch>/shm` (or `<root>/../shm`). Its parent is `<scratch>`.
    let shm = path::shm_dir().to_bytes();
    if let Some(slash) = shm.iter().rposition(|&b| b == b'/') {
        let mut buf = Vec::with_capacity(slash + 16);
        buf.extend_from_slice(&shm[..slash]);
        buf.extend_from_slice(b"/bt.sock");
        if buf.len() < out.len() {
            copy_cstr(out, &buf);
            return true;
        }
    }
    let root = path::root().to_bytes();
    if let Some(slash) = root.iter().rposition(|&b| b == b'/') {
        let mut buf = Vec::with_capacity(slash + 16);
        buf.extend_from_slice(&root[..slash]);
        buf.extend_from_slice(b"/bt.sock");
        if buf.len() < out.len() {
            copy_cstr(out, &buf);
            return true;
        }
    }
    false
}

/// Reads the 6-byte raw BD_ADDR written by xnuhost (`<bt.sock dir>/bt.mac`). Returns `false` if unavailable.
pub fn read_mac(out: &mut [u8; 6]) -> bool {
    let mut sock = [0u8; path::kMax];
    if !socket_path(&mut sock) {
        return false;
    }
    let s = cbuf(&sock).to_bytes();
    let Some(slash) = s.iter().rposition(|&b| b == b'/') else {
        return false;
    };
    let mut mac_path = [0u8; path::kMax];
    let mut tmp = Vec::with_capacity(slash + 16);
    tmp.extend_from_slice(&s[..slash]);
    tmp.extend_from_slice(b"/bt.mac");
    if tmp.len() >= mac_path.len() {
        return false;
    }
    copy_cstr(&mut mac_path, &tmp);
    // SAFETY: reads up to 6 bytes from a NUL-terminated path.
    unsafe {
        let fd = libc::open(cbuf(&mac_path).as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return false;
        }
        let mut raw = [0u8; 6];
        let n = libc::read(fd, raw.as_mut_ptr().cast(), 6);
        libc::close(fd);
        if n == 6 && raw != [0u8; 6] {
            *out = raw;
            return true;
        }
    }
    false
}

/// True when xnuhost's `bt.sock` exists on the filesystem.
pub fn is_available() -> bool {
    let mut sock = [0u8; path::kMax];
    if !socket_path(&mut sock) {
        return false;
    }
    // SAFETY: access(F_OK) on NUL-terminated path.
    unsafe { libc::access(cbuf(&sock).as_ptr(), libc::F_OK) == 0 }
}

pub fn is_device_path(host_path: &CStr) -> bool {
    matches!(host_path.to_bytes(), b"/dev/cu.bluetooth" | b"/dev/uart.bluetooth" | b"/dev/btwake" | b"/dev/bt-hci")
}

pub fn is_wake_path(host_path: &CStr) -> bool {
    host_path.to_bytes() == b"/dev/btwake"
}

pub fn is_bluetoothd(gpath: &CStr) -> bool {
    let b = gpath.to_bytes();
    b == b"/usr/sbin/bluetoothd" || b.rsplit(|&c| c == b'/').next() == Some(b"bluetoothd")
}

/// Populates a character-device `stat` for `/dev/cu.bluetooth`, `/dev/uart.bluetooth`, `/dev/btwake`, `/dev/bt-hci`.
pub fn stat_device(host_path: &CStr, st: &mut libc::stat) -> bool {
    let minor: u64 = match host_path.to_bytes() {
        b"/dev/uart.bluetooth" => 0,
        b"/dev/cu.bluetooth" => 1,
        b"/dev/btwake" => 2,
        b"/dev/bt-hci" => 3,
        _ => return false,
    };
    *st = unsafe { zeroed() };
    st.st_mode = libc::S_IFCHR | 0o666;
    st.st_nlink = 1;
    st.st_ino = 0x410 + minor;
    st.st_rdev = (0x10 << 8) | minor;
    st.st_blksize = 4096;
    true
}

/// Connects to `sock_path` (`AF_UNIX`, `SOCK_STREAM`, same-UID verified) and returns the connected host fd.
fn connect_bt_sock(sock_path: &CStr) -> Result<c_int, c_int> {
    // SAFETY: standard Unix socket connect + SO_PEERCRED UID verification.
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
        let host_fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if host_fd < 0 {
            return Err(d::err(errno()));
        }
        let addr_len = (offset_of!(libc::sockaddr_un, sun_path) + bytes.len()) as libc::socklen_t;
        if libc::connect(host_fd, ptr::from_ref(&addr).cast(), addr_len) != 0 {
            let e = d::err(errno());
            libc::close(host_fd);
            return Err(e);
        }
        let mut cred: libc::ucred = zeroed();
        let mut cred_len = size_of::<libc::ucred>() as libc::socklen_t;
        if libc::getsockopt(
            host_fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            ptr::from_mut(&mut cred).cast(),
            &mut cred_len,
        ) != 0
            || cred.uid != libc::getuid()
        {
            libc::close(host_fd);
            return Err(d::EACCES_);
        }
        Ok(host_fd)
    }
}

#[derive(Clone, Copy)]
struct BtFdEntry {
    fd: c_int,
    termios: DarwinBtTermios,
}

static BT_FDS_LOCK: Lock = Lock::new();
static BT_FDS: Global<Vec<BtFdEntry>> = Global::new(Vec::new());
static BT_FD_COUNT: AtomicUsize = AtomicUsize::new(0);

fn register_fd(fd: c_int) {
    let _hold = Hold::new(&BT_FDS_LOCK);
    // SAFETY: guarded by BT_FDS_LOCK.
    unsafe {
        let v = &mut *BT_FDS.get();
        v.retain(|e| e.fd != fd);
        v.push(BtFdEntry { fd, termios: DarwinBtTermios::default() });
        BT_FD_COUNT.store(v.len(), Ordering::Release);
    }
}

/// Fast check whether `fd` is an active guest serial Bluetooth HCI descriptor.
pub fn is_bt_fd(fd: c_int) -> bool {
    if BT_FD_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let _hold = Hold::new(&BT_FDS_LOCK);
    // SAFETY: guarded by BT_FDS_LOCK.
    unsafe { (*BT_FDS.get()).iter().any(|e| e.fd == fd) }
}

// ---- iOS 27 `com.apple.uart.sk.bluetooth` kernel control + Skywalk kernel-pipe channel ------------------------------

fn track_active_handles(handles: &mut Vec<u16>, frame: &[u8]) {
    if frame.len() < 3 || frame[0] != H4_EVENT || usize::from(frame[2]) + 3 != frame.len() {
        return;
    }
    match frame[1] {
        // Connection Complete (0x03): status[3], handle[4..6]
        0x03 if frame.len() >= 6 && frame[3] == 0x00 => {
            let h = u16::from_le_bytes([frame[4], frame[5]]) & 0x0fff;
            if !handles.contains(&h) {
                handles.push(h);
            }
        }
        // Disconnection Complete (0x05): status[3], handle[4..6]
        0x05 if frame.len() >= 6 && frame[3] == 0x00 => {
            let h = u16::from_le_bytes([frame[4], frame[5]]) & 0x0fff;
            handles.retain(|&x| x != h);
        }
        // LE Meta (0x3e): LE Connection Complete (0x01), Enhanced (0x0a), Enhanced v2 (0x29)
        0x3e if frame.len() >= 7 && matches!(frame[3], 0x01 | 0x0a | 0x29) && frame[4] == 0x00 => {
            let h = u16::from_le_bytes([frame[5], frame[6]]) & 0x0fff;
            if !handles.contains(&h) {
                handles.push(h);
            }
        }
        _ => {}
    }
}

fn format_h4_event_tag(frame: &[u8]) -> String {
    match frame[1] {
        0x0e if frame.len() >= 7 => {
            let op = u16::from_le_bytes([frame[4], frame[5]]);
            format!("cc:{op:04x}={:02x}", frame[6])
        }
        0x0f if frame.len() >= 7 => {
            let op = u16::from_le_bytes([frame[5], frame[6]]);
            format!("cs:{op:04x}={:02x}", frame[3])
        }
        0x3e if frame.len() >= 4 => format!("le:{:02x}", frame[3]),
        event => format!("ev:{event:02x}"),
    }
}

struct SkShared {
    shim: HciShim,
    tx_framer: H4Framer,
    tx_queue: VecDeque<Vec<u8>>,
    rx_queue: VecDeque<(Vec<u8>, bool)>, // frame bytes and whether this is the first fragment
    active_handles: Vec<u16>,
    defunct: bool,
    wake_wr: c_int, // write end of socketpair (high fd); -1 once closed
    tx_cmds: u64,
    local_answers: u64,
    rx_frames: u64,
    rx_slots_published: u64,
    sync_tx_calls: u64,
    sync_rx_calls: u64,
    diag_acl_dropped: u64,
    version_logged: bool,
    init_logged: bool,
    cmd_trace: Vec<String>,
    ev_trace: Vec<String>,
}

impl SkShared {
    fn new(wake_wr: c_int) -> Self {
        Self {
            shim: HciShim::default(),
            tx_framer: H4Framer::new(),
            tx_queue: VecDeque::new(),
            rx_queue: VecDeque::new(),
            active_handles: Vec::new(),
            defunct: false,
            wake_wr,
            tx_cmds: 0,
            local_answers: 0,
            rx_frames: 0,
            rx_slots_published: 0,
            sync_tx_calls: 0,
            sync_rx_calls: 0,
            diag_acl_dropped: 0,
            version_logged: false,
            init_logged: false,
            cmd_trace: Vec::with_capacity(SK_INIT_TRACE_MAX),
            ev_trace: Vec::with_capacity(SK_INIT_TRACE_MAX),
        }
    }

    fn record_tx_locked(&mut self, frame: &[u8], local: bool) {
        if frame.first().copied() == Some(H4_COMMAND) && frame.len() >= 3 {
            let op = u16::from_le_bytes([frame[1], frame[2]]);
            self.tx_cmds += 1;
            if local {
                self.local_answers += 1;
            }
            if op == 0x0c03 {
                self.active_handles.clear();
            }
            if self.cmd_trace.len() < SK_INIT_TRACE_MAX {
                let suffix = if local { "*" } else { "" };
                self.cmd_trace.push(format!("{op:04x}{suffix}"));
            }
        }
    }

    fn push_rx(&mut self, frame: Vec<u8>) {
        // Belt-and-suspenders: drop unsolicited controller diagnostic ACL packets on inactive handles
        // (e.g. WCN785x handle 0x0000 / 0x0edc) before they ever enter bluetoothd's Skywalk RX ring.
        if frame.first().copied() == Some(H4_ACL) && frame.len() >= 5 {
            let handle = u16::from_le_bytes([frame[1], frame[2]]) & 0x0fff;
            if !self.active_handles.contains(&handle) {
                self.diag_acl_dropped += 1;
                return;
            }
        }
        if frame.first().copied() == Some(H4_EVENT) {
            track_active_handles(&mut self.active_handles, &frame);
        }
        if self.rx_queue.len() >= SK_RX_QUEUE_MAX {
            self.rx_queue.pop_front();
        }
        self.rx_queue.push_back((frame, true));
    }

    fn signal_rx_locked(&mut self) {
        if self.wake_wr >= 0 {
            let b = [1u8];
            // SAFETY: non-blocking notification on the open socketpair.
            unsafe { libc::send(self.wake_wr, b.as_ptr().cast(), 1, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
        }
    }

    fn clear_rx_locked(&self, chan_fd: c_int) {
        let mut sink = 0u8;
        // SAFETY: this socket carries one notification byte, refreshed under the channel lock.
        unsafe { libc::recv(chan_fd, (&raw mut sink).cast(), 1, libc::MSG_DONTWAIT) };
    }

    fn format_summary_cstrs(&self) -> (Vec<u8>, Vec<u8>) {
        let mut cmds = self.cmd_trace.join(",").into_bytes();
        cmds.push(0);
        let mut evs = self.ev_trace.join(",").into_bytes();
        evs.push(0);
        (cmds, evs)
    }

    fn log_summary(&self, phase: &CStr) {
        let (cmds, evs) = self.format_summary_cstrs();
        logf!(
            "ikernel: bt: sk %s (tx=%llu local=%llu rx=%llu rx_slots=%llu pending=%zu sync_tx=%llu sync_rx=%llu diag_acl_dropped=%llu cmds=[%s] evs=[%s])",
            phase.as_ptr(), self.tx_cmds, self.local_answers, self.rx_frames, self.rx_slots_published,
            self.rx_queue.len(), self.sync_tx_calls, self.sync_rx_calls, self.diag_acl_dropped,
            cmds.as_ptr(), evs.as_ptr(),
        );
    }

    fn close_wake_wr_locked(&mut self) {
        if self.wake_wr >= 0 {
            let fd = self.wake_wr;
            self.wake_wr = -1;
            // SAFETY: closing peer end delivers EPOLLHUP / EV_EOF to any kevent/poll waiter on chan_fd.
            unsafe { libc::close(fd) };
        }
    }
}

struct SkProxyArgs {
    host_fd: c_int,
    tx_wake: c_int,
    stop_fd: c_int,
    stopped: Arc<AtomicBool>,
    shared: Arc<Mutex<SkShared>>,
}

fn sk_proxy_loop(args: SkProxyArgs) {
    let mut rx_framer = H4Framer::new();
    let mut read_buf = [0u8; 4096];
    let mut cur_tx: Vec<u8> = Vec::new();
    let mut cur_tx_off: usize = 0;

    while !args.stopped.load(Ordering::Acquire) {
        if cur_tx_off >= cur_tx.len() {
            cur_tx.clear();
            cur_tx_off = 0;
            let mut st = args.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(next) = st.tx_queue.pop_front() {
                cur_tx = next;
            }
        }

        let mut host_events = libc::POLLIN;
        if cur_tx_off < cur_tx.len() {
            host_events |= libc::POLLOUT;
        }

        let mut fds = [
            libc::pollfd { fd: args.host_fd, events: host_events, revents: 0 },
            libc::pollfd { fd: args.tx_wake, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: args.stop_fd, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: blocks in poll(2) until host controller sends data, guest queues TX, or stop fires.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 3, -1) };
        if r < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            break;
        }
        if fds[2].revents != 0 || args.stopped.load(Ordering::Acquire) {
            break;
        }
        if fds[1].revents != 0 {
            drain_eventfd(args.tx_wake);
        }

        // Non-blocking write of queued H4 TX bytes to bt.sock.
        if fds[0].revents & libc::POLLOUT != 0 && cur_tx_off < cur_tx.len() {
            // SAFETY: non-blocking send on open stream socket.
            let n = unsafe {
                libc::send(
                    args.host_fd,
                    cur_tx[cur_tx_off..].as_ptr().cast(),
                    cur_tx.len() - cur_tx_off,
                    libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
                )
            };
            if n > 0 {
                cur_tx_off += n as usize;
            } else if n < 0 {
                let e = errno();
                if e != libc::EAGAIN && e != libc::EWOULDBLOCK && e != libc::EINTR {
                    break;
                }
            } else {
                break;
            }
        }

        // Non-blocking read of H4 RX bytes from bt.sock.
        if fds[0].revents & libc::POLLIN != 0 {
            // SAFETY: non-blocking read into stack buffer.
            let n = unsafe { libc::read(args.host_fd, read_buf.as_mut_ptr().cast(), read_buf.len()) };
            if n > 0 {
                let frames = rx_framer.feed(&read_buf[..n as usize]);
                if !frames.is_empty() {
                    {
                        let mut st = args.shared.lock().unwrap_or_else(|e| e.into_inner());
                        for mut frame in frames {
                            st.shim.fix_event(&mut frame);
                            st.push_rx(frame);
                        }
                    }
                    let _hold = Hold::new(&SK_LOCK);
                    // SAFETY: guarded by SK_LOCK. A removed channel's mapping cannot be accessed here.
                    if let Some(ch) =
                        unsafe { &mut *SK_CHANNELS.get() }.iter_mut().find(|ch| Arc::ptr_eq(&ch.shared, &args.shared))
                    {
                        ch.publish_rx(false);
                    }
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

    // Mark defunct and close host_fd immediately so bt_link.rs sends HCI_Reset and releases Android's BT HAL.
    {
        let mut st = args.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.defunct = true;
        if !st.init_logged {
            st.log_summary(c"closed");
        }
        st.close_wake_wr_locked();
    }
    // SAFETY: closes proxy-owned descriptors.
    unsafe {
        libc::close(args.host_fd);
        libc::close(args.tx_wake);
        libc::close(args.stop_fd);
    }
}

extern "C" fn sk_proxy_entry(arg: *mut c_void) -> *mut c_void {
    // SAFETY: arg was Box::into_raw(Box::new(SkProxyArgs { .. })) in spawn_sk_proxy.
    let args = unsafe { Box::from_raw(arg.cast::<SkProxyArgs>()) };
    sk_proxy_loop(*args);
    ptr::null_mut()
}

fn spawn_sk_proxy(args: SkProxyArgs) -> Option<libc::pthread_t> {
    let raw = Box::into_raw(Box::new(args)).cast::<c_void>();
    // SAFETY: spawns a joinable host thread (signals::create_host_thread masks guest SIGSYS handling).
    unsafe {
        let mut tid = MaybeUninit::<libc::pthread_t>::uninit();
        #[cfg(not(test))]
        let rc = crate::signals::create_host_thread(tid.as_mut_ptr(), ptr::null(), sk_proxy_entry, raw);
        #[cfg(test)]
        let rc = libc::pthread_create(tid.as_mut_ptr(), ptr::null(), sk_proxy_entry, raw);
        if rc != 0 {
            drop(Box::from_raw(raw.cast::<SkProxyArgs>()));
            None
        } else {
            Some(tid.assume_init())
        }
    }
}

struct SkChannel {
    chan_fd: c_int,
    uuid: [u8; 16],
    upp: bool,
    buf_size: u32,
    tx_slots: u32,
    rx_slots: u32,
    af_slots: u32,
    num_pkts: u32,
    mem_base: u64,
    mem_map_size: u64,
    tx_ring_off: u64,
    rx_ring_off: u64,
    alloc_ring_off: u64,
    free_ring_off: u64,
    tx_sd_off: u64,
    rx_sd_off: u64,
    alloc_sd_off: u64,
    free_sd_off: u64,
    md_region_off: u64,
    buf_region_off: u64,
    free_pool: VecDeque<u32>, // UPP kernel-owned free packet indices
    cinfo: ChInfo,
    tx_wake: c_int, // duplicated high fd kept for channel_sync(TX); closed on shutdown
    stop_fd: c_int, // duplicated high fd kept for shutdown; closed on shutdown
    stopped: Arc<AtomicBool>,
    shared: Arc<Mutex<SkShared>>,
    proxy_tid: Option<libc::pthread_t>,
}

impl SkChannel {
    #[inline]
    unsafe fn schema_ptr(&self) -> *mut UserChannelSchemaHdr {
        self.mem_base as usize as *mut UserChannelSchemaHdr
    }

    #[inline]
    unsafe fn ring_ptr(&self, off: u64) -> *mut UserChannelRing {
        (self.mem_base + off) as usize as *mut UserChannelRing
    }

    #[inline]
    unsafe fn sd_ptr(&self, sd_off: u64, idx: u32) -> *mut UserSlotDesc {
        ((self.mem_base + sd_off) as usize as *mut UserSlotDesc).add(idx as usize)
    }

    #[inline]
    unsafe fn preamble_ptr(&self, midx: u32) -> *mut MetadataPreamble {
        (self.mem_base + self.md_region_off + u64::from(midx) * u64::from(SK_MD_OBJ_SIZE)) as usize
            as *mut MetadataPreamble
    }

    #[inline]
    unsafe fn packet_ptr(&self, midx: u32) -> *mut UserPacket {
        (self.mem_base
            + self.md_region_off
            + u64::from(midx) * u64::from(SK_MD_OBJ_SIZE)
            + size_of::<MetadataPreamble>() as u64) as usize as *mut UserPacket
    }

    #[inline]
    unsafe fn buf_ptr(&self, bidx: u32) -> *mut u8 {
        (self.mem_base + self.buf_region_off + u64::from(bidx) * u64::from(self.buf_size)) as usize as *mut u8
    }

    #[inline]
    fn buf_addr(&self, bidx: u32) -> u64 {
        self.mem_base + self.buf_region_off + u64::from(bidx) * u64::from(self.buf_size)
    }

    unsafe fn init_packet(&self, midx: u32) {
        let md_off = u64::from(midx) * u64::from(SK_MD_OBJ_SIZE) + size_of::<MetadataPreamble>() as u64;
        // SAFETY: midx < self.num_pkts and region is mapped RW.
        unsafe {
            ptr::write(
                self.preamble_ptr(midx),
                MetadataPreamble {
                    mdp_redzone: md_off ^ SK_MD_REDZONE_COOKIE,
                    mdp_idx: midx,
                    mdp_type: NEXUS_META_TYPE_PACKET as u16,
                    mdp_subtype: NEXUS_META_SUBTYPE_RAW as u16,
                },
            );
            let mut pkt: UserPacket = zeroed();
            pkt.pkt_qum.qum_buf = UserBuflet {
                nbft_addr: 0,
                baddr: self.buf_addr(midx),
                bft_idx: OBJ_IDX_NONE,
                bidx: midx,
                nbft_idx: OBJ_IDX_NONE,
                dlim: self.buf_size,
                doff: 0,
                dlen: 0,
                flag: 0,
            };
            pkt.pkt_bufs_max = 1;
            pkt.pkt_bufs_cnt = 1;
            ptr::write(self.packet_ptr(midx), pkt);
        }
    }

    unsafe fn reset_packet_for_user(&self, midx: u32) {
        // SAFETY: midx < self.num_pkts and region is mapped RW.
        unsafe {
            let pkt = &mut *self.packet_ptr(midx);
            pkt.pkt_qum.flow_id = [0; 16];
            pkt.pkt_qum.qum_len = 0;
            pkt.pkt_qum.qum_qflags = 0;
            pkt.pkt_qum.qum_usecnt = 0;
            pkt.pkt_qum.qum_buf.nbft_addr = 0;
            pkt.pkt_qum.qum_buf.baddr = self.buf_addr(midx);
            pkt.pkt_qum.qum_buf.bidx = midx;
            pkt.pkt_qum.qum_buf.nbft_idx = OBJ_IDX_NONE;
            pkt.pkt_qum.qum_buf.dlim = self.buf_size;
            pkt.pkt_qum.qum_buf.doff = 0;
            pkt.pkt_qum.qum_buf.dlen = 0;
            pkt.pkt_qum.qum_buf.flag = 0;
            pkt.pkt_headroom = 0;
            pkt.pkt_l2_len = 0;
            pkt.pkt_pflags = 0;
            pkt.pkt_bufs_max = 1;
            pkt.pkt_bufs_cnt = 1;
        }
    }

    fn mark_defunct(&self) {
        // SAFETY: schema_ptr points to mapped shared memory; atomic clear of CSM_ACTIVE.
        unsafe {
            let flags_ptr = ptr::addr_of_mut!((*self.schema_ptr()).csm_flags) as *const AtomicU32;
            (*flags_ptr).fetch_and(!CSM_ACTIVE, Ordering::Release);
        }
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.defunct = true;
        st.close_wake_wr_locked();
    }

    fn stop_proxy(&mut self) -> Option<libc::pthread_t> {
        self.mark_defunct();
        self.stopped.store(true, Ordering::Release);
        wake_eventfd(self.stop_fd);
        if self.tx_wake >= 0 {
            let fd = self.tx_wake;
            self.tx_wake = -1;
            // SAFETY: closes channel's duplicate of tx_wake.
            unsafe { libc::close(fd) };
        }
        if self.stop_fd >= 0 {
            let fd = self.stop_fd;
            self.stop_fd = -1;
            // SAFETY: closes channel's duplicate of stop_fd.
            unsafe { libc::close(fd) };
        }
        self.proxy_tid.take()
    }

    fn shutdown_and_unmap(&mut self) {
        if let Some(tid) = self.stop_proxy() {
            // SAFETY: proxy thread is joinable and wakes immediately on stop_fd.
            unsafe {
                libc::pthread_join(tid, ptr::null_mut());
            }
        }
        if self.mem_base != 0 {
            let base = self.mem_base;
            let len = self.mem_map_size;
            self.mem_base = 0;
            self.mem_map_size = 0;
            // SAFETY: proxy thread has already exited and never touches guest mmap anyway.
            unsafe { unmap_skywalk_region(base, len) };
        }
    }

    fn sync_tx(&mut self) -> c_int {
        // SAFETY: rings and slot descriptors lie inside self.mem_base..self.mem_base+self.mem_map_size.
        unsafe {
            let ring = &mut *self.ring_ptr(self.tx_ring_off);
            let nslots = self.tx_slots;
            let head = ptr::read_volatile(&ring.ring_head);
            let mut khead = ring.ring_khead;
            if head >= nslots || khead >= nslots {
                return d::EFAULT_;
            }

            let mut any_tx_queued = false;
            let rx_pending;
            {
                let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if st.defunct {
                    return d::ENXIO_;
                }
                st.sync_tx_calls += 1;
                while khead != head {
                    let sd = &mut *self.sd_ptr(self.tx_sd_off, khead);
                    if (sd.sd_flags & SD_IDX_VALID) != 0 {
                        let midx = sd.sd_md_idx;
                        if midx >= self.num_pkts {
                            return d::EFAULT_;
                        }
                        let pkt = &*self.packet_ptr(midx);
                        let bidx = pkt.pkt_qum.qum_buf.bidx;
                        let doff = pkt.pkt_qum.qum_buf.doff as usize;
                        let bdlen = pkt.pkt_qum.qum_buf.dlen as usize;
                        let qlen = pkt.pkt_qum.qum_len as usize;
                        let dlen = if bdlen != 0 {
                            bdlen
                        } else if qlen != 0 {
                            qlen
                        } else {
                            sd.sd_len as usize
                        };
                        if bidx < self.num_pkts && dlen > 0 && doff.saturating_add(dlen) <= self.buf_size as usize {
                            let bytes = core::slice::from_raw_parts(self.buf_ptr(bidx).add(doff), dlen);
                            let frames = st.tx_framer.feed(bytes);
                            for mut frame in frames {
                                if let Some(local_ev) = st.shim.local_answer(&frame) {
                                    st.record_tx_locked(&frame, true);
                                    st.push_rx(local_ev);
                                } else {
                                    st.shim.fix_command(&mut frame);
                                    st.record_tx_locked(&frame, false);
                                    if st.tx_queue.len() >= SK_TX_QUEUE_MAX {
                                        st.tx_queue.pop_front();
                                    }
                                    st.tx_queue.push_back(frame);
                                    any_tx_queued = true;
                                }
                            }
                        }
                        if self.upp {
                            sd.sd_md_idx = OBJ_IDX_NONE;
                            sd.sd_flags &= !SD_IDX_VALID;
                            sd.sd_len = 0;
                            self.reset_packet_for_user(midx);
                            self.free_pool.push_back(midx);
                        } else {
                            self.reset_packet_for_user(midx);
                            sd.sd_len = 0;
                        }
                    }
                    khead = (khead + 1) % nslots;
                }
                rx_pending = !st.rx_queue.is_empty();
            }

            ring.ring_khead = khead;
            ptr::write_volatile(&mut ring.ring_tail, (khead + nslots - 1) % nslots);
            ring.ring_sync_time = monotonic_ns();
            core::sync::atomic::fence(Ordering::SeqCst);

            if any_tx_queued {
                wake_eventfd(self.tx_wake);
            }
            if rx_pending {
                self.publish_rx(false);
            }
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if !st.init_logged && st.tx_cmds >= SK_INIT_TRACE_MAX as u64 {
                st.init_logged = true;
                st.log_summary(c"init ok");
            }
            0
        }
    }

    // XNU runs RX sync when evaluating a channel's read readiness. Publish here before
    // waking the socket so clients can read slots directly after kevent() or poll().
    // Both producer threads and explicit RX sync serialize through SK_LOCK.
    fn publish_rx(&mut self, explicit_sync: bool) -> c_int {
        // SAFETY: rings and slot descriptors lie inside self.mem_base..self.mem_base+self.mem_map_size.
        unsafe {
            let ring = self.ring_ptr(self.rx_ring_off);
            let nslots = self.rx_slots;
            let head = AtomicU32::from_ptr(&raw mut (*ring).ring_head).load(Ordering::Acquire);
            let mut khead = (*ring).ring_khead;
            let tail_ptr = AtomicU32::from_ptr(&raw mut (*ring).ring_tail);
            let mut tail = tail_ptr.load(Ordering::Relaxed);
            if head >= nslots || khead >= nslots || tail >= nslots {
                return d::EFAULT_;
            }
            let distance = |idx| (idx + nslots - khead) % nslots;
            if distance(head) > distance(tail) {
                return d::EFAULT_;
            }

            // 1. Reclaim slots consumed by userspace in [khead .. head).
            while khead != head {
                let sd = &mut *self.sd_ptr(self.rx_sd_off, khead);
                if self.upp {
                    if (sd.sd_flags & SD_IDX_VALID) != 0 {
                        let midx = sd.sd_md_idx;
                        sd.sd_md_idx = OBJ_IDX_NONE;
                        sd.sd_flags &= !SD_IDX_VALID;
                        sd.sd_len = 0;
                        if midx < self.num_pkts {
                            self.reset_packet_for_user(midx);
                            self.free_pool.push_back(midx);
                        }
                    }
                } else {
                    let midx = self.tx_slots + khead;
                    self.reset_packet_for_user(midx);
                    sd.sd_md_idx = midx;
                    sd.sd_flags = SD_IDX_VALID;
                    sd.sd_len = 0;
                }
                khead = (khead + 1) % nslots;
            }
            (*ring).ring_khead = khead;

            // 2. Fill available RX slots [tail .. khead - 1) from rx_queue.
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if st.defunct && !explicit_sync {
                return d::ENXIO_;
            }
            st.sync_rx_calls += u64::from(explicit_sync);
            let mut delivered = false;
            let mut version_published = false;
            while (tail + 1) % nslots != khead {
                let Some((mut frame, first_fragment)) = st.rx_queue.pop_front() else {
                    break;
                };
                let midx = if self.upp {
                    let Some(m) = self.free_pool.pop_front() else {
                        st.rx_queue.push_front((frame, first_fragment));
                        break;
                    };
                    m
                } else {
                    self.tx_slots + tail
                };

                let cap = self.buf_size as usize;
                if first_fragment {
                    st.rx_frames += 1;
                    if frame.first().copied() == Some(H4_EVENT) && st.ev_trace.len() < SK_INIT_TRACE_MAX {
                        st.ev_trace.push(format_h4_event_tag(&frame));
                        if frame.len() == 15 && frame[1] == 0x0e && frame[4..6] == [0x01, 0x10] {
                            version_published = true;
                        }
                    }
                }
                let n = if frame.len() <= cap {
                    frame.len()
                } else {
                    let rest = frame.split_off(cap);
                    st.rx_queue.push_front((rest, false));
                    cap
                };

                ptr::copy_nonoverlapping(frame.as_ptr(), self.buf_ptr(midx), n);
                self.reset_packet_for_user(midx);
                let pkt = &mut *self.packet_ptr(midx);
                pkt.pkt_qum.qum_len = n as u32;
                pkt.pkt_qum.qum_qflags = QUM_F_FINALIZED;
                pkt.pkt_qum.qum_buf.doff = 0;
                pkt.pkt_qum.qum_buf.dlen = n as u32;

                let sd = &mut *self.sd_ptr(self.rx_sd_off, tail);
                sd.sd_md_idx = midx;
                sd.sd_flags = SD_IDX_VALID;
                sd.sd_len = n as u16;

                tail = (tail + 1) % nslots;
                delivered = true;
                st.rx_slots_published += 1;
            }

            let now = monotonic_ns();
            (*ring).ring_sync_time = now;
            if delivered {
                (*ring).ring_notify_time = now;
            }
            tail_ptr.store(tail, Ordering::Release);

            if !st.defunct && (delivered || explicit_sync) {
                st.clear_rx_locked(self.chan_fd);
                if (!explicit_sync && delivered) || !st.rx_queue.is_empty() {
                    st.signal_rx_locked();
                }
            }
            // Kernel fd cleanup on process exit can bypass both guest close handlers.
            if version_published && !st.version_logged {
                st.version_logged = true;
                st.log_summary(c"version delivered");
            }

            if st.defunct && head == tail {
                d::ENXIO_
            } else {
                0
            }
        }
    }

    fn sync_upp_free(&mut self) -> c_int {
        if !self.upp {
            return 0;
        }
        // SAFETY: free ring lies inside mapped region.
        unsafe {
            let ring = &mut *self.ring_ptr(self.free_ring_off);
            let nslots = self.af_slots;
            let head = ptr::read_volatile(&ring.ring_head);
            let mut khead = ring.ring_khead;
            if head >= nslots || khead >= nslots {
                return d::EFAULT_;
            }
            while khead != head {
                let sd = &mut *self.sd_ptr(self.free_sd_off, khead);
                if (sd.sd_flags & SD_IDX_VALID) != 0 {
                    let midx = sd.sd_md_idx;
                    sd.sd_md_idx = OBJ_IDX_NONE;
                    sd.sd_flags &= !SD_IDX_VALID;
                    sd.sd_len = 0;
                    if midx < self.num_pkts {
                        self.reset_packet_for_user(midx);
                        self.free_pool.push_back(midx);
                    }
                }
                khead = (khead + 1) % nslots;
            }
            ring.ring_khead = khead;
            ptr::write_volatile(&mut ring.ring_tail, (khead + nslots - 1) % nslots);
            ring.ring_sync_time = monotonic_ns();
            self.update_upp_stats();
            0
        }
    }

    fn sync_upp_alloc(&mut self, purge: bool) -> c_int {
        if !self.upp {
            return 0;
        }
        // SAFETY: alloc ring lies inside mapped region.
        unsafe {
            let ring = &mut *self.ring_ptr(self.alloc_ring_off);
            let nslots = self.af_slots;
            let head = ptr::read_volatile(&ring.ring_head);
            let mut tail = ring.ring_tail;
            if head >= nslots || tail >= nslots {
                return d::EFAULT_;
            }
            ring.ring_khead = head;
            if purge {
                ring.ring_alloc_ws = 0;
            } else {
                while (tail + 1) % nslots != head {
                    let Some(midx) = self.free_pool.pop_front() else {
                        break;
                    };
                    self.reset_packet_for_user(midx);
                    let sd = &mut *self.sd_ptr(self.alloc_sd_off, tail);
                    sd.sd_md_idx = midx;
                    sd.sd_flags = SD_IDX_VALID;
                    sd.sd_len = 0;
                    tail = (tail + 1) % nslots;
                }
                ptr::write_volatile(&mut ring.ring_tail, tail);
                ring.ring_alloc_ws = nslots - 1;
            }
            ring.ring_sync_time = monotonic_ns();
            self.update_upp_stats();
            0
        }
    }

    unsafe fn update_upp_stats(&self) {
        if !self.upp {
            return;
        }
        // SAFETY: schema_ptr is mapped RW.
        unsafe {
            let schema = &mut *self.schema_ptr();
            schema.csm_upp_buf_total = u64::from(self.num_pkts);
            schema.csm_upp_buf_inuse = u64::from(self.num_pkts.saturating_sub(self.free_pool.len() as u32));
        }
    }
}

struct SkControl {
    connected: bool,
    ctl_fd: c_int,
    unit: u32,
    spec: [u32; 3],
    termios: DarwinBtTermios,
    nexus_ready: bool,
    uuid: [u8; 16],
    host_fd: c_int,
}

impl SkControl {
    const fn empty() -> Self {
        Self {
            connected: false,
            ctl_fd: -1,
            unit: 0,
            spec: [2048, 16, 16],
            termios: DarwinBtTermios {
                iflag: 0,
                oflag: 0,
                cflag: 0x0003_8b00,
                lflag: 0,
                cc: [
                    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
                    0, 0xff, 0xff,
                ],
                pad: [0; 4],
                ispeed: kLineSpeed,
                ospeed: kLineSpeed,
            },
            nexus_ready: false,
            uuid: [0; 16],
            host_fd: -1,
        }
    }
}

static SK_LOCK: Lock = Lock::new();
static SK_CTL: Global<SkControl> = Global::new(SkControl::empty());
static SK_CHANNELS: Global<Vec<SkChannel>> = Global::new(Vec::new());
static SK_ACTIVE_FDS: AtomicUsize = AtomicUsize::new(0);

/// A Skywalk reader can consume every mapped slot without calling CHANNEL_SYNC_RX.
/// Discard the old level notification only after seeing the guest advance head.
/// SK_LOCK serializes the check and drain with all publishers and channel close.
pub(crate) fn consumed_rx_notification(fd: c_int) -> bool {
    if SK_ACTIVE_FDS.load(Ordering::Acquire) == 0 {
        return false;
    }
    let _hold = Hold::new(&SK_LOCK);
    // SAFETY: SK_LOCK keeps the channel and its ring mapping live. The guest
    // publishes its read position through ring_head, as in publish_rx.
    unsafe {
        let Some(ch) = (*SK_CHANNELS.get()).iter().find(|c| c.chan_fd == fd) else {
            return false;
        };
        let ring = ch.ring_ptr(ch.rx_ring_off);
        let head = AtomicU32::from_ptr(&raw mut (*ring).ring_head).load(Ordering::Acquire);
        let tail = AtomicU32::from_ptr(&raw mut (*ring).ring_tail).load(Ordering::Acquire);
        if head != tail || head >= ch.rx_slots {
            return false;
        }
        let st = ch.shared.lock().unwrap_or_else(|e| e.into_inner());
        if st.defunct || !st.rx_queue.is_empty() {
            return false;
        }
        st.clear_rx_locked(fd);
        true
    }
}
static SK_UUID_SEQ: AtomicU64 = AtomicU64::new(1);

fn refresh_sk_active_count() {
    // SAFETY: caller holds SK_LOCK.
    unsafe {
        let ctl_n = usize::from((*SK_CTL.get()).connected);
        let ch_n = (*SK_CHANNELS.get()).len();
        SK_ACTIVE_FDS.store(ctl_n + ch_n, Ordering::Release);
    }
}

fn generate_channel_uuid() -> [u8; 16] {
    let seq = SK_UUID_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = unsafe { libc::getpid() } as u32;
    let mut u = [0u8; 16];
    // Deterministic RFC 4122 v4-shaped UUID with process pid + monotonic sequence.
    u[0..4].copy_from_slice(&0x4254_534bu32.to_be_bytes()); // "BTSK"
    u[4..8].copy_from_slice(&pid.to_be_bytes());
    u[8..16].copy_from_slice(&seq.to_be_bytes());
    u[6] = (u[6] & 0x0f) | 0x40;
    u[8] = (u[8] & 0x3f) | 0x80;
    u
}

fn is_sk_ctl_fd(fd: c_int) -> bool {
    if SK_ACTIVE_FDS.load(Ordering::Acquire) == 0 {
        return false;
    }
    let _hold = Hold::new(&SK_LOCK);
    // SAFETY: guarded by SK_LOCK.
    unsafe {
        let ctl = &*SK_CTL.get();
        ctl.connected && ctl.ctl_fd == fd
    }
}

/// Intercepts `connect(fd, &sockaddr_ctl, addr_len)` for `com.apple.uart.sk.bluetooth`.
/// Returns `None` for all non-BT sockets so `bsd_net.rs` handles them untouched.
pub fn connect(fd: c_int, addr_ptr: u64, addr_len: u64) -> Option<Sys> {
    if addr_len < 12 || !valid_guest_range(addr_ptr, 12) {
        return None;
    }
    // struct sockaddr_ctl { u8 sc_len; u8 sc_family; u16 ss_sysaddr; u32 sc_id; u32 sc_unit; ... }
    // SAFETY: valid_guest_range verified >= 12 readable bytes.
    let (sc_family, sc_id, sc_unit) = unsafe {
        let base = addr_ptr as usize as *const u8;
        let family = ptr::read_unaligned(base.add(1));
        let id = ptr::read_unaligned(base.add(4).cast::<u32>());
        let unit = ptr::read_unaligned(base.add(8).cast::<u32>());
        (family, id, unit)
    };
    if sc_family != DARWIN_AF_SYSTEM || sc_id != kCtlSkId {
        return None;
    }

    let mut sock = [0u8; path::kMax];
    if !socket_path(&mut sock) {
        return Some(Sys::fail(d::ENOENT_));
    }

    // Reserve the control slot before connecting to bt.sock.
    {
        let _hold = Hold::new(&SK_LOCK);
        // SAFETY: guarded by SK_LOCK.
        let ctl = unsafe { &mut *SK_CTL.get() };
        if ctl.connected {
            return Some(Sys::fail(d::EBUSY_));
        }
        ctl.connected = true;
        ctl.ctl_fd = fd;
        ctl.unit = sc_unit;
        ctl.spec = [2048, 16, 16];
        ctl.termios = DarwinBtTermios::default();
        ctl.nexus_ready = false;
        ctl.uuid = [0; 16];
        ctl.host_fd = -1;
        refresh_sk_active_count();
    }

    let host_fd = match connect_bt_sock(cbuf(&sock)) {
        Ok(hfd) => move_fd_high(hfd),
        Err(e) => {
            let _hold = Hold::new(&SK_LOCK);
            // SAFETY: guarded by SK_LOCK.
            unsafe {
                let ctl = &mut *SK_CTL.get();
                if ctl.ctl_fd == fd {
                    *ctl = SkControl::empty();
                    refresh_sk_active_count();
                }
            }
            return Some(Sys::fail(e));
        }
    };

    {
        let _hold = Hold::new(&SK_LOCK);
        // SAFETY: guarded by SK_LOCK.
        let ctl = unsafe { &mut *SK_CTL.get() };
        if ctl.connected && ctl.ctl_fd == fd {
            ctl.host_fd = host_fd;
        } else {
            // Closed concurrently before connect completed: release HAL immediately.
            // SAFETY: host_fd is exclusively owned here.
            unsafe { libc::close(host_fd) };
            return Some(Sys::fail(d::EBADF_));
        }
    }

    logf!("ikernel: bt: com.apple.uart.sk.bluetooth connected (fd=%d)", fd);
    Some(Sys::ok(0))
}

fn sk_handle_set_opt(fd: c_int, opt: u32, data_ptr: u64, data_len: u64) -> Sys {
    match opt {
        SK_SET_SPEC => {
            if data_len != 12 || !valid_guest_range(data_ptr, 12) {
                return Sys::fail(d::EINVAL_);
            }
            // SAFETY: valid_guest_range verified 12 bytes.
            let wanted = unsafe { ptr::read_unaligned(data_ptr as usize as *const [u32; 3]) };
            let buf_size = wanted[0];
            let tx_slots = wanted[1];
            let rx_slots = wanted[2];
            if buf_size == 0
                || !buf_size.is_power_of_two()
                || buf_size > 4096
                || tx_slots == 0
                || tx_slots > 512
                || rx_slots == 0
                || rx_slots > 512
            {
                return Sys::fail(d::EINVAL_);
            }
            let _hold = Hold::new(&SK_LOCK);
            // SAFETY: guarded by SK_LOCK.
            let ctl = unsafe { &mut *SK_CTL.get() };
            if !ctl.connected || ctl.ctl_fd != fd {
                return Sys::fail(d::ENXIO_);
            }
            if !ctl.nexus_ready {
                ctl.spec = wanted;
                ctl.uuid = generate_channel_uuid();
                ctl.nexus_ready = true;
            }
            Sys::ok(0)
        }
        SK_SET_TERMIOS | TIOCSETAW | TIOCSETAF => {
            if data_len != size_of::<DarwinBtTermios>() as u64
                || !valid_guest_range(data_ptr, size_of::<DarwinBtTermios>() as u64)
            {
                return Sys::fail(d::EINVAL_);
            }
            // SAFETY: valid_guest_range verified 72 bytes.
            let t = unsafe { ptr::read_unaligned(data_ptr as usize as *const DarwinBtTermios) };
            let _hold = Hold::new(&SK_LOCK);
            // SAFETY: guarded by SK_LOCK.
            let ctl = unsafe { &mut *SK_CTL.get() };
            if !ctl.connected || ctl.ctl_fd != fd {
                return Sys::fail(d::ENXIO_);
            }
            ctl.termios = t;
            Sys::ok(0)
        }
        _ => Sys::fail(d::ENOPROTOOPT_),
    }
}

fn sk_handle_get_opt_inner(fd: c_int, opt: u32, data_ptr: u64, cap: u32) -> Result<u32, c_int> {
    let _hold = Hold::new(&SK_LOCK);
    // SAFETY: guarded by SK_LOCK.
    let ctl = unsafe { &mut *SK_CTL.get() };
    if !ctl.connected || ctl.ctl_fd != fd {
        return Err(d::ENXIO_);
    }
    match opt {
        SK_GET_SPEC => {
            if cap < 12 || !valid_guest_range(data_ptr, 12) {
                return Err(d::EINVAL_);
            }
            // SAFETY: valid_guest_range verified above.
            unsafe { ptr::write_unaligned(data_ptr as usize as *mut [u32; 3], ctl.spec) };
            Ok(12)
        }
        SK_GET_UUID => {
            if cap < 16 || !valid_guest_range(data_ptr, 16) {
                return Err(d::EINVAL_);
            }
            if !ctl.nexus_ready {
                return Err(d::ENXIO_);
            }
            // SAFETY: valid_guest_range verified above.
            unsafe { ptr::write_unaligned(data_ptr as usize as *mut [u8; 16], ctl.uuid) };
            Ok(16)
        }
        SK_GET_TERMIOS => {
            let need = size_of::<DarwinBtTermios>() as u32;
            if cap < need || !valid_guest_range(data_ptr, u64::from(need)) {
                return Err(d::EINVAL_);
            }
            ctl.termios.ispeed = kLineSpeed;
            ctl.termios.ospeed = kLineSpeed;
            // SAFETY: valid_guest_range verified above.
            unsafe { ptr::write_unaligned(data_ptr as usize as *mut DarwinBtTermios, ctl.termios) };
            Ok(need)
        }
        _ => Err(d::ENOPROTOOPT_),
    }
}

fn sk_handle_get_opt(fd: c_int, opt: u32, data_ptr: u64, len_ptr: u64) -> Sys {
    if !valid_guest_range(len_ptr, size_of::<u32>() as u64) {
        return Sys::fail(d::EFAULT_);
    }
    // SAFETY: valid_guest_range verified 4 bytes.
    let cap = unsafe { ptr::read_unaligned(len_ptr as usize as *const u32) };
    match sk_handle_get_opt_inner(fd, opt, data_ptr, cap) {
        Ok(written) => {
            // SAFETY: valid_guest_range verified 4 bytes above.
            unsafe { ptr::write_unaligned(len_ptr as usize as *mut u32, written) };
            Sys::ok(0)
        }
        Err(e) => Sys::fail(e),
    }
}

/// Intercepts `setsockopt`/`getsockopt` on a connected `com.apple.uart.sk.bluetooth` control fd.
/// Returns `None` for non-BT fds or socket-level advisory options so `bsd_net.rs` handles them untouched.
pub fn sockopt(fd: c_int, a: &[u64], get: bool) -> Option<Sys> {
    if !is_sk_ctl_fd(fd) {
        return None;
    }
    let level = a[1] as c_int;
    let opt = a[2] as u32;
    let is_sk_opt = matches!(opt, SK_SET_SPEC | SK_GET_SPEC | SK_GET_UUID | SK_SET_TERMIOS | SK_GET_TERMIOS);
    if level != DARWIN_SYSPROTO_CONTROL && !is_sk_opt {
        return None;
    }
    if get {
        Some(sk_handle_get_opt(fd, opt, a[3], a[4]))
    } else {
        Some(sk_handle_set_opt(fd, opt, a[3], a[4]))
    }
}

/// Darwin syscall 510: `int __channel_open(struct ch_init *init, const uint32_t init_len)`.
pub fn channel_open(a: &[u64]) -> Sys {
    let init_ptr = a[0];
    let init_len = a[1] as u32;
    if (init_len as usize) < size_of::<ChInit>() || !valid_guest_range(init_ptr, size_of::<ChInit>() as u64) {
        return Sys::fail(d::EINVAL_);
    }
    // SAFETY: valid_guest_range verified size_of::<ChInit>() readable bytes.
    let mut init = unsafe { ptr::read_unaligned(init_ptr as usize as *const ChInit) };
    if init.ci_version != CHANNEL_INIT_CURRENT_VERSION {
        return Sys::fail(d::ENOTSUP_);
    }
    if init.ci_nx_uuid == [0u8; 16] {
        return Sys::fail(d::EINVAL_);
    }
    if (init.ci_key_len != 0 && init.ci_key == 0) || (init.ci_key_len == 0 && init.ci_key != 0) {
        return Sys::fail(d::EINVAL_);
    }
    if init.ci_nx_port != NEXUS_PORT_KERNEL_PIPE_CLIENT {
        return Sys::fail(d::EINVAL_);
    }
    if init.ci_ch_ring_id != CHANNEL_RING_ID_ANY && init.ci_ch_ring_id != 0 {
        return Sys::fail(d::EINVAL_);
    }
    if (init.ci_ch_mode & (CHMODE_EVENT_RING | CHMODE_LOW_LATENCY)) != 0 {
        return Sys::fail(d::ENOTSUP_);
    }

    // Match the requested nexus UUID against our active `com.apple.uart.sk.bluetooth` control.
    let (spec, mut host_fd) = {
        let _hold = Hold::new(&SK_LOCK);
        // SAFETY: guarded by SK_LOCK.
        unsafe {
            let ctl = &mut *SK_CTL.get();
            if !ctl.connected || !ctl.nexus_ready || ctl.uuid != init.ci_nx_uuid {
                return Sys::fail(d::ENOENT_);
            }
            if (*SK_CHANNELS.get()).iter().any(|c| c.uuid == init.ci_nx_uuid) {
                return Sys::fail(d::EBUSY_);
            }
            let hfd = ctl.host_fd;
            ctl.host_fd = -1;
            (ctl.spec, hfd)
        }
    };

    if host_fd < 0 {
        let mut sock = [0u8; path::kMax];
        if !socket_path(&mut sock) {
            return Sys::fail(d::ENOENT_);
        }
        match connect_bt_sock(cbuf(&sock)) {
            Ok(hfd) => host_fd = move_fd_high(hfd),
            Err(e) => return Sys::fail(e),
        }
    }

    // Put host_fd into non-blocking mode for the proxy thread so stop_fd always wakes & exits promptly.
    // SAFETY: host_fd is a valid open socket.
    unsafe {
        let fl = libc::fcntl(host_fd, libc::F_GETFL);
        if fl >= 0 {
            libc::fcntl(host_fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }

    let upp = (init.ci_ch_mode & CHMODE_USER_PACKET_POOL) != 0;
    let buf_size = spec[0].clamp(64, 4096);
    let tx_slots = spec[1].clamp(2, 512);
    let rx_slots = spec[2].clamp(2, 512);
    let af_slots = if upp { ((tx_slots + rx_slots) * 2).clamp(32, 1024) } else { 0 };
    let num_pkts = if upp { tx_slots + rx_slots + af_slots } else { tx_slots + rx_slots };
    let total_rings: usize = if upp { 4 } else { 2 };

    // Compute exact contiguous mmap offsets (all 64-byte aligned).
    let schema_end = align64((size_of::<UserChannelSchemaHdr>() + total_rings * size_of::<RingOfs>()) as u64);
    let ring_stride = 128u64; // cache-line padded __user_channel_ring (96 <= 128)
    let tx_ring_off = schema_end;
    let rx_ring_off = tx_ring_off + ring_stride;
    let alloc_ring_off = if upp { rx_ring_off + ring_stride } else { 0 };
    let free_ring_off = if upp { alloc_ring_off + ring_stride } else { 0 };
    let sd_base_start = schema_end + (total_rings as u64) * ring_stride;

    let tx_sd_off = sd_base_start;
    let rx_sd_off = align64(tx_sd_off + u64::from(tx_slots) * size_of::<UserSlotDesc>() as u64);
    let (alloc_sd_off, free_sd_off, md_region_off) = if upp {
        let a_off = align64(rx_sd_off + u64::from(rx_slots) * size_of::<UserSlotDesc>() as u64);
        let f_off = align64(a_off + u64::from(af_slots) * size_of::<UserSlotDesc>() as u64);
        let m_off = align64(f_off + u64::from(af_slots) * size_of::<UserSlotDesc>() as u64);
        (a_off, f_off, m_off)
    } else {
        let m_off = align64(rx_sd_off + u64::from(rx_slots) * size_of::<UserSlotDesc>() as u64);
        (0, 0, m_off)
    };
    let buf_region_off = align64(md_region_off + u64::from(num_pkts) * u64::from(SK_MD_OBJ_SIZE));
    let total_bytes = buf_region_off + u64::from(num_pkts) * u64::from(buf_size);

    // Create channel fd (socketpair so kevent/poll see EPOLLIN + FIONREAD >= 1 + EPOLLHUP on defunct).
    let mut pair = [-1 as c_int; 2];
    // SAFETY: creates non-blocking CLOEXEC Unix stream socketpair.
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
            pair.as_mut_ptr(),
        )
    } != 0
    {
        let e = d::err(errno());
        unsafe { libc::close(host_fd) };
        return Sys::fail(e);
    }
    let chan_fd = pair[0];
    let wake_wr = move_fd_high(pair[1]);

    let tx_wake = make_high_eventfd();
    let stop_fd = make_high_eventfd();
    if tx_wake < 0 || stop_fd < 0 {
        unsafe {
            libc::close(host_fd);
            libc::close(chan_fd);
            libc::close(wake_wr);
            if tx_wake >= 0 {
                libc::close(tx_wake);
            }
            if stop_fd >= 0 {
                libc::close(stop_fd);
            }
        }
        return Sys::fail(d::EMFILE_);
    }

    let tx_wake_proxy = move_fd_high(unsafe { libc::fcntl(tx_wake, libc::F_DUPFD_CLOEXEC, SK_INTERNAL_FD_MIN) });
    let stop_fd_proxy = move_fd_high(unsafe { libc::fcntl(stop_fd, libc::F_DUPFD_CLOEXEC, SK_INTERNAL_FD_MIN) });
    if tx_wake_proxy < 0 || stop_fd_proxy < 0 {
        unsafe {
            libc::close(host_fd);
            libc::close(chan_fd);
            libc::close(wake_wr);
            libc::close(tx_wake);
            libc::close(stop_fd);
            if tx_wake_proxy >= 0 {
                libc::close(tx_wake_proxy);
            }
            if stop_fd_proxy >= 0 {
                libc::close(stop_fd_proxy);
            }
        }
        return Sys::fail(d::EMFILE_);
    }

    let Some((mem_base, mem_map_size)) = (unsafe { map_skywalk_region(total_bytes) }) else {
        unsafe {
            libc::close(host_fd);
            libc::close(chan_fd);
            libc::close(wake_wr);
            libc::close(tx_wake);
            libc::close(stop_fd);
            libc::close(tx_wake_proxy);
            libc::close(stop_fd_proxy);
        }
        return Sys::fail(d::ENOMEM_);
    };

    let ch_uuid = generate_channel_uuid();
    let mut prov_params: NxprovParams = unsafe { zeroed() };
    let pname_len = kCtlSkName.len().min(prov_params.nxp_name.len() - 1);
    prov_params.nxp_name[..pname_len].copy_from_slice(&kCtlSkName[..pname_len]);
    prov_params.nxp_namelen = pname_len as u32;
    prov_params.nxp_type = NEXUS_TYPE_KERNEL_PIPE;
    prov_params.nxp_md_type = NEXUS_META_TYPE_PACKET;
    prov_params.nxp_md_subtype = NEXUS_META_SUBTYPE_RAW;
    prov_params.nxp_flags = NXPF_USER_CHANNEL;
    prov_params.nxp_tx_rings = 1;
    prov_params.nxp_rx_rings = 1;
    prov_params.nxp_tx_slots = tx_slots;
    prov_params.nxp_rx_slots = rx_slots;
    prov_params.nxp_buf_size = buf_size;
    prov_params.nxp_meta_size = u32::from(SK_MD_OBJ_SIZE);
    prov_params.nxp_capabilities = NXPCAP_USER_CHANNEL | if upp { NXPCAP_USER_PACKET_POOL } else { 0 };
    prov_params.nxp_max_frags = 1;

    let cinfo = ChInfo {
        cinfo_ch_id: ch_uuid,
        cinfo_ch_mode: init.ci_ch_mode,
        cinfo_ch_ring_id: init.ci_ch_ring_id,
        cinfo_nxprov_params: prov_params,
        cinfo_nx_uuid: init.ci_nx_uuid,
        cinfo_nx_port: init.ci_nx_port,
        cinfo_num_bufs: num_pkts,
        cinfo_mem_map_size: mem_map_size,
        cinfo_mem_base: mem_base,
        cinfo_schema_offset: 0,
        cinfo_first_tx_ring: 0,
        cinfo_last_tx_ring: 0,
        cinfo_first_rx_ring: 0,
        cinfo_last_rx_ring: 0,
        cinfo_tx_lowat: init.ci_tx_lowat,
        cinfo_rx_lowat: init.ci_rx_lowat,
    };

    let shared = Arc::new(Mutex::new(SkShared::new(wake_wr)));
    let stopped = Arc::new(AtomicBool::new(false));
    let mut ch = SkChannel {
        chan_fd,
        uuid: init.ci_nx_uuid,
        upp,
        buf_size,
        tx_slots,
        rx_slots,
        af_slots,
        num_pkts,
        mem_base,
        mem_map_size,
        tx_ring_off,
        rx_ring_off,
        alloc_ring_off,
        free_ring_off,
        tx_sd_off,
        rx_sd_off,
        alloc_sd_off,
        free_sd_off,
        md_region_off,
        buf_region_off,
        free_pool: VecDeque::new(),
        cinfo,
        tx_wake,
        stop_fd,
        stopped: stopped.clone(),
        shared: shared.clone(),
        proxy_tid: None,
    };

    // Populate the Skywalk shared-memory schema, rings, slot descriptors, and packet metadata.
    // SAFETY: mem_base..mem_base+mem_map_size is freshly mapped RW and sized for all regions.
    unsafe {
        let mut schema: UserChannelSchemaHdr = zeroed();
        schema.csm_ver = CSM_CURRENT_VERSION;
        schema.csm_flags = CSM_ACTIVE;
        let kname = b"Darwin OneiOS ikernel";
        schema.csm_kern_name[..kname.len()].copy_from_slice(kname);
        schema.csm_kern_uuid = ch_uuid;
        schema.csm_upp_buf_total = if upp { u64::from(num_pkts) } else { 0 };
        schema.csm_tx_rings = 1;
        schema.csm_rx_rings = 1;
        schema.csm_allocator_ring_pairs = if upp { 1 } else { 0 };
        schema.csm_md_redzone_cookie = SK_MD_REDZONE_COOKIE;
        schema.csm_md_type = NEXUS_META_TYPE_PACKET;
        schema.csm_md_subtype = NEXUS_META_SUBTYPE_RAW;
        ptr::write(ch.schema_ptr(), schema);

        let ring_ofs_ptr = (mem_base + size_of::<UserChannelSchemaHdr>() as u64) as usize as *mut RingOfs;
        ptr::write(ring_ofs_ptr.add(0), RingOfs { ring_off: tx_ring_off, sd_off: tx_sd_off });
        ptr::write(ring_ofs_ptr.add(1), RingOfs { ring_off: rx_ring_off, sd_off: rx_sd_off });
        if upp {
            ptr::write(ring_ofs_ptr.add(2), RingOfs { ring_off: alloc_ring_off, sd_off: alloc_sd_off });
            ptr::write(ring_ofs_ptr.add(3), RingOfs { ring_off: free_ring_off, sd_off: free_sd_off });
        }

        let make_ring = |ring_off: u64, sd_off: u64, nslots: u32, kind: u16, head: u32, tail: u32| UserChannelRing {
            ring_head: head,
            ring_tail: tail,
            ring_khead: head,
            ring_num_slots: nslots,
            ring_def_buf_size: buf_size,
            ring_large_buf_size: 0,
            ring_md_size: SK_MD_OBJ_SIZE,
            ring_bft_size: 0,
            ring_id: 0,
            ring_kind: kind,
            ring_def_buf_base: buf_region_off - ring_off,
            ring_large_buf_base: 0,
            ring_md_base: md_region_off - ring_off,
            ring_sd_base: sd_off - ring_off,
            ring_bft_base: 0,
            ring_sync_time: monotonic_ns(),
            ring_notify_time: 0,
            ring_alloc_ws: if kind == CR_KIND_ALLOC { nslots.saturating_sub(1) } else { 0 },
            ring_alloc_buf_ws: 0,
        };

        ptr::write(ch.ring_ptr(tx_ring_off), make_ring(tx_ring_off, tx_sd_off, tx_slots, CR_KIND_TX, 0, tx_slots - 1));
        ptr::write(ch.ring_ptr(rx_ring_off), make_ring(rx_ring_off, rx_sd_off, rx_slots, CR_KIND_RX, 0, 0));

        for midx in 0..num_pkts {
            ch.init_packet(midx);
        }

        if upp {
            for i in 0..tx_slots {
                ptr::write(ch.sd_ptr(tx_sd_off, i), UserSlotDesc { sd_md_idx: OBJ_IDX_NONE, sd_flags: 0, sd_len: 0 });
            }
            for i in 0..rx_slots {
                ptr::write(ch.sd_ptr(rx_sd_off, i), UserSlotDesc { sd_md_idx: OBJ_IDX_NONE, sd_flags: 0, sd_len: 0 });
            }
            for midx in 0..num_pkts {
                ch.free_pool.push_back(midx);
            }
            let prefill = (af_slots - 1).min(num_pkts / 2);
            for i in 0..af_slots {
                if i < prefill {
                    let midx = ch.free_pool.pop_front().unwrap();
                    ptr::write(
                        ch.sd_ptr(alloc_sd_off, i),
                        UserSlotDesc { sd_md_idx: midx, sd_flags: SD_IDX_VALID, sd_len: 0 },
                    );
                } else {
                    ptr::write(
                        ch.sd_ptr(alloc_sd_off, i),
                        UserSlotDesc { sd_md_idx: OBJ_IDX_NONE, sd_flags: 0, sd_len: 0 },
                    );
                }
                ptr::write(ch.sd_ptr(free_sd_off, i), UserSlotDesc { sd_md_idx: OBJ_IDX_NONE, sd_flags: 0, sd_len: 0 });
            }
            ptr::write(
                ch.ring_ptr(alloc_ring_off),
                make_ring(alloc_ring_off, alloc_sd_off, af_slots, CR_KIND_ALLOC, 0, prefill),
            );
            ptr::write(
                ch.ring_ptr(free_ring_off),
                make_ring(free_ring_off, free_sd_off, af_slots, CR_KIND_FREE, 0, af_slots - 1),
            );
            ch.update_upp_stats();
        } else {
            for i in 0..tx_slots {
                ptr::write(ch.sd_ptr(tx_sd_off, i), UserSlotDesc { sd_md_idx: i, sd_flags: SD_IDX_VALID, sd_len: 0 });
            }
            for i in 0..rx_slots {
                ptr::write(
                    ch.sd_ptr(rx_sd_off, i),
                    UserSlotDesc { sd_md_idx: tx_slots + i, sd_flags: SD_IDX_VALID, sd_len: 0 },
                );
            }
        }
        core::sync::atomic::fence(Ordering::SeqCst);
    }

    let Some(tid) =
        spawn_sk_proxy(SkProxyArgs { host_fd, tx_wake: tx_wake_proxy, stop_fd: stop_fd_proxy, stopped, shared })
    else {
        unsafe {
            libc::close(host_fd);
            libc::close(tx_wake_proxy);
            libc::close(stop_fd_proxy);
        }
        ch.shutdown_and_unmap();
        unsafe { libc::close(chan_fd) };
        return Sys::fail(d::EAGAIN_);
    };
    ch.proxy_tid = Some(tid);

    // Generate deterministic non-zero guard ID and write updated ChInit back to guest.
    init.ci_guard = u64::from_le_bytes(init.ci_nx_uuid[0..8].try_into().unwrap()) | 1;
    init.ci_key = 0;
    // SAFETY: valid_guest_range verified size_of::<ChInit>() writable bytes.
    unsafe { ptr::write_unaligned(init_ptr as usize as *mut ChInit, init) };

    let uuid_str = format_uuid_cstr(&init.ci_nx_uuid);
    {
        let _hold = Hold::new(&SK_LOCK);
        // The proxy can receive an event before this channel is registered.
        ch.publish_rx(false);
        // SAFETY: guarded by SK_LOCK.
        unsafe {
            (*SK_CHANNELS.get()).push(ch);
            refresh_sk_active_count();
        }
    }

    logf!(
        "ikernel: bt: bluetoothd opened com.apple.uart.sk.bluetooth channel (uuid=%s, fd=%d, buf=%u, tx=%u, rx=%u, upp=%u)",
        uuid_str.as_ptr(),
        chan_fd,
        buf_size,
        tx_slots,
        rx_slots,
        u32::from(upp),
    );
    Sys::ok(chan_fd as u64)
}

/// Darwin syscall 511: `int __channel_get_info(int c, struct ch_info *cinfo, const uint32_t cinfolen)`.
pub fn channel_get_info(a: &[u64]) -> Sys {
    let fd = a[0] as c_int;
    let cinfo_ptr = a[1];
    let cinfolen = a[2] as u32;
    if (cinfolen as usize) < size_of::<ChInfo>() || !valid_guest_range(cinfo_ptr, size_of::<ChInfo>() as u64) {
        return Sys::fail(d::EINVAL_);
    }
    let _hold = Hold::new(&SK_LOCK);
    // SAFETY: guarded by SK_LOCK.
    unsafe {
        let Some(ch) = (*SK_CHANNELS.get()).iter().find(|c| c.chan_fd == fd) else {
            return Sys::fail(d::err(libc::ENODEV));
        };
        ptr::write_unaligned(cinfo_ptr as usize as *mut ChInfo, ch.cinfo);
    }
    Sys::ok(0)
}

/// Darwin syscall 512: `int __channel_sync(int c, const int mode, const sync_flags_t flags)`.
pub fn channel_sync(a: &[u64]) -> Sys {
    let fd = a[0] as c_int;
    let mode = a[1] as u32;
    let flags = a[2] as u32;
    if !matches!(mode, CHANNEL_SYNC_TX | CHANNEL_SYNC_RX | CHANNEL_SYNC_UPP) {
        return Sys::fail(d::EINVAL_);
    }
    let _hold = Hold::new(&SK_LOCK);
    // SAFETY: guarded by SK_LOCK.
    unsafe {
        let Some(ch) = (*SK_CHANNELS.get()).iter_mut().find(|c| c.chan_fd == fd) else {
            return Sys::fail(d::err(libc::ENODEV));
        };
        if !ch.upp && (flags & (CHANNEL_SYNCF_ALLOC | CHANNEL_SYNCF_FREE | CHANNEL_SYNCF_ALLOC_BUF)) != 0 {
            return Sys::fail(d::EINVAL_);
        }
        let mut err = match mode {
            CHANNEL_SYNC_TX => ch.sync_tx(),
            CHANNEL_SYNC_RX => ch.publish_rx(true),
            CHANNEL_SYNC_UPP => 0,
            _ => d::EINVAL_,
        };
        if ch.upp {
            if (flags & CHANNEL_SYNCF_FREE) != 0 {
                let fe = ch.sync_upp_free();
                if err == 0 {
                    err = fe;
                }
            }
            if (flags & (CHANNEL_SYNCF_ALLOC | CHANNEL_SYNCF_LARGE_ALLOC)) != 0 {
                let ae = ch.sync_upp_alloc((flags & CHANNEL_SYNCF_PURGE) != 0);
                if err == 0 {
                    err = ae;
                }
            }
        }
        if err != 0 {
            Sys::fail(err)
        } else {
            Sys::ok(0)
        }
    }
}

/// Darwin syscall 513: `int __channel_get_opt(int c, uint32_t opt, void *optval, uint32_t *optlen)`.
pub fn channel_get_opt(a: &[u64]) -> Sys {
    let fd = a[0] as c_int;
    let opt = a[1] as u32;
    let val_ptr = a[2];
    let len_ptr = a[3];
    if !valid_guest_range(len_ptr, size_of::<u32>() as u64) {
        return Sys::fail(d::EINVAL_);
    }
    let _hold = Hold::new(&SK_LOCK);
    // SAFETY: guarded by SK_LOCK.
    unsafe {
        let Some(ch) = (*SK_CHANNELS.get()).iter().find(|c| c.chan_fd == fd) else {
            return Sys::fail(d::err(libc::ENODEV));
        };
        let thresh = match opt {
            CHOPT_TX_LOWAT_THRESH => ch.cinfo.cinfo_tx_lowat,
            CHOPT_RX_LOWAT_THRESH => ch.cinfo.cinfo_rx_lowat,
            _ => return Sys::fail(d::ENOPROTOOPT_),
        };
        let need = size_of::<ChEvThresh>() as u32;
        if val_ptr != 0 {
            let cap = ptr::read_unaligned(len_ptr as usize as *const u32);
            if cap < need || !valid_guest_range(val_ptr, u64::from(need)) {
                return Sys::fail(d::EINVAL_);
            }
            ptr::write_unaligned(val_ptr as usize as *mut ChEvThresh, thresh);
        }
        ptr::write_unaligned(len_ptr as usize as *mut u32, need);
    }
    Sys::ok(0)
}

/// Darwin syscall 514: `int __channel_set_opt(int c, uint32_t opt, const void *optval, uint32_t optlen)`.
pub fn channel_set_opt(a: &[u64]) -> Sys {
    let fd = a[0] as c_int;
    let opt = a[1] as u32;
    let val_ptr = a[2];
    let val_len = a[3] as u32;
    let _hold = Hold::new(&SK_LOCK);
    // SAFETY: guarded by SK_LOCK.
    unsafe {
        let Some(ch) = (*SK_CHANNELS.get()).iter_mut().find(|c| c.chan_fd == fd) else {
            return Sys::fail(d::err(libc::ENODEV));
        };
        match opt {
            CHOPT_TX_LOWAT_THRESH | CHOPT_RX_LOWAT_THRESH => {
                if (val_len as usize) < size_of::<ChEvThresh>()
                    || !valid_guest_range(val_ptr, size_of::<ChEvThresh>() as u64)
                {
                    return Sys::fail(d::EINVAL_);
                }
                let thresh = ptr::read_unaligned(val_ptr as usize as *const ChEvThresh);
                if opt == CHOPT_TX_LOWAT_THRESH {
                    ch.cinfo.cinfo_tx_lowat = thresh;
                } else {
                    ch.cinfo.cinfo_rx_lowat = thresh;
                }
                Sys::ok(0)
            }
            CHOPT_IF_ADV_CONF => Sys::ok(0),
            _ => Sys::fail(d::ENOPROTOOPT_),
        }
    }
}

/// Unregisters a tracked serial BT fd, `com.apple.uart.sk.bluetooth` control fd, or Skywalk channel fd on close.
/// Always stops the proxy and closes `bt.sock` so Android's Bluetooth HAL is released cleanly for One UI.
pub fn close_fd(fd: c_int) {
    if BT_FD_COUNT.load(Ordering::Acquire) != 0 {
        let _hold = Hold::new(&BT_FDS_LOCK);
        // SAFETY: guarded by BT_FDS_LOCK.
        unsafe {
            let v = &mut *BT_FDS.get();
            v.retain(|e| e.fd != fd);
            BT_FD_COUNT.store(v.len(), Ordering::Release);
        }
    }

    if SK_ACTIVE_FDS.load(Ordering::Acquire) == 0 {
        return;
    }

    let mut close_host_fd: c_int = -1;
    let mut join_tid: Option<libc::pthread_t> = None;
    let mut removed_channel: Option<SkChannel> = None;
    let mut disconnected_ctl = false;

    {
        let _hold = Hold::new(&SK_LOCK);
        // SAFETY: guarded by SK_LOCK.
        unsafe {
            let ctl = &mut *SK_CTL.get();
            if ctl.connected && ctl.ctl_fd == fd {
                let uuid = ctl.uuid;
                close_host_fd = ctl.host_fd;
                *ctl = SkControl::empty();
                disconnected_ctl = true;
                // bluetoothd often closes the control socket before calling os_channel_destroy:
                // stop the proxy & release the HAL now, while keeping the mmap valid until chan_fd closes.
                if let Some(ch) = (*SK_CHANNELS.get()).iter_mut().find(|c| c.uuid == uuid) {
                    join_tid = ch.stop_proxy();
                }
                refresh_sk_active_count();
            } else if let Some(pos) = (*SK_CHANNELS.get()).iter().position(|c| c.chan_fd == fd) {
                removed_channel = Some((*SK_CHANNELS.get()).swap_remove(pos));
                refresh_sk_active_count();
            }
        }
    }

    if close_host_fd >= 0 {
        // SAFETY: host_fd was exclusively owned by SkControl.
        unsafe { libc::close(close_host_fd) };
    }
    if let Some(tid) = join_tid {
        // SAFETY: proxy thread wakes immediately on stop_fd and never takes SK_LOCK.
        unsafe { libc::pthread_join(tid, ptr::null_mut()) };
    }
    if let Some(mut ch) = removed_channel {
        ch.shutdown_and_unmap();
    }
    if disconnected_ctl {
        logf!("ikernel: bt: com.apple.uart.sk.bluetooth disconnected (fd=%d)", fd);
    }
}

/// Handles Darwin TTY/serial `ioctl`s on tracked BT descriptors (and fallback `ioctl`s on `com.apple.uart.sk.bluetooth`).
/// Returns `None` if `fd` is not a BT fd.
pub fn ioctl(fd: c_int, req: u32, arg: u64) -> Option<Sys> {
    if is_sk_ctl_fd(fd) {
        let to_sys = |r: Result<u32, c_int>| match r {
            Ok(_) => Sys::ok(0),
            Err(e) => Sys::fail(e),
        };
        return match req {
            SK_SET_SPEC => Some(sk_handle_set_opt(fd, SK_SET_SPEC, arg, 12)),
            SK_GET_SPEC => Some(to_sys(sk_handle_get_opt_inner(fd, SK_GET_SPEC, arg, 12))),
            SK_GET_UUID => Some(to_sys(sk_handle_get_opt_inner(fd, SK_GET_UUID, arg, 16))),
            SK_SET_TERMIOS | TIOCSETAW | TIOCSETAF => {
                Some(sk_handle_set_opt(fd, req, arg, size_of::<DarwinBtTermios>() as u64))
            }
            SK_GET_TERMIOS => {
                Some(to_sys(sk_handle_get_opt_inner(fd, SK_GET_TERMIOS, arg, size_of::<DarwinBtTermios>() as u32)))
            }
            TIOCMGET => {
                if !valid_guest_range(arg, size_of::<u32>() as u64) {
                    return Some(Sys::fail(d::EFAULT_));
                }
                // SAFETY: valid_guest_range verified above.
                unsafe { ptr::write_unaligned(arg as usize as *mut u32, TIOCM_ONLINE) };
                Some(Sys::ok(0))
            }
            FIOASYNC | TIOCEXCL | TIOCNXCL | TIOCFLUSH | TIOCMSET | TIOCSDTR | TIOCCDTR => Some(Sys::ok(0)),
            _ => None, // Let CTLIOCGINFO / FIONBIO / etc. fall through to bsd.rs
        };
    }
    if !is_bt_fd(fd) {
        return None;
    }
    match req {
        TIOCGETA => {
            if !valid_guest_range(arg, size_of::<DarwinBtTermios>() as u64) {
                return Some(Sys::fail(d::EFAULT_));
            }
            let _hold = Hold::new(&BT_FDS_LOCK);
            // SAFETY: guarded by BT_FDS_LOCK and valid_guest_range verified above.
            unsafe {
                if let Some(e) = (*BT_FDS.get()).iter().find(|e| e.fd == fd) {
                    ptr::write_unaligned(arg as usize as *mut DarwinBtTermios, e.termios);
                    return Some(Sys::ok(0));
                }
            }
            Some(Sys::fail(d::EBADF_))
        }
        TIOCSETA | TIOCSETAW | TIOCSETAF => {
            if !valid_guest_range(arg, size_of::<DarwinBtTermios>() as u64) {
                return Some(Sys::fail(d::EFAULT_));
            }
            // SAFETY: valid_guest_range verified above.
            let t = unsafe { ptr::read_unaligned(arg as usize as *const DarwinBtTermios) };
            let _hold = Hold::new(&BT_FDS_LOCK);
            // SAFETY: guarded by BT_FDS_LOCK.
            unsafe {
                if let Some(e) = (*BT_FDS.get()).iter_mut().find(|e| e.fd == fd) {
                    e.termios = t;
                    return Some(Sys::ok(0));
                }
            }
            Some(Sys::fail(d::EBADF_))
        }
        FIONREAD => {
            if !valid_guest_range(arg, size_of::<c_int>() as u64) {
                return Some(Sys::fail(d::EFAULT_));
            }
            let mut avail: c_int = 0;
            // SAFETY: Linux FIONREAD (0x541b) on Unix stream socketpair fd.
            let r = unsafe { libc::ioctl(fd, 0x541b, &mut avail as *mut c_int) };
            if r < 0 {
                return Some(Sys::fail(d::err(errno())));
            }
            // SAFETY: valid_guest_range verified above.
            unsafe { ptr::write_unaligned(arg as usize as *mut c_int, avail) };
            Some(Sys::ok(0))
        }
        FIONBIO => {
            if !valid_guest_range(arg, size_of::<c_int>() as u64) {
                return Some(Sys::fail(d::EFAULT_));
            }
            // SAFETY: valid_guest_range verified above.
            let on = unsafe { ptr::read_unaligned(arg as usize as *const c_int) };
            // SAFETY: fcntl on valid open fd.
            unsafe {
                let fl = libc::fcntl(fd, libc::F_GETFL);
                if fl < 0 {
                    return Some(Sys::fail(d::err(errno())));
                }
                let next = if on != 0 { fl | libc::O_NONBLOCK } else { fl & !libc::O_NONBLOCK };
                if libc::fcntl(fd, libc::F_SETFL, next) < 0 {
                    return Some(Sys::fail(d::err(errno())));
                }
            }
            Some(Sys::ok(0))
        }
        TIOCMGET => {
            if !valid_guest_range(arg, size_of::<u32>() as u64) {
                return Some(Sys::fail(d::EFAULT_));
            }
            // SAFETY: valid_guest_range verified above.
            unsafe { ptr::write_unaligned(arg as usize as *mut u32, TIOCM_ONLINE) };
            Some(Sys::ok(0))
        }
        FIOASYNC | TIOCEXCL | TIOCNXCL | TIOCFLUSH | TIOCMSET | TIOCSDTR | TIOCCDTR => Some(Sys::ok(0)),
        _ => Some(Sys::fail(d::ENOTTY_)),
    }
}

/// Opens `/dev/btwake` (no-op wake descriptor).
pub fn open_wake(lflags: c_int) -> Sys {
    // SAFETY: opens /dev/null with O_CLOEXEC.
    let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | (lflags & libc::O_CLOEXEC)) };
    if fd < 0 {
        Sys::fail(d::err(errno()))
    } else {
        Sys::ok(fd as u64)
    }
}

/// Opens `/dev/cu.bluetooth`, `/dev/uart.bluetooth`, or `/dev/bt-hci`, connecting to `<scratch>/bt.sock`.
pub fn open_device(lflags: c_int) -> Sys {
    let mut sock = [0u8; path::kMax];
    if !socket_path(&mut sock) {
        return Sys::fail(d::ENOENT_);
    }
    match open_device_to(cbuf(&sock), lflags) {
        Ok(fd) => Sys::ok(fd as u64),
        Err(e) => Sys::fail(e),
    }
}

struct ProxyArgs {
    guest_side: c_int,
    host_side: c_int,
}

fn write_all_fd(fd: c_int, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        // SAFETY: send(MSG_NOSIGNAL) on open stream socket.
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

fn proxy_loop(guest_side: c_int, host_side: c_int) {
    let mut g2h = H4Framer::new();
    let mut h2g = H4Framer::new();
    let mut shim = HciShim::default();
    let mut buf = [0u8; 4096];

    loop {
        let mut fds = [
            libc::pollfd { fd: guest_side, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: host_side, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: blocks in poll(2) until guest writes H4 or host delivers an HCI event.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if r < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            break;
        }

        // Guest -> Host
        if fds[0].revents & libc::POLLIN != 0 {
            // SAFETY: reads guest bytes from socketpair.
            let n = unsafe { libc::read(guest_side, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                if n < 0 && errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            for mut frame in g2h.feed(&buf[..n as usize]) {
                if let Some(local_ev) = shim.local_answer(&frame) {
                    if !write_all_fd(guest_side, &local_ev) {
                        break;
                    }
                    continue;
                }
                shim.fix_command(&mut frame);
                if !write_all_fd(host_side, &frame) {
                    break;
                }
            }
        } else if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }

        // Host -> Guest
        if fds[1].revents & libc::POLLIN != 0 {
            // SAFETY: reads host controller bytes from bt.sock.
            let n = unsafe { libc::read(host_side, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                if n < 0 && errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            for mut frame in h2g.feed(&buf[..n as usize]) {
                shim.fix_event(&mut frame);
                if !write_all_fd(guest_side, &frame) {
                    break;
                }
            }
        } else if fds[1].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }
    }

    // SAFETY: closes both proxy descriptors; closing host_side triggers bt_link.rs HCI Reset + HAL close.
    unsafe {
        libc::close(guest_side);
        libc::close(host_side);
    }
}

extern "C" fn proxy_entry(arg: *mut c_void) -> *mut c_void {
    // SAFETY: arg was Box::into_raw(Box::new(ProxyArgs { .. })) in open_device_to.
    let args = unsafe { Box::from_raw(arg.cast::<ProxyArgs>()) };
    proxy_loop(args.guest_side, args.host_side);
    ptr::null_mut()
}

fn spawn_proxy(guest_side: c_int, host_side: c_int) -> bool {
    let raw = Box::into_raw(Box::new(ProxyArgs { guest_side, host_side })).cast::<c_void>();
    // SAFETY: starts a detached host thread (signals::create_host_thread masks guest SIGSYS handling).
    unsafe {
        let mut attr = MaybeUninit::<libc::pthread_attr_t>::uninit();
        if libc::pthread_attr_init(attr.as_mut_ptr()) != 0 {
            drop(Box::from_raw(raw.cast::<ProxyArgs>()));
            return false;
        }
        let mut ok = libc::pthread_attr_setdetachstate(attr.as_mut_ptr(), libc::PTHREAD_CREATE_DETACHED) == 0;
        if ok {
            let mut tid = MaybeUninit::<libc::pthread_t>::uninit();
            #[cfg(not(test))]
            let rc = crate::signals::create_host_thread(tid.as_mut_ptr(), attr.as_ptr(), proxy_entry, raw);
            #[cfg(test)]
            let rc = libc::pthread_create(tid.as_mut_ptr(), attr.as_ptr(), proxy_entry, raw);
            ok = rc == 0;
        }
        libc::pthread_attr_destroy(attr.as_mut_ptr());
        if !ok {
            drop(Box::from_raw(raw.cast::<ProxyArgs>()));
        }
        ok
    }
}

/// Connects to `sock_path` (`AF_UNIX`, `SOCK_STREAM`, same-UID verified) and returns the guest-facing socketpair fd.
pub fn open_device_to(sock_path: &CStr, lflags: c_int) -> Result<c_int, c_int> {
    let host_fd = connect_bt_sock(sock_path)?;
    // SAFETY: socketpair setup for serial H4 proxy.
    unsafe {
        let mut pair = [0 as c_int; 2];
        let pflags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | (lflags & libc::O_NONBLOCK);
        if libc::socketpair(libc::AF_UNIX, pflags, 0, pair.as_mut_ptr()) != 0 {
            let e = d::err(errno());
            libc::close(host_fd);
            return Err(e);
        }
        // Keep proxy's end blocking so poll()+write_all_fd never busy-spins.
        let fl = libc::fcntl(pair[1], libc::F_GETFL);
        if fl >= 0 && (fl & libc::O_NONBLOCK) != 0 {
            libc::fcntl(pair[1], libc::F_SETFL, fl & !libc::O_NONBLOCK);
        }

        register_fd(pair[0]);
        if !spawn_proxy(pair[1], host_fd) {
            close_fd(pair[0]);
            libc::close(pair[0]);
            libc::close(pair[1]);
            libc::close(host_fd);
            return Err(d::EAGAIN_);
        }
        Ok(pair[0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    // Serialize Skywalk global-control tests since SK_CTL is process-global.
    static SK_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockaddrCtl {
        sc_len: u8,
        sc_family: u8,
        ss_sysaddr: u16,
        sc_id: u32,
        sc_unit: u32,
        sc_reserved: [u32; 5],
    }

    fn poll_readable(fd: c_int, timeout_ms: c_int) -> bool {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let r = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        r > 0 && (pfd.revents & libc::POLLIN) != 0
    }

    #[test]
    fn skywalk_abi_offsets_match_xnu_and_ios27() {
        assert_eq!(kBtEnv, c"BT_HCI_TRANSPORT=H4:POSIX");
        assert_eq!(size_of::<ChInit>(), 72);
        assert_eq!(size_of::<NxprovParams>(), 192);
        assert_eq!(size_of::<ChInfo>(), 384);
        assert_eq!(size_of::<UserChannelSchemaHdr>(), 368);
        assert_eq!(size_of::<UserChannelRing>(), 96);
        assert_eq!(size_of::<UserSlotDesc>(), 8);
        assert_eq!(size_of::<MetadataPreamble>(), 16);
        assert_eq!(size_of::<UserBuflet>(), 42);
        assert_eq!(size_of::<UserQuantum>(), 80);
        assert_eq!(size_of::<UserPacket>(), 160);
        assert_eq!(offset_of!(ChInfo, cinfo_mem_base), 288);
        assert_eq!(offset_of!(ChInfo, cinfo_nxprov_params) + offset_of!(NxprovParams, nxp_max_frags), 212);
        assert_eq!(offset_of!(UserChannelSchemaHdr, csm_md_type), 336);
        assert_eq!(offset_of!(UserChannelSchemaHdr, csm_md_subtype), 340);
    }

    #[test]
    fn h4_framer_handles_splits_and_ibs_bytes() {
        let mut f = H4Framer::new();
        let mut stream = vec![0xfe, 0xfa]; // Qualcomm IBS sleep/wake bytes ignored between frames
        stream.extend_from_slice(&[H4_COMMAND, 0x03, 0x0c, 0x00]);
        stream.extend_from_slice(&[H4_ACL, 0x01, 0x00, 0x02, 0x00, 0x11, 0x22]);
        stream.extend_from_slice(&[H4_EVENT, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]);

        let mut got = Vec::new();
        for ch in stream.chunks(1) {
            got.extend(f.feed(ch));
        }
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], vec![H4_COMMAND, 0x03, 0x0c, 0x00]);
        assert_eq!(got[1], vec![H4_ACL, 0x01, 0x00, 0x02, 0x00, 0x11, 0x22]);
        assert_eq!(got[2], vec![H4_EVENT, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]);
    }

    #[test]
    fn hci_shim_answers_vscs_and_handles_airdrop_dup_bypass() {
        let mut shim = HciShim::default();

        // Apple/Broadcom VSC (0xfc01) answered locally with status 0 in BTVC/VM mode.
        let vsc = [H4_COMMAND, 0x01, 0xfc, 0x01, 0xaa];
        let cc = shim.local_answer(&vsc).expect("VSC intercepted");
        assert_eq!(cc, vec![H4_EVENT, 0x0e, 0x04, 0x01, 0x01, 0xfc, 0x00]);

        // Broadcom 0xfce2 sub-op 0x1e enables AirDrop dup-bypass.
        let dup_on = [H4_COMMAND, 0xe2, 0xfc, 0x08, 0x1e, 0, 0, 0, 1, 0, 0, 0];
        assert!(shim.local_answer(&dup_on).is_some());
        assert!(shim.dup_bypass);

        // LE Set Extended Scan Enable (0x2042) has Filter_Duplicates (byte 5) cleared while dup_bypass is on.
        let mut ext_scan = [H4_COMMAND, 0x42, 0x20, 0x06, 0x01, 0x01, 0, 0, 0, 0];
        assert!(shim.fix_command(&mut ext_scan));
        assert_eq!(ext_scan[5], 0x00);

        // HCI Reset clears dup_bypass and is NOT locally swallowed.
        let reset = [H4_COMMAND, 0x03, 0x0c, 0x00];
        assert!(shim.local_answer(&reset).is_none());
        assert!(!shim.dup_bypass);

        // Write_LE_Host_Support (0x0c6d) clears Simultaneous_LE_Host.
        let mut le_host = [H4_COMMAND, 0x6d, 0x0c, 0x02, 0x01, 0x01];
        assert!(shim.fix_command(&mut le_host));
        assert_eq!(le_host[5], 0x00);

        // Event fix: 0x0c6d error becomes 0x00.
        let mut cc_err = [H4_EVENT, 0x0e, 0x04, 0x01, 0x6d, 0x0c, 0x12];
        assert!(shim.fix_event(&mut cc_err));
        assert_eq!(cc_err[6], 0x00);
    }

    #[test]
    fn proxy_forwards_h4_intercepts_vsc_and_handles_termios_ioctls() {
        let dir = std::env::temp_dir().join(format!("oneios-ikernel-bt-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("bt.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut cmd = [0u8; 4];
            conn.read_exact(&mut cmd).unwrap();
            assert_eq!(cmd, [H4_COMMAND, 0x03, 0x0c, 0x00], "only standard HCI Reset should hit host");
            conn.write_all(&[H4_EVENT, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]).unwrap();
            let mut eof = [0u8; 1];
            let _ = conn.read(&mut eof);
        });

        let cpath = CString::new(sock_path.display().to_string()).unwrap();
        let fd = open_device_to(&cpath, libc::O_RDWR | libc::O_CLOEXEC).unwrap();
        assert!(is_bt_fd(fd));

        // 1. VSC 0xfc01 is answered locally by the shim without hitting the host server.
        let vsc = [H4_COMMAND, 0x01, 0xfc, 0x00];
        assert_eq!(unsafe { libc::write(fd, vsc.as_ptr().cast(), vsc.len()) }, 4);
        let mut ev = [0u8; 7];
        assert_eq!(unsafe { libc::read(fd, ev.as_mut_ptr().cast(), ev.len()) }, 7);
        assert_eq!(ev, [H4_EVENT, 0x0e, 0x04, 0x01, 0x01, 0xfc, 0x00]);

        // 2. Standard HCI Reset (0x0c03) is forwarded to the host server and its CC returns.
        let reset = [H4_COMMAND, 0x03, 0x0c, 0x00];
        assert_eq!(unsafe { libc::write(fd, reset.as_ptr().cast(), reset.len()) }, 4);
        assert_eq!(unsafe { libc::read(fd, ev.as_mut_ptr().cast(), ev.len()) }, 7);
        assert_eq!(ev, [H4_EVENT, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]);

        // 3. Termios defaults & non-BT ioctl handling.
        assert_eq!(ioctl(fd, TIOCEXCL, 0), Some(Sys::ok(0)));
        assert_eq!(ioctl(fd, TIOCFLUSH, 0), Some(Sys::ok(0)));

        close_fd(fd);
        assert!(!is_bt_fd(fd));
        unsafe { libc::close(fd) };
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Simulates iOS 27 `libsystem_kernel.dylib`'s exact `os_channel_create` + `os_channel_get_next_slot`
    /// + `os_channel_advance_slot` + `os_channel_sync` verification (including redzone cookie & metadata checks)
    /// over `com.apple.uart.sk.bluetooth` -> `bt.sock`.
    fn run_skywalk_roundtrip(upp: bool) {
        let _guard = SK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let dir = std::env::temp_dir().join(format!(
            "oneios-ikernel-bt-sk-{}-{}",
            std::process::id(),
            if upp { "upp" } else { "slot" }
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("bt.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            // Must receive standard HCI Reset (0x0c03), NOT the intercepted VSC (0xfc01).
            let mut cmd = [0u8; 4];
            conn.read_exact(&mut cmd).unwrap();
            assert_eq!(cmd, [H4_COMMAND, 0x03, 0x0c, 0x00]);
            conn.write_all(&[H4_EVENT, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]).unwrap();
            // Wait until client disconnects (proving clean HAL release!).
            let mut eof = [0u8; 1];
            let n = conn.read(&mut eof).unwrap();
            assert_eq!(n, 0, "expected clean EOF on bt.sock when bluetoothd closes control/channel");
        });

        let cpath = CString::new(sock_path.display().to_string()).unwrap();
        set_socket(&cpath);

        // 1. Create a PF_SYSTEM control socket stand-in and connect to com.apple.uart.sk.bluetooth.
        let ctl_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        assert!(ctl_fd >= 0);
        let sac = SockaddrCtl {
            sc_len: size_of::<SockaddrCtl>() as u8,
            sc_family: DARWIN_AF_SYSTEM,
            ss_sysaddr: 2,
            sc_id: kCtlSkId,
            sc_unit: 0,
            sc_reserved: [0; 5],
        };
        assert_eq!(
            connect(ctl_fd, ptr::from_ref(&sac) as usize as u64, size_of::<SockaddrCtl>() as u64),
            Some(Sys::ok(0))
        );

        // 2. setsockopt(IOAOSSKYSETCHANNELSPEC) and getsockopt(IOAOSSKYGETCHANNELUUID) + termios roundtrip.
        let spec: [u32; 3] = [2048, 16, 16];
        let set_args =
            [ctl_fd as u64, DARWIN_SYSPROTO_CONTROL as u64, SK_SET_SPEC as u64, spec.as_ptr() as usize as u64, 12];
        assert_eq!(sockopt(ctl_fd, &set_args, false), Some(Sys::ok(0)));

        let mut uuid = [0u8; 16];
        let mut uuid_len = 16u32;
        let get_uuid_args = [
            ctl_fd as u64,
            DARWIN_SYSPROTO_CONTROL as u64,
            SK_GET_UUID as u64,
            uuid.as_mut_ptr() as usize as u64,
            ptr::from_mut(&mut uuid_len) as usize as u64,
        ];
        assert_eq!(sockopt(ctl_fd, &get_uuid_args, true), Some(Sys::ok(0)));
        assert_eq!(uuid_len, 16);
        assert_ne!(uuid, [0u8; 16]);

        let mut tio: DarwinBtTermios = unsafe { zeroed() };
        let mut tio_len = size_of::<DarwinBtTermios>() as u32;
        let get_tio_args = [
            ctl_fd as u64,
            DARWIN_SYSPROTO_CONTROL as u64,
            SK_GET_TERMIOS as u64,
            ptr::from_mut(&mut tio) as usize as u64,
            ptr::from_mut(&mut tio_len) as usize as u64,
        ];
        assert_eq!(sockopt(ctl_fd, &get_tio_args, true), Some(Sys::ok(0)));
        assert_eq!(tio.ispeed, kLineSpeed);

        // 3. __channel_open (510) and __channel_get_info (511).
        let mut init: ChInit = unsafe { zeroed() };
        init.ci_version = CHANNEL_INIT_CURRENT_VERSION;
        init.ci_ch_mode = if upp { CHMODE_USER_PACKET_POOL | CHMODE_EXCLUSIVE } else { CHMODE_EXCLUSIVE };
        init.ci_ch_ring_id = CHANNEL_RING_ID_ANY;
        init.ci_nx_port = NEXUS_PORT_KERNEL_PIPE_CLIENT;
        init.ci_nx_uuid = uuid;

        let open_res = channel_open(&[ptr::from_mut(&mut init) as usize as u64, size_of::<ChInit>() as u64]);
        assert_eq!(open_res.err, 0);
        assert_ne!(init.ci_guard, 0);
        let chan_fd = open_res.v0 as c_int;
        assert!(chan_fd >= 0);

        let mut cinfo: ChInfo = unsafe { zeroed() };
        let info_res =
            channel_get_info(&[chan_fd as u64, ptr::from_mut(&mut cinfo) as usize as u64, size_of::<ChInfo>() as u64]);
        assert_eq!(info_res, Sys::ok(0));
        assert_eq!(cinfo.cinfo_nx_uuid, uuid);
        assert_eq!(cinfo.cinfo_first_tx_ring, 0);
        assert_eq!(cinfo.cinfo_last_tx_ring, 0);
        assert_eq!(cinfo.cinfo_first_rx_ring, 0);
        assert_eq!(cinfo.cinfo_last_rx_ring, 0);
        assert_eq!(cinfo.cinfo_nxprov_params.nxp_buf_size, 2048);
        assert_eq!(cinfo.cinfo_nxprov_params.nxp_tx_slots, 16);
        assert_eq!(cinfo.cinfo_nxprov_params.nxp_rx_slots, 16);
        assert_eq!(cinfo.cinfo_nxprov_params.nxp_max_frags, 1);

        // Verify schema header matches libsystem_kernel's exact checks!
        let schema_base = cinfo.cinfo_mem_base + cinfo.cinfo_schema_offset;
        let schema = unsafe { &*(schema_base as usize as *const UserChannelSchemaHdr) };
        assert_eq!(schema.csm_ver, CSM_CURRENT_VERSION);
        assert_ne!(schema.csm_flags & CSM_ACTIVE, 0);
        assert_eq!(schema.csm_tx_rings, 1);
        assert_eq!(schema.csm_rx_rings, 1);
        assert_eq!(schema.csm_allocator_ring_pairs, if upp { 1 } else { 0 });
        assert_eq!(schema.csm_md_type, NEXUS_META_TYPE_PACKET);
        assert_eq!(schema.csm_md_subtype, NEXUS_META_SUBTYPE_RAW);
        let redzone_cookie = schema.csm_md_redzone_cookie;

        let ring_ofs = unsafe {
            core::slice::from_raw_parts(
                (schema_base + size_of::<UserChannelSchemaHdr>() as u64) as usize as *const RingOfs,
                if upp { 4 } else { 2 },
            )
        };
        let tx_ring = unsafe { &mut *((schema_base + ring_ofs[0].ring_off) as usize as *mut UserChannelRing) };
        let tx_sds = unsafe {
            core::slice::from_raw_parts_mut((schema_base + ring_ofs[0].sd_off) as usize as *mut UserSlotDesc, 16)
        };
        let rx_ring = unsafe { &mut *((schema_base + ring_ofs[1].ring_off) as usize as *mut UserChannelRing) };
        let rx_sds = unsafe {
            core::slice::from_raw_parts_mut((schema_base + ring_ofs[1].sd_off) as usize as *mut UserSlotDesc, 16)
        };

        let tx_md_base = (tx_ring as *const UserChannelRing as usize as u64) + tx_ring.ring_md_base;
        let tx_buf_base = (tx_ring as *const UserChannelRing as usize as u64) + tx_ring.ring_def_buf_base;
        let rx_md_base = (rx_ring as *const UserChannelRing as usize as u64) + rx_ring.ring_md_base;
        let rx_buf_base = (rx_ring as *const UserChannelRing as usize as u64) + rx_ring.ring_def_buf_base;

        // Helper matching libsystem_kernel's _METADATA_VERIFY + _initialize_metadata_address!
        let verify_pkt = |md_base: u64, midx: u32| -> *mut UserPacket {
            let pre_addr = md_base + u64::from(midx) * u64::from(tx_ring.ring_md_size);
            let q_addr = pre_addr + size_of::<MetadataPreamble>() as u64;
            let pre = unsafe { &*(pre_addr as usize as *const MetadataPreamble) };
            assert_eq!(pre.mdp_redzone, (q_addr - md_base) ^ redzone_cookie, "redzone mismatch!");
            assert_eq!(pre.mdp_idx, midx);
            let pkt = unsafe { &*(q_addr as usize as *const UserPacket) };
            assert_eq!(pkt.pkt_bufs_cnt, 1);
            assert_eq!(pkt.pkt_bufs_max, 1);
            let bidx = pkt.pkt_qum.qum_buf.bidx;
            let nbft_idx = pkt.pkt_qum.qum_buf.nbft_idx;
            assert_ne!(bidx, OBJ_IDX_NONE);
            assert_eq!(nbft_idx, OBJ_IDX_NONE);
            q_addr as usize as *mut UserPacket
        };

        // 4. Write two commands into TX ring:
        //    Slot 0: Broadcom VSC 0xfc01 (must be answered locally by HciShim!)
        //    Slot 1: Standard HCI Reset 0x0c03 (must go to bt.sock and return CC!)
        let cmds: [&[u8]; 2] = [&[H4_COMMAND, 0x01, 0xfc, 0x00], &[H4_COMMAND, 0x03, 0x0c, 0x00]];
        for (i, cmd) in cmds.iter().enumerate() {
            let slot_idx = tx_ring.ring_head as usize;
            let midx = if upp {
                // Allocate from ALLOC ring (just like os_channel_packet_alloc).
                let alloc_ring =
                    unsafe { &mut *((schema_base + ring_ofs[2].ring_off) as usize as *mut UserChannelRing) };
                let alloc_sds = unsafe {
                    core::slice::from_raw_parts_mut(
                        (schema_base + ring_ofs[2].sd_off) as usize as *mut UserSlotDesc,
                        alloc_ring.ring_num_slots as usize,
                    )
                };
                assert_ne!(alloc_ring.ring_head, alloc_ring.ring_tail);
                let aidx = alloc_ring.ring_head as usize;
                assert_ne!(alloc_sds[aidx].sd_flags & SD_IDX_VALID, 0);
                let m = alloc_sds[aidx].sd_md_idx;
                alloc_sds[aidx].sd_md_idx = OBJ_IDX_NONE;
                alloc_sds[aidx].sd_flags &= !SD_IDX_VALID;
                alloc_ring.ring_head = (alloc_ring.ring_head + 1) % alloc_ring.ring_num_slots;
                assert_eq!(tx_sds[slot_idx].sd_flags & SD_IDX_VALID, 0);
                tx_sds[slot_idx].sd_md_idx = m;
                tx_sds[slot_idx].sd_flags |= SD_IDX_VALID;
                m
            } else {
                assert_ne!(tx_sds[slot_idx].sd_flags & SD_IDX_VALID, 0);
                tx_sds[slot_idx].sd_md_idx
            };
            let pkt = unsafe { &mut *verify_pkt(tx_md_base, midx) };
            let baddr = tx_buf_base + u64::from(pkt.pkt_qum.qum_buf.bidx) * u64::from(tx_ring.ring_def_buf_size);
            unsafe { ptr::copy_nonoverlapping(cmd.as_ptr(), baddr as usize as *mut u8, cmd.len()) };
            pkt.pkt_qum.qum_len = cmd.len() as u32;
            pkt.pkt_qum.qum_buf.doff = 0;
            pkt.pkt_qum.qum_buf.dlen = cmd.len() as u32;
            pkt.pkt_qum.qum_qflags = QUM_F_FINALIZED;
            tx_ring.ring_head = ((slot_idx + 1) as u32) % tx_ring.ring_num_slots;
            let _ = i;
        }

        let tx_flags = if upp { CHANNEL_SYNCF_ALLOC | CHANNEL_SYNCF_FREE } else { 0 };
        assert_eq!(channel_sync(&[chan_fd as u64, CHANNEL_SYNC_TX as u64, tx_flags as u64]), Sys::ok(0));
        assert_eq!(tx_ring.ring_head, tx_ring.ring_khead);

        // 5. Wait for chan_fd to wake poll(POLLIN) with FIONREAD > 0 and receive BOTH events!
        let mut received: Vec<Vec<u8>> = Vec::new();
        while received.len() < 2 {
            assert!(poll_readable(chan_fd, 3000), "chan_fd should become POLLIN when HCI event arrives");
            let mut avail: c_int = 0;
            assert_eq!(unsafe { libc::ioctl(chan_fd, 0x541b, &mut avail) }, 0);
            assert!(avail > 0, "FIONREAD on chan_fd must be > 0 for kevent EVFILT_READ data");

            let rx_flags = if upp { CHANNEL_SYNCF_FREE } else { 0 };
            assert_eq!(channel_sync(&[chan_fd as u64, CHANNEL_SYNC_RX as u64, rx_flags as u64]), Sys::ok(0));
            while rx_ring.ring_head != rx_ring.ring_tail {
                let sidx = rx_ring.ring_head as usize;
                assert_ne!(rx_sds[sidx].sd_flags & SD_IDX_VALID, 0);
                let midx = rx_sds[sidx].sd_md_idx;
                let pkt = unsafe { &*verify_pkt(rx_md_base, midx) };
                assert_ne!(pkt.pkt_qum.qum_qflags & QUM_F_FINALIZED, 0);
                let baddr = rx_buf_base + u64::from(pkt.pkt_qum.qum_buf.bidx) * u64::from(rx_ring.ring_def_buf_size);
                let doff = pkt.pkt_qum.qum_buf.doff as usize;
                let dlen = pkt.pkt_qum.qum_buf.dlen as usize;
                let data = unsafe { core::slice::from_raw_parts((baddr as usize as *const u8).add(doff), dlen) };
                received.push(data.to_vec());
                if upp {
                    // Detach + return to FREE ring (just like os_channel_slot_detach_packet + os_channel_packet_free).
                    rx_sds[sidx].sd_md_idx = OBJ_IDX_NONE;
                    rx_sds[sidx].sd_flags &= !SD_IDX_VALID;
                    let free_ring =
                        unsafe { &mut *((schema_base + ring_ofs[3].ring_off) as usize as *mut UserChannelRing) };
                    let free_sds = unsafe {
                        core::slice::from_raw_parts_mut(
                            (schema_base + ring_ofs[3].sd_off) as usize as *mut UserSlotDesc,
                            free_ring.ring_num_slots as usize,
                        )
                    };
                    let fidx = free_ring.ring_head as usize;
                    free_sds[fidx].sd_md_idx = midx;
                    free_sds[fidx].sd_flags |= SD_IDX_VALID;
                    free_ring.ring_head = (free_ring.ring_head + 1) % free_ring.ring_num_slots;
                }
                rx_ring.ring_head = ((sidx + 1) as u32) % rx_ring.ring_num_slots;
            }
        }

        assert_eq!(received[0], vec![H4_EVENT, 0x0e, 0x04, 0x01, 0x01, 0xfc, 0x00]);
        assert_eq!(received[1], vec![H4_EVENT, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]);

        // After draining all RX packets, a final sync(RX) must clear POLLIN so kevent sleeps cleanly!
        let rx_flags = if upp { CHANNEL_SYNCF_FREE } else { 0 };
        assert_eq!(channel_sync(&[chan_fd as u64, CHANNEL_SYNC_RX as u64, rx_flags as u64]), Sys::ok(0));
        assert!(!poll_readable(chan_fd, 20), "chan_fd must go idle once RX ring and queue are drained");

        // 6. Close control first (bluetoothd's teardown order), verify channel turns defunct and bt.sock sees EOF!
        close_fd(ctl_fd);
        unsafe { libc::close(ctl_fd) };
        assert_eq!(schema.csm_flags & CSM_ACTIVE, 0, "closing control must mark Skywalk channel defunct");
        server.join().unwrap();

        // 7. Destroy channel (guarded_close_np -> close_fd).
        close_fd(chan_fd);
        unsafe { libc::close(chan_fd) };
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skywalk_channel_slot_mode_roundtrip() {
        run_skywalk_roundtrip(false);
    }

    #[test]
    fn skywalk_channel_upp_mode_roundtrip() {
        run_skywalk_roundtrip(true);
    }

    #[test]
    fn skywalk_channel_ioctl_fallback_opts_and_reconnect() {
        let _guard = SK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let dir = std::env::temp_dir().join(format!("oneios-ikernel-bt-sk-reconn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("bt.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = std::thread::spawn(move || {
            for _session in 0..2 {
                let (mut conn, _) = listener.accept().unwrap();
                let mut eof = [0u8; 1];
                let n = conn.read(&mut eof).unwrap();
                assert_eq!(n, 0);
            }
        });

        let cpath = CString::new(sock_path.display().to_string()).unwrap();
        set_socket(&cpath);

        let mut prev_cookie = 0u64;
        for session in 0..2 {
            let ctl_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
            let sac = SockaddrCtl {
                sc_len: size_of::<SockaddrCtl>() as u8,
                sc_family: DARWIN_AF_SYSTEM,
                ss_sysaddr: 2,
                sc_id: kCtlSkId,
                sc_unit: session,
                sc_reserved: [0; 5],
            };
            assert_eq!(
                connect(ctl_fd, ptr::from_ref(&sac) as usize as u64, size_of::<SockaddrCtl>() as u64),
                Some(Sys::ok(0))
            );
            let spec: [u32; 3] = [1024, 8, 8];
            assert_eq!(ioctl(ctl_fd, SK_SET_SPEC, spec.as_ptr() as usize as u64), Some(Sys::ok(0)));
            let mut got_spec = [0u32; 3];
            assert_eq!(ioctl(ctl_fd, SK_GET_SPEC, got_spec.as_mut_ptr() as usize as u64), Some(Sys::ok(0)));
            assert_eq!(got_spec, spec);
            let mut uuid = [0u8; 16];
            assert_eq!(ioctl(ctl_fd, SK_GET_UUID, uuid.as_mut_ptr() as usize as u64), Some(Sys::ok(0)));
            assert_ne!(uuid, [0u8; 16]);

            let mut init: ChInit = unsafe { zeroed() };
            init.ci_version = CHANNEL_INIT_CURRENT_VERSION;
            init.ci_ch_ring_id = CHANNEL_RING_ID_ANY;
            init.ci_nx_port = NEXUS_PORT_KERNEL_PIPE_CLIENT;
            init.ci_nx_uuid = uuid;
            let open_res = channel_open(&[ptr::from_mut(&mut init) as usize as u64, size_of::<ChInit>() as u64]);
            assert_eq!(open_res.err, 0);
            let chan_fd = open_res.v0 as c_int;

            // Verify __channel_set_opt / __channel_get_opt (514 / 513).
            let set_thresh = ChEvThresh { cet_unit: 1, cet_value: 64 };
            assert_eq!(
                channel_set_opt(&[
                    chan_fd as u64,
                    CHOPT_RX_LOWAT_THRESH as u64,
                    ptr::from_ref(&set_thresh) as usize as u64,
                    size_of::<ChEvThresh>() as u64,
                ]),
                Sys::ok(0)
            );
            let mut get_thresh = ChEvThresh::default();
            let mut len = size_of::<ChEvThresh>() as u32;
            assert_eq!(
                channel_get_opt(&[
                    chan_fd as u64,
                    CHOPT_RX_LOWAT_THRESH as u64,
                    ptr::from_mut(&mut get_thresh) as usize as u64,
                    ptr::from_mut(&mut len) as usize as u64,
                ]),
                Sys::ok(0)
            );
            assert_eq!(get_thresh, set_thresh);

            let mut cinfo: ChInfo = unsafe { zeroed() };
            assert_eq!(
                channel_get_info(&[
                    chan_fd as u64,
                    ptr::from_mut(&mut cinfo) as usize as u64,
                    size_of::<ChInfo>() as u64,
                ]),
                Sys::ok(0)
            );
            let schema = unsafe {
                &*((cinfo.cinfo_mem_base + cinfo.cinfo_schema_offset) as usize as *const UserChannelSchemaHdr)
            };
            if prev_cookie == 0 {
                prev_cookie = schema.csm_md_redzone_cookie;
            } else {
                assert_eq!(
                    schema.csm_md_redzone_cookie, prev_cookie,
                    "redzone cookie must remain stable across reconnects for libsystem_kernel"
                );
            }

            // Close channel first in session 0, control first in session 1.
            if session == 0 {
                close_fd(chan_fd);
                unsafe { libc::close(chan_fd) };
                close_fd(ctl_fd);
                unsafe { libc::close(ctl_fd) };
            } else {
                close_fd(ctl_fd);
                unsafe { libc::close(ctl_fd) };
                close_fd(chan_fd);
                unsafe { libc::close(chan_fd) };
            }
        }

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Exercises Boot #17's non-UPP channel with explicit RX sync for reset, then reads completed
    /// packets directly from the ring after EV_CLEAR/EPOLLET readiness.
    /// - Verifies WCN785x handle-0x0000 / 0x0edc diagnostic ACL packets are filtered before entering the RX ring.
    /// - Verifies `HciShim` local VSC answers, `0x1002` mask normalization, `0x0c6d` command/event fixups, and
    ///   RX ring-full burst re-signaling (> 62 queued frames).
    #[test]
    fn skywalk_epollet_bluetoothd_startup_sequence_and_burst() {
        let _guard = SK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let dir = std::env::temp_dir().join(format!("oneios-ikernel-bt-epollet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("bt.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut framer = H4Framer::new();
            let mut buf = [0u8; 256];
            let mut got_ops: Vec<u16> = Vec::new();
            while got_ops.len() < 9 {
                let n = conn.read(&mut buf).unwrap();
                assert!(n > 0);
                for frame in framer.feed(&buf[..n]) {
                    assert_eq!(frame[0], H4_COMMAND);
                    let op = u16::from_le_bytes([frame[1], frame[2]]);
                    got_ops.push(op);
                    match op {
                        0x0c03 => {
                            conn.write_all(&[H4_EVENT, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]).unwrap();
                        }
                        0x1001 => {
                            // Inject unsolicited WCN785x diagnostic ACL packets (handle 0x0000 and 0x0edc) before CC.
                            let mut diag0 = vec![H4_ACL, 0x00, 0x20, 24, 0];
                            diag0.resize(29, 0xaa);
                            let mut diag_qca = vec![H4_ACL, 0xdc, 0x2e, 24, 0];
                            diag_qca.resize(29, 0xbb);
                            conn.write_all(&diag0).unwrap();
                            conn.write_all(&diag_qca).unwrap();
                            conn.write_all(&[
                                H4_EVENT, 0x0e, 0x0c, 0x01, 0x01, 0x10, 0x00, 12, 0, 0, 12, 0x1d, 0, 1, 0,
                            ])
                            .unwrap();
                        }
                        0x1002 => {
                            // Read_Local_Supported_Commands (7 + 64 bytes), octet 18 bits 2/3 initially 0.
                            let mut ev = vec![0u8; 7 + 64];
                            ev[0] = H4_EVENT;
                            ev[1] = 0x0e;
                            ev[2] = 4 + 64;
                            ev[3] = 1;
                            ev[4] = 0x02;
                            ev[5] = 0x10;
                            ev[6] = 0x00;
                            conn.write_all(&ev).unwrap();
                        }
                        0x1009 => {
                            conn.write_all(&[
                                H4_EVENT, 0x0e, 0x0a, 0x01, 0x09, 0x10, 0x00, 0x2f, 0x53, 0x4a, 0x90, 0xa4, 0xa4,
                            ])
                            .unwrap();
                        }
                        0x0c6d => {
                            // Verify HciShim cleared Simultaneous_LE_Host (byte 5) before forwarding.
                            assert_eq!(frame[5], 0x00, "0x0c6d Simultaneous_LE_Host must be cleared");
                            // Reply with error status 0x12; HciShim::fix_event must normalize to 0x00.
                            conn.write_all(&[H4_EVENT, 0x0e, 0x04, 0x01, 0x6d, 0x0c, 0x12]).unwrap();
                        }
                        0x2042 => {
                            assert_eq!(frame[5], 0, "AirDrop must receive repeated LE advertisements");
                            conn.write_all(&[H4_EVENT, 0x0e, 0x04, 1, 0x42, 0x20, 0]).unwrap();
                        }
                        0x2035 => {
                            assert_eq!(&frame[4..], &[2, 1, 2, 3, 4, 5, 0xc6]);
                            conn.write_all(&[H4_EVENT, 0x0e, 0x04, 1, 0x35, 0x20, 0]).unwrap();
                        }
                        0x2036 => {
                            assert_eq!((frame.len(), frame[4], frame[14]), (29, 2, 1));
                            conn.write_all(&[H4_EVENT, 0x0e, 0x05, 1, 0x36, 0x20, 0, 20]).unwrap();
                        }
                        0x1003 => {
                            // Trigger a 70-event burst (> rx_slots - 1 = 62) to test ring-full EPOLLET re-signal.
                            for seq in 0u8..70 {
                                conn.write_all(&[H4_EVENT, 0x0e, 0x05, 0x01, 0x03, 0x10, 0x00, seq]).unwrap();
                            }
                        }
                        other => panic!("unexpected opcode {other:#06x}"),
                    }
                }
            }
            assert_eq!(got_ops, [0x0c03, 0x1001, 0x1002, 0x1009, 0x0c6d, 0x2042, 0x2035, 0x2036, 0x1003]);
            let mut eof = [0u8; 1];
            assert_eq!(conn.read(&mut eof).unwrap(), 0);
        });

        let cpath = CString::new(sock_path.display().to_string()).unwrap();
        set_socket(&cpath);

        let ctl_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        let sac = SockaddrCtl {
            sc_len: size_of::<SockaddrCtl>() as u8,
            sc_family: DARWIN_AF_SYSTEM,
            ss_sysaddr: 2,
            sc_id: kCtlSkId,
            sc_unit: 0,
            sc_reserved: [0; 5],
        };
        assert_eq!(
            connect(ctl_fd, ptr::from_ref(&sac) as usize as u64, size_of::<SockaddrCtl>() as u64),
            Some(Sys::ok(0))
        );
        // Boot #16 exact channel spec: buf=1024, tx=63, rx=63, upp=0.
        let spec: [u32; 3] = [1024, 63, 63];
        let set_args =
            [ctl_fd as u64, DARWIN_SYSPROTO_CONTROL as u64, SK_SET_SPEC as u64, spec.as_ptr() as usize as u64, 12];
        assert_eq!(sockopt(ctl_fd, &set_args, false), Some(Sys::ok(0)));
        let mut uuid = [0u8; 16];
        let mut uuid_len = 16u32;
        let get_uuid_args = [
            ctl_fd as u64,
            DARWIN_SYSPROTO_CONTROL as u64,
            SK_GET_UUID as u64,
            uuid.as_mut_ptr() as usize as u64,
            ptr::from_mut(&mut uuid_len) as usize as u64,
        ];
        assert_eq!(sockopt(ctl_fd, &get_uuid_args, true), Some(Sys::ok(0)));

        let mut init: ChInit = unsafe { zeroed() };
        init.ci_version = CHANNEL_INIT_CURRENT_VERSION;
        init.ci_ch_mode = CHMODE_EXCLUSIVE; // upp=0
        init.ci_ch_ring_id = CHANNEL_RING_ID_ANY;
        init.ci_nx_port = NEXUS_PORT_KERNEL_PIPE_CLIENT;
        init.ci_nx_uuid = uuid;
        let open_res = channel_open(&[ptr::from_mut(&mut init) as usize as u64, size_of::<ChInit>() as u64]);
        assert_eq!(open_res.err, 0);
        let chan_fd = open_res.v0 as c_int;

        let mut cinfo: ChInfo = unsafe { zeroed() };
        assert_eq!(
            channel_get_info(&[chan_fd as u64, ptr::from_mut(&mut cinfo) as usize as u64, size_of::<ChInfo>() as u64]),
            Sys::ok(0)
        );
        let schema_base = cinfo.cinfo_mem_base + cinfo.cinfo_schema_offset;
        let ring_ofs = unsafe {
            core::slice::from_raw_parts(
                (schema_base + size_of::<UserChannelSchemaHdr>() as u64) as usize as *const RingOfs,
                2,
            )
        };
        let tx_ring = unsafe { &mut *((schema_base + ring_ofs[0].ring_off) as usize as *mut UserChannelRing) };
        let tx_sds = unsafe {
            core::slice::from_raw_parts_mut((schema_base + ring_ofs[0].sd_off) as usize as *mut UserSlotDesc, 63)
        };
        let rx_ring = unsafe { &mut *((schema_base + ring_ofs[1].ring_off) as usize as *mut UserChannelRing) };
        let rx_sds = unsafe {
            core::slice::from_raw_parts_mut((schema_base + ring_ofs[1].sd_off) as usize as *mut UserSlotDesc, 63)
        };
        let tx_md_base = (tx_ring as *const UserChannelRing as usize as u64) + tx_ring.ring_md_base;
        let tx_buf_base = (tx_ring as *const UserChannelRing as usize as u64) + tx_ring.ring_def_buf_base;
        let rx_md_base = (rx_ring as *const UserChannelRing as usize as u64) + rx_ring.ring_md_base;
        let rx_buf_base = (rx_ring as *const UserChannelRing as usize as u64) + rx_ring.ring_def_buf_base;

        // Register chan_fd with EPOLLET exactly as kevent.rs does for EVFILT_READ | EV_CLEAR.
        let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        assert!(epfd >= 0);
        let mut ev = libc::epoll_event { events: (libc::EPOLLIN | libc::EPOLLRDHUP | libc::EPOLLET) as u32, u64: 1 };
        assert_eq!(unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, chan_fd, &mut ev) }, 0);

        let send_cmd = |cmd: &[u8], tx_ring: &mut UserChannelRing| {
            let sidx = tx_ring.ring_head as usize;
            let midx = tx_sds[sidx].sd_md_idx;
            let pkt_addr =
                tx_md_base + u64::from(midx) * u64::from(tx_ring.ring_md_size) + size_of::<MetadataPreamble>() as u64;
            let pkt = unsafe { &mut *(pkt_addr as usize as *mut UserPacket) };
            let baddr = tx_buf_base + u64::from(pkt.pkt_qum.qum_buf.bidx) * u64::from(tx_ring.ring_def_buf_size);
            unsafe { ptr::copy_nonoverlapping(cmd.as_ptr(), baddr as usize as *mut u8, cmd.len()) };
            pkt.pkt_qum.qum_len = cmd.len() as u32;
            pkt.pkt_qum.qum_buf.doff = 0;
            pkt.pkt_qum.qum_buf.dlen = cmd.len() as u32;
            pkt.pkt_qum.qum_qflags = QUM_F_FINALIZED;
            tx_ring.ring_head = ((sidx + 1) as u32) % tx_ring.ring_num_slots;
            assert_eq!(channel_sync(&[chan_fd as u64, CHANNEL_SYNC_TX as u64, 0]), Sys::ok(0));
        };

        let wait_and_read_batch = |rx_ring: &mut UserChannelRing, explicit_sync: bool| -> Vec<Vec<u8>> {
            let mut out_ev = libc::epoll_event { events: 0, u64: 0 };
            let n = unsafe { libc::epoll_wait(epfd, &mut out_ev, 1, 2000) };
            assert_eq!(n, 1, "EPOLLET must wake for every sequential HCI response (no lost wakeups!)");
            assert_ne!(out_ev.events & libc::EPOLLIN as u32, 0);
            if explicit_sync {
                assert_eq!(channel_sync(&[chan_fd as u64, CHANNEL_SYNC_RX as u64, 0]), Sys::ok(0));
            }
            assert_ne!(rx_ring.ring_head, rx_ring.ring_tail, "Skywalk exposes RX slots when read readiness fires");
            let mut batch = Vec::new();
            while rx_ring.ring_head != rx_ring.ring_tail {
                let sidx = rx_ring.ring_head as usize;
                let slot = rx_sds[sidx];
                assert_eq!(slot.sd_flags, SD_IDX_VALID);
                let midx = slot.sd_md_idx;
                let pkt_addr = rx_md_base
                    + u64::from(midx) * u64::from(rx_ring.ring_md_size)
                    + size_of::<MetadataPreamble>() as u64;
                let pkt = unsafe { &*(pkt_addr as usize as *const UserPacket) };
                let baddr = rx_buf_base + u64::from(pkt.pkt_qum.qum_buf.bidx) * u64::from(rx_ring.ring_def_buf_size);
                let doff = pkt.pkt_qum.qum_buf.doff as usize;
                let dlen = pkt.pkt_qum.qum_buf.dlen as usize;
                assert_eq!(dlen, usize::from(slot.sd_len));
                assert_eq!(dlen, pkt.pkt_qum.qum_len as usize);
                let data = unsafe { core::slice::from_raw_parts((baddr as usize as *const u8).add(doff), dlen) };
                batch.push(data.to_vec());
                rx_ring.ring_head = ((sidx + 1) as u32) % rx_ring.ring_num_slots;
            }
            batch
        };

        let mut adv_params = [0; 29];
        adv_params[..5].copy_from_slice(&[H4_COMMAND, 0x36, 0x20, 25, 2]);
        adv_params[14] = 1;
        let startup_cmds: &[(&[u8], u16)] = &[
            (&[H4_COMMAND, 0x03, 0x0c, 0x00], 0x0c03),
            (&[H4_COMMAND, 0x01, 0x10, 0x00], 0x1001),
            (&[H4_COMMAND, 0x02, 0x10, 0x00], 0x1002),
            (&[H4_COMMAND, 0x09, 0x10, 0x00], 0x1009),
            (&[H4_COMMAND, 0xe2, 0xfc, 8, 0x1e, 0, 0, 0, 1, 0, 0, 0], 0xfce2),
            (&[H4_COMMAND, 0x6d, 0x0c, 0x02, 0x01, 0x01], 0x0c6d),
            (&[H4_COMMAND, 0x42, 0x20, 6, 1, 1, 0, 0, 0, 0], 0x2042),
            (&[H4_COMMAND, 0x35, 0x20, 7, 2, 1, 2, 3, 4, 5, 0xc6], 0x2035),
            (&adv_params, 0x2036),
        ];
        for &(cmd, expected_op) in startup_cmds {
            send_cmd(cmd, tx_ring);
            let batch = wait_and_read_batch(rx_ring, expected_op == 0x0c03);
            if expected_op == 0x1001 {
                assert!(poll_readable(chan_fd, 0));
                assert!(consumed_rx_notification(chan_fd));
                assert!(!poll_readable(chan_fd, 0));
            }
            assert_eq!(batch.len(), 1, "expected exactly 1 event for opcode {expected_op:#06x} (diag ACLs filtered)");
            let ev_pkt = &batch[0];
            assert_eq!(ev_pkt[0], H4_EVENT);
            assert_eq!(ev_pkt[1], 0x0e);
            assert_eq!(u16::from_le_bytes([ev_pkt[4], ev_pkt[5]]), expected_op);
            assert_eq!(ev_pkt[6], 0x00, "status for {expected_op:#06x} must be 0x00");
            if expected_op == 0x1001 {
                assert_eq!(&ev_pkt[7..], &[12, 0, 0, 12, 0x1d, 0, 1, 0]);
            }
            if expected_op == 0x1002 {
                assert_eq!(ev_pkt[7 + 18] & 0x0c, 0x0c, "0x1002 Erroneous Data Reporting bits must be set");
            }
        }
        {
            let _hold = Hold::new(&SK_LOCK);
            let channels = unsafe { &*SK_CHANNELS.get() };
            let ch = channels.iter().find(|ch| ch.chan_fd == chan_fd).unwrap();
            let st = ch.shared.lock().unwrap();
            assert_eq!(st.sync_rx_calls, 1);
            assert!(st.version_logged);
            assert!(st.cmd_trace.iter().any(|tag| tag == "fce2*"));
            assert!(st.ev_trace.iter().any(|tag| tag == "cc:fce2=00"));
        }

        // A burst exceeds the ring's 62 usable slots and requires RX sync to reclaim them.
        send_cmd(&[H4_COMMAND, 0x03, 0x10, 0x00], tx_ring);
        let mut burst: Vec<u8> = Vec::new();
        while burst.len() < 70 {
            for ev_pkt in wait_and_read_batch(rx_ring, true) {
                assert_eq!(u16::from_le_bytes([ev_pkt[4], ev_pkt[5]]), 0x1003);
                burst.push(ev_pkt[7]);
            }
        }
        assert_eq!(burst, (0u8..70).collect::<Vec<u8>>());

        unsafe { libc::close(epfd) };
        close_fd(ctl_fd);
        unsafe { libc::close(ctl_fd) };
        server.join().unwrap();
        close_fd(chan_fd);
        unsafe { libc::close(chan_fd) };
        let _ = std::fs::remove_dir_all(&dir);
    }
}
