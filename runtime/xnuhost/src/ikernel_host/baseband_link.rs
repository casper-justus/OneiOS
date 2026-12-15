// SPDX-License-Identifier: MIT
//! Host Cellular Baseband link for `ikernel` (`<scratch>/baseband.sock`, `AF_UNIX`, `SOCK_STREAM`).
//!
//! Bridges iOS `CommCenter` (`AppleBaseband`, `AppleBasebandPCIControl`, `AppleBasebandPCIInterface` `qmux1`/`qmux2`,
//! and `pdp_ip0..9`) to OneiOS's real Android host modem stack:
//! - [`onebridges::baseband::backend::Backend`] — Qualcomm QRTR/QMUX proxy (`qmux_proxy.c`), raw-IP `rmnet_data*`
//!   cellular data bridge (`celldata.c`), and Samsung call-audio routing (`call_audio.rs`).
//! - [`onecell`] — privacy-safe Android property / SIM slot / `rmnet_data*` uplink inspection (plus read-only
//!   `IRadio*` HAL probe).
//!
//! Wire protocol over `<scratch>/baseband.sock` (`OBB1` framed stream, little-endian):
//! - 8-byte header: `[b'O', b'B', b'B', b'1', kind_lo, kind_hi, len_lo, len_hi]` (`len <= 4096`).
//! - `kind = 1` (`WIRE_BB_OPEN`, guest -> host): `u32 iface` (opens `qmux1`=4 or `qmux2`=5; non-boot diagnostic
//!   interfaces are acknowledged locally; firmware-download interfaces `pbl`/`rom`/`sahara`/`boot` are always refused).
//! - `kind = 2` (`WIRE_BB_CLOSE`, guest -> host): `u32 iface`.
//! - `kind = 3` (`WIRE_BB_DATA`, bidirectional): `u32 iface` + complete QMUX frame (`0x01 | u16 len | ctrl | svc | cid | SDU`).
//! - `kind = 4` (`WIRE_BB_STATE`, host -> guest): `u32 link` (0=down, 1=up), `u32 stage` (0=down, 3=AMSS).
//!   A live Android modem which answered a real NAS request appends `QMI1` on a new worker report.
//! - `kind = 5` (`WIRE_BB_QUERY`, guest -> host): empty; triggers `WIRE_BB_STATE` reply.
//! - `kind = 6` (`WIRE_BB_PACKET`, bidirectional): `u32 unit` (`0..10` for `pdp_ip<unit>`) + raw IPv4/IPv6 packet.
//! - `kind = 0x10` / `0x11` (`WIRE_BB_INFO_REQ` / `WIRE_BB_INFO_RESP`): real modem identity, SIM slot state, radio
//!   power, and cellular data (`pdp_ip0` / `rmnet_data*`) snapshot.
//! - `kind = 0x12` / `0x13` (`WIRE_BB_EUICC_REQ` / `WIRE_BB_EUICC_RESP`): legacy request answered with `ENOTSUP`.
//!   Native guests cannot access the shared eUICC profile store.
//! - `kind = 0x14` / `0x15` / `0x16` (`WIRE_BB_SET_POWER_REQ` / `WIRE_BB_SET_DATA_REQ` / `WIRE_BB_CTRL_RESP`):
//!   radio power (online/low-power) and cellular data state control.
//!
//! Lifecycle & safe-return guarantees (the way back to One UI always works):
//! - Read-only `probe_qrtr()` checks `AF_QIPCRTR` socket availability without opening modem clients.
//! - Multi-client event-driven `poll(2)` + `eventfd` server (zero `sleep`, zero polling loops, zero realtime threads,
//!   never touches `/sys/power` or side keys, verifies same-UID `SO_PEERCRED` on every peer).
//! - Opens the modem backend lazily on first guest connection (`clients: 0 -> 1`).
//! - Power-on starts a private NAS watcher. Guest QMUX opens and closes own only their PCI channels.
//! - On client disconnect (e.g. `CommCenter` restart), closes any QMUX interfaces owned by that client cleanly; when
//!   the last client disconnects (`clients: 1 -> 0`) or on [`BasebandServer::stop`] / `Drop`, closes the backend
//!   immediately so QRTR sockets, `rmnet` packet sockets, and Samsung call-audio routing are released for One UI.
//! - Privacy: IMEI, ICCID, EID, IMSI, and raw QMI TLV payloads are never written to logs.

use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use onebridges::baseband::backend::Backend as NativeQmuxBackend;
use onebridges::baseband::Request as BridgeRequest;
use onebridges::proto::{
    ObBbIf, ObBbPacket, ObBbState, Wire, OB_BB_CLOSE, OB_BB_DATA, OB_BB_DATA_UNITS, OB_BB_IF_ARI, OB_BB_IF_AT,
    OB_BB_IF_BOOT, OB_BB_IF_BOOT_LOGGER, OB_BB_IF_DIAG, OB_BB_IF_DPL, OB_BB_IF_GNSS, OB_BB_IF_MEDIACTL, OB_BB_IF_PBL,
    OB_BB_IF_QDSS, OB_BB_IF_QMUX1, OB_BB_IF_QMUX2, OB_BB_IF_REFS, OB_BB_IF_ROM, OB_BB_IF_SAHARA, OB_BB_IF_TIMESYNC,
    OB_BB_IF_TRACE, OB_BB_IF_VCOM, OB_BB_LINK_DOWN, OB_BB_OPEN, OB_BB_PACKET, OB_BB_QUERY, OB_BB_STAGE_DOWN,
    OB_BB_STATE, OB_MAX_PAYLOAD,
};
use onebridges::proto::{OB_BB_LINK_UP, OB_BB_STAGE_AMSS};
use onecell::props::{Props, SimState};
use onecell::uplink::{kind_of, Kind as UplinkKind};
use xh_core::{loge, logi};

/// Linux `AF_QIPCRTR` address family for Qualcomm IPC Router (QRTR).
pub const AF_QIPCRTR: libc::c_int = 42;

// ---- `<scratch>/baseband.sock` Wire Protocol (`OBB1`) ----

pub const WIRE_MAGIC: [u8; 4] = *b"OBB1";
pub const WIRE_HEADER_LEN: usize = 8;
pub const WIRE_MAX_PAYLOAD: usize = OB_MAX_PAYLOAD as usize;
pub const QMUX_MAX_FRAME: usize = WIRE_MAX_PAYLOAD - ObBbIf::SIZE;

pub const WIRE_BB_OPEN: u16 = OB_BB_OPEN;
pub const WIRE_BB_CLOSE: u16 = OB_BB_CLOSE;
pub const WIRE_BB_DATA: u16 = OB_BB_DATA;
pub const WIRE_BB_STATE: u16 = OB_BB_STATE;
pub const WIRE_BB_QUERY: u16 = OB_BB_QUERY;
pub const WIRE_BB_PACKET: u16 = OB_BB_PACKET;

pub const WIRE_BB_INFO_REQ: u16 = 0x0010;
pub const WIRE_BB_INFO_RESP: u16 = 0x0011;
pub const WIRE_BB_EUICC_REQ: u16 = 0x0012;
pub const WIRE_BB_EUICC_RESP: u16 = 0x0013;
pub const WIRE_BB_SET_POWER_REQ: u16 = 0x0014;
pub const WIRE_BB_SET_DATA_REQ: u16 = 0x0015;
pub const WIRE_BB_CTRL_RESP: u16 = 0x0016;

// `ModemInfo::flags` bitmask.
pub const INFO_HAS_QRTR: u32 = 1 << 0;
pub const INFO_HAS_IRADIO: u32 = 1 << 1;
pub const INFO_RADIO_ON: u32 = 1 << 2;
pub const INFO_DATA_ENABLED: u32 = 1 << 3;
pub const INFO_DATA_ACTIVE: u32 = 1 << 4;
const INFO_EUICC_PRESENT: u32 = 1 << 5;
pub const INFO_DUAL_SIM: u32 = 1 << 6;
/// The registration byte belongs to a current NAS observation and an unambiguous line.
pub const INFO_REG_KNOWN: u32 = 1 << 7;

/// Matches `OneiOSBaseband.cpp`'s `kMaxQueue = 512` so initial NAS/CTL indication bursts never overflow.
const CLIENT_TX_QUEUE_MAX: usize = 512;
const BACKEND_EVENT_QUEUE_MAX: usize = 512;
const MAX_CLIENTS: usize = 16;

/// QMUX frame indicator byte (standard Qualcomm QMUX header prefix).
pub const QMUX_IF_TYPE: u8 = 0x01;
pub const QMUX_HEADER_LEN: usize = 6;
pub const QMUX_CTRL_SERVICE: u8 = 0x80;

/// Validated 6-byte QMUX header parsed from a `WIRE_BB_DATA` frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QmuxHeader {
    pub length: u16,
    pub ctrl_flags: u8,
    pub service: u8,
    pub client_id: u8,
}

/// Validates a complete QMUX frame (`0x01 | u16 len | u8 ctrl | u8 svc | u8 cid | SDU`) and returns its header + SDU.
pub fn parse_qmux_frame(frame: &[u8]) -> Option<(QmuxHeader, &[u8])> {
    if frame.len() < QMUX_HEADER_LEN || frame.len() > QMUX_MAX_FRAME || frame[0] != QMUX_IF_TYPE {
        return None;
    }
    let length = u16::from_le_bytes([frame[1], frame[2]]);
    let total = usize::from(length).checked_add(1)?;
    if usize::from(length) < QMUX_HEADER_LEN - 1 || total != frame.len() {
        return None;
    }
    let hdr = QmuxHeader { length, ctrl_flags: frame[3], service: frame[4], client_id: frame[5] };
    Some((hdr, &frame[QMUX_HEADER_LEN..]))
}

/// Builds a valid QMUX frame from `(ctrl_flags, service, client_id, sdu)`.
pub fn encode_qmux_frame(ctrl_flags: u8, service: u8, client_id: u8, sdu: &[u8]) -> Option<Vec<u8>> {
    let total = QMUX_HEADER_LEN.checked_add(sdu.len())?;
    if total > QMUX_MAX_FRAME {
        return None;
    }
    let length = u16::try_from(total - 1).ok()?;
    let mut out = Vec::with_capacity(total);
    out.push(QMUX_IF_TYPE);
    out.extend_from_slice(&length.to_le_bytes());
    out.push(ctrl_flags);
    out.push(service);
    out.push(client_id);
    out.extend_from_slice(sdu);
    Some(out)
}

/// True for firmware-download interfaces that OneiOS must NEVER expose or accept (`pbl`, `rom`, `sahara`, `boot`).
pub const fn is_boot_interface(iface: u32) -> bool {
    matches!(iface, OB_BB_IF_PBL | OB_BB_IF_ROM | OB_BB_IF_SAHARA | OB_BB_IF_BOOT)
}

/// True for live QMUX transport interfaces backed by `onebridges::baseband::backend::Backend`.
pub const fn is_qmux_interface(iface: u32) -> bool {
    matches!(iface, OB_BB_IF_QMUX1 | OB_BB_IF_QMUX2)
}

/// True for operating non-boot interfaces that `CommCenter` may open (QMUX1/QMUX2 live; others accepted locally).
pub const fn is_operating_interface(iface: u32) -> bool {
    matches!(
        iface,
        OB_BB_IF_QMUX1
            | OB_BB_IF_QMUX2
            | OB_BB_IF_DIAG
            | OB_BB_IF_REFS
            | OB_BB_IF_ARI
            | OB_BB_IF_TRACE
            | OB_BB_IF_AT
            | OB_BB_IF_DPL
            | OB_BB_IF_MEDIACTL
            | OB_BB_IF_VCOM
            | OB_BB_IF_GNSS
            | OB_BB_IF_QDSS
            | OB_BB_IF_TIMESYNC
            | OB_BB_IF_BOOT_LOGGER
    )
}

/// Encodes one `OBB1` framed packet (`8`-byte header + `payload`).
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

/// Incremental `OBB1` stream parser handling arbitrary Unix stream splits, coalescing, and bad-byte resync.
#[derive(Debug, Default)]
pub struct WireFramer {
    buf: Vec<u8>,
    dropped_bytes: u64,
}

impl WireFramer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn dropped_bytes(&self) -> u64 {
        self.dropped_bytes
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
                    let drop_n = pos + 1;
                    self.buf.drain(..drop_n);
                    self.dropped_bytes += drop_n as u64;
                } else {
                    let keep = self.buf.len().min(3);
                    let drop_n = self.buf.len() - keep;
                    self.buf.drain(..drop_n);
                    self.dropped_bytes += drop_n as u64;
                }
                continue;
            }
            let kind = u16::from_le_bytes([self.buf[4], self.buf[5]]);
            let len = u16::from_le_bytes([self.buf[6], self.buf[7]]) as usize;
            if len > WIRE_MAX_PAYLOAD {
                self.buf.drain(..4);
                self.dropped_bytes += 4;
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

// ---- Modem Identity, SIM, eUICC, and Cellular Data Wire Types ----

/// Compact wire encoding of one SIM slot's state.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SimSlotCode {
    #[default]
    NotReady = 0,
    Absent = 1,
    Ready = 2,
    Locked = 3,
    Error = 4,
}

impl SimSlotCode {
    pub fn from_sim_state(s: &SimState) -> Self {
        match s {
            SimState::Absent => Self::Absent,
            SimState::Ready => Self::Ready,
            SimState::Locked(_) => Self::Locked,
            SimState::Error(_) => Self::Error,
            SimState::NotReady | SimState::Other(_) => Self::NotReady,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Absent,
            2 => Self::Ready,
            3 => Self::Locked,
            4 => Self::Error,
            _ => Self::NotReady,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NotReady => "not-ready",
            Self::Absent => "absent",
            Self::Ready => "ready",
            Self::Locked => "locked",
            Self::Error => "error",
        }
    }
}

/// Compact wire encoding of cellular Radio Access Technology (RAT).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RatCode {
    #[default]
    Unknown = 0,
    Gsm = 1,
    Umts = 2,
    Lte = 3,
    Nr5g = 4,
}

impl RatCode {
    pub fn from_prop(s: &str) -> Self {
        let up = s.trim().to_ascii_uppercase();
        if up.contains("NR") || up.contains("5G") {
            Self::Nr5g
        } else if up.contains("LTE") || up.contains("4G") {
            Self::Lte
        } else if up.contains("UMTS") || up.contains("HSPA") || up.contains("WCDMA") || up.contains("3G") {
            Self::Umts
        } else if up.contains("GSM") || up.contains("EDGE") || up.contains("GPRS") {
            Self::Gsm
        } else {
            Self::Unknown
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Gsm,
            2 => Self::Umts,
            3 => Self::Lte,
            4 => Self::Nr5g,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Gsm => "GSM",
            Self::Umts => "UMTS",
            Self::Lte => "LTE",
            Self::Nr5g => "5G",
        }
    }
}

/// Snapshot of real host modem identity, SIM slot state, radio power, and `pdp_ip0` / `rmnet_data*` state.
///
/// Subscriber/hardware identifiers (`imei`, `iccid`, `eid`) are transported only to the same-UID guest over
/// `baseband.sock` when explicitly populated and are NEVER logged by [`Self::summary_line`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModemInfo {
    pub flags: u32,
    pub sim1_state: SimSlotCode,
    pub sim2_state: SimSlotCode,
    /// `0` = none, `1` = SIM1, `2` = SIM2.
    pub active_data_slot: u8,
    pub reg_state: u8,
    pub rat: RatCode,
    pub signal_bars: u8,
    pub signal_dbm: i16,
    pub euicc_slot1_enabled: u16,
    pub euicc_slot1_disabled: u16,
    pub euicc_slot2_enabled: u16,
    pub euicc_slot2_disabled: u16,
    pub baseband_version: String,
    pub imei: String,
    pub iccid: String,
    pub eid: String,
    pub carrier: String,
    pub data_ifname: String,
    pub data_ipv4: String,
}

impl Default for ModemInfo {
    fn default() -> Self {
        Self {
            flags: 0,
            sim1_state: SimSlotCode::NotReady,
            sim2_state: SimSlotCode::NotReady,
            active_data_slot: 0,
            reg_state: 0,
            rat: RatCode::Unknown,
            signal_bars: 0,
            signal_dbm: i16::MIN,
            euicc_slot1_enabled: 0,
            euicc_slot1_disabled: 0,
            euicc_slot2_enabled: 0,
            euicc_slot2_disabled: 0,
            baseband_version: String::new(),
            imei: String::new(),
            iccid: String::new(),
            eid: String::new(),
            carrier: String::new(),
            data_ifname: String::new(),
            data_ipv4: String::new(),
        }
    }
}

const MODEM_INFO_FIXED_LEN: usize = 20;

fn push_len_str(out: &mut Vec<u8>, s: &str, max_len: usize) {
    let bytes = s.as_bytes();
    let take = bytes.len().min(max_len);
    out.extend_from_slice(&(take as u16).to_le_bytes());
    out.extend_from_slice(&bytes[..take]);
}

fn take_len_str(input: &mut &[u8]) -> Option<String> {
    if input.len() < 2 {
        return None;
    }
    let len = u16::from_le_bytes([input[0], input[1]]) as usize;
    let rest = &input[2..];
    if rest.len() < len {
        return None;
    }
    let s = std::str::from_utf8(&rest[..len]).ok()?.to_owned();
    *input = &rest[len..];
    Some(s)
}

impl ModemInfo {
    fn redact_profile_info(&mut self) {
        // Keep the old wire fields reserved while the native guest has no isolated eUICC.
        self.flags &= !INFO_EUICC_PRESENT;
        self.euicc_slot1_enabled = 0;
        self.euicc_slot1_disabled = 0;
        self.euicc_slot2_enabled = 0;
        self.euicc_slot2_disabled = 0;
        self.eid.clear();
        self.iccid.clear();
    }

    pub fn encode_wire(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(MODEM_INFO_FIXED_LEN + 128);
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.push(self.sim1_state as u8);
        out.push(self.sim2_state as u8);
        out.push(self.active_data_slot);
        out.push(self.reg_state);
        out.push(self.rat as u8);
        out.push(self.signal_bars);
        out.extend_from_slice(&self.signal_dbm.to_le_bytes());
        out.extend_from_slice(&self.euicc_slot1_enabled.to_le_bytes());
        out.extend_from_slice(&self.euicc_slot1_disabled.to_le_bytes());
        out.extend_from_slice(&self.euicc_slot2_enabled.to_le_bytes());
        out.extend_from_slice(&self.euicc_slot2_disabled.to_le_bytes());
        debug_assert_eq!(out.len(), MODEM_INFO_FIXED_LEN);
        push_len_str(&mut out, &self.baseband_version, 64);
        push_len_str(&mut out, &self.imei, 32);
        push_len_str(&mut out, &self.iccid, 32);
        push_len_str(&mut out, &self.eid, 48);
        push_len_str(&mut out, &self.carrier, 64);
        push_len_str(&mut out, &self.data_ifname, 32);
        push_len_str(&mut out, &self.data_ipv4, 32);
        out
    }

    pub fn decode_wire(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < MODEM_INFO_FIXED_LEN {
            return None;
        }
        let flags = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
        let sim1_state = SimSlotCode::from_u8(bytes[4]);
        let sim2_state = SimSlotCode::from_u8(bytes[5]);
        let active_data_slot = bytes[6];
        let reg_state = bytes[7];
        let rat = RatCode::from_u8(bytes[8]);
        let signal_bars = bytes[9];
        let signal_dbm = i16::from_le_bytes(bytes[10..12].try_into().ok()?);
        let euicc_slot1_enabled = u16::from_le_bytes(bytes[12..14].try_into().ok()?);
        let euicc_slot1_disabled = u16::from_le_bytes(bytes[14..16].try_into().ok()?);
        let euicc_slot2_enabled = u16::from_le_bytes(bytes[16..18].try_into().ok()?);
        let euicc_slot2_disabled = u16::from_le_bytes(bytes[18..20].try_into().ok()?);
        let mut tail = &bytes[MODEM_INFO_FIXED_LEN..];
        let baseband_version = take_len_str(&mut tail)?;
        let imei = take_len_str(&mut tail)?;
        let iccid = take_len_str(&mut tail)?;
        let eid = take_len_str(&mut tail)?;
        let carrier = take_len_str(&mut tail)?;
        let data_ifname = take_len_str(&mut tail)?;
        let data_ipv4 = take_len_str(&mut tail)?;
        if !tail.is_empty() {
            return None;
        }
        Some(Self {
            flags,
            sim1_state,
            sim2_state,
            active_data_slot,
            reg_state,
            rat,
            signal_bars,
            signal_dbm,
            euicc_slot1_enabled,
            euicc_slot1_disabled,
            euicc_slot2_enabled,
            euicc_slot2_disabled,
            baseband_version,
            imei,
            iccid,
            eid,
            carrier,
            data_ifname,
            data_ipv4,
        })
    }

    /// Privacy-safe one-line summary for `xnuhost.log` (never includes IMEI, ICCID, EID, or IPv4).
    pub fn summary_line(&self) -> String {
        let bb = if self.baseband_version.is_empty() { "-" } else { &self.baseband_version };
        let carrier = if self.carrier.is_empty() { "-" } else { &self.carrier };
        let data = if !self.data_ifname.is_empty() && (self.flags & INFO_DATA_ACTIVE) != 0 {
            format!("active({})", self.data_ifname)
        } else if (self.flags & INFO_DATA_ENABLED) != 0 {
            "enabled(idle)".to_owned()
        } else {
            "off".to_owned()
        };
        format!(
            "bb={} sim1={} sim2={} slot={} rat={} carrier={} radio={} data={} imei={} iccid={} eid={}",
            bb,
            self.sim1_state.label(),
            self.sim2_state.label(),
            self.active_data_slot,
            self.rat.label(),
            carrier,
            if (self.flags & INFO_RADIO_ON) != 0 { "on" } else { "low-power" },
            data,
            if self.imei.is_empty() { "absent" } else { "present" },
            if self.iccid.is_empty() { "absent" } else { "present" },
            if self.eid.is_empty() { "absent" } else { "present" },
        )
    }
}

/// Encodes a `WIRE_BB_INFO_RESP` payload (`req_id`, `status`, and optional `ModemInfo`).
pub fn encode_info_resp(req_id: u32, status: i32, info: Option<&ModemInfo>) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + 160);
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(&status.to_le_bytes());
    if status == 0 {
        if let Some(m) = info {
            out.extend_from_slice(&m.encode_wire());
        }
    }
    out
}

/// Decodes a `WIRE_BB_INFO_RESP` payload.
pub fn decode_info_resp(bytes: &[u8]) -> Option<(u32, i32, Option<ModemInfo>)> {
    if bytes.len() < 8 {
        return None;
    }
    let req_id = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let status = i32::from_le_bytes(bytes[4..8].try_into().ok()?);
    if status != 0 || bytes.len() == 8 {
        return Some((req_id, status, None));
    }
    let info = ModemInfo::decode_wire(&bytes[8..])?;
    Some((req_id, status, Some(info)))
}

/// Encodes a `WIRE_BB_CTRL_RESP` payload (`req_id`, `status`, `state`).
pub fn encode_ctrl_resp(req_id: u32, status: i32, state: u32) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[0..4].copy_from_slice(&req_id.to_le_bytes());
    out[4..8].copy_from_slice(&status.to_le_bytes());
    out[8..12].copy_from_slice(&state.to_le_bytes());
    out
}

/// Decodes a `WIRE_BB_CTRL_RESP` payload.
pub fn decode_ctrl_resp(bytes: &[u8]) -> Option<(u32, i32, u32)> {
    if bytes.len() != 12 {
        return None;
    }
    Some((
        u32::from_le_bytes(bytes[0..4].try_into().ok()?),
        i32::from_le_bytes(bytes[4..8].try_into().ok()?),
        u32::from_le_bytes(bytes[8..12].try_into().ok()?),
    ))
}

// ---- Pluggable BasebandBackend Trait & Native Implementation ----

/// Events pushed asynchronously from a [`BasebandBackend`] into [`BasebandServer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendEvent {
    State { link: u32, stage: u32 },
    QmuxFrame { iface: u32, bytes: Vec<u8> },
    IpPacket { unit: u32, bytes: Vec<u8> },
}

/// Callback invoked by a [`BasebandBackend`] when modem link state, QMUX frames, or PDP IP packets arrive.
pub type BasebandEventCallback = Arc<dyn Fn(BackendEvent) + Send + Sync>;

/// Configuration for [`BasebandServer`] and [`NativeBasebandBackend`].
#[derive(Clone, Debug, Default)]
pub struct BasebandConfig {
    /// Host-side Unix stream socket path (typically `<scratch>/baseband.sock`).
    pub socket_path: String,
    /// Run against `onebridges::baseband`'s in-process simulated QRTR endpoint (`baseband=sim`, host tests).
    pub simulated: bool,
    /// Optional explicit IMEI override (never logged; passed to guest only when explicitly configured).
    pub imei: Option<String>,
    /// Optional explicit baseband firmware version override (falls back to `getprop gsm.version.baseband`).
    pub baseband_version: Option<String>,
}

impl BasebandConfig {
    pub fn new(socket_path: String, simulated: bool) -> Self {
        Self { socket_path, simulated, imei: None, baseband_version: None }
    }
}

/// Backend abstraction so [`BasebandServer`] runs against OneiOS's real Qualcomm QRTR/QMUX + `rmnet`
/// bridge on the phone and against deterministic mock/loopback backends in host unit tests.
pub trait BasebandBackend: Send + Sync {
    fn label(&self) -> &'static str;
    /// A live physical QMI exchange, independent of network registration.
    fn host_managed_radio(&self) -> bool {
        false
    }
    /// Lazily opens the modem transport for an active guest session.
    fn open_session(&self, on_event: BasebandEventCallback) -> Result<(), String>;
    /// Immediately closes all modem/QRTR/packet-socket/call-audio handles so One UI regains cellular.
    fn close_session(&self);
    /// Resets active QMUX channels (discarding stale in-flight frames) on client restart.
    fn reset_session(&self);
    /// Forwards one `OB_BB_*` command (`OB_BB_OPEN`, `OB_BB_CLOSE`, `OB_BB_DATA`, `OB_BB_QUERY`, `OB_BB_PACKET`).
    fn push(&self, kind: u16, payload: &[u8]) -> Result<(), i32>;
    /// Queries real modem identity, SIM slot states, radio power, and `pdp_ip0` / `rmnet_data*` state.
    fn query_info(&self) -> Result<ModemInfo, i32>;
    /// Sets radio power state (online vs low-power). Returns resulting power state.
    fn set_radio_power(&self, on: bool) -> Result<bool, i32>;
    /// Enables or disables cellular data (`pdp_ip0` / `rmnet_data*` gate). Returns whether cellular data is enabled.
    fn set_cellular_data(&self, enable: bool, slot: u8) -> Result<bool, i32>;
}

/// Read-only probe of Linux `AF_QIPCRTR` socket support (safe beside One UI; opens and immediately closes a socket).
pub fn probe_qrtr() -> Result<(), i32> {
    // SAFETY: creates and immediately closes a single AF_QIPCRTR SOCK_DGRAM socket; never binds or transmits.
    let fd = unsafe { libc::socket(AF_QIPCRTR, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().raw_os_error().unwrap_or(libc::ENOSYS));
    }
    // SAFETY: `fd` is a valid open descriptor returned by socket(2).
    unsafe { libc::close(fd) };
    Ok(())
}

/// Scans Linux network interfaces via `getifaddrs(3)` for an active `UP` cellular `rmnet_data*` / `v4-rmnet*` uplink.
fn scan_active_rmnet(data_prefix: Option<&str>) -> Option<(String, String)> {
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates a linked list freed by freeifaddrs below.
    if unsafe { libc::getifaddrs(&raw mut ifap) } != 0 || ifap.is_null() {
        return None;
    }
    let mut cur = ifap;
    let mut best_up: Option<(String, String)> = None;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid node in the list returned by getifaddrs.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_name.is_null() {
            continue;
        }
        // SAFETY: ifa_name is a NUL-terminated C string.
        let Ok(name) = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_str() else { continue };
        if kind_of(name, data_prefix) != UplinkKind::Cellular {
            continue;
        }
        let up = (ifa.ifa_flags & (libc::IFF_UP as libc::c_uint)) != 0;
        if !up {
            continue;
        }
        let mut ip_str = String::new();
        if !ifa.ifa_addr.is_null() {
            // SAFETY: ifa_addr points to a valid sockaddr struct.
            let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            if family == libc::AF_INET {
                // SAFETY: family == AF_INET guarantees sockaddr_in layout.
                let sin = unsafe { &*ifa.ifa_addr.cast::<libc::sockaddr_in>() };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !ip.is_unspecified() && !ip.is_loopback() {
                    ip_str = ip.to_string();
                }
            }
        }
        if !ip_str.is_empty() {
            best_up = Some((name.to_owned(), ip_str));
            break;
        }
        if best_up.is_none() {
            best_up = Some((name.to_owned(), String::new()));
        }
    }
    // SAFETY: frees the list allocated by getifaddrs.
    unsafe { libc::freeifaddrs(ifap) };
    best_up
}

fn read_android_getprop() -> String {
    if !cfg!(target_os = "android") {
        return String::new();
    }
    Command::new("getprop")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default()
}

// A preferred line, a stale carrier name and a surviving rmnet device are not evidence of a subscription.
fn serving_slot(first: SimSlotCode, second: SimSlotCode, radio: bool) -> u8 {
    match (radio, first == SimSlotCode::Ready, second == SimSlotCode::Ready) {
        (true, true, false) => 1,
        (true, false, true) => 2,
        _ => 0,
    }
}

struct NativeSession {
    backend: Option<NativeQmuxBackend>,
    radio_power_on: bool,
    data_enabled: bool,
    active_data_slot: u8,
}

impl Default for NativeSession {
    fn default() -> Self {
        Self { backend: None, radio_power_on: true, data_enabled: true, active_data_slot: 1 }
    }
}

fn normalize_baseband_version(raw: &str) -> String {
    raw.split(',').map(str::trim).find(|part| !part.is_empty()).unwrap_or("").to_owned()
}

/// Real host baseband backend backed by [`onebridges::baseband::backend::Backend`] (Qualcomm QRTR/QMUX + `celldata`
/// `rmnet_data*` + Samsung call-audio route).
pub struct NativeBasebandBackend {
    cfg: BasebandConfig,
    session: Mutex<NativeSession>,
}

impl NativeBasebandBackend {
    pub fn new(cfg: BasebandConfig) -> Self {
        Self { cfg, session: Mutex::new(NativeSession::default()) }
    }
}

impl BasebandBackend for NativeBasebandBackend {
    fn host_managed_radio(&self) -> bool {
        if self.cfg.simulated || !cfg!(target_os = "android") {
            return false;
        }
        let st = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        st.radio_power_on && st.backend.as_ref().and_then(NativeQmuxBackend::registration).is_some()
    }

    fn label(&self) -> &'static str {
        if self.cfg.simulated {
            "QRTR/QMUX-sim"
        } else {
            "QRTR/QMUX"
        }
    }

    fn open_session(&self, on_event: BasebandEventCallback) -> Result<(), String> {
        let mut st = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if st.backend.is_some() {
            return Ok(());
        }
        let backend = NativeQmuxBackend::start_for_native_guest(
            self.cfg.simulated,
            Box::new(move |_generation, kind, body| match kind {
                OB_BB_STATE => {
                    if let Some(s) = ObBbState::parse(body) {
                        on_event(BackendEvent::State { link: s.link, stage: s.stage });
                    }
                }
                OB_BB_DATA => {
                    if let Some((hdr, frame)) = body.split_at_checked(ObBbIf::SIZE) {
                        let iface = ObBbIf::read_from(hdr).iface;
                        if is_qmux_interface(iface) && !frame.is_empty() {
                            on_event(BackendEvent::QmuxFrame { iface, bytes: frame.to_vec() });
                        }
                    }
                }
                OB_BB_PACKET => {
                    if let Some((hdr, ip)) = body.split_at_checked(ObBbPacket::SIZE) {
                        let unit = ObBbPacket::read_from(hdr).unit;
                        if unit < OB_BB_DATA_UNITS && !ip.is_empty() {
                            on_event(BackendEvent::IpPacket { unit, bytes: ip.to_vec() });
                        }
                    }
                }
                _ => {}
            }),
        )
        .map_err(|e| format!("failed to start native baseband worker: {e}"))?;
        st.backend = Some(backend);
        Ok(())
    }

    fn close_session(&self) {
        let backend = self.session.lock().unwrap_or_else(PoisonError::into_inner).backend.take();
        if let Some(b) = backend {
            b.close();
            drop(b);
            logi!("ikernel: baseband: native QMUX/QRTR session closed (modem released for One UI)");
        }
    }

    fn reset_session(&self) {
        let st = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ref b) = st.backend {
            b.reset();
        }
    }

    fn push(&self, kind: u16, payload: &[u8]) -> Result<(), i32> {
        // Enforce the exact OneiOS baseband security policy: never pass boot/firmware interfaces or invalid packets.
        match kind {
            OB_BB_OPEN | OB_BB_CLOSE => {
                let hdr = payload.get(..ObBbIf::SIZE).ok_or(-libc::EINVAL)?;
                let iface = ObBbIf::read_from(hdr).iface;
                if is_boot_interface(iface) {
                    return Err(-libc::EPERM);
                }
                if !is_operating_interface(iface) {
                    return Err(-libc::EINVAL);
                }
                if !is_qmux_interface(iface) {
                    // Non-QMUX operating interfaces (diag, refs, ari, ...) open/close locally without hitting QRTR.
                    return Ok(());
                }
            }
            OB_BB_DATA => {
                let Some(BridgeRequest::Qmux { interface, bytes }) = BridgeRequest::parse(kind, payload) else {
                    return Err(-libc::EINVAL);
                };
                if !is_qmux_interface(interface) || bytes.is_empty() {
                    return Err(-libc::EINVAL);
                }
            }
            OB_BB_PACKET => {
                let Some(BridgeRequest::Packet { .. }) = BridgeRequest::parse(kind, payload) else {
                    return Err(-libc::EINVAL);
                };
                let data_on = self.session.lock().unwrap_or_else(PoisonError::into_inner).data_enabled;
                if !data_on {
                    return Err(-libc::ENETDOWN);
                }
            }
            OB_BB_QUERY => {
                if !payload.is_empty() {
                    return Err(-libc::EINVAL);
                }
            }
            _ => return Err(-libc::EINVAL),
        }

        let st = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(ref backend) = st.backend else {
            return Err(-libc::ENOTCONN);
        };
        backend.try_push(kind, payload).then_some(()).ok_or(-libc::EAGAIN)
    }

    fn query_info(&self) -> Result<ModemInfo, i32> {
        let (radio_power_on, data_enabled, active_slot_pref, registration) = {
            let st = self.session.lock().unwrap_or_else(PoisonError::into_inner);
            (
                st.radio_power_on,
                st.data_enabled,
                st.active_data_slot,
                st.backend.as_ref().and_then(NativeQmuxBackend::registration),
            )
        };
        if self.cfg.simulated {
            let mut flags = INFO_HAS_QRTR | INFO_DUAL_SIM;
            if radio_power_on {
                flags |= INFO_RADIO_ON;
            }
            if data_enabled {
                flags |= INFO_DATA_ENABLED | INFO_DATA_ACTIVE;
            }
            let baseband_version = self
                .cfg
                .baseband_version
                .as_deref()
                .map(normalize_baseband_version)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "OneiOS-sim".to_owned());
            return Ok(ModemInfo {
                flags,
                sim1_state: SimSlotCode::Ready,
                sim2_state: SimSlotCode::Absent,
                active_data_slot: if active_slot_pref == 2 { 2 } else { 1 },
                reg_state: if radio_power_on { 1 } else { 0 },
                rat: if radio_power_on { RatCode::Lte } else { RatCode::Unknown },
                signal_bars: if radio_power_on { 4 } else { 0 },
                signal_dbm: if radio_power_on { -85 } else { i16::MIN },
                baseband_version,
                imei: self.cfg.imei.clone().unwrap_or_default(),
                iccid: String::new(),
                eid: String::new(),
                carrier: "OneiOS-Sim".to_owned(),
                data_ifname: if data_enabled { "rmnet_data7".to_owned() } else { String::new() },
                data_ipv4: if data_enabled { "10.0.0.2".to_owned() } else { String::new() },
                ..ModemInfo::default()
            });
        }

        let props_text = read_android_getprop();
        let props = Props::from_getprop(&props_text);
        let sim1 = props.sim.first().map(SimSlotCode::from_sim_state).unwrap_or(SimSlotCode::NotReady);
        let sim2 = props.sim.get(1).map(SimSlotCode::from_sim_state).unwrap_or(SimSlotCode::Absent);
        let active_slot = serving_slot(sim1, sim2, radio_power_on && !props.airplane);
        let registered = active_slot != 0 && registration == Some(1);
        let (carrier, rat) = if registered {
            let idx = usize::from(active_slot - 1);
            (
                props.operator_alpha.get(idx).cloned().unwrap_or_default(),
                props.network_type.get(idx).map(|s| RatCode::from_prop(s)).unwrap_or_default(),
            )
        } else {
            (String::new(), RatCode::Unknown)
        };
        let rmnet = if registered && data_enabled { scan_active_rmnet(props.data_prefix.as_deref()) } else { None };

        let mut flags = 0u32;
        if active_slot != 0 && matches!(registration, Some(0..=3)) {
            flags |= INFO_REG_KNOWN;
        }
        if probe_qrtr().is_ok() {
            flags |= INFO_HAS_QRTR;
        }
        if cfg!(target_os = "android") && onecell::client::probe_slot(None, onecell::iradio::RadioSlot::Slot1).is_ok() {
            flags |= INFO_HAS_IRADIO;
        }
        if radio_power_on && !props.airplane {
            flags |= INFO_RADIO_ON;
        }
        if data_enabled {
            flags |= INFO_DATA_ENABLED;
        }
        if data_enabled && rmnet.as_ref().is_some_and(|(_, ip)| !ip.is_empty()) {
            flags |= INFO_DATA_ACTIVE;
        }
        if props.multisim.as_deref().is_some_and(|m| m.eq_ignore_ascii_case("dsds") || m.eq_ignore_ascii_case("dsda")) {
            flags |= INFO_DUAL_SIM;
        }

        let (data_ifname, data_ipv4) = rmnet.unwrap_or_default();
        let baseband_version = self
            .cfg
            .baseband_version
            .as_deref()
            .map(normalize_baseband_version)
            .filter(|s| !s.is_empty())
            .or_else(|| props.baseband.as_deref().map(normalize_baseband_version).filter(|s| !s.is_empty()))
            .unwrap_or_default();

        Ok(ModemInfo {
            flags,
            sim1_state: sim1,
            sim2_state: sim2,
            active_data_slot: active_slot,
            reg_state: u8::from(registered),
            rat,
            signal_bars: 0,
            signal_dbm: i16::MIN,
            baseband_version,
            imei: self.cfg.imei.clone().unwrap_or_default(),
            iccid: String::new(),
            eid: String::new(),
            carrier,
            data_ifname,
            data_ipv4,
            ..ModemInfo::default()
        })
    }

    fn set_radio_power(&self, on: bool) -> Result<bool, i32> {
        let mut st = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let backend = st.backend.as_ref().ok_or(-libc::ENOTCONN)?;
        // The power request belongs to the session. A PCI close releases
        // guest clients, but must not tear down the worker's NAS watcher.
        // Only acknowledge either direction after the worker accepts it.
        if !backend.try_set_native_power(on) {
            return Err(-libc::EAGAIN);
        }
        st.radio_power_on = on;
        logi!("ikernel: baseband: radio power requested -> {}", if on { "online" } else { "low-power" });
        Ok(on)
    }

    fn set_cellular_data(&self, enable: bool, slot: u8) -> Result<bool, i32> {
        if slot > 2 {
            return Err(-libc::EINVAL);
        }
        let mut st = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        st.data_enabled = enable;
        if slot != 0 {
            st.active_data_slot = slot;
        }
        logi!(
            "ikernel: baseband: cellular data requested -> {} (slot {})",
            if enable { "enabled" } else { "disabled" },
            st.active_data_slot
        );
        Ok(enable)
    }
}

// ---- Low-level AF_UNIX / eventfd / SO_PEERCRED Helpers ----

fn bind_stream(path: &str) -> io::Result<OwnedFd> {
    let cpath = CString::new(path).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: sockaddr_un is POD and fully zero-initialized before setting fields.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = cpath.as_bytes_with_nul();
    if bytes.len() > addr.sun_path.len() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    for (d, &s) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *d = s as libc::c_char;
    }
    // SAFETY: unlinks stale socket path and creates/binds/listens on non-blocking CLOEXEC AF_UNIX SOCK_STREAM.
    unsafe {
        let _ = libc::unlink(cpath.as_ptr());
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len()) as libc::socklen_t;
        if libc::bind(owned.as_raw_fd(), (&raw const addr).cast(), len) != 0 || libc::listen(owned.as_raw_fd(), 8) != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(owned)
    }
}

fn same_uid(fd: RawFd) -> bool {
    // SAFETY: getsockopt(SO_PEERCRED) fills ucred with the peer's kernel-verified credentials.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) == 0
            && cred.uid == libc::getuid()
    }
}

fn make_eventfd() -> io::Result<OwnedFd> {
    // SAFETY: creates a fresh non-blocking CLOEXEC eventfd.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd was returned by eventfd(2) and is exclusively owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn wake_eventfd(fd: RawFd) {
    let one: u64 = 1;
    // SAFETY: writes 8 bytes to a valid eventfd.
    let _ = unsafe { libc::write(fd, (&raw const one).cast(), 8) };
}

fn drain_eventfd(fd: RawFd) {
    let mut val: u64 = 0;
    // SAFETY: reads 8 bytes from a non-blocking eventfd.
    let _ = unsafe { libc::read(fd, (&raw mut val).cast(), 8) };
}

// ---- Active `<scratch>/baseband.sock` Multi-Client Event-Driven Server ----

/// Active `<scratch>/baseband.sock` listener backed by [`BasebandBackend`].
pub struct BasebandServer {
    socket_path: String,
    stop: OwnedFd,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl BasebandServer {
    /// Probes Linux QRTR availability (unless `simulated` is true) and starts listening on `socket_path`.
    /// Returns `None` cleanly if QRTR is unavailable.
    pub fn start(socket_path: String, simulated: bool) -> Option<Self> {
        let cfg = BasebandConfig::new(socket_path, simulated);
        if !simulated {
            match probe_qrtr() {
                Ok(()) => logi!("ikernel: baseband: probed AF_QIPCRTR ok (read-only)"),
                Err(e) => {
                    logi!("ikernel: baseband: off (AF_QIPCRTR unavailable, errno={e})");
                    return None;
                }
            }
        }
        let backend: Arc<dyn BasebandBackend> = Arc::new(NativeBasebandBackend::new(cfg.clone()));
        Self::start_with_backend(cfg, backend)
    }

    /// Starts listening with an explicit [`BasebandConfig`] and [`BasebandBackend`] (used by [`Self::start`] and tests).
    pub fn start_with_backend(cfg: BasebandConfig, backend: Arc<dyn BasebandBackend>) -> Option<Self> {
        let listener = match bind_stream(&cfg.socket_path) {
            Ok(fd) => fd,
            Err(e) => {
                loge!("ikernel: baseband: cannot listen on {}: {}", cfg.socket_path, e);
                return None;
            }
        };
        let stop = match make_eventfd() {
            Ok(fd) => fd,
            Err(e) => {
                loge!("ikernel: baseband: eventfd: {}", e);
                return None;
            }
        };
        let Ok(stop_rx) = stop.try_clone() else {
            return None;
        };
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_t = Arc::clone(&stopped);
        let socket_path = cfg.socket_path.clone();
        let socket_path_t = socket_path.clone();
        logi!(
            "ikernel: baseband: listening on {} ({}); modem opened lazily on guest connect",
            socket_path,
            backend.label()
        );
        let thread = std::thread::Builder::new()
            .name("xh-ik-bb".into())
            .spawn(move || serve_loop(listener, stop_rx, stopped_t, backend, socket_path_t))
            .map_err(|e| loge!("ikernel: baseband: worker thread: {}", e))
            .ok()?;
        Some(Self { socket_path, stop, stopped, thread: Some(thread) })
    }

    /// Stops the server, closes any active modem/QRTR/packet-socket/call-audio handles so One UI regains cellular
    /// immediately, and unlinks `<scratch>/baseband.sock`. Safe to call multiple times.
    pub fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        wake_eventfd(self.stop.as_raw_fd());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Ok(cpath) = CString::new(self.socket_path.as_str()) {
            // SAFETY: unlinks our socket path on shutdown.
            unsafe { libc::unlink(cpath.as_ptr()) };
        }
    }
}

impl Drop for BasebandServer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ClientState {
    id: u64,
    fd: OwnedFd,
    framer: WireFramer,
    tx_queue: VecDeque<Vec<u8>>,
    tx_offset: usize,
    tx_dropped: u64,
}

impl ClientState {
    fn new(id: u64, fd: OwnedFd) -> Self {
        Self { id, fd, framer: WireFramer::new(), tx_queue: VecDeque::new(), tx_offset: 0, tx_dropped: 0 }
    }

    fn enqueue(&mut self, frame: Vec<u8>) {
        if self.tx_queue.len() >= CLIENT_TX_QUEUE_MAX {
            // Never drop a partially written head frame; drop the oldest unsent frame after head if needed.
            if self.tx_offset > 0 && self.tx_queue.len() > 1 {
                self.tx_queue.remove(1);
            } else {
                self.tx_queue.pop_front();
                self.tx_offset = 0;
            }
            self.tx_dropped += 1;
        }
        self.tx_queue.push_back(frame);
    }

    /// Flushes queued outbound frames non-blockingly. Returns `false` if the peer closed or errored.
    fn flush_nonblock(&mut self) -> bool {
        while let Some(front) = self.tx_queue.front() {
            let slice = &front[self.tx_offset..];
            // SAFETY: non-blocking send on a valid stream socket.
            let n = unsafe {
                libc::send(
                    self.fd.as_raw_fd(),
                    slice.as_ptr().cast(),
                    slice.len(),
                    libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    return true;
                }
                return false;
            }
            if n == 0 {
                return false;
            }
            self.tx_offset += n as usize;
            if self.tx_offset >= front.len() {
                self.tx_queue.pop_front();
                self.tx_offset = 0;
            }
        }
        true
    }
}

#[derive(Default)]
struct ServerStats {
    qmux_tx: u64,
    qmux_rx: u64,
    pdp_tx: u64,
    pdp_rx: u64,
    info_queries: u64,
    euicc_denied: u64,
}

#[derive(Default)]
struct EventQueue {
    items: VecDeque<BackendEvent>,
    dropped: u64,
}

fn qmux_index(iface: u32) -> Option<usize> {
    match iface {
        OB_BB_IF_QMUX1 => Some(0),
        OB_BB_IF_QMUX2 => Some(1),
        _ => None,
    }
}

fn live_state(state: &ObBbState, verified: bool) -> Vec<u8> {
    let mut body = state.to_bytes();
    if verified && state.link == OB_BB_LINK_UP && state.stage == OB_BB_STAGE_AMSS {
        body.extend_from_slice(b"QMI1");
    }
    body
}

fn serve_loop(
    listener: OwnedFd,
    stop: OwnedFd,
    stopped: Arc<AtomicBool>,
    backend: Arc<dyn BasebandBackend>,
    socket_path: String,
) {
    let Ok(rx_wake) = make_eventfd() else {
        loge!("ikernel: baseband: rx eventfd failed");
        return;
    };
    let rx_wake_fd = rx_wake.as_raw_fd();
    let event_queue = Arc::new(Mutex::new(EventQueue::default()));

    let eq_cb = Arc::clone(&event_queue);
    let on_event: BasebandEventCallback = Arc::new(move |ev: BackendEvent| {
        let mut q = eq_cb.lock().unwrap_or_else(PoisonError::into_inner);
        if q.items.len() >= BACKEND_EVENT_QUEUE_MAX {
            q.items.pop_front();
            q.dropped += 1;
        }
        q.items.push_back(ev);
        drop(q);
        wake_eventfd(rx_wake_fd);
    });

    let mut clients: Vec<ClientState> = Vec::new();
    let mut next_client_id: u64 = 1;
    let mut session_active = false;
    let mut qmux_owner: [Option<u64>; 2] = [None, None];
    let mut last_state = ObBbState { link: OB_BB_LINK_DOWN, stage: OB_BB_STAGE_DOWN };
    let mut stats = ServerStats::default();
    let mut read_buf = [0u8; 8192];

    while !stopped.load(Ordering::Acquire) {
        let mut pollfds = Vec::with_capacity(3 + clients.len());
        pollfds.push(libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        pollfds.push(libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        pollfds.push(libc::pollfd { fd: rx_wake.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        for c in &clients {
            let mut ev = libc::POLLIN;
            if !c.tx_queue.is_empty() {
                ev |= libc::POLLOUT;
            }
            pollfds.push(libc::pollfd { fd: c.fd.as_raw_fd(), events: ev, revents: 0 });
        }

        // SAFETY: blocks in poll(2) until a client connects/sends/drains, a modem event arrives, or stop fires.
        let r = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, -1) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if pollfds[1].revents != 0 || stopped.load(Ordering::Acquire) {
            break;
        }

        // 1. Accept new guest connections (same-UID SO_PEERCRED enforced).
        if pollfds[0].revents & libc::POLLIN != 0 {
            loop {
                // SAFETY: non-blocking accept4 with SOCK_CLOEXEC | SOCK_NONBLOCK.
                let fd = unsafe {
                    libc::accept4(
                        listener.as_raw_fd(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                    )
                };
                if fd < 0 {
                    break;
                }
                // SAFETY: `fd` was just returned by accept4.
                let peer = unsafe { OwnedFd::from_raw_fd(fd) };
                if !same_uid(peer.as_raw_fd()) {
                    continue;
                }
                if clients.len() >= MAX_CLIENTS {
                    loge!("ikernel: baseband: max clients ({MAX_CLIENTS}) reached; rejecting peer");
                    continue;
                }
                if !session_active {
                    match backend.open_session(Arc::clone(&on_event)) {
                        Ok(()) => {
                            session_active = true;
                            logi!("ikernel: baseband: modem session active ({})", backend.label());
                        }
                        Err(e) => {
                            loge!("ikernel: baseband: open_session failed: {e}");
                        }
                    }
                }
                let id = next_client_id;
                next_client_id += 1;
                let mut client = ClientState::new(id, peer);
                // Immediately advertise current link/stage so newly connected clients do not wait for a poll.
                if let Some(frame) = encode_wire_frame(WIRE_BB_STATE, &last_state.to_bytes()) {
                    client.enqueue(frame);
                }
                clients.push(client);
                logi!("ikernel: baseband: guest client #{id} connected (clients={})", clients.len());
            }
        }

        // 2. Drain backend -> guest events (`State`, `QmuxFrame`, `IpPacket`).
        if pollfds[2].revents != 0 {
            drain_eventfd(rx_wake.as_raw_fd());
            let drained: Vec<BackendEvent> = {
                let mut q = event_queue.lock().unwrap_or_else(PoisonError::into_inner);
                q.items.drain(..).collect()
            };
            for ev in drained {
                match ev {
                    BackendEvent::State { link, stage } => {
                        let changed = last_state.link != link || last_state.stage != stage;
                        last_state = ObBbState { link, stage };
                        if changed {
                            logi!("ikernel: baseband: host state: link {}, stage {}", link, stage);
                        }
                        // Cached snapshots and query fallbacks cannot establish firmware ownership.
                        let report = live_state(&last_state, backend.host_managed_radio());
                        if let Some(frame) = encode_wire_frame(WIRE_BB_STATE, &report) {
                            for c in &mut clients {
                                c.enqueue(frame.clone());
                            }
                        }
                    }
                    BackendEvent::QmuxFrame { iface, bytes } => {
                        // An unowned frame cannot belong to an arbitrary platform client.
                        let Some(owner) = qmux_index(iface).and_then(|i| qmux_owner[i]) else { continue };
                        let Some(client) = clients.iter_mut().find(|c| c.id == owner) else { continue };
                        stats.qmux_rx += 1;
                        if stats.qmux_rx.is_power_of_two() {
                            logi!(
                                "ikernel: baseband: guest QMUX iface {iface} rx {} tx {}",
                                stats.qmux_rx,
                                stats.qmux_tx
                            );
                        }
                        let mut body = ObBbIf { iface }.to_bytes();
                        body.extend_from_slice(&bytes);
                        if let Some(frame) = encode_wire_frame(WIRE_BB_DATA, &body) {
                            client.enqueue(frame);
                        }
                    }
                    BackendEvent::IpPacket { unit, bytes } => {
                        stats.pdp_rx += 1;
                        let mut body = ObBbPacket { unit }.to_bytes();
                        body.extend_from_slice(&bytes);
                        if let Some(frame) = encode_wire_frame(WIRE_BB_PACKET, &body) {
                            // Prefer the QMUX1 owner (CommCenter), else deliver to the first connected client.
                            if let Some(owner_id) = qmux_owner[0] {
                                if let Some(c) = clients.iter_mut().find(|c| c.id == owner_id) {
                                    c.enqueue(frame);
                                }
                            } else if let Some(c) = clients.first_mut() {
                                c.enqueue(frame);
                            }
                        }
                    }
                }
            }
        }

        // 3. Service active guest clients (read requests, flush pending writes, prune disconnected peers).
        let mut disconnected: Vec<usize> = Vec::new();
        for (idx, pfd) in pollfds.iter().skip(3).enumerate() {
            if idx >= clients.len() {
                break;
            }
            let mut alive = true;
            if pfd.revents & libc::POLLIN != 0 {
                // SAFETY: non-blocking read from an open peer socket into stack buffer.
                let n =
                    unsafe { libc::read(clients[idx].fd.as_raw_fd(), read_buf.as_mut_ptr().cast(), read_buf.len()) };
                if n > 0 {
                    let frames = clients[idx].framer.feed(&read_buf[..n as usize]);
                    for (kind, payload) in frames {
                        handle_client_frame(
                            idx,
                            kind,
                            &payload,
                            &mut clients,
                            &mut qmux_owner,
                            &last_state,
                            backend.as_ref(),
                            &mut stats,
                        );
                    }
                } else if n == 0 {
                    alive = false;
                } else {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::WouldBlock && err.kind() != io::ErrorKind::Interrupted {
                        alive = false;
                    }
                }
            } else if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                alive = false;
            }

            if alive && !clients[idx].tx_queue.is_empty() && !clients[idx].flush_nonblock() {
                alive = false;
            }
            if !alive {
                disconnected.push(idx);
            }
        }

        // Also opportunistically flush any newly enqueued responses on peers that didn't have POLLOUT set yet.
        for (idx, c) in clients.iter_mut().enumerate() {
            if !disconnected.contains(&idx) && !c.tx_queue.is_empty() && !c.flush_nonblock() {
                disconnected.push(idx);
            }
        }

        disconnected.sort_unstable();
        disconnected.dedup();
        for idx in disconnected.into_iter().rev() {
            let client = clients.remove(idx);
            cleanup_client_channels(&client, &mut qmux_owner, backend.as_ref());
            logi!(
                "ikernel: baseband: guest client #{} disconnected (clients={}, tx-dropped={})",
                client.id,
                clients.len(),
                client.tx_dropped
            );
        }

        // Release modem/QRTR/celldata/call-audio handles as soon as the last guest disconnects.
        if clients.is_empty() && session_active {
            backend.close_session();
            // The worker and readers have joined. A final asynchronous state
            // or frame from the retired session must not reach its replacement.
            event_queue.lock().unwrap_or_else(PoisonError::into_inner).items.clear();
            session_active = false;
            qmux_owner = [None, None];
            last_state = ObBbState { link: OB_BB_LINK_DOWN, stage: OB_BB_STAGE_DOWN };
            logi!(
                "ikernel: baseband: all guest clients disconnected (qmux tx={} rx={}, pdp tx={} rx={}, info={}, euicc denied={}); modem closed",
                stats.qmux_tx,
                stats.qmux_rx,
                stats.pdp_tx,
                stats.pdp_rx,
                stats.info_queries,
                stats.euicc_denied
            );
        }
    }

    // Final teardown on stop() / Drop: release every client and close the modem backend cleanly for One UI.
    for client in clients.drain(..) {
        cleanup_client_channels(&client, &mut qmux_owner, backend.as_ref());
    }
    if session_active {
        backend.close_session();
    }
    logi!("ikernel: baseband: stopped ({})", socket_path);
}

fn cleanup_client_channels(client: &ClientState, qmux_owner: &mut [Option<u64>; 2], backend: &dyn BasebandBackend) {
    for (slot_idx, iface) in [(0usize, OB_BB_IF_QMUX1), (1usize, OB_BB_IF_QMUX2)] {
        if qmux_owner[slot_idx] == Some(client.id) {
            qmux_owner[slot_idx] = None;
            let _ = backend.push(OB_BB_CLOSE, &ObBbIf { iface }.to_bytes());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_client_frame(
    idx: usize,
    kind: u16,
    payload: &[u8],
    clients: &mut [ClientState],
    qmux_owner: &mut [Option<u64>; 2],
    last_state: &ObBbState,
    backend: &dyn BasebandBackend,
    stats: &mut ServerStats,
) {
    let client_id = clients[idx].id;
    match kind {
        WIRE_BB_QUERY => {
            if backend.push(OB_BB_QUERY, &[]).is_err() {
                if let Some(frame) = encode_wire_frame(WIRE_BB_STATE, &last_state.to_bytes()) {
                    clients[idx].enqueue(frame);
                }
            }
        }
        WIRE_BB_OPEN => {
            if payload.len() != ObBbIf::SIZE {
                return;
            }
            let iface = ObBbIf::read_from(payload).iface;
            if is_boot_interface(iface) {
                loge!("ikernel: baseband: client #{client_id} attempted to open forbidden boot interface {iface}");
                return;
            }
            if let Some(slot_idx) = qmux_index(iface) {
                if qmux_owner[slot_idx].is_some_and(|prev| prev != client_id) {
                    // Clean handover if a new CommCenter instance takes over before the old fd closed.
                    if backend.push(OB_BB_CLOSE, payload).is_err() {
                        return;
                    }
                    qmux_owner[slot_idx] = None;
                }
            }
            if let Err(rc) = backend.push(OB_BB_OPEN, payload) {
                loge!("ikernel: baseband: open iface {iface} failed ({rc})");
                return;
            }
            if let Some(slot_idx) = qmux_index(iface) {
                qmux_owner[slot_idx] = Some(client_id);
                logi!(
                    "ikernel: baseband: client #{client_id} opens {}",
                    if iface == OB_BB_IF_QMUX1 { "qmux1" } else { "qmux2" }
                );
            }
        }
        WIRE_BB_CLOSE => {
            if payload.len() != ObBbIf::SIZE {
                return;
            }
            let iface = ObBbIf::read_from(payload).iface;
            if let Some(slot_idx) = qmux_index(iface) {
                if qmux_owner[slot_idx] != Some(client_id) {
                    return;
                }
                qmux_owner[slot_idx] = None;
            }
            let _ = backend.push(OB_BB_CLOSE, payload);
        }
        WIRE_BB_DATA => {
            if let Some((hdr, frame)) = payload.split_at_checked(ObBbIf::SIZE) {
                let iface = ObBbIf::read_from(hdr).iface;
                if qmux_index(iface).and_then(|i| qmux_owner[i]) == Some(client_id)
                    && !frame.is_empty()
                    && backend.push(OB_BB_DATA, payload).is_ok()
                {
                    stats.qmux_tx += 1;
                    if stats.qmux_tx.is_power_of_two() {
                        logi!("ikernel: baseband: guest QMUX iface {iface} tx {} rx {}", stats.qmux_tx, stats.qmux_rx);
                    }
                }
            }
        }
        WIRE_BB_PACKET => {
            if let Some((hdr, ip)) = payload.split_at_checked(ObBbPacket::SIZE) {
                let unit = ObBbPacket::read_from(hdr).unit;
                if unit < OB_BB_DATA_UNITS && !ip.is_empty() {
                    stats.pdp_tx += 1;
                    let _ = backend.push(OB_BB_PACKET, payload);
                }
            }
        }
        WIRE_BB_INFO_REQ => {
            if payload.len() < 4 {
                return;
            }
            let req_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
            stats.info_queries += 1;
            let resp = match backend.query_info() {
                Ok(mut info) => {
                    info.redact_profile_info();
                    if stats.info_queries == 1 {
                        logi!("ikernel: baseband: info: {}", info.summary_line());
                    }
                    encode_info_resp(req_id, 0, Some(&info))
                }
                Err(err) => encode_info_resp(req_id, err, None),
            };
            if let Some(frame) = encode_wire_frame(WIRE_BB_INFO_RESP, &resp) {
                clients[idx].enqueue(frame);
            }
        }
        WIRE_BB_EUICC_REQ => {
            if payload.len() < 8 {
                return;
            }
            stats.euicc_denied += 1;
            // Keep the legacy reply shape for older guests, with its error set before any modem operation.
            let mut resp = [0u8; 24];
            resp[..4].copy_from_slice(&payload[..4]);
            resp[4..8].copy_from_slice(&(-libc::ENOTSUP).to_le_bytes());
            resp[8..10].copy_from_slice(&[payload[5], payload[4]]);
            if let Some(frame) = encode_wire_frame(WIRE_BB_EUICC_RESP, &resp) {
                clients[idx].enqueue(frame);
            }
        }
        WIRE_BB_SET_POWER_REQ => {
            if payload.len() < 5 {
                return;
            }
            let req_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
            let on = payload[4] != 0;
            let resp = match backend.set_radio_power(on) {
                Ok(actual) => encode_ctrl_resp(req_id, 0, u32::from(actual)),
                Err(err) => encode_ctrl_resp(req_id, err, 0),
            };
            if let Some(frame) = encode_wire_frame(WIRE_BB_CTRL_RESP, &resp) {
                clients[idx].enqueue(frame);
            }
        }
        WIRE_BB_SET_DATA_REQ => {
            if payload.len() < 6 {
                return;
            }
            let req_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
            let enable = payload[4] != 0;
            let slot = payload[5];
            let resp = match backend.set_cellular_data(enable, slot) {
                Ok(actual) => encode_ctrl_resp(req_id, 0, u32::from(actual)),
                Err(err) => encode_ctrl_resp(req_id, err, 0),
            };
            if let Some(frame) = encode_wire_frame(WIRE_BB_CTRL_RESP, &resp) {
                clients[idx].enqueue(frame);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEGACY_PROFILE_COUNT: u8 = 1;

    fn assert_profile_request_denied(reply: &[u8], request_id: u32, slot: u8, op: u8) {
        assert_eq!(reply.len(), 24);
        assert_eq!(&reply[..4], &request_id.to_le_bytes());
        assert_eq!(&reply[4..8], &(-libc::ENOTSUP).to_le_bytes());
        assert_eq!(&reply[8..10], &[slot, op]);
        assert_eq!(&reply[10..], &[0; 14]);
    }
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicU32;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn unique_sock(tag: &str) -> String {
        static SEQ: AtomicU32 = AtomicU32::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        format!("/tmp/oneios-bb-test-{}-{}-{}-{}.sock", tag, std::process::id(), ts, n)
    }

    fn read_one_frame(stream: &mut UnixStream, framer: &mut WireFramer) -> (u16, Vec<u8>) {
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).expect("read from baseband.sock");
            assert!(n > 0, "unexpected EOF on baseband.sock");
            let frames = framer.feed(&buf[..n]);
            if let Some(first) = frames.into_iter().next() {
                return first;
            }
        }
    }

    fn read_until_kind(stream: &mut UnixStream, framer: &mut WireFramer, want: u16) -> Vec<u8> {
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut pending = VecDeque::new();
        let mut buf = [0u8; 4096];
        loop {
            while let Some((kind, payload)) = pending.pop_front() {
                if kind == want {
                    return payload;
                }
            }
            let n = stream.read(&mut buf).expect("read from baseband.sock");
            assert!(n > 0, "unexpected EOF waiting for kind {want:#x}");
            pending.extend(framer.feed(&buf[..n]));
        }
    }

    #[test]
    fn wire_framer_handles_splits_coalescing_and_resync() {
        let f1 = encode_wire_frame(WIRE_BB_OPEN, &ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes()).unwrap();
        let f2 = encode_wire_frame(WIRE_BB_QUERY, &[]).unwrap();
        let mut stream = vec![0xaa, 0xbb, b'O', b'X'];
        stream.extend_from_slice(&f1);
        stream.extend_from_slice(&f2);

        let mut framer = WireFramer::new();
        let mut got = Vec::new();
        for chunk in stream.chunks(3) {
            got.extend(framer.feed(chunk));
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], (WIRE_BB_OPEN, ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes()));
        assert_eq!(got[1], (WIRE_BB_QUERY, Vec::new()));
        assert_eq!(framer.dropped_bytes(), 4);
    }

    #[test]
    fn qmux_frame_validation_and_interface_policy() {
        // CTL Get Version Info (service 0, cid 0, flags 0x00, txn 1, msg 0x0021, len 0).
        let sdu = [0x00u8, 0x01, 0x21, 0x00, 0x00, 0x00];
        let frame = encode_qmux_frame(0x00, 0x00, 0x00, &sdu).unwrap();
        let (hdr, parsed_sdu) = parse_qmux_frame(&frame).unwrap();
        assert_eq!(hdr, QmuxHeader { length: 11, ctrl_flags: 0, service: 0, client_id: 0 });
        assert_eq!(parsed_sdu, &sdu);

        // Truncated or wrong marker rejected.
        assert!(parse_qmux_frame(&frame[..frame.len() - 1]).is_none());
        let mut bad = frame.clone();
        bad[0] = 0x02;
        assert!(parse_qmux_frame(&bad).is_none());

        // Security policy: boot interfaces never exposed; QMUX1/QMUX2 live; others operating-only.
        for boot_if in [OB_BB_IF_PBL, OB_BB_IF_ROM, OB_BB_IF_SAHARA, OB_BB_IF_BOOT] {
            assert!(is_boot_interface(boot_if));
            assert!(!is_operating_interface(boot_if));
        }
        assert!(is_qmux_interface(OB_BB_IF_QMUX1));
        assert!(is_qmux_interface(OB_BB_IF_QMUX2));
        assert!(is_operating_interface(OB_BB_IF_DIAG));
        assert!(!is_qmux_interface(OB_BB_IF_DIAG));
    }

    #[test]
    fn modem_info_round_trip_and_privacy_safe_summary() {
        let info = ModemInfo {
            flags: INFO_HAS_QRTR | INFO_RADIO_ON | INFO_DATA_ENABLED | INFO_DATA_ACTIVE | INFO_EUICC_PRESENT,
            sim1_state: SimSlotCode::Ready,
            sim2_state: SimSlotCode::Absent,
            active_data_slot: 1,
            reg_state: 1,
            rat: RatCode::Nr5g,
            signal_bars: 4,
            signal_dbm: -88,
            euicc_slot1_enabled: 1,
            euicc_slot1_disabled: 2,
            euicc_slot2_enabled: 0,
            euicc_slot2_disabled: 0,
            baseband_version: "S928BXXS6EZJ1".into(),
            imei: "350000001234567".into(),
            iccid: "89014103211118510720".into(),
            eid: "89049032005008882600012345678901".into(),
            carrier: "TestCarrier".into(),
            data_ifname: "rmnet_data7".into(),
            data_ipv4: "10.42.0.5".into(),
        };
        let encoded = encode_info_resp(7, 0, Some(&info));
        let (req_id, status, decoded) = decode_info_resp(&encoded).unwrap();
        assert_eq!((req_id, status), (7, 0));
        assert_eq!(decoded, Some(info.clone()));

        let line = info.summary_line();
        assert!(line.contains("S928BXXS6EZJ1"));
        assert!(line.contains("TestCarrier"));
        assert!(line.contains("active(rmnet_data7)"));
        // Privacy invariant: subscriber/hardware identifiers must NEVER appear in logs.
        assert!(!line.contains("350000001234567"));
        assert!(!line.contains("89014103211118510720"));
        assert!(!line.contains("89049032005008882600012345678901"));
        assert!(!line.contains("10.42.0.5"));
    }

    #[test]
    fn managed_radio_needs_a_current_physical_response_and_live_link() {
        let up = ObBbState { link: OB_BB_LINK_UP, stage: OB_BB_STAGE_AMSS };
        assert_eq!(live_state(&up, false), up.to_bytes());
        assert_eq!(&live_state(&up, true)[8..], b"QMI1");
        for other in [
            ObBbState { link: OB_BB_LINK_DOWN, stage: OB_BB_STAGE_AMSS },
            ObBbState { link: OB_BB_LINK_UP, stage: OB_BB_STAGE_DOWN },
        ] {
            assert_eq!(live_state(&other, true), other.to_bytes());
        }
        let simulated = NativeBasebandBackend::new(BasebandConfig::new(String::new(), true));
        assert!(!simulated.host_managed_radio());
    }

    #[test]
    fn no_default_data_line_for_missing_locked_or_ambiguous_cards() {
        use SimSlotCode::*;
        assert_eq!(serving_slot(Ready, Absent, true), 1);
        assert_eq!(serving_slot(Locked, Ready, true), 2);
        assert_eq!(serving_slot(Ready, Absent, false), 0);
        assert_eq!(serving_slot(Ready, Ready, true), 0);
        assert_eq!(serving_slot(Absent, Absent, true), 0);
        assert_eq!(serving_slot(NotReady, Locked, true), 0);
    }

    #[test]
    fn power_on_discovers_transport_before_a_guest_claims_qmux() {
        let sock = unique_sock("power");
        let mut server = BasebandServer::start(sock.clone(), true).unwrap();
        let mut platform = UnixStream::connect(&sock).unwrap();
        let mut framer = WireFramer::new();
        let (_, body) = read_one_frame(&mut platform, &mut framer);
        assert_eq!(ObBbState::parse(&body).unwrap().link, OB_BB_LINK_DOWN);
        let power = |on: bool| encode_wire_frame(WIRE_BB_SET_POWER_REQ, &[7, 0, 0, 0, u8::from(on), 0, 0, 0]).unwrap();
        for on in [true, false, true] {
            platform.write_all(&power(on)).unwrap();
            // The ACK and the independent worker state can share one stream read.
            let mut buf = [0; 128];
            let mut frames = Vec::new();
            while frames.len() < 2 {
                let n = platform.read(&mut buf).unwrap();
                assert_ne!(n, 0);
                frames.extend(framer.feed(&buf[..n]));
            }
            assert_eq!(frames[0].0, WIRE_BB_CTRL_RESP);
            assert_eq!(decode_ctrl_resp(&frames[0].1), Some((7, 0, u32::from(on))));
            assert_eq!(frames[1].0, WIRE_BB_STATE);
            let state = ObBbState::parse(&frames[1].1).unwrap();
            assert_eq!((state.link, state.stage), if on { (OB_BB_LINK_UP, OB_BB_STAGE_AMSS) } else { (0, 0) });
        }
        // A different connection can claim QMUX1. Closing the power connection
        // must leave that owner's transport alive.
        let mut guest = UnixStream::connect(&sock).unwrap();
        let mut guest_frames = WireFramer::new();
        let (_, body) = read_one_frame(&mut guest, &mut guest_frames);
        assert_eq!(ObBbState::parse(&body).unwrap().link, OB_BB_LINK_UP);
        let iface = ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes();
        guest.write_all(&encode_wire_frame(WIRE_BB_OPEN, &iface).unwrap()).unwrap();
        let _ = read_until_kind(&mut guest, &mut guest_frames, WIRE_BB_STATE);
        drop(platform);
        // Allocate a DMS client and leave it live when the guest closes.
        let mut data = iface.clone();
        data.extend(encode_qmux_frame(0, 0, 0, &[0, 1, 0x22, 0, 4, 0, 1, 1, 0, 2]).unwrap());
        guest.write_all(&encode_wire_frame(WIRE_BB_DATA, &data).unwrap()).unwrap();
        let reply = read_until_kind(&mut guest, &mut guest_frames, WIRE_BB_DATA);
        let (_, sdu) = parse_qmux_frame(&reply[4..]).unwrap();
        assert_eq!(&sdu[..4], &[1, 1, 0x22, 0]);
        assert!(sdu.ends_with(&[1, 2, 0, 2, 1]), "expected DMS client 1");

        // Boot 37 closed both PCI interfaces without another platform power
        // request. Query the worker while neither interface has an owner.
        let qmux2 = ObBbIf { iface: OB_BB_IF_QMUX2 }.to_bytes();
        guest.write_all(&encode_wire_frame(WIRE_BB_OPEN, &qmux2).unwrap()).unwrap();
        let _ = read_until_kind(&mut guest, &mut guest_frames, WIRE_BB_STATE);
        for (kind, body) in [(WIRE_BB_CLOSE, &qmux2[..]), (WIRE_BB_CLOSE, &iface[..]), (WIRE_BB_QUERY, &[])] {
            guest.write_all(&encode_wire_frame(kind, body).unwrap()).unwrap();
        }
        let up = ObBbState { link: OB_BB_LINK_UP, stage: OB_BB_STAGE_AMSS }.to_bytes();
        assert_eq!(read_until_kind(&mut guest, &mut guest_frames, WIRE_BB_STATE), up);
        guest.write_all(&encode_wire_frame(WIRE_BB_OPEN, &iface).unwrap()).unwrap();
        assert_eq!(read_until_kind(&mut guest, &mut guest_frames, WIRE_BB_STATE), up);
        // The proxy reuses the first free ID. A retained guest pipe would
        // give us client 2 even though the link stayed up in both cases.
        guest.write_all(&encode_wire_frame(WIRE_BB_DATA, &data).unwrap()).unwrap();
        assert_eq!(read_until_kind(&mut guest, &mut guest_frames, WIRE_BB_DATA), reply);
        server.stop();
    }

    #[test]
    fn failed_power_queue_does_not_acknowledge_a_change() {
        let backend = NativeBasebandBackend::new(BasebandConfig::new(String::new(), true));
        assert_eq!(backend.set_radio_power(true), Err(-libc::ENOTCONN));
        backend.open_session(Arc::new(|_| {})).unwrap();
        backend.session.lock().unwrap().backend.as_ref().unwrap().close();
        assert_eq!(backend.set_radio_power(false), Err(-libc::EAGAIN));
        assert!(backend.session.lock().unwrap().radio_power_on);
        backend.close_session();
    }

    #[test]
    fn simulated_native_backend_qmux1_qmux2_info_euicc_and_controls() {
        let sock = unique_sock("sim");
        let mut server = BasebandServer::start(sock.clone(), true).expect("start simulated BasebandServer");

        let mut client = UnixStream::connect(&sock).expect("connect to baseband.sock");
        let mut framer = WireFramer::new();

        // Initial state frame arrives on connect (down before QMUX1 open).
        let (kind, body) = read_one_frame(&mut client, &mut framer);
        assert_eq!(kind, WIRE_BB_STATE);
        assert_eq!(ObBbState::parse(&body).unwrap().link, OB_BB_LINK_DOWN);

        // Open QMUX1 -> host backend starts simulated QRTR proxy and announces link UP / AMSS.
        client
            .write_all(&encode_wire_frame(WIRE_BB_OPEN, &ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes()).unwrap())
            .unwrap();
        let st_body = read_until_kind(&mut client, &mut framer, WIRE_BB_STATE);
        let st = ObBbState::parse(&st_body).unwrap();
        assert_eq!((st.link, st.stage), (OB_BB_LINK_UP, OB_BB_STAGE_AMSS));

        // Send CTL Get Version Info (txn 1, msg 0x0021) on QMUX1 -> verify live qmux_proxy.c answer.
        let ctl_ver = encode_qmux_frame(0x00, 0x00, 0x00, &[0x00, 0x01, 0x21, 0x00, 0x00, 0x00]).unwrap();
        let mut data_msg = ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes();
        data_msg.extend_from_slice(&ctl_ver);
        client.write_all(&encode_wire_frame(WIRE_BB_DATA, &data_msg).unwrap()).unwrap();
        let reply = read_until_kind(&mut client, &mut framer, WIRE_BB_DATA);
        assert_eq!(ObBbIf::read_from(&reply[..4]).iface, OB_BB_IF_QMUX1);
        let (hdr, sdu) = parse_qmux_frame(&reply[4..]).expect("valid QMUX1 CTL reply");
        assert_eq!((hdr.ctrl_flags, hdr.service, hdr.client_id), (QMUX_CTRL_SERVICE, 0, 0));
        assert_eq!(&sdu[0..4], &[0x01, 0x01, 0x21, 0x00]); // CTL response, txn 1, msg 0x0021

        // Open QMUX2 -> CTL Get Client ID for DMS (svc 2) -> DMS Get Revision (0x0023) -> "OneiOS-sim".
        client
            .write_all(&encode_wire_frame(WIRE_BB_OPEN, &ObBbIf { iface: OB_BB_IF_QMUX2 }.to_bytes()).unwrap())
            .unwrap();
        let _ = read_until_kind(&mut client, &mut framer, WIRE_BB_STATE);

        let ctl_get_cid =
            encode_qmux_frame(0x00, 0x00, 0x00, &[0x00, 0x02, 0x22, 0x00, 0x04, 0x00, 0x01, 0x01, 0x00, 0x02]).unwrap();
        let mut q2_cid = ObBbIf { iface: OB_BB_IF_QMUX2 }.to_bytes();
        q2_cid.extend_from_slice(&ctl_get_cid);
        client.write_all(&encode_wire_frame(WIRE_BB_DATA, &q2_cid).unwrap()).unwrap();
        let cid_reply = read_until_kind(&mut client, &mut framer, WIRE_BB_DATA);
        assert_eq!(ObBbIf::read_from(&cid_reply[..4]).iface, OB_BB_IF_QMUX2);
        let (_, cid_sdu) = parse_qmux_frame(&cid_reply[4..]).unwrap();
        // TLV 0x01 (Assigned Client ID): [0x01, 0x02, 0x00, svc=2, cid]
        let pos = cid_sdu.windows(4).position(|w| w == [0x01, 0x02, 0x00, 0x02]).expect("assigned DMS cid TLV");
        let dms_cid = cid_sdu[pos + 4];
        assert!(dms_cid >= 1);

        let dms_rev = encode_qmux_frame(0x00, 0x02, dms_cid, &[0x00, 0x03, 0x00, 0x23, 0x00, 0x00, 0x00]).unwrap();
        let mut q2_rev = ObBbIf { iface: OB_BB_IF_QMUX2 }.to_bytes();
        q2_rev.extend_from_slice(&dms_rev);
        client.write_all(&encode_wire_frame(WIRE_BB_DATA, &q2_rev).unwrap()).unwrap();
        let rev_reply = read_until_kind(&mut client, &mut framer, WIRE_BB_DATA);
        assert_eq!(ObBbIf::read_from(&rev_reply[..4]).iface, OB_BB_IF_QMUX2);
        assert!(rev_reply[4..].windows(10).any(|w| w == b"OneiOS-sim"));

        // Modem info remains available alongside an explicit refusal to inspect shared profiles.
        let mut info_req = [0u8; 8];
        info_req[0..4].copy_from_slice(&11u32.to_le_bytes());
        client.write_all(&encode_wire_frame(WIRE_BB_INFO_REQ, &info_req).unwrap()).unwrap();
        let info_body = read_until_kind(&mut client, &mut framer, WIRE_BB_INFO_RESP);
        let (rid, status, info) = decode_info_resp(&info_body).unwrap();
        assert_eq!((rid, status), (11, 0));
        let info = info.unwrap();
        assert_eq!(info.baseband_version, "OneiOS-sim");
        assert_eq!(info.sim1_state, SimSlotCode::Ready);
        assert_eq!(info.data_ifname, "rmnet_data7");

        let mut euicc_req = [0u8; 8];
        euicc_req[0..4].copy_from_slice(&12u32.to_le_bytes());
        euicc_req[4] = LEGACY_PROFILE_COUNT;
        euicc_req[5] = 1;
        client.write_all(&encode_wire_frame(WIRE_BB_EUICC_REQ, &euicc_req).unwrap()).unwrap();
        let euicc_body = read_until_kind(&mut client, &mut framer, WIRE_BB_EUICC_RESP);
        assert_profile_request_denied(&euicc_body, 12, 1, LEGACY_PROFILE_COUNT);

        // Radio power & cellular data toggle round-trip.
        let mut pwr = [0u8; 8];
        pwr[0..4].copy_from_slice(&13u32.to_le_bytes());
        pwr[4] = 0; // low-power
        client.write_all(&encode_wire_frame(WIRE_BB_SET_POWER_REQ, &pwr).unwrap()).unwrap();
        let pwr_body = read_until_kind(&mut client, &mut framer, WIRE_BB_CTRL_RESP);
        assert_eq!(decode_ctrl_resp(&pwr_body), Some((13, 0, 0)));

        let mut data_req = [0u8; 8];
        data_req[0..4].copy_from_slice(&14u32.to_le_bytes());
        data_req[4] = 0; // disable cellular data
        data_req[5] = 1;
        client.write_all(&encode_wire_frame(WIRE_BB_SET_DATA_REQ, &data_req).unwrap()).unwrap();
        let data_body = read_until_kind(&mut client, &mut framer, WIRE_BB_CTRL_RESP);
        assert_eq!(decode_ctrl_resp(&data_body), Some((14, 0, 0)));

        drop(client);
        server.stop();
        assert!(!std::path::Path::new(&sock).exists(), "socket must be unlinked on stop()");
    }

    struct MockState {
        opens: u32,
        closes: u32,
        resets: u32,
        pushed: Vec<(u16, Vec<u8>)>,
        cb: Option<BasebandEventCallback>,
        power_on: bool,
        data_on: bool,
    }

    struct MockBackend {
        st: Mutex<MockState>,
        cv: std::sync::Condvar,
    }

    impl MockBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                st: Mutex::new(MockState {
                    opens: 0,
                    closes: 0,
                    resets: 0,
                    pushed: Vec::new(),
                    cb: None,
                    power_on: true,
                    data_on: true,
                }),
                cv: std::sync::Condvar::new(),
            })
        }

        fn wait_closes(&self, want: u32, timeout: Duration) -> bool {
            let deadline = std::time::Instant::now() + timeout;
            let mut g = self.st.lock().unwrap();
            while g.closes < want {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    return false;
                };
                let (next, res) = self.cv.wait_timeout(g, rem).unwrap();
                g = next;
                if res.timed_out() && g.closes < want {
                    return false;
                }
            }
            true
        }
    }

    impl BasebandBackend for MockBackend {
        fn label(&self) -> &'static str {
            "mock-loopback"
        }

        fn open_session(&self, on_event: BasebandEventCallback) -> Result<(), String> {
            let mut g = self.st.lock().unwrap();
            g.opens += 1;
            g.cb = Some(on_event);
            self.cv.notify_all();
            Ok(())
        }

        fn close_session(&self) {
            let mut g = self.st.lock().unwrap();
            g.closes += 1;
            g.cb = None;
            self.cv.notify_all();
        }

        fn reset_session(&self) {
            self.st.lock().unwrap().resets += 1;
        }

        fn push(&self, kind: u16, payload: &[u8]) -> Result<(), i32> {
            let cb = {
                let mut g = self.st.lock().unwrap();
                g.pushed.push((kind, payload.to_vec()));
                g.cb.clone()
            };
            let Some(cb) = cb else { return Err(-libc::ENOTCONN) };
            match kind {
                OB_BB_OPEN => {
                    cb(BackendEvent::State { link: OB_BB_LINK_UP, stage: OB_BB_STAGE_AMSS });
                }
                OB_BB_DATA => {
                    let iface = ObBbIf::read_from(&payload[..4]).iface;
                    let mut reply = payload[4..].to_vec();
                    if reply.len() >= QMUX_HEADER_LEN {
                        reply[3] |= QMUX_CTRL_SERVICE;
                    }
                    cb(BackendEvent::QmuxFrame { iface, bytes: reply });
                }
                OB_BB_PACKET => {
                    let unit = ObBbPacket::read_from(&payload[..4]).unit;
                    cb(BackendEvent::IpPacket { unit, bytes: payload[4..].to_vec() });
                }
                _ => {}
            }
            Ok(())
        }

        fn query_info(&self) -> Result<ModemInfo, i32> {
            let g = self.st.lock().unwrap();
            Ok(ModemInfo {
                flags: INFO_HAS_QRTR
                    | INFO_EUICC_PRESENT
                    | if g.power_on { INFO_RADIO_ON } else { 0 }
                    | if g.data_on { INFO_DATA_ENABLED | INFO_DATA_ACTIVE } else { 0 },
                sim1_state: SimSlotCode::Ready,
                sim2_state: SimSlotCode::Absent,
                active_data_slot: 1,
                rat: RatCode::Nr5g,
                baseband_version: "MOCK-BB-1".into(),
                euicc_slot1_disabled: 2,
                iccid: "test-shared-iccid".into(),
                eid: "test-shared-eid".into(),
                carrier: "MockTel".into(),
                data_ifname: "rmnet_data7".into(),
                data_ipv4: "10.1.2.3".into(),
                ..Default::default()
            })
        }

        fn set_radio_power(&self, on: bool) -> Result<bool, i32> {
            self.st.lock().unwrap().power_on = on;
            Ok(on)
        }

        fn set_cellular_data(&self, enable: bool, _slot: u8) -> Result<bool, i32> {
            self.st.lock().unwrap().data_on = enable;
            Ok(enable)
        }
    }

    #[test]
    fn qmux_handover_ignores_the_old_clients_writes_and_close() {
        let mock = MockBackend::new();
        mock.open_session(Arc::new(|_| {})).unwrap();
        let (a, b) = UnixStream::pair().unwrap();
        let mut clients = [ClientState::new(1, a.into()), ClientState::new(2, b.into())];
        let mut owners = [None; 2];
        let mut stats = ServerStats::default();
        let state = ObBbState { link: OB_BB_LINK_DOWN, stage: OB_BB_STAGE_DOWN };
        let mut send = |i, kind, body: &[u8]| {
            handle_client_frame(i, kind, body, &mut clients, &mut owners, &state, mock.as_ref(), &mut stats);
        };
        let iface = ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes();
        let mut data = iface.clone();
        data.push(1);
        send(0, WIRE_BB_DATA, &data);
        send(0, WIRE_BB_OPEN, &iface);
        send(1, WIRE_BB_OPEN, &iface);
        send(0, WIRE_BB_DATA, &data);
        send(0, WIRE_BB_CLOSE, &iface);
        send(0, WIRE_BB_OPEN, &data);
        send(1, WIRE_BB_DATA, &data);
        cleanup_client_channels(&clients[0], &mut owners, mock.as_ref());
        assert_eq!(owners, [Some(2), None]);
        assert_eq!(stats.qmux_tx, 1);
        assert_eq!(
            mock.st.lock().unwrap().pushed,
            vec![(OB_BB_OPEN, iface.clone()), (OB_BB_CLOSE, iface.clone()), (OB_BB_OPEN, iface), (OB_BB_DATA, data)]
        );
    }

    #[test]
    fn mock_backend_reconnect_multi_client_and_clean_teardown() {
        let sock = unique_sock("mock");
        let mock = MockBackend::new();
        let mut server =
            BasebandServer::start_with_backend(BasebandConfig::new(sock.clone(), false), mock.clone()).unwrap();

        // Session 1: CommCenter connects, opens QMUX1, exchanges a frame, and disconnects.
        {
            let mut c1 = UnixStream::connect(&sock).unwrap();
            let mut f1 = WireFramer::new();
            let _ = read_one_frame(&mut c1, &mut f1); // initial state

            c1.write_all(&encode_wire_frame(WIRE_BB_OPEN, &ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes()).unwrap())
                .unwrap();
            let _ = read_until_kind(&mut c1, &mut f1, WIRE_BB_STATE);

            let q1 = encode_qmux_frame(0x00, 0x0b, 0x01, &[0x00, 0x01, 0x00, 0x2f, 0x00, 0x00, 0x00]).unwrap();
            let mut payload = ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes();
            payload.extend_from_slice(&q1);
            c1.write_all(&encode_wire_frame(WIRE_BB_DATA, &payload).unwrap()).unwrap();
            let echoed = read_until_kind(&mut c1, &mut f1, WIRE_BB_DATA);
            let (hdr, _) = parse_qmux_frame(&echoed[4..]).unwrap();
            assert_eq!((hdr.ctrl_flags, hdr.service, hdr.client_id), (QMUX_CTRL_SERVICE, 0x0b, 0x01));

            for (request_id, slot, op) in [(1u32, 1, LEGACY_PROFILE_COUNT), (2, 2, 0xff), (3, 3, LEGACY_PROFILE_COUNT)]
            {
                let mut req = [0u8; 8];
                req[..4].copy_from_slice(&request_id.to_le_bytes());
                req[4] = op;
                req[5] = slot;
                c1.write_all(&encode_wire_frame(WIRE_BB_EUICC_REQ, &req).unwrap()).unwrap();
                let reply = read_until_kind(&mut c1, &mut f1, WIRE_BB_EUICC_RESP);
                assert_profile_request_denied(&reply, request_id, slot, op);
            }

            c1.write_all(&encode_wire_frame(WIRE_BB_INFO_REQ, &4u32.to_le_bytes()).unwrap()).unwrap();
            let reply = read_until_kind(&mut c1, &mut f1, WIRE_BB_INFO_RESP);
            let (req_id, status, info) = decode_info_resp(&reply).unwrap();
            assert_eq!((req_id, status), (4, 0));
            let info = info.unwrap();
            assert_eq!(info.carrier, "MockTel");
            assert_eq!(info.flags & INFO_EUICC_PRESENT, 0);
            assert_eq!(info.euicc_slot1_disabled, 0);
            assert!(info.iccid.is_empty() && info.eid.is_empty());
        }
        // Deterministically wait (via Condvar, zero polling) for Session 1's disconnect teardown before reconnect.
        assert!(mock.wait_closes(1, Duration::from_secs(3)), "disconnecting last client must close modem session");

        // Session 2: Multi-client reconnect (locationd + CommCenter simultaneously) + PDP IPv4 packet loopback.
        let mut loc = UnixStream::connect(&sock).unwrap();
        let mut floc = WireFramer::new();
        let _ = read_one_frame(&mut loc, &mut floc);

        let mut cc = UnixStream::connect(&sock).unwrap();
        let mut fcc = WireFramer::new();
        let _ = read_one_frame(&mut cc, &mut fcc);

        // Both clients work concurrently without blocking each other.
        let mut info_req = [0u8; 8];
        info_req[0..4].copy_from_slice(&99u32.to_le_bytes());
        loc.write_all(&encode_wire_frame(WIRE_BB_INFO_REQ, &info_req).unwrap()).unwrap();
        let loc_info = read_until_kind(&mut loc, &mut floc, WIRE_BB_INFO_RESP);
        assert_eq!(decode_info_resp(&loc_info).unwrap().2.unwrap().carrier, "MockTel");

        cc.write_all(&encode_wire_frame(WIRE_BB_OPEN, &ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes()).unwrap()).unwrap();
        let _ = read_until_kind(&mut cc, &mut fcc, WIRE_BB_STATE);

        // Raw IPv4 packet on pdp_ip0 (unit 0).
        let mut ipv4 = [0u8; 20];
        ipv4[0] = 0x45;
        ipv4[3] = 20;
        let mut pdp_msg = ObBbPacket { unit: 0 }.to_bytes();
        pdp_msg.extend_from_slice(&ipv4);
        cc.write_all(&encode_wire_frame(WIRE_BB_PACKET, &pdp_msg).unwrap()).unwrap();
        let pdp_reply = read_until_kind(&mut cc, &mut fcc, WIRE_BB_PACKET);
        assert_eq!(ObBbPacket::read_from(&pdp_reply[..4]).unit, 0);
        assert_eq!(&pdp_reply[4..], &ipv4);

        // Server stop() while clients are still connected cleanly closes the modem session & unlinks socket.
        server.stop();
        let g = mock.st.lock().unwrap();
        assert_eq!(g.opens, 2, "backend must have opened lazily for Session 1 and reopened for Session 2");
        assert_eq!(g.closes, 2, "every open_session must be matched by close_session on disconnect/stop");
        assert!(g.pushed.iter().any(|(k, _)| *k == OB_BB_CLOSE), "QMUX1 close must be sent on disconnect/teardown");
        assert!(!std::path::Path::new(&sock).exists());
    }

    #[test]
    fn simulated_commcenter_keeps_cellular_and_denies_euicc_management() {
        assert_eq!(normalize_baseband_version("S928BXXU4AYB1,S928BXXU4AYB1"), "S928BXXU4AYB1");
        assert_eq!(normalize_baseband_version(", S928BXXU4AYB1"), "S928BXXU4AYB1");
        assert_eq!(normalize_baseband_version(""), "");

        let sock = unique_sock("commcenter-qmi");
        let mut cfg = BasebandConfig::new(sock.clone(), true);
        cfg.baseband_version = Some("S928BXXU4AYB1,S928BXXU4AYB1".to_owned());
        let backend = Arc::new(NativeBasebandBackend::new(cfg.clone()));
        let mut server = BasebandServer::start_with_backend(cfg, backend).expect("start simulated BasebandServer");

        let mut client = UnixStream::connect(&sock).unwrap();
        let mut framer = WireFramer::new();
        let (init_kind, init_body) = read_one_frame(&mut client, &mut framer);
        assert_eq!(init_kind, WIRE_BB_STATE);
        assert_eq!(ObBbState::parse(&init_body).unwrap().link, OB_BB_LINK_DOWN);

        // Open QMUX1 -> host starts simulated qmux_proxy and reports link UP / AMSS (3).
        client
            .write_all(&encode_wire_frame(WIRE_BB_OPEN, &ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes()).unwrap())
            .unwrap();
        let st_body = read_until_kind(&mut client, &mut framer, WIRE_BB_STATE);
        let st = ObBbState::parse(&st_body).unwrap();
        assert_eq!((st.link, st.stage), (OB_BB_LINK_UP, OB_BB_STAGE_AMSS));

        let send_qmux = |c: &mut UnixStream, fr: &mut WireFramer, qmux: Vec<u8>| -> Vec<u8> {
            let mut msg = ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes();
            msg.extend_from_slice(&qmux);
            c.write_all(&encode_wire_frame(WIRE_BB_DATA, &msg).unwrap()).unwrap();
            let reply = read_until_kind(c, fr, WIRE_BB_DATA);
            assert_eq!(ObBbIf::read_from(&reply[..4]).iface, OB_BB_IF_QMUX1);
            reply[4..].to_vec()
        };

        let alloc_cid = |c: &mut UnixStream, fr: &mut WireFramer, txn: u8, svc: u8| -> u8 {
            let req = encode_qmux_frame(0x00, 0x00, 0x00, &[0x00, txn, 0x22, 0x00, 0x04, 0x00, 0x01, 0x01, 0x00, svc])
                .unwrap();
            let reply = send_qmux(c, fr, req);
            let (_, sdu) = parse_qmux_frame(&reply).unwrap();
            let pos = sdu.windows(4).position(|w| w == [0x01, 0x02, 0x00, svc]).unwrap();
            sdu[pos + 4]
        };

        let svc_req = |svc: u8, cid: u8, txn: u16, msg_id: u16, tlvs: &[u8]| -> Vec<u8> {
            let mut sdu = Vec::with_capacity(7 + tlvs.len());
            sdu.push(0x00);
            sdu.extend_from_slice(&txn.to_le_bytes());
            sdu.extend_from_slice(&msg_id.to_le_bytes());
            sdu.extend_from_slice(&(tlvs.len() as u16).to_le_bytes());
            sdu.extend_from_slice(tlvs);
            encode_qmux_frame(0x00, svc, cid, &sdu).unwrap()
        };

        let tlv = |id: u8, data: &[u8]| -> Vec<u8> {
            let mut out = vec![id];
            out.extend_from_slice(&(data.len() as u16).to_le_bytes());
            out.extend_from_slice(data);
            out
        };

        let qmi_res = |reply: &[u8]| -> u16 {
            let (_, sdu) = parse_qmux_frame(reply).unwrap();
            assert_eq!(sdu[7], 0x02);
            u16::from_le_bytes([sdu[10], sdu[11]])
        };

        let dms = alloc_cid(&mut client, &mut framer, 1, 2);
        let uim = alloc_cid(&mut client, &mut framer, 2, 11);
        let nas = alloc_cid(&mut client, &mut framer, 3, 3);
        let wds = alloc_cid(&mut client, &mut framer, 4, 1);

        // DMS GetDeviceSerialNumbers (0x25) returns 3GPP test TAC IMEI.
        let sn = send_qmux(&mut client, &mut framer, svc_req(2, dms, 1, 0x25, &[]));
        assert_eq!(qmi_res(&sn), 0);
        assert!(sn.windows(15).any(|w| w == b"004999010640000"));

        // UIM GetCardStatus (0x2f) & GetSlotsStatus (0x47).
        assert_eq!(qmi_res(&send_qmux(&mut client, &mut framer, svc_req(11, uim, 2, 0x2f, &[]))), 0);
        let slots = send_qmux(&mut client, &mut framer, svc_req(11, uim, 3, 0x47, &[]));
        assert_eq!(qmi_res(&slots), 0);
        let (_, sdu) = parse_qmux_frame(&slots).unwrap();
        // Keep the physical slot status and ATR, without the shared eUICC flag or EID TLV.
        assert_eq!(&sdu[14..18], &[0x10, 31, 0, 2]);
        assert_eq!(&sdu[48..], tlv(0x11, &[2, 2, 0, 0, 0, 1, 1, 0x3b, 0, 2, 0, 0, 0, 0, 0, 0]));
        assert_eq!(qmi_res(&send_qmux(&mut client, &mut framer, svc_req(11, uim, 3, 0xffff, &[]))), 1);

        // Neither form of a logical channel open can select the shared ISD-R.
        let isdr =
            [16u8, 0xa0, 0x00, 0x00, 0x05, 0x59, 0x10, 0x10, 0xff, 0xff, 0xff, 0xff, 0x89, 0x00, 0x00, 0x01, 0x00];
        let mut open_tlvs = tlv(0x01, &[1]);
        open_tlvs.extend_from_slice(&tlv(0x10, &isdr));
        assert_eq!(qmi_res(&send_qmux(&mut client, &mut framer, svc_req(11, uim, 4, 0x42, &open_tlvs))), 1);
        assert_eq!(qmi_res(&send_qmux(&mut client, &mut framer, svc_req(11, uim, 4, 0x3f, &open_tlvs))), 1);

        // Ordinary UIM app selection and closure are available without exposing raw APDUs.
        let mut normal_open = tlv(0x01, &[1]);
        normal_open.extend_from_slice(&tlv(0x10, &[7, 0xa0, 0, 0, 0, 0x87, 0x10, 0x02]));
        assert_eq!(qmi_res(&send_qmux(&mut client, &mut framer, svc_req(11, uim, 4, 0x42, &normal_open))), 0);

        let mut eid_tlvs = tlv(0x01, &[1]);
        eid_tlvs.extend_from_slice(&tlv(0x02, &[8, 0, 0x81, 0xe2, 0x91, 0x00, 0x03, 0xbf, 0x3e, 0x00]));
        eid_tlvs.extend_from_slice(&tlv(0x10, &[1]));
        let eid = send_qmux(&mut client, &mut framer, svc_req(11, uim, 5, 0x3b, &eid_tlvs));
        assert_eq!(qmi_res(&eid), 1);
        assert!(!eid.windows(2).any(|w| w == [0xbf, 0x3e]));
        let mut profile_tlvs = tlv(0x01, &[1]);
        profile_tlvs.extend_from_slice(&tlv(0x02, &[8, 0, 0x81, 0xe2, 0x91, 0x00, 0x03, 0xbf, 0x2d, 0x00]));
        profile_tlvs.extend_from_slice(&tlv(0x10, &[1]));
        let profiles = send_qmux(&mut client, &mut framer, svc_req(11, uim, 5, 0x3b, &profile_tlvs));
        assert_eq!(qmi_res(&profiles), 1);
        assert!(!profiles.windows(2).any(|w| w == [0xbf, 0x2d]));

        let mut write_tlvs = tlv(0x01, &[1]);
        write_tlvs.extend_from_slice(&tlv(0x02, &[8, 0, 0x81, 0xe2, 0x91, 0x00, 0x03, 0xbf, 0x31, 0x00]));
        write_tlvs.extend_from_slice(&tlv(0x10, &[1]));
        assert_eq!(qmi_res(&send_qmux(&mut client, &mut framer, svc_req(11, uim, 6, 0x3b, &write_tlvs))), 1);
        let mut close_tlvs = tlv(0x01, &[1]);
        close_tlvs.extend_from_slice(&tlv(0x11, &[1]));
        assert_eq!(qmi_res(&send_qmux(&mut client, &mut framer, svc_req(11, uim, 6, 0x3f, &close_tlvs))), 0);

        // NAS GetServingSystem (0x24), GetSignalInfo (0x4f), WDS StartNetworkInterface (0x20).
        assert_eq!(qmi_res(&send_qmux(&mut client, &mut framer, svc_req(3, nas, 7, 0x24, &[]))), 0);
        assert_eq!(qmi_res(&send_qmux(&mut client, &mut framer, svc_req(3, nas, 8, 0x4f, &[]))), 0);
        assert_eq!(qmi_res(&send_qmux(&mut client, &mut framer, svc_req(1, wds, 9, 0x20, &[]))), 0);

        // Reject the legacy profile probe and keep the modem-info fields reserved and zero.
        let mut euicc_req = [0u8; 8];
        euicc_req[0..4].copy_from_slice(&21u32.to_le_bytes());
        euicc_req[4] = LEGACY_PROFILE_COUNT;
        euicc_req[5] = 1;
        client.write_all(&encode_wire_frame(WIRE_BB_EUICC_REQ, &euicc_req).unwrap()).unwrap();
        let reply = read_until_kind(&mut client, &mut framer, WIRE_BB_EUICC_RESP);
        assert_profile_request_denied(&reply, 21, 1, LEGACY_PROFILE_COUNT);

        let mut info_req = [0u8; 8];
        info_req[0..4].copy_from_slice(&22u32.to_le_bytes());
        client.write_all(&encode_wire_frame(WIRE_BB_INFO_REQ, &info_req).unwrap()).unwrap();
        let info_body = read_until_kind(&mut client, &mut framer, WIRE_BB_INFO_RESP);
        let (_, status, info) = decode_info_resp(&info_body).unwrap();
        assert_eq!(status, 0);
        let info = info.unwrap();
        assert_eq!(info.baseband_version, "S928BXXU4AYB1");
        assert_eq!(info.flags & INFO_EUICC_PRESENT, 0);
        assert_eq!(info.euicc_slot1_enabled, 0);
        assert_eq!(info.euicc_slot1_disabled, 0);
        assert_eq!(info.euicc_slot2_enabled, 0);
        assert_eq!(info.euicc_slot2_disabled, 0);
        assert!(info.eid.is_empty());

        drop(client);
        server.stop();
        assert!(!std::path::Path::new(&sock).exists());
    }
}
