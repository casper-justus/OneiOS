// SPDX-License-Identifier: GPL-3.0-or-later

//! iOS's Wi-Fi control in ikernel mode: the Apple80211 requests (`SIOCGA80211`/`SIOCSA80211` on en0, from wifid and
//! IO80211.framework) and the Darwin kernel-event sockets (`PF_SYSTEM`/`SYSPROTO_EVENT`, from wifid, configd and the
//! rest), both through xnuhost's control socket `<scratch>/wifi.sock`
//! (`runtime/xnuhost/src/ikernel_host/net_uplink.rs`, "live Wi-Fi control": the wire format is described there and
//! the numbers below must stay in step with it).
//!
//! Each iOS program is its own ikernel process, so the radio's state and its events live in xnuhost: a process
//! connects lazily, one command connection per process (re-made after a fork), and every kernel-event socket a
//! program opens IS a connection to the same server, subscribed: xnuhost writes ready-made `kern_event_msg` packets
//! to it and the program reads them with its own recv(), kevent() and dispatch sources, as from XNU's.
//!
//! The answers' layouts are the hosted kernel's (`kernel/patches/oneios-hosted/net/OneiOSWifi.cpp`), which joins and
//! scans with 24A446's wifid on the phone: the 2280-byte scan record with its TIMESTAMP and PHY mode, the 656/592-byte
//! association layouts, the 10016-byte channel information, the refused-set bitmap. Without the control socket
//! (an older xnuhost) the requests are answered read-only from `<scratch>/uplink.state` as before (the fallback state
//! `bsd_if` passes in). The optional `awdl.sock` forwards virtual-interface control to the session's AWDL engine.

use core::ffi::c_int;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::trap::{copy_in, copy_out, Sys};
use crate::{commpage, darwin as d};

// ---- the control socket's protocol (net_uplink.rs) ----
pub const CTL_SOCK_NAME: &str = "wifi.sock";
pub const CTL_OP_SUBSCRIBE: u16 = 1;
pub const CTL_OP_FILTER: u16 = 2;
pub const CTL_OP_GET_STATE: u16 = 10;
pub const CTL_OP_SET_POWER: u16 = 11;
pub const CTL_OP_SCAN: u16 = 12;
pub const CTL_OP_GET_SCAN: u16 = 13;
pub const CTL_OP_JOIN: u16 = 14;
pub const CTL_OP_DISCONNECT: u16 = 15;
pub const CTL_OP_SCAN_CLEAR: u16 = 16;
const CTL_OP_AWDL_REQUEST: u16 = 17;
const CTL_OP_AWDL_SUBSCRIBE: u16 = 18;
const CTL_OP_CURRENT_BSS: u16 = 19;
const CTL_AWDL_SOCK_NAME: &str = "awdl.sock";
pub(crate) const AWDL_MAX_REQUEST: usize = 4096;
pub const CTL_REPLY: u16 = 0x8000;
pub const CTL_HDR_LEN: usize = 8;
pub const CTL_REPLY_HDR_LEN: usize = 12;
pub const CTL_STATE_LEN: usize = 104;
pub const CTL_JOIN_LEN: usize = 106;
pub const CTL_SCAN_ENTRY_FIXED: usize = 55;
pub const CTL_MAX_MSG: usize = 32 * 1024;

pub const LINK_OFF: u8 = 0;
pub const LINK_IDLE: u8 = 1;
pub const LINK_SCANNING: u8 = 2;
pub const LINK_AUTH: u8 = 3;
pub const LINK_ASSOC: u8 = 4;
pub const LINK_UP: u8 = 5;

pub const ASSOC_OK: u8 = 1;
pub const ASSOC_FAILED: u8 = 2;

pub const KEY_NONE: u8 = 0;
pub const KEY_PASSPHRASE: u8 = 1;
pub const KEY_PMK: u8 = 2;

// ---- Apple80211 (IO80211.framework's request numbers; `OneiOSWifi.cpp`, apple80211_ioctl.h) ----
pub const IOC_SSID: i32 = 1;
pub const IOC_AUTH_TYPE: i32 = 2;
pub const IOC_CIPHER_KEY: i32 = 3;
pub const IOC_CHANNEL: i32 = 4;
pub const IOC_POWERSAVE: i32 = 5;
pub const IOC_PROTMODE: i32 = 6;
pub const IOC_TXPOWER: i32 = 7;
pub const IOC_RATE: i32 = 8;
pub const IOC_BSSID: i32 = 9;
pub const IOC_SCAN_REQ: i32 = 10;
pub const IOC_SCAN_RESULT: i32 = 11;
pub const IOC_CARD_CAPABILITIES: i32 = 12;
pub const IOC_STATE: i32 = 13;
pub const IOC_PHY_MODE: i32 = 14;
pub const IOC_OP_MODE: i32 = 15;
pub const IOC_RSSI: i32 = 16;
pub const IOC_NOISE: i32 = 17;
pub const IOC_POWER: i32 = 19;
pub const IOC_ASSOCIATE: i32 = 20;
pub const IOC_ASSOCIATE_RESULT: i32 = 21;
pub const IOC_DISASSOCIATE: i32 = 22;
pub const IOC_STATUS_DEV_NAME: i32 = 23;
pub const IOC_SUPPORTED_CHANNELS: i32 = 27;
pub const IOC_LOCALE: i32 = 28;
pub const IOC_DEAUTH: i32 = 29;
pub const IOC_FRAG_THRESHOLD: i32 = 31;
pub const IOC_RATE_SET: i32 = 32;
pub const IOC_DRIVER_VERSION: i32 = 43;
pub const IOC_HARDWARE_VERSION: i32 = 44;
pub const IOC_COUNTRY_CODE: i32 = 51;
pub const IOC_WOW_PARAMETERS: i32 = 69;
pub const IOC_ROAM_THRESH: i32 = 80;
pub const IOC_SCAN_REQ_MULTIPLE: i32 = 86;
pub const IOC_SCANCACHE_CLEAR: i32 = 90;
pub const IOC_VIRTUAL_IF_CREATE: i32 = 94;
pub const IOC_VIRTUAL_IF_DELETE: i32 = 95;
pub const IOC_VIRTUAL_IF_ROLE: i32 = 96;
pub const IOC_VIRTUAL_IF_PARENT: i32 = 97;
pub const IOC_CURRENT_NETWORK: i32 = 103;
pub const IOC_RSSI_BOUNDS: i32 = 106;
pub const IOC_AWDL_SYNC_ENABLED: i32 = 117;
pub const IOC_CHANNELS_INFO: i32 = 207;
pub const IOC_AWDL_OPER_MODE: i32 = 217;
pub const IOC_HW_SUPPORTED_CHANNELS: i32 = 254;
const IOC_USERSPACE_P2P_OPTIONS: i32 = 389;
pub const IOC_VIRTUAL_IF_STATE: i32 = 503;

/// The 24A446 scan record (2280 bytes): the 1164-byte `apple80211_scan_result`, a longer element area, the tail with
/// TIMESTAMP (0x8d0, continuous-clock ns) and PHY_MODE (0x8e0).
pub const SCAN_RECORD27: usize = 2280;
pub const SCAN_RESULT_LEN: usize = 1164;
pub const SCAN_RECORD_TIMESTAMP: usize = 0x8d0;
pub const SCAN_RECORD_PHY_MODE: usize = 0x8e0;
pub const CHANNELS_INFO_LEN: usize = 10016;
pub const CHANNELS_LIST_LEN: usize = 4824;
pub const ASSOC_REQUEST_LEN: u32 = 592;
pub const ASSOC_REQUEST27_LEN: u32 = 656;
/// apple80211_cipher_type of an association's key: 6 the 32-byte PMK, 10 the passphrase.
pub const CIPHER_PMK: u32 = 6;
pub const CIPHER_PASSPHRASE: u32 = 10;
const NOISE_DBM: i32 = -95;

/// `struct apple80211req` (40 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Apple80211Req {
    pub req_if_name: [u8; 16],
    pub req_type: i32,
    pub req_val: i32,
    pub req_len: u32,
    pub _pad: u32,
    pub req_data: u64,
}

const _: () = {
    assert!(core::mem::size_of::<Apple80211Req>() == 40);
    assert!(core::mem::offset_of!(Apple80211Req, req_data) == 32);
};

/// Sets this driver cannot carry out (the hosted driver's kRefusedSets, 24A446's numbers): another kind of driver's
/// requests (WCL, AWDL, NAN, P2P, virtual interfaces, access point modes, offloads, ranging) and actions on the chip.
/// Refused, the daemon uses the plain requests; every other set is accepted with no effect.
const REFUSED_SETS: [u8; 76] = [
    0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1c, 0x00, 0xf8, 0x3f, 0x08, 0xf3, 0xff, 0xff, 0xff, 0xff,
    0xc8, 0x9f, 0x1f, 0x5f, 0xb8, 0xe3, 0x3f, 0x39, 0x9a, 0x27, 0xd2, 0xdf, 0x26, 0xc0, 0xf6, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xbf, 0xe5, 0xe8, 0x19, 0xc0, 0x0d, 0x30, 0x22, 0xc8, 0x0b, 0x70, 0x13, 0xff, 0xff, 0x5f, 0x02,
    0xf1, 0x1b, 0x7c, 0x00, 0xf8, 0xc0, 0x81, 0x00, 0x00, 0x04, 0x00, 0x00, 0x9e, 0x80, 0x22, 0xba, 0x01, 0x2c, 0x60,
];

pub fn refused_set(ty: i32) -> bool {
    // Without the AWDL control socket, virtual interfaces use the infrastructure driver's refusal.
    if ty == IOC_VIRTUAL_IF_CREATE || ty == IOC_VIRTUAL_IF_DELETE || ty == IOC_VIRTUAL_IF_STATE {
        return true;
    }
    ty >= 0 && (ty as usize) < REFUSED_SETS.len() * 8 && (REFUSED_SETS[ty as usize / 8] >> (ty % 8)) & 1 != 0
}

// Built-in 2.4 GHz (1..13) + 5 GHz (36..165) channel table (OneiOSWifi.cpp's list before the host's came).
pub const BUILTIN_WIFI_FREQS_MHZ: [u16; 38] = [
    2412, 2417, 2422, 2427, 2432, 2437, 2442, 2447, 2452, 2457, 2462, 2467, 2472, 5180, 5200, 5220, 5240, 5260, 5280,
    5300, 5320, 5500, 5520, 5540, 5560, 5580, 5600, 5620, 5640, 5660, 5680, 5700, 5720, 5745, 5765, 5785, 5805, 5825,
];

fn le_u16(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2).map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}
fn le_u32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
fn ne_u32_at(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |s| u32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
}
fn put_ne(buf: &mut [u8], at: usize, bytes: &[u8]) {
    buf[at..at + bytes.len()].copy_from_slice(bytes);
}
fn u32s(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_ne_bytes()).collect()
}

/// The radio's state as iOS sees it (xnuhost's `LiveWifi`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WifiState {
    pub powered: bool,
    pub link: u8,
    pub assoc_result: u8,
    pub keyed: bool,
    pub ssid: Vec<u8>,
    pub bssid: [u8; 6],
    pub freq_mhz: u32,
    pub rssi_dbm: i32,
    pub noise_dbm: i32,
    pub tx_rate_mbps: u32,
    pub ipv4: [u8; 4],
    pub prefix: u8,
    pub gateway: [u8; 4],
    pub scan_gen: u32,
    pub mac: [u8; 6],
    pub country: [u8; 2],
}

impl WifiState {
    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < CTL_STATE_LEN {
            return None;
        }
        let n = usize::from(b[4]).min(32);
        Some(WifiState {
            powered: b[0] != 0,
            link: b[1],
            assoc_result: b[2],
            keyed: b[3] != 0,
            ssid: b[5..5 + n].to_vec(),
            bssid: b[37..43].try_into().ok()?,
            freq_mhz: le_u32(b, 44),
            rssi_dbm: le_u32(b, 48) as i32,
            noise_dbm: le_u32(b, 52) as i32,
            tx_rate_mbps: le_u32(b, 56),
            ipv4: b[60..64].try_into().ok()?,
            prefix: b[64],
            gateway: b[68..72].try_into().ok()?,
            scan_gen: le_u32(b, 88),
            mac: b[92..98].try_into().ok()?,
            country: [b[98], b[99]],
        })
    }

    pub fn up(&self) -> bool {
        self.powered && self.link == LINK_UP
    }

    fn noise(&self) -> i32 {
        if self.noise_dbm < 0 {
            self.noise_dbm
        } else {
            NOISE_DBM
        }
    }

    fn rssi(&self, scanned: Option<i16>) -> i32 {
        std::iter::once(self.rssi_dbm)
            .chain(scanned.map(i32::from))
            .find(|value| (-126..0).contains(value))
            .unwrap_or(-50)
    }

    /// APPLE80211_IOC_STATE: 0 init/off, 1 scanning, 2 authenticating, 3 associating, 4 running.
    pub fn apple_state(&self) -> u32 {
        if !self.powered {
            return 0;
        }
        match self.link {
            LINK_SCANNING => 1,
            LINK_AUTH => 2,
            LINK_ASSOC => 3,
            LINK_UP => 4,
            _ => 0,
        }
    }
}

/// One visible network (a GET_SCAN entry).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanEntry {
    pub bssid: [u8; 6],
    pub ssid: Vec<u8>,
    pub rssi_dbm: i16,
    pub noise_dbm: i16,
    pub freq_mhz: u16,
    pub beacon_interval: u16,
    pub capability: u16,
    pub age_ms: u32,
    pub ies: Vec<u8>,
}

/// A GET_SCAN page: (generation, total, entries).
pub fn decode_scan_page(b: &[u8]) -> Option<(u32, u32, Vec<ScanEntry>)> {
    if b.len() < 16 {
        return None;
    }
    let (generation, total, count) = (le_u32(b, 0), le_u32(b, 4), le_u32(b, 12));
    let mut out = Vec::with_capacity(count as usize);
    let mut at = 16;
    for _ in 0..count {
        let e = b.get(at..at + CTL_SCAN_ENTRY_FIXED)?;
        let n = usize::from(e[6]).min(32);
        let ie_len = usize::from(le_u16(e, 53));
        let ies = b.get(at + CTL_SCAN_ENTRY_FIXED..at + CTL_SCAN_ENTRY_FIXED + ie_len)?.to_vec();
        out.push(ScanEntry {
            bssid: e[..6].try_into().ok()?,
            ssid: e[7..7 + n].to_vec(),
            rssi_dbm: le_u16(e, 39) as i16,
            noise_dbm: le_u16(e, 41) as i16,
            freq_mhz: le_u16(e, 43),
            beacon_interval: le_u16(e, 45),
            capability: le_u16(e, 47),
            age_ms: le_u32(e, 49),
            ies,
        });
        at += CTL_SCAN_ENTRY_FIXED + ie_len;
    }
    Some((generation, total, out))
}

/// An iOS association request's network, for the control's JOIN. The key is zeroed on drop.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Join {
    pub ssid: Vec<u8>,
    pub bssid: [u8; 6],
    pub key_kind: u8,
    pub key: Vec<u8>,
    pub modern: bool,
}

impl Drop for Join {
    fn drop(&mut self) {
        for b in &mut self.key {
            // SAFETY: a valid byte of our own buffer.
            unsafe { core::ptr::write_volatile(b, 0) };
        }
    }
}

impl Join {
    pub fn encode(&self) -> [u8; CTL_JOIN_LEN] {
        let mut b = [0u8; CTL_JOIN_LEN];
        let n = self.ssid.len().min(32);
        b[0] = n as u8;
        b[1..1 + n].copy_from_slice(&self.ssid[..n]);
        b[33..39].copy_from_slice(&self.bssid);
        b[39] = self.key_kind;
        let k = self.key.len().min(64);
        b[40] = k as u8;
        b[41..41 + k].copy_from_slice(&self.key[..k]);
        b[105] = u8::from(self.modern);
        b
    }
}

/// Parses APPLE80211_IOC_ASSOCIATE's request: the 656-byte layout of 24A446+ (32-bit authentication fields, the
/// network at 0x10) or the older 592-byte one (the network at 0x0c); version 1. The network: ssid_length (u32),
/// ssid[32], bssid[6], 2 unused, key_version, key_length (0x30), key_cipher (0x34), key_flags, key_index, key[64]
/// (0x3c). A key is a 32-byte PMK (cipher 6), a passphrase of 8 to 63 bytes, or none (open): the hosted `join()`.
pub fn parse_associate(data: &[u8], req_len: u32) -> Result<Join, c_int> {
    let modern = match req_len {
        ASSOC_REQUEST27_LEN => true,
        ASSOC_REQUEST_LEN => false,
        _ => return Err(d::EINVAL_),
    };
    if data.len() < req_len as usize || ne_u32_at(data, 0) != 1 {
        return Err(d::EINVAL_);
    }
    let net = if modern { 0x10 } else { 0x0c };
    let ssid_len = ne_u32_at(data, net) as usize;
    let key_len = ne_u32_at(data, net + 0x30) as usize;
    let cipher = ne_u32_at(data, net + 0x34);
    if ssid_len == 0 || ssid_len > 32 || key_len > 64 {
        return Err(d::EINVAL_);
    }
    let key_kind = if key_len == 32 && cipher == CIPHER_PMK {
        KEY_PMK
    } else if (8..=63).contains(&key_len) {
        KEY_PASSPHRASE // cipher 10; another cipher with such a key is taken as one too (the hosted driver's rule)
    } else if key_len == 0 {
        KEY_NONE
    } else {
        return Err(d::EINVAL_);
    };
    Ok(Join {
        ssid: data[net + 4..net + 4 + ssid_len].to_vec(),
        bssid: data[net + 36..net + 42].try_into().map_err(|_| d::EINVAL_)?,
        key_kind,
        key: data[net + 0x3c..net + 0x3c + key_len].to_vec(),
        modern,
    })
}

// ---- the records ----

/// `struct apple80211_channel { u32 version, channel, flags; }`: 2.4 GHz (0x8), 5 GHz (0x10), 6 GHz (0x10|0x2000),
/// 20 MHz (0x2).
pub fn channel_of(mhz: u32) -> [u32; 3] {
    let freq = if mhz == 0 { 5180 } else { mhz };
    if freq >= 5925 {
        [1, (freq - 5950) / 5, 0x2 | 0x10 | 0x2000]
    } else if freq >= 4900 {
        [1, (freq - 5000) / 5, 0x2 | 0x10]
    } else {
        let ch = if freq == 2484 { 14 } else { freq.saturating_sub(2407) / 5 };
        [1, ch, 0x2 | 0x8]
    }
}

/// The rates of the Supported Rates (1) and Extended Supported Rates (50) elements, in 500 kb/s units.
pub fn rates_of(ies: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 <= ies.len() {
        let (id, len) = (ies[i], usize::from(ies[i + 1]));
        if i + 2 + len > ies.len() {
            break;
        }
        if id == 1 || id == 50 {
            out.extend(ies[i + 2..i + 2 + len].iter().map(|r| u32::from(r & 0x7f)));
        }
        i += 2 + len;
    }
    out.truncate(15);
    out
}

/// PHY modes of a network from its band, rates and elements: 11a 0x2, 11b 0x4, 11g 0x8, 11n 0x10 (HT, 45), 11ac
/// 0x80 (VHT, 191), 11ax 0x100 (HE, extension 35).
pub fn phy_mode_of(freq_mhz: u32, ies: &[u8]) -> u32 {
    let mut mode = 0;
    if freq_mhz >= 4900 {
        mode |= 0x2;
    } else {
        mode |= 0x4;
        if rates_of(ies).iter().any(|&r| r == 12 || r == 18 || r == 24 || r >= 36) {
            mode |= 0x8;
        }
    }
    let mut i = 0;
    while i + 2 <= ies.len() {
        let (id, len) = (ies[i], usize::from(ies[i + 1]));
        if i + 2 + len > ies.len() {
            break;
        }
        match id {
            45 => mode |= 0x10,
            191 => mode |= 0x80,
            255 if len >= 1 && ies[i + 2] == 35 => mode |= 0x100,
            _ => {}
        }
        i += 2 + len;
    }
    mode
}

/// The host includes time in its cache up to GET_SCAN. Anchor each page on receipt so slow readers
/// advance AGE without moving TIMESTAMP or charging the host's cache time twice.
fn scan_record(e: &ScanEntry, received_ns: u64, now_ns: u64) -> Vec<u8> {
    let mut r = vec![0u8; SCAN_RECORD27];
    let ch = channel_of(u32::from(e.freq_mhz));
    put_ne(&mut r, 0, &1u32.to_ne_bytes());
    put_ne(&mut r, 4, &u32s(&ch));
    let noise: i16 = if e.noise_dbm < 0 { e.noise_dbm } else { NOISE_DBM as i16 };
    put_ne(&mut r, 16, &1u16.to_ne_bytes());
    put_ne(&mut r, 18, &noise.to_ne_bytes());
    put_ne(&mut r, 20, &(e.rssi_dbm - noise).to_ne_bytes());
    put_ne(&mut r, 22, &e.rssi_dbm.to_ne_bytes());
    put_ne(&mut r, 24, &e.beacon_interval.to_ne_bytes());
    put_ne(&mut r, 26, &e.capability.to_ne_bytes());
    put_ne(&mut r, 28, &e.bssid);
    let rates = rates_of(&e.ies);
    r[34] = rates.len() as u8;
    for (i, rate) in rates.iter().enumerate() {
        put_ne(&mut r, 36 + i * 4, &(rate / 2).to_ne_bytes()); // Mb/s
    }
    let n = e.ssid.len().min(32);
    r[0x60] = n as u8;
    r[0x61..0x61 + n].copy_from_slice(&e.ssid[..n]);
    // Older hosts send MAX for a missing nl80211 age. The page is our first known observation.
    let age_ms = if e.age_ms == u32::MAX { 0 } else { u64::from(e.age_ms) };
    let seen = received_ns.saturating_sub(age_ms * 1_000_000);
    let age = (age_ms + now_ns.saturating_sub(received_ns) / 1_000_000).min(u64::from(u32::MAX)) as u32;
    put_ne(&mut r, 0x84, &age.to_ne_bytes());
    let ies = &e.ies[..e.ies.len().min(1024)];
    put_ne(&mut r, 138, &(ies.len() as u16).to_ne_bytes());
    r[140..140 + ies.len()].copy_from_slice(ies);
    put_ne(&mut r, SCAN_RECORD_TIMESTAMP, &seen.to_ne_bytes());
    put_ne(&mut r, SCAN_RECORD_PHY_MODE, &phy_mode_of(u32::from(e.freq_mhz), &e.ies).to_ne_bytes());
    r
}

/// APPLE80211_IOC_CURRENT_NETWORK: the joined network's record (its scan entry's elements when the last scan has
/// it), seen now.
pub fn current_network_record(st: &WifiState, seen: Option<&ScanEntry>, now_ns: u64) -> Vec<u8> {
    // A station sample may arrive after ASSOC_DONE. Only borrow measurements
    // from this exact AP, never a same-name neighbor or the previous association.
    let seen = seen.filter(|e| st.bssid != [0; 6] && e.bssid == st.bssid && e.ssid == st.ssid);
    let mut e = seen.cloned().unwrap_or_else(|| ScanEntry {
        bssid: st.bssid,
        ssid: st.ssid.clone(),
        beacon_interval: 100,
        capability: if st.keyed { 0x0411 } else { 0x0401 }, // ESS, short slot, privacy when keyed
        // Supported rates 6..54 Mb/s, so the record shows an OFDM network.
        ies: vec![1, 8, 0x8c, 0x12, 0x98, 0x24, 0xb0, 0x48, 0x60, 0x6c],
        ..ScanEntry::default()
    });
    if st.freq_mhz != 0 {
        e.freq_mhz = st.freq_mhz.min(u32::from(u16::MAX)) as u16;
    }
    e.rssi_dbm = st.rssi(seen.map(|entry| entry.rssi_dbm)) as i16;
    if st.noise_dbm < 0 {
        e.noise_dbm = st.noise_dbm as i16;
    }
    e.age_ms = 0;
    scan_record(&e, now_ns, now_ns)
}

/// APPLE80211_IOC_CHANNELS_INFO (10016 bytes): count at 0x0c, per channel the number at 0x32e+i, DFS 0x64e+i, 40 MHz
/// 0x96e+i, 80 MHz 0xafe+i, 6 GHz 0x1aa0+i.
pub fn channels_info() -> Vec<u8> {
    let mut raw = vec![0u8; CHANNELS_INFO_LEN];
    put_ne(&mut raw, 0, &1u32.to_ne_bytes());
    let n = BUILTIN_WIFI_FREQS_MHZ.len();
    for (i, &f) in BUILTIN_WIFI_FREQS_MHZ.iter().enumerate() {
        let six = f >= 5925;
        let five = f >= 4900 && !six;
        raw[0x32e + i] = channel_of(u32::from(f))[1] as u8;
        if five || six {
            raw[0x96e + i] = 1;
            raw[0xafe + i] = 1;
        }
        if six {
            raw[0x1aa0 + i] = 1;
        }
    }
    put_ne(&mut raw, 0x0c, &(n as u16).to_ne_bytes());
    raw
}

/// `struct channels_list { u32 version, count; channel list[401]; u32 unused; }` (4824 bytes), active channels.
pub fn supported_channels() -> Vec<u8> {
    let mut out = vec![0u8; CHANNELS_LIST_LEN];
    put_ne(&mut out, 0, &1u32.to_ne_bytes());
    put_ne(&mut out, 4, &(BUILTIN_WIFI_FREQS_MHZ.len() as u32).to_ne_bytes());
    for (i, &f) in BUILTIN_WIFI_FREQS_MHZ.iter().enumerate() {
        let mut ch = channel_of(u32::from(f));
        ch[2] |= 0x80; // APPLE80211_C_FLAG_ACTIVE
        put_ne(&mut out, 8 + i * 12, &u32s(&ch));
    }
    out
}

/// AES, AES-CCM, power management, short slot/preamble, WPA2, WME, short GI (bit n in byte n / 8).
pub fn card_caps() -> [u8; 12] {
    let mut caps = [0u8; 12];
    for bit in [2usize, 3, 6, 9, 10, 14, 17, 19] {
        caps[bit / 8] |= 1u8 << (bit % 8);
    }
    caps
}

/// What a get answers, as the hosted driver's helpers do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// answer_value: in req_val with no buffer, else `{version 1, value}`.
    Value(u32),
    /// copy_out: at most req_len bytes.
    Out(Vec<u8>),
    /// answer_bytes: at most req_len bytes, req_len set to the full length.
    Bytes(Vec<u8>),
    /// A Darwin errno.
    Err(c_int),
}

/// The answer to a get of `ty` from `st` (no I/O: SCAN_RESULT and CURRENT_NETWORK come with their record).
pub fn answer_get(ty: i32, st: &WifiState) -> Answer {
    let up = st.up();
    let assoc = st.powered && st.link >= LINK_ASSOC;
    match ty {
        IOC_POWER => Answer::Out(u32s(&[1, 1, u32::from(st.powered), 0, 0, 0])),
        IOC_STATE => Answer::Value(st.apple_state()),
        IOC_OP_MODE => Answer::Value(1), // station
        IOC_AUTH_TYPE => {
            // {version, lower: open system, upper: WPA2 personal or none, extension}
            Answer::Out(u32s(&[1, 1, if st.keyed && st.powered && st.link >= LINK_AUTH { 0x10 } else { 0 }, 0]))
        }
        IOC_CIPHER_KEY => {
            let mut key = vec![0u8; 96];
            put_ne(&mut key, 0, &1u32.to_ne_bytes());
            if up && st.keyed {
                put_ne(&mut key, 8, &4u32.to_ne_bytes()); // CCMP
            }
            Answer::Out(key)
        }
        IOC_POWERSAVE => Answer::Value(0),
        IOC_PROTMODE => Answer::Value(0),
        IOC_TXPOWER => Answer::Value(15),
        IOC_FRAG_THRESHOLD => Answer::Value(2346),
        IOC_CARD_CAPABILITIES => Answer::Bytes(card_caps().to_vec()),
        IOC_PHY_MODE => {
            let active = if up {
                if st.freq_mhz >= 4900 {
                    0x2
                } else {
                    0x8
                }
            } else {
                0
            };
            Answer::Out(u32s(&[1, 0x7f, active]))
        }
        IOC_SSID if !assoc => Answer::Err(d::ENOENT_),
        IOC_SSID => Answer::Bytes(st.ssid.clone()),
        IOC_BSSID if !assoc => Answer::Err(d::ENOENT_),
        IOC_BSSID => Answer::Bytes(st.bssid.to_vec()),
        IOC_CHANNEL if !(st.powered && st.link >= LINK_AUTH) || st.freq_mhz == 0 => Answer::Err(d::ENOENT_),
        IOC_CHANNEL => {
            let ch = channel_of(st.freq_mhz);
            Answer::Out(u32s(&[1, ch[0], ch[1], ch[2]]))
        }
        IOC_RSSI if !up => Answer::Err(d::ENOENT_),
        IOC_RSSI | IOC_NOISE => {
            // {version, radios, unit (0: dBm), per chain[4], aggregate, extension per chain[4], its aggregate}
            let v = (if ty == IOC_RSSI { st.rssi(None) } else { st.noise() }) as u32;
            Answer::Out(u32s(&[1, 1, 0, v, v, v, v, v, v, v, v, v, v]))
        }
        IOC_RSSI_BOUNDS => Answer::Out(u32s(&[1, (-90i32) as u32, (-40i32) as u32, (-80i32) as u32])),
        IOC_RATE => Answer::Value(if up {
            if st.tx_rate_mbps != 0 {
                st.tx_rate_mbps
            } else {
                54
            }
        } else {
            0
        }),
        IOC_RATE_SET => {
            // {version, u16 count, 2 pad, {version, rate Mb/s, flags}[15]}: the OFDM set (a guess at the layout's
            // tail from apple80211_var.h; wifid reads the count first)
            let rates = [6u32, 9, 12, 18, 24, 36, 48, 54];
            let mut b = vec![0u8; 8 + 15 * 12];
            put_ne(&mut b, 0, &1u32.to_ne_bytes());
            put_ne(&mut b, 4, &(rates.len() as u16).to_ne_bytes());
            for (i, r) in rates.iter().enumerate() {
                put_ne(&mut b, 8 + i * 12, &u32s(&[1, *r, 0]));
            }
            Answer::Out(b)
        }
        IOC_ROAM_THRESH => Answer::Out(u32s(&[1, (-75i32) as u32, 0])),
        IOC_LOCALE => Answer::Value(0),
        IOC_STATUS_DEV_NAME => Answer::Bytes(b"en0\0".to_vec()),
        IOC_DRIVER_VERSION | IOC_HARDWARE_VERSION => {
            let mut ver = vec![0u8; 256];
            let s: &[u8] = if ty == IOC_DRIVER_VERSION {
                b"oneios-ikernel-wifi 2"
            } else {
                b"WCN785x (the phone's, through its vendor stack)"
            };
            ver[..s.len()].copy_from_slice(s);
            Answer::Out(ver)
        }
        IOC_COUNTRY_CODE => {
            let cc = if st.country[0].is_ascii_uppercase() { st.country } else { *b"US" };
            Answer::Bytes(vec![cc[0], cc[1], 0])
        }
        IOC_ASSOCIATE_RESULT => Answer::Value(u32::from(st.assoc_result)),
        IOC_SUPPORTED_CHANNELS | IOC_HW_SUPPORTED_CHANNELS => Answer::Out(supported_channels()),
        IOC_CHANNELS_INFO => Answer::Out(channels_info()),
        // No wake-on-wireless in a session beside One UI; no virtual/AWDL interface on infrastructure en0
        // (AirPlay discovers and streams over infrastructure Wi-Fi Bonjour/mDNS without advertising a dead awdl0).
        IOC_WOW_PARAMETERS
        | IOC_VIRTUAL_IF_ROLE
        | IOC_VIRTUAL_IF_PARENT
        | IOC_AWDL_SYNC_ENABLED
        | IOC_AWDL_OPER_MODE => Answer::Err(d::EOPNOTSUPP_),
        _ => Answer::Err(d::EOPNOTSUPP_),
    }
}

/// Whether `ty` is a get this module answers (the rest are logged once as unhandled).
fn known_get(ty: i32) -> bool {
    matches!(
        ty,
        IOC_POWER
            | IOC_STATE
            | IOC_OP_MODE
            | IOC_AUTH_TYPE
            | IOC_CIPHER_KEY
            | IOC_POWERSAVE
            | IOC_PROTMODE
            | IOC_TXPOWER
            | IOC_FRAG_THRESHOLD
            | IOC_CARD_CAPABILITIES
            | IOC_PHY_MODE
            | IOC_SSID
            | IOC_BSSID
            | IOC_CHANNEL
            | IOC_RSSI
            | IOC_NOISE
            | IOC_RSSI_BOUNDS
            | IOC_RATE
            | IOC_RATE_SET
            | IOC_ROAM_THRESH
            | IOC_LOCALE
            | IOC_STATUS_DEV_NAME
            | IOC_DRIVER_VERSION
            | IOC_HARDWARE_VERSION
            | IOC_COUNTRY_CODE
            | IOC_ASSOCIATE_RESULT
            | IOC_SUPPORTED_CHANNELS
            | IOC_HW_SUPPORTED_CHANNELS
            | IOC_CHANNELS_INFO
            | IOC_WOW_PARAMETERS
            | IOC_VIRTUAL_IF_ROLE
            | IOC_VIRTUAL_IF_PARENT
            | IOC_AWDL_SYNC_ENABLED
            | IOC_AWDL_OPER_MODE
            | IOC_SCAN_RESULT
            | IOC_CURRENT_NETWORK
    )
}

static LOGGED: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];

/// One line per request type and direction the first time this process sees one it does not carry out: a new
/// wifid's request shows on the first boot.
fn log_unhandled(ty: i32, set: bool, what: &core::ffi::CStr) {
    let bit = (ty as u32 as usize).min(511) * 2 + usize::from(set);
    let (word, mask) = (bit / 64, 1u64 << (bit % 64));
    if word < LOGGED.len() && LOGGED[word].fetch_or(mask, Ordering::Relaxed) & mask == 0 {
        logf!("ikernel: wifi: unhandled APPLE80211 req=%d set=%d (%s)", ty, c_int::from(set), what.as_ptr());
    }
}

// ---- the client ----

struct Conn {
    fd: c_int,
    pid: libc::pid_t,
    seq: u32,
}

static CONN: Mutex<Option<Conn>> = Mutex::new(None);
/// The socket's path: `<scratch>/wifi.sock` (the scratch folder is the shm folder's parent); tests set their own.
static SOCK_PATH: Mutex<Option<String>> = Mutex::new(None);
/// GET_STATE's last answer: wifid asks a burst of gets per change, one round trip serves them for this long.
static STATE: Mutex<Option<(Instant, WifiState)>> = Mutex::new(None);
const STATE_FRESH: Duration = Duration::from_millis(250);
static NO_SOCKET_SAID: AtomicU64 = AtomicU64::new(0);
static CTL_CONNECTED_SAID: AtomicBool = AtomicBool::new(false);
static EV_CONNECTED_SAID: AtomicBool = AtomicBool::new(false);
static FIRST_POWER_SAID: AtomicBool = AtomicBool::new(false);
static FIRST_SCAN_SAID: AtomicBool = AtomicBool::new(false);
static FIRST_JOIN_SAID: AtomicBool = AtomicBool::new(false);
/// After a failed connect the next try waits this long (an xnuhost without the control: en0's flags are asked often).
static RETRY_AT: Mutex<Option<Instant>> = Mutex::new(None);
const RETRY_AFTER: Duration = Duration::from_secs(2);
/// The radio's power as this process last set it: the fallback state's, without the control (iOS boots with
/// Wi-Fi on).
static LOCAL_POWER: AtomicBool = AtomicBool::new(true);

pub fn local_power() -> bool {
    LOCAL_POWER.load(Ordering::Relaxed)
}

fn sock_path() -> Option<String> {
    if let Some(p) = SOCK_PATH.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(p);
    }
    socket_beside_shm(crate::path::shm_dir(), CTL_SOCK_NAME)
}

fn socket_beside_shm(shm: &std::ffi::CStr, name: &str) -> Option<String> {
    let shm = shm.to_bytes();
    if shm.is_empty() {
        return None;
    }
    let shm = core::str::from_utf8(shm).ok()?;
    let parent = std::path::Path::new(shm).parent()?;
    Some(parent.join(name).to_string_lossy().into_owned())
}

pub fn awdl_transport_available() -> bool {
    use std::os::unix::fs::FileTypeExt;
    socket_beside_shm(crate::path::shm_dir(), CTL_AWDL_SOCK_NAME)
        .and_then(|path| std::fs::metadata(path).ok())
        .is_some_and(|meta| meta.file_type().is_socket())
}

#[cfg(test)]
pub fn set_sock_path_for_test(p: Option<String>) {
    *RETRY_AT.lock().unwrap() = None;
    *SOCK_PATH.lock().unwrap() = p;
    *STATE.lock().unwrap() = None;
    if let Some(c) = CONN.lock().unwrap().take() {
        // SAFETY: our own descriptor.
        unsafe { libc::close(c.fd) };
    }
}

/// A SOCK_SEQPACKET connection to the control socket (errno on failure). `high`: moved above the guest's
/// descriptors (a command connection, never seen by the program); a kernel-event socket stays where the program's
/// socket() would have put it.
fn connect_ctl(high: bool) -> Result<c_int, c_int> {
    let path = sock_path().ok_or(libc::ENOENT)?;
    connect_control(&path, high, 3)
}

fn connect_control(path: &str, high: bool, timeout_secs: libc::time_t) -> Result<c_int, c_int> {
    // SAFETY: plain socket calls on a descriptor we own until it is returned.
    unsafe {
        let mut fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(crate::sys::errno());
        }
        let mut addr: libc::sockaddr_un = core::mem::zeroed();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        if path.len() >= addr.sun_path.len() {
            libc::close(fd);
            return Err(libc::ENAMETOOLONG);
        }
        for (dst, src) in addr.sun_path.iter_mut().zip(path.as_bytes()) {
            *dst = *src as libc::c_char;
        }
        if libc::connect(fd, (&raw const addr).cast(), core::mem::size_of::<libc::sockaddr_un>() as u32) != 0 {
            let e = crate::sys::errno();
            libc::close(fd);
            return Err(e);
        }
        if high {
            let moved = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 900);
            if moved >= 0 {
                libc::close(fd);
                fd = moved;
            }
            let tv = libc::timeval { tv_sec: timeout_secs, tv_usec: 0 };
            for opt in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    opt,
                    (&raw const tv).cast(),
                    core::mem::size_of::<libc::timeval>() as u32,
                );
            }
        }
        Ok(fd)
    }
}

fn send_packet(fd: c_int, op: u16, seq: u32, payload: &[u8]) -> bool {
    let mut m = Vec::with_capacity(CTL_HDR_LEN + payload.len());
    m.extend_from_slice(&op.to_le_bytes());
    m.extend_from_slice(&0u16.to_le_bytes());
    m.extend_from_slice(&seq.to_le_bytes());
    m.extend_from_slice(payload);
    // SAFETY: sends our buffer on our socket.
    let n = unsafe { libc::send(fd, m.as_ptr().cast(), m.len(), libc::MSG_NOSIGNAL) };
    for b in &mut m {
        // SAFETY: a valid byte of our own buffer (a JOIN carries the key).
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    n == (CTL_HDR_LEN + payload.len()) as isize
}

fn call_on(conn: &mut Conn, op: u16, payload: &[u8]) -> Result<(i32, Vec<u8>), c_int> {
    conn.seq = conn.seq.wrapping_add(1);
    if !send_packet(conn.fd, op, conn.seq, payload) {
        return Err(libc::EPIPE);
    }
    let mut buf = vec![0u8; CTL_MAX_MSG];
    loop {
        // SAFETY: receives one packet into our buffer (SO_RCVTIMEO bounds the wait).
        let n = unsafe { libc::recv(conn.fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n <= 0 {
            return Err(if n == 0 { libc::EPIPE } else { crate::sys::errno() });
        }
        let r = &buf[..n as usize];
        if r.len() < CTL_REPLY_HDR_LEN || le_u16(r, 0) != op | CTL_REPLY || le_u32(r, 4) != conn.seq {
            continue; // a late reply of an earlier, timed-out request
        }
        return Ok((le_u32(r, 8) as i32, r[CTL_REPLY_HDR_LEN..].to_vec()));
    }
}

/// One request to xnuhost: (rc, payload); Err(errno) when the control is unreachable. Reconnects once (after a
/// fork the child makes its own connection: a shared one would mix the two processes' replies).
fn call(op: u16, payload: &[u8]) -> Result<(i32, Vec<u8>), c_int> {
    let mut guard = CONN.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: getpid has no precondition.
    let pid = unsafe { libc::getpid() };
    if guard.as_ref().is_some_and(|c| c.pid != pid) {
        if let Some(c) = guard.take() {
            // SAFETY: the inherited copy of the parent's descriptor.
            unsafe { libc::close(c.fd) };
        }
    }
    for attempt in 0..2 {
        if guard.is_none() {
            let mut retry = RETRY_AT.lock().unwrap_or_else(|e| e.into_inner());
            if retry.is_some_and(|at| Instant::now() < at) {
                return Err(libc::ENOENT);
            }
            match connect_ctl(true) {
                Ok(fd) => {
                    *retry = None;
                    *guard = Some(Conn { fd, pid, seq: 0 });
                    if !CTL_CONNECTED_SAID.swap(true, Ordering::Relaxed) {
                        if let Some(p) = sock_path() {
                            if let Ok(c) = std::ffi::CString::new(p) {
                                logf!("ikernel: wifi: connected to control socket %s", c.as_ptr());
                            }
                        }
                    }
                }
                Err(e) => {
                    *retry = Some(Instant::now() + RETRY_AFTER);
                    if NO_SOCKET_SAID.fetch_add(1, Ordering::Relaxed) == 0 {
                        logf!("ikernel: wifi: no control socket (errno %d): Apple80211 answers from uplink.state", e);
                    }
                    return Err(e);
                }
            }
        }
        let conn = guard.as_mut().expect("connected above");
        match call_on(conn, op, payload) {
            Ok(r) => return Ok(r),
            Err(e) => {
                if let Some(c) = guard.take() {
                    // SAFETY: our own descriptor.
                    unsafe { libc::close(c.fd) };
                }
                // A lost reply does not imply the worker missed the command. Replaying
                // a JOIN or DISCONNECT can tear down a newly established association.
                if attempt == 1 || matches!(op, CTL_OP_JOIN | CTL_OP_DISCONNECT | CTL_OP_SET_POWER) {
                    return Err(e);
                }
            }
        }
    }
    Err(libc::EIO)
}

fn linux_rc_to_darwin(rc: i32) -> c_int {
    if rc < 0 {
        d::err(-rc)
    } else {
        0
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum AwdlInterface {
    Parent = 0,
    Peer = 1,
}

fn awdl_interface(rq: &Apple80211Req, set: bool) -> Option<AwdlInterface> {
    let name = rq.req_if_name.split(|&b| b == 0).next().unwrap_or_default();
    match name {
        b"awdl0" => Some(AwdlInterface::Peer),
        b"en0" | b""
            if set
                && matches!(
                    rq.req_type,
                    IOC_VIRTUAL_IF_CREATE | IOC_VIRTUAL_IF_DELETE | IOC_VIRTUAL_IF_STATE | IOC_USERSPACE_P2P_OPTIONS
                ) =>
        {
            Some(AwdlInterface::Parent)
        }
        _ => None,
    }
}

fn awdl_request(interface: AwdlInterface, set: bool, rq: &Apple80211Req, data: &[u8]) -> Result<(i32, Vec<u8>), c_int> {
    let path = socket_beside_shm(crate::path::shm_dir(), CTL_AWDL_SOCK_NAME).ok_or(d::EOPNOTSUPP_)?;
    let request = awdl_request_payload(interface, set, rq, data)?;
    let fd = connect_control(&path, true, 5).map_err(|e| {
        if matches!(e, libc::ENOENT | libc::ECONNREFUSED) {
            d::EOPNOTSUPP_
        } else {
            d::err(e)
        }
    })?;
    // Apply a mutating request at most once, including when a reply is lost.
    // SAFETY: getpid has no precondition, and we own this new descriptor.
    let mut conn = Conn { fd, pid: unsafe { libc::getpid() }, seq: 0 };
    let reply = call_on(&mut conn, CTL_OP_AWDL_REQUEST, &request);
    unsafe { libc::close(fd) };
    awdl_reply(reply.map_err(d::err)?, rq.req_len)
}

pub fn open_awdl_event_stream() -> Result<std::os::fd::OwnedFd, c_int> {
    use std::os::fd::FromRawFd;

    let path = socket_beside_shm(crate::path::shm_dir(), CTL_AWDL_SOCK_NAME).ok_or(libc::ENOENT)?;
    let fd = connect_control(&path, true, 3)?;
    // SAFETY: fd is newly opened above; OwnedFd closes it on every subsequent error.
    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let (status, payload) =
        call_on(&mut Conn { fd, pid: unsafe { libc::getpid() }, seq: 0 }, CTL_OP_AWDL_SUBSCRIBE, &[])?;
    if status < 0 {
        return Err(status.checked_neg().unwrap_or(libc::EIO));
    }
    if status != 0 || !payload.is_empty() {
        return Err(libc::EPROTO);
    }
    // Bound only the handshake. The event reader blocks until a packet, close, or shutdown.
    let timeout = libc::timeval { tv_sec: 0, tv_usec: 0 };
    // SAFETY: resets the receive timeout on this connection using a stack timeval.
    let result = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const timeout).cast(),
            core::mem::size_of_val(&timeout) as _,
        )
    };
    if result != 0 {
        Err(crate::sys::errno())
    } else {
        Ok(owned)
    }
}

fn awdl_request_payload(
    interface: AwdlInterface,
    set: bool,
    rq: &Apple80211Req,
    data: &[u8],
) -> Result<Vec<u8>, c_int> {
    let len = rq.req_len as usize;
    if len > AWDL_MAX_REQUEST || data.len() != if set { len } else { 0 } {
        return Err(d::EINVAL_);
    }
    let mut request = Vec::with_capacity(12 + data.len());
    request.extend_from_slice(&[interface as u8, u8::from(set)]);
    request.extend_from_slice(&(len as u16).to_le_bytes());
    request.extend_from_slice(&rq.req_type.to_le_bytes());
    request.extend_from_slice(&rq.req_val.to_le_bytes());
    request.extend_from_slice(data);
    Ok(request)
}

fn awdl_reply((rc, reply): (i32, Vec<u8>), capacity: u32) -> Result<(i32, Vec<u8>), c_int> {
    if rc == -libc::EOPNOTSUPP {
        return Err(d::EOPNOTSUPP_);
    }
    if rc != 0 {
        return Err(if rc < 0 && rc != i32::MIN { linux_rc_to_darwin(rc) } else { d::EIO_ });
    }
    if !(4..=4 + capacity as usize).contains(&reply.len()) {
        return Err(d::EIO_);
    }
    let val = le_u32(&reply, 0) as i32;
    Ok((val, reply[4..].to_vec()))
}

fn live_card_caps() -> [u8; 12] {
    let mut caps = card_caps();
    let req = Apple80211Req { req_type: IOC_CARD_CAPABILITIES, req_len: caps.len() as u32, ..Default::default() };
    if let Ok((_, bytes)) = awdl_request(AwdlInterface::Parent, false, &req, &[]) {
        if let Some(byte) = bytes.get(4) {
            caps[4] |= byte & 1;
        }
    }
    caps
}

/// The radio's state: GET_STATE (cached for a burst of gets), or `fallback` (uplink.state) without the control.
pub fn state(fallback: impl FnOnce() -> WifiState) -> WifiState {
    {
        let cached = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, st)) = cached.as_ref() {
            if at.elapsed() < STATE_FRESH {
                return st.clone();
            }
        }
    }
    match call(CTL_OP_GET_STATE, &[]) {
        Ok((0, b)) => match WifiState::decode(&b) {
            Some(st) => {
                *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), st.clone()));
                st
            }
            None => fallback(),
        },
        _ => fallback(),
    }
}

fn invalidate_state() {
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Whether xnuhost's control answers (the live state is the truth for en0's flags and media).
pub fn control_available() -> bool {
    sock_path().is_some_and(|p| std::path::Path::new(&p).exists())
}

// ---- SCAN_RESULT: the list, a cursor per reading thread ----

/// IO80211.framework reads a scan's records in one loop of SCAN_RESULT gets until EIO, one loop per client thread
/// (wifid, locationd, ... each its own): one cursor per thread, as the hosted driver keeps (one shared cursor split
/// the list between two loops). A loop's first read fetches the list as it is now.
struct ScanView {
    generation: u32,
    list: Vec<ScanSample>,
    readers: Vec<(libc::pid_t, usize, u64)>, // (thread, next index, last use)
    clock: u64,
}

static SCAN: Mutex<ScanView> = Mutex::new(ScanView { generation: 0, list: Vec::new(), readers: Vec::new(), clock: 0 });
const READERS: usize = 8;

struct ScanSample {
    entry: ScanEntry,
    received_ns: u64,
}

fn fetch_scan() -> Option<(u32, Vec<ScanSample>)> {
    let mut list = Vec::new();
    let mut generation = 0;
    loop {
        let (rc, page) = call(CTL_OP_GET_SCAN, &(list.len() as u32).to_le_bytes()).ok()?;
        if rc != 0 {
            return None;
        }
        let received_ns = guest_continuous_ns();
        let (g, total, entries) = decode_scan_page(&page)?;
        if !list.is_empty() && g != generation {
            list.clear(); // a new scan finished between two pages: start again
            generation = g;
            continue;
        }
        generation = g;
        let got = entries.len();
        list.extend(entries.into_iter().map(|entry| ScanSample { entry, received_ns }));
        if got == 0 || list.len() >= total as usize {
            return Some((generation, list));
        }
    }
}

/// The next record of this thread's loop, or None at its end (the loop's EIO; its cursor is freed).
fn next_scan_record(tid: libc::pid_t) -> Option<Vec<u8>> {
    let mut v = SCAN.lock().unwrap_or_else(|e| e.into_inner());
    v.clock += 1;
    let clock = v.clock;
    let slot = match v.readers.iter().position(|r| r.0 == tid) {
        Some(i) => i,
        None => {
            if v.readers.len() >= READERS {
                let oldest = v.readers.iter().enumerate().min_by_key(|(_, r)| r.2).map_or(0, |(i, _)| i);
                v.readers.remove(oldest);
            }
            if let Some((g, list)) = fetch_scan() {
                v.generation = g;
                v.list = list;
            }
            v.readers.push((tid, 0, clock));
            v.readers.len() - 1
        }
    };
    let index = v.readers[slot].1;
    match v.list.get(index) {
        Some(sample) => {
            let record = scan_record(&sample.entry, sample.received_ns, guest_continuous_ns());
            v.readers[slot].1 = index + 1;
            v.readers[slot].2 = clock;
            Some(record)
        }
        None => {
            v.readers.remove(slot);
            None
        }
    }
}

fn scan_entry_of(st: &WifiState) -> Option<ScanEntry> {
    let bssid = st.bssid;
    // A scan may omit the current AP, and the guest can explicitly clear its scan cache.
    // The radio keeps the association record separately. Reject a raced reply after a roam.
    if let Ok((0, page)) = call(CTL_OP_CURRENT_BSS, &[]) {
        if let Some((_, _, mut entries)) = decode_scan_page(&page) {
            if let Some(current) = entries.pop().filter(|e| e.bssid == bssid && e.ssid == st.ssid) {
                return Some(current);
            }
        }
    }
    let mut v = SCAN.lock().unwrap_or_else(|e| e.into_inner());
    if !v.list.iter().any(|s| s.entry.bssid == bssid) {
        if let Some((g, list)) = fetch_scan() {
            v.generation = g;
            v.list = list;
        }
    }
    v.list.iter().map(|s| &s.entry).find(|e| e.bssid == bssid && e.ssid == st.ssid).cloned()
}

fn clear_scan_view() {
    let mut v = SCAN.lock().unwrap_or_else(|e| e.into_inner());
    v.list.clear();
    v.readers.clear();
}

/// CoreWiFi subtracts TIMESTAMP from Darwin CLOCK_MONOTONIC_RAW. The commpage's continuous
/// offset is zero, so this is guest absolute time in ns. Linux uptime has a different epoch.
fn guest_continuous_ns() -> u64 {
    let ns = u128::from(commpage::absolute_time()) * u128::from(commpage::kTimebaseNumer)
        / u128::from(commpage::kTimebaseDenom);
    u64::try_from(ns).unwrap_or(u64::MAX)
}

/// A get of `ty` with `st` (SCAN_RESULT and CURRENT_NETWORK read the scan list).
pub fn get(ty: i32, st: &WifiState) -> Answer {
    match ty {
        IOC_CARD_CAPABILITIES => Answer::Out(live_card_caps().to_vec()),
        IOC_SCAN_RESULT => {
            // SAFETY: gettid has no precondition.
            let tid = unsafe { libc::gettid() };
            match next_scan_record(tid) {
                Some(record) => Answer::Out(record),
                None => Answer::Err(d::EIO_), // after the last record
            }
        }
        IOC_CURRENT_NETWORK => {
            if !(st.powered && st.link >= LINK_ASSOC) {
                return Answer::Err(d::ENOENT_);
            }
            let seen = scan_entry_of(st);
            Answer::Out(current_network_record(st, seen.as_ref(), guest_continuous_ns()))
        }
        _ => {
            if !known_get(ty) {
                log_unhandled(ty, false, c"get");
            }
            answer_get(ty, st)
        }
    }
}

/// A set of `ty` with the request's data (`req_len` as the program gave it). Darwin errno on failure.
pub fn set(ty: i32, data: &[u8], req_len: u32) -> Result<(), c_int> {
    let rc = match ty {
        IOC_POWER => {
            // { version, count, power[4] }
            if data.len() < 12 {
                return Err(d::EINVAL_);
            }
            let on = ne_u32_at(data, 8) != 0;
            if !FIRST_POWER_SAID.swap(true, Ordering::Relaxed) {
                logf!("ikernel: wifi: first POWER request (on=%d)", c_int::from(on));
            }
            LOCAL_POWER.store(on, Ordering::Relaxed);
            match call(CTL_OP_SET_POWER, &[u8::from(on)]) {
                // Without the control the switch is kept here (en0's flags and POWER answer it), as before.
                Err(_) => return Ok(()),
                r => r,
            }
        }
        IOC_SCAN_REQ | IOC_SCAN_REQ_MULTIPLE => {
            if !FIRST_SCAN_SAID.swap(true, Ordering::Relaxed) {
                logf!("ikernel: wifi: first SCAN request (req=%d)", ty);
            }
            call(CTL_OP_SCAN, &[0u8; 33])
        }
        IOC_ASSOCIATE => {
            let join = parse_associate(data, req_len)?;
            if !FIRST_JOIN_SAID.swap(true, Ordering::Relaxed) {
                logf!("ikernel: wifi: first JOIN request (ssid_len=%zu)", join.ssid.len());
            }
            let wire = join.encode();
            let r = call(CTL_OP_JOIN, &wire);
            let mut wire = wire;
            for b in &mut wire {
                // SAFETY: a valid byte of our own buffer (it carries the key).
                unsafe { core::ptr::write_volatile(b, 0) };
            }
            r
        }
        IOC_DISASSOCIATE | IOC_DEAUTH => {
            // The supplicant reports reason 3 for either local request. Keep the originating
            // Apple80211 command and executable, without recording any network or key data.
            let exe = crate::global::cbuf(unsafe { &*crate::g_exe_path.get() });
            logf!("ikernel: wifi: guest leave req=%d bytes=%u (%s)", ty, req_len, exe.as_ptr());
            call(CTL_OP_DISCONNECT, &[])
        }
        IOC_SCANCACHE_CLEAR => {
            clear_scan_view();
            call(CTL_OP_SCAN_CLEAR, &[])
        }
        _ if refused_set(ty) => return Err(d::EOPNOTSUPP_),
        _ => {
            // The daemon tells the driver its state and policies this way (AUTH_TYPE, CIPHER_KEY, POWERSAVE, ...):
            // accepted with no effect, as the hosted driver does.
            if !matches!(ty, IOC_AUTH_TYPE | IOC_CIPHER_KEY | IOC_POWERSAVE | IOC_TXPOWER | IOC_ROAM_THRESH) {
                log_unhandled(ty, true, c"accepted without effect");
            }
            return Ok(());
        }
    };
    invalidate_state();
    match rc {
        Ok((rc, _)) => match linux_rc_to_darwin(rc) {
            0 => Ok(()),
            e => Err(e),
        },
        // No control (an older xnuhost): a power set is kept locally by the caller; everything else needs it.
        Err(_) => Err(d::err(libc::ENETDOWN)),
    }
}

/// Answers one Apple80211 ioctl on en0 or awdl0, copying data from and back to the guest.
pub fn ioctl(set_req: bool, arg: u64, fallback: impl FnOnce() -> WifiState) -> Sys {
    let mut rq = Apple80211Req::default();
    if !copy_in((&raw mut rq).cast(), arg, core::mem::size_of::<Apple80211Req>()) {
        return Sys::fail(d::EFAULT_);
    }
    if let Some(interface) = awdl_interface(&rq, set_req) {
        return match awdl_ioctl(interface, set_req, arg, &mut rq) {
            Ok(()) => Sys::ok(0),
            Err(e) => Sys::fail(e),
        };
    }
    if set_req {
        let mut data = Vec::new();
        if rq.req_data != 0 && rq.req_len != 0 {
            data = vec![0u8; (rq.req_len as usize).min(16 * 1024)];
            if !copy_in(data.as_mut_ptr().cast(), rq.req_data, data.len()) {
                return Sys::fail(d::EFAULT_);
            }
        }
        let r = set(rq.req_type, &data, rq.req_len);
        for b in &mut data {
            // SAFETY: a valid byte of our own buffer (an association's key).
            unsafe { core::ptr::write_volatile(b, 0) };
        }
        return match r {
            Ok(()) => Sys::ok(0),
            Err(e) => Sys::fail(e),
        };
    }
    let st = state(fallback);
    let rc = match get(rq.req_type, &st) {
        Answer::Err(e) => Err(e),
        Answer::Value(v) => {
            if rq.req_len == 0 || rq.req_data == 0 {
                rq.req_val = v as i32;
                Ok(())
            } else {
                out(&rq, &u32s(&[1, v]))
            }
        }
        Answer::Out(b) => {
            if rq.req_len == 0 || rq.req_data == 0 {
                Err(d::EINVAL_)
            } else {
                out(&rq, &b)
            }
        }
        Answer::Bytes(b) => {
            if rq.req_data == 0 {
                Err(d::EINVAL_)
            } else {
                let r = if rq.req_len == 0 || b.is_empty() { Ok(()) } else { out(&rq, &b) };
                rq.req_len = b.len() as u32;
                r
            }
        }
    };
    match rc {
        Ok(()) if copy_out(arg, (&raw const rq).cast(), core::mem::size_of::<Apple80211Req>()) => Sys::ok(0),
        Ok(()) => Sys::fail(d::EFAULT_),
        Err(e) => Sys::fail(e),
    }
}

fn awdl_ioctl(interface: AwdlInterface, set_req: bool, arg: u64, rq: &mut Apple80211Req) -> Result<(), c_int> {
    let len = rq.req_len as usize;
    if len > AWDL_MAX_REQUEST {
        return Err(d::EINVAL_);
    }
    let mut data = Vec::new();
    if set_req && len != 0 {
        data.resize(len, 0);
        if rq.req_data == 0 || !copy_in(data.as_mut_ptr().cast(), rq.req_data, len) {
            return Err(d::EFAULT_);
        }
    }
    let (value, bytes) = awdl_request(interface, set_req, rq, &data)?;
    if set_req {
        if rq.req_type == IOC_VIRTUAL_IF_CREATE {
            out(rq, &bytes)?;
        }
        return Ok(());
    }
    if rq.req_data != 0 && !bytes.is_empty() {
        out(rq, &bytes)?;
    }
    rq.req_val = value;
    rq.req_len = bytes.len() as u32;
    if !copy_out(arg, (rq as *const Apple80211Req).cast(), core::mem::size_of::<Apple80211Req>()) {
        return Err(d::EFAULT_);
    }
    Ok(())
}

fn out(rq: &Apple80211Req, src: &[u8]) -> Result<(), c_int> {
    let n = (rq.req_len as usize).min(src.len());
    if copy_out(rq.req_data, src.as_ptr().cast(), n) {
        Ok(())
    } else {
        Err(d::EFAULT_)
    }
}

/// Answers an `IO80211Interface` UserClient selector 0 request (24B156 `IO80211.framework`
/// `_Apple80211BindToInterfaceWithService` sends a 0x3c30-byte block with `ioctl_cmd` at `+0` and
/// `struct apple80211req` at `+0x3c08`; its bind sanity check queries `IOC_DRIVER_VERSION` = 43).
pub fn userclient_request(
    set_req: bool,
    rq: &Apple80211Req,
    in_payload: &[u8],
    out_cap: usize,
    fallback: impl FnOnce() -> WifiState,
) -> Result<Vec<u8>, c_int> {
    if let Some(interface) = awdl_interface(rq, set_req) {
        let mut awdl_rq = *rq;
        let data = if set_req {
            in_payload.get(..rq.req_len as usize).ok_or(d::EINVAL_)?
        } else {
            awdl_rq.req_len = (rq.req_len as usize).min(out_cap) as u32;
            &[]
        };
        let (value, mut bytes) = awdl_request(interface, set_req, &awdl_rq, data)?;
        if set_req && rq.req_type != IOC_VIRTUAL_IF_CREATE {
            return Ok(Vec::new());
        }
        if !set_req && bytes.is_empty() && rq.req_len == 0 && out_cap >= core::mem::size_of::<i32>() {
            bytes = value.to_ne_bytes().to_vec();
        }
        bytes.truncate(out_cap);
        return Ok(bytes);
    }
    let req_len = rq.req_len;
    if set_req {
        let len = if req_len != 0 { (req_len as usize).min(in_payload.len()) } else { 0 };
        set(rq.req_type, &in_payload[..len], req_len)?;
        return Ok(Vec::new());
    }
    let st = state(fallback);
    let mut bytes = match get(rq.req_type, &st) {
        Answer::Err(e) => return Err(e),
        Answer::Value(v) => {
            if out_cap >= 8 {
                u32s(&[1, v])
            } else {
                v.to_ne_bytes().to_vec()
            }
        }
        Answer::Out(b) | Answer::Bytes(b) => b,
    };
    if bytes.len() > out_cap {
        bytes.truncate(out_cap);
    }
    Ok(bytes)
}

// ---- PF_SYSTEM / SYSPROTO_EVENT: kernel-event sockets ----

const KEV_FD_BITS: usize = 4096;
static KEV_FDS: [AtomicU64; KEV_FD_BITS / 64] = [const { AtomicU64::new(0) }; KEV_FD_BITS / 64];
/// SIOCSKEVFILT's last filter per event socket (SIOCGKEVFILT answers it).
static KEV_FILTERS: Mutex<Vec<(c_int, [u32; 3])>> = Mutex::new(Vec::new());
static KEV_SAID: AtomicU64 = AtomicU64::new(0);

pub const SIOCGKEVID: u32 = 0x4004_6501; // _IOR('e', 1, u_int32_t)
pub const SIOCSKEVFILT: u32 = 0x800c_6502; // _IOW('e', 2, struct kev_request)
pub const SIOCGKEVFILT: u32 = 0x400c_6503; // _IOR('e', 3, struct kev_request)
pub const SIOCGKEVVENDOR: u32 = 0xc0cc_6504; // _IOWR('e', 4, struct kev_vendor_code): u32 + char[200]
pub const KEV_VENDOR_APPLE: u32 = 1;

fn kev_mark(fd: c_int, on: bool) {
    if fd < 0 || fd as usize >= KEV_FD_BITS {
        return;
    }
    let (w, m) = (fd as usize / 64, 1u64 << (fd as usize % 64));
    if on {
        KEV_FDS[w].fetch_or(m, Ordering::Relaxed);
    } else {
        KEV_FDS[w].fetch_and(!m, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(crate) fn mark_test_event_socket(fd: c_int) {
    kev_mark(fd, true);
}

pub fn is_event_socket(fd: c_int) -> bool {
    fd >= 0 && (fd as usize) < KEV_FD_BITS && KEV_FDS[fd as usize / 64].load(Ordering::Relaxed) & (1 << (fd % 64)) != 0
}

// Stock mDNSResponder holds mDNS_Lock across SysEventCallBack's recv(..., 284, 0).
// A stale or coalesced dispatch after another callback drains the event must return
// EAGAIN promptly or it stalls DNS-SD until the next link change. Do this only for
// its event stream. Other subscribers retain the normal socket() blocking mode.
fn configure_event_socket(fd: c_int, program: &[u8]) -> bool {
    // SAFETY: fd is the new subscription, still exclusively owned by the caller.
    unsafe {
        if program == b"/usr/sbin/mDNSResponder" {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) != 0 {
                return false;
            }
        }
        // SOCK_CLOEXEC was only for the connect. The guest controls it from here.
        libc::fcntl(fd, libc::F_SETFD, 0) == 0
    }
}

/// A kernel-event socket for the program: a subscribed connection to xnuhost's control (it takes no event until
/// SIOCSKEVFILT, as XNU's). None without the control (the caller keeps its quiet socket).
pub fn open_event_socket() -> Option<c_int> {
    let fd = match connect_ctl(false) {
        Ok(fd) => fd,
        Err(e) => {
            if KEV_SAID.fetch_add(1, Ordering::Relaxed) == 0 {
                logf!("ikernel: wifi: kernel-event sockets stay quiet: no control socket (errno %d)", e);
            }
            return None;
        }
    };
    // SAFETY: the executable's name is fixed before the guest starts.
    let program = crate::global::cbuf(unsafe { &*crate::g_exe_path.get() });
    if !send_packet(fd, CTL_OP_SUBSCRIBE, 0, &[]) || !configure_event_socket(fd, program.to_bytes()) {
        // SAFETY: our own descriptor.
        unsafe { libc::close(fd) };
        return None;
    }
    kev_mark(fd, true);
    if !EV_CONNECTED_SAID.swap(true, Ordering::Relaxed) {
        if let Some(p) = sock_path() {
            if let Ok(c) = std::ffi::CString::new(p) {
                logf!("ikernel: wifi: connected event socket to %s", c.as_ptr());
            }
        }
    }
    Some(fd)
}

/// A descriptor was closed (or replaced by dup2): no longer an event socket.
pub fn fd_closed(fd: c_int) {
    if is_event_socket(fd) {
        kev_mark(fd, false);
        KEV_FILTERS.lock().unwrap_or_else(|e| e.into_inner()).retain(|(f, _)| *f != fd);
    }
}

/// `kev_request` (12 bytes) as the control's FILTER payload.
pub fn filter_payload(req: [u32; 3]) -> [u8; 12] {
    let mut p = [0u8; 12];
    for (i, w) in req.iter().enumerate() {
        p[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    p
}

/// SIOCGKEVVENDOR's code for a vendor string: "com.apple" is KEV_VENDOR_APPLE; another string a stable code above
/// the reserved ones (XNU hands out codes from its own table; nothing here posts a third party's events).
pub fn vendor_code(name: &[u8]) -> u32 {
    if name == b"com.apple" {
        return KEV_VENDOR_APPLE;
    }
    let h = name.iter().fold(0x811c_9dc5u32, |h, &b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    1000 + (h % 1_000_000)
}

/// The 'e' ioctls of an event socket; None for any other ioctl or descriptor (so FIONBIO, FIONREAD, FIOCLEX and
/// interface ioctls fall through to bsd_if/bsd.rs as before).
pub fn kev_ioctl(fd: c_int, cmd: u32, arg: u64) -> Option<Sys> {
    if (cmd & 0xff00) != ((b'e' as u32) << 8) || !is_event_socket(fd) {
        return None;
    }
    Some(match cmd {
        SIOCSKEVFILT => {
            let mut req = [0u32; 3];
            if !copy_in(req.as_mut_ptr().cast(), arg, 12) {
                return Some(Sys::fail(d::EFAULT_));
            }
            if !send_packet(fd, CTL_OP_FILTER, 0, &filter_payload(req)) {
                return Some(Sys::fail(d::err(crate::sys::errno())));
            }
            let mut filters = KEV_FILTERS.lock().unwrap_or_else(|e| e.into_inner());
            filters.retain(|(f, _)| *f != fd);
            filters.push((fd, req));
            Sys::ok(0)
        }
        SIOCGKEVFILT => {
            let filters = KEV_FILTERS.lock().unwrap_or_else(|e| e.into_inner());
            let req = filters.iter().find(|(f, _)| *f == fd).map_or([u32::MAX, 0, 0], |(_, r)| *r);
            if copy_out(arg, req.as_ptr().cast(), 12) {
                Sys::ok(0)
            } else {
                Sys::fail(d::EFAULT_)
            }
        }
        SIOCGKEVID => {
            let id: u32 = 0;
            if copy_out(arg, (&raw const id).cast(), 4) {
                Sys::ok(0)
            } else {
                Sys::fail(d::EFAULT_)
            }
        }
        SIOCGKEVVENDOR => {
            let mut v = [0u8; 204];
            if !copy_in(v.as_mut_ptr().cast(), arg, v.len()) {
                return Some(Sys::fail(d::EFAULT_));
            }
            let name = &v[4..];
            let n = name.iter().position(|&b| b == 0).unwrap_or(name.len());
            let code = vendor_code(&name[..n]);
            if copy_out(arg, (&raw const code).cast(), 4) {
                Sys::ok(0)
            } else {
                Sys::fail(d::EFAULT_)
            }
        }
        _ => Sys::fail(d::EINVAL_),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    static CONTROL_TEST: Mutex<()> = Mutex::new(());

    fn state_bytes() -> Vec<u8> {
        // The bytes xnuhost's LiveWifi::encode writes (net_uplink.rs checks the same offsets).
        let mut b = vec![0u8; CTL_STATE_LEN];
        b[..5].copy_from_slice(&[1, LINK_UP, ASSOC_OK, 1, 4]);
        b[5..9].copy_from_slice(b"Home");
        b[37..43].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        b[43] = 2;
        b[44..48].copy_from_slice(&5180u32.to_le_bytes());
        b[48..52].copy_from_slice(&(-41i32).to_le_bytes());
        b[52..56].copy_from_slice(&(-95i32).to_le_bytes());
        b[56..60].copy_from_slice(&1201u32.to_le_bytes());
        b[60..65].copy_from_slice(&[192, 168, 1, 103, 24]);
        b[68..72].copy_from_slice(&[192, 168, 1, 1]);
        b[88..92].copy_from_slice(&7u32.to_le_bytes());
        b[92..98].copy_from_slice(&[0xaa; 6]);
        b[98..100].copy_from_slice(b"IN");
        b
    }

    fn words(b: &[u8]) -> Vec<u32> {
        b.chunks(4).map(|c| u32::from_ne_bytes(c.try_into().unwrap())).collect()
    }

    #[test]
    fn state_decodes_and_gets_answer_like_the_hosted_driver() {
        let st = WifiState::decode(&state_bytes()).unwrap();
        assert_eq!(
            (st.powered, st.link, st.ssid.as_slice(), st.freq_mhz, st.rssi_dbm),
            (true, LINK_UP, &b"Home"[..], 5180, -41)
        );
        assert_eq!((st.ipv4, st.prefix, st.scan_gen, st.country), ([192, 168, 1, 103], 24, 7, *b"IN"));
        assert_eq!(WifiState::decode(&state_bytes()[..50]), None);

        assert_eq!(answer_get(IOC_POWER, &st), Answer::Out(u32s(&[1, 1, 1, 0, 0, 0])));
        assert_eq!(answer_get(IOC_STATE, &st), Answer::Value(4));
        assert_eq!(answer_get(IOC_OP_MODE, &st), Answer::Value(1));
        assert_eq!(answer_get(IOC_SSID, &st), Answer::Bytes(b"Home".to_vec()));
        assert_eq!(answer_get(IOC_BSSID, &st), Answer::Bytes(vec![1, 2, 3, 4, 5, 6]));
        assert_eq!(answer_get(IOC_CHANNEL, &st), Answer::Out(u32s(&[1, 1, 36, 0x12])));
        assert_eq!(answer_get(IOC_RATE, &st), Answer::Value(1201));
        assert_eq!(answer_get(IOC_AUTH_TYPE, &st), Answer::Out(u32s(&[1, 1, 0x10, 0])));
        assert_eq!(answer_get(IOC_ASSOCIATE_RESULT, &st), Answer::Value(1));
        assert_eq!(answer_get(IOC_COUNTRY_CODE, &st), Answer::Bytes(b"IN\0".to_vec()));
        assert_eq!(answer_get(IOC_STATUS_DEV_NAME, &st), Answer::Bytes(b"en0\0".to_vec()));
        let Answer::Out(rssi) = answer_get(IOC_RSSI, &st) else { panic!() };
        assert_eq!(
            words(&rssi),
            vec![
                1,
                1,
                0,
                -41i32 as u32,
                -41i32 as u32,
                -41i32 as u32,
                -41i32 as u32,
                -41i32 as u32,
                -41i32 as u32,
                -41i32 as u32,
                -41i32 as u32,
                -41i32 as u32,
                -41i32 as u32
            ]
        );
        let Answer::Out(ci) = answer_get(IOC_CHANNELS_INFO, &st) else { panic!() };
        assert_eq!((ci.len(), u16::from_ne_bytes([ci[0x0c], ci[0x0d]])), (CHANNELS_INFO_LEN, 38));
        assert_eq!((ci[0x32e], ci[0x32e + 13], ci[0x96e + 13]), (1, 36, 1));
        let Answer::Out(sc) = answer_get(IOC_SUPPORTED_CHANNELS, &st) else { panic!() };
        assert_eq!((sc.len(), words(&sc[..8]), words(&sc[8..20])), (CHANNELS_LIST_LEN, vec![1, 38], vec![1, 1, 0x8a]));
        assert_eq!(answer_get(IOC_WOW_PARAMETERS, &st), Answer::Err(d::EOPNOTSUPP_));
        assert_eq!(answer_get(9999, &st), Answer::Err(d::EOPNOTSUPP_));

        // Off: no network, state 0, power 0; scanning reads 1.
        let off = WifiState { powered: false, link: LINK_OFF, ..st.clone() };
        assert_eq!(answer_get(IOC_SSID, &off), Answer::Err(d::ENOENT_));
        assert_eq!(answer_get(IOC_RSSI, &off), Answer::Err(d::ENOENT_));
        assert_eq!(answer_get(IOC_STATE, &off), Answer::Value(0));
        assert_eq!(answer_get(IOC_POWER, &off), Answer::Out(u32s(&[1, 1, 0, 0, 0, 0])));
        assert_eq!(answer_get(IOC_RATE, &off), Answer::Value(0));
        let scanning = WifiState { link: LINK_SCANNING, ..st.clone() };
        assert_eq!(answer_get(IOC_STATE, &scanning), Answer::Value(1));
        assert_eq!(answer_get(IOC_BSSID, &scanning), Answer::Err(d::ENOENT_));
    }

    #[test]
    fn scan_age_advances_only_since_page_receipt_and_timestamp_stays_fixed() {
        let fields = |age_ms, received_ns, now_ns| {
            let r = scan_record(&ScanEntry { age_ms, ..ScanEntry::default() }, received_ns, now_ns);
            (
                u32::from_ne_bytes(r[0x84..0x88].try_into().unwrap()),
                u64::from_ne_bytes(r[0x8d0..0x8d8].try_into().unwrap()),
            )
        };
        // Both pages describe the same observation. The second includes six seconds of host reuse.
        assert_eq!(fields(125, 2_000_000_000, 2_000_000_000), (125, 1_875_000_000));
        assert_eq!(fields(6125, 8_000_000_000, 8_025_000_000), (6150, 1_875_000_000));
        assert_eq!(fields(u32::MAX, 8_000_000_000, 8_025_000_000), (25, 8_000_000_000));
        // A real observation before this process's epoch must not wrap into the future.
        assert_eq!(fields(6000, 1_000_000_000, 1_001_000_000), (6001, 0));
        assert_eq!(fields(u32::MAX - 1, 1_000_000_000, u64::MAX), (u32::MAX, 0));
    }

    #[test]
    fn scan_records_and_pages_have_the_24a446_layout() {
        // An HT + VHT + HE 5 GHz network with OFDM rates.
        let ies = vec![0, 4, b'C', b'a', b'f', b'e', 1, 4, 0x8c, 0x12, 0x98, 0x24, 45, 1, 0, 191, 1, 0, 255, 2, 35, 0];
        let e = ScanEntry {
            bssid: [9; 6],
            ssid: b"Cafe".to_vec(),
            rssi_dbm: -60,
            noise_dbm: -95,
            freq_mhz: 5745,
            beacon_interval: 100,
            capability: 0x0411,
            age_ms: 1500,
            ies: ies.clone(),
        };
        let r = scan_record(&e, 10_000_000_000, 10_000_000_000);
        assert_eq!(r.len(), SCAN_RECORD27);
        assert_eq!(words(&r[..16]), vec![1, 1, 149, 0x12]);
        assert_eq!(i16::from_ne_bytes([r[22], r[23]]), -60);
        assert_eq!(i16::from_ne_bytes([r[20], r[21]]), 35, "SNR");
        assert_eq!((u16::from_ne_bytes([r[24], r[25]]), u16::from_ne_bytes([r[26], r[27]])), (100, 0x0411));
        assert_eq!(&r[28..34], &[9; 6]);
        assert_eq!((r[34], words(&r[36..52])), (4, vec![6, 9, 12, 18]));
        assert_eq!((r[0x60], &r[0x61..0x65]), (4, &b"Cafe"[..]));
        assert_eq!(u32::from_ne_bytes(r[0x84..0x88].try_into().unwrap()), 1500);
        assert_eq!(u16::from_ne_bytes([r[138], r[139]]) as usize, ies.len());
        assert_eq!(&r[140..140 + ies.len()], &ies[..]);
        assert_eq!(u64::from_ne_bytes(r[0x8d0..0x8d8].try_into().unwrap()), 10_000_000_000 - 1_500_000_000);
        assert_eq!(u32::from_ne_bytes(r[0x8e0..0x8e4].try_into().unwrap()), 0x2 | 0x10 | 0x80 | 0x100);
        assert_eq!(phy_mode_of(2437, &[1, 4, 0x02, 0x04, 0x0b, 0x16]), 0x4, "11b only");
        assert_eq!(phy_mode_of(2437, &[1, 2, 0x82, 0x0c]), 0x4 | 0x8, "11g by its 6 Mb/s rate");

        // The joined network's record: its scan elements, the live signal, seen now.
        let st = WifiState {
            powered: true,
            link: LINK_UP,
            ssid: b"Cafe".to_vec(),
            bssid: [9; 6],
            freq_mhz: 5745,
            rssi_dbm: -48,
            keyed: true,
            ..WifiState::default()
        };
        let cur = current_network_record(&st, Some(&e), 5_000);
        assert_eq!(
            (i16::from_ne_bytes([cur[22], cur[23]]), u32::from_ne_bytes(cur[0x84..0x88].try_into().unwrap())),
            (-48, 0)
        );
        assert_eq!(u64::from_ne_bytes(cur[0x8d0..0x8d8].try_into().unwrap()), 5_000);
        let bare = current_network_record(&st, None, 5_000);
        assert_eq!((bare[0x60], bare[34]), (4, 8), "without a scan entry: the name and an OFDM rate set");

        // A GET_SCAN page as xnuhost encodes it.
        let mut page = Vec::new();
        page.extend_from_slice(&3u32.to_le_bytes());
        page.extend_from_slice(&1u32.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes());
        page.extend_from_slice(&1u32.to_le_bytes());
        page.extend_from_slice(&[9; 6]);
        page.push(4);
        let mut ssid = [0u8; 32];
        ssid[..4].copy_from_slice(b"Cafe");
        page.extend_from_slice(&ssid);
        for v in [(-60i16) as u16, (-95i16) as u16, 5745, 100, 0x0411] {
            page.extend_from_slice(&v.to_le_bytes());
        }
        page.extend_from_slice(&1500u32.to_le_bytes());
        page.extend_from_slice(&(ies.len() as u16).to_le_bytes());
        page.extend_from_slice(&ies);
        assert_eq!(decode_scan_page(&page), Some((3, 1, vec![e])));
        assert_eq!(decode_scan_page(&page[..page.len() - 1]), None, "a cut entry is refused");
    }

    #[test]
    fn current_network_keeps_matched_measurements_until_each_station_value_arrives() {
        let mut st = WifiState {
            powered: true,
            link: LINK_UP,
            ssid: b"Cafe".to_vec(),
            bssid: [2, 0, 0, 0, 0, 1],
            ..WifiState::default()
        };
        let mut scan = ScanEntry {
            bssid: st.bssid,
            ssid: st.ssid.clone(),
            freq_mhz: 5220,
            rssi_dbm: -39,
            noise_dbm: -92,
            ..ScanEntry::default()
        };
        let reading = |state: &WifiState, entry: Option<&ScanEntry>| {
            let record = current_network_record(state, entry, 123);
            let signed = |at| i16::from_ne_bytes([record[at], record[at + 1]]);
            assert_eq!(&record[28..34], &state.bssid);
            (ne_u32_at(&record, 8), signed(22), signed(18), signed(20))
        };
        assert_eq!(reading(&st, Some(&scan)), (44, -39, -92, 53));
        st.rssi_dbm = -127;
        st.freq_mhz = 2422;
        assert_eq!(reading(&st, Some(&scan)), (3, -39, -92, 53));
        st.freq_mhz = 0;
        st.rssi_dbm = -50;
        assert_eq!(reading(&st, Some(&scan)), (44, -50, -92, 42));
        st.freq_mhz = 2422;
        st.rssi_dbm = -20;
        st.noise_dbm = -94;
        assert_eq!(reading(&st, Some(&scan)), (3, -20, -94, 74));

        st.freq_mhz = 0;
        st.rssi_dbm = 0;
        st.noise_dbm = 0;
        let bare = reading(&st, None);
        scan.bssid[5] = 2;
        assert_eq!(reading(&st, Some(&scan)), bare);
        scan.bssid = st.bssid;
        scan.ssid = b"Other".to_vec();
        assert_eq!(reading(&st, Some(&scan)), bare);
        scan.ssid = st.ssid.clone();
        scan.bssid = [0; 6];
        st.bssid = [0; 6];
        assert_eq!(reading(&st, Some(&scan)), bare);
    }

    #[test]
    fn association_requests_parse_both_layouts_and_refused_sets_match_hosted() {
        let mut req = vec![0u8; ASSOC_REQUEST27_LEN as usize];
        req[0..4].copy_from_slice(&1u32.to_ne_bytes());
        let net = 0x10;
        req[net..net + 4].copy_from_slice(&4u32.to_ne_bytes());
        req[net + 4..net + 8].copy_from_slice(b"Cafe");
        req[net + 36..net + 42].copy_from_slice(&[7; 6]);
        req[net + 0x30..net + 0x34].copy_from_slice(&9u32.to_ne_bytes());
        req[net + 0x34..net + 0x38].copy_from_slice(&CIPHER_PASSPHRASE.to_ne_bytes());
        req[net + 0x3c..net + 0x3c + 9].copy_from_slice(b"password1");
        let j = parse_associate(&req, ASSOC_REQUEST27_LEN).unwrap();
        assert_eq!(
            (j.ssid.as_slice(), j.bssid, j.key_kind, j.key.as_slice(), j.modern),
            (&b"Cafe"[..], [7; 6], KEY_PASSPHRASE, &b"password1"[..], true)
        );
        let wire = j.encode();
        assert_eq!(
            (wire[0], &wire[1..5], &wire[33..39], wire[39], wire[40], wire[105]),
            (4, &b"Cafe"[..], &[7u8; 6][..], KEY_PASSPHRASE, 9, 1)
        );

        // The older layout: the network at 0x0c; a 32-byte PMK.
        let mut old = vec![0u8; ASSOC_REQUEST_LEN as usize];
        old[0..4].copy_from_slice(&1u32.to_ne_bytes());
        old[0x0c..0x10].copy_from_slice(&2u32.to_ne_bytes());
        old[0x10..0x12].copy_from_slice(b"Hi");
        old[0x0c + 0x30..0x0c + 0x34].copy_from_slice(&32u32.to_ne_bytes());
        old[0x0c + 0x34..0x0c + 0x38].copy_from_slice(&CIPHER_PMK.to_ne_bytes());
        let j = parse_associate(&old, ASSOC_REQUEST_LEN).unwrap();
        assert_eq!((j.ssid.as_slice(), j.key_kind, j.key.len(), j.modern), (&b"Hi"[..], KEY_PMK, 32, false));

        // Open; and refusals: another length, a bad version, a 5-byte key, an empty name.
        let mut open = req.clone();
        open[net + 0x30..net + 0x34].copy_from_slice(&0u32.to_ne_bytes());
        assert_eq!(parse_associate(&open, ASSOC_REQUEST27_LEN).unwrap().key_kind, KEY_NONE);
        assert_eq!(parse_associate(&req, 600).err(), Some(d::EINVAL_));
        let mut v2 = req.clone();
        v2[0] = 2;
        assert_eq!(parse_associate(&v2, ASSOC_REQUEST27_LEN).err(), Some(d::EINVAL_));
        let mut short = req.clone();
        short[net + 0x30..net + 0x34].copy_from_slice(&5u32.to_ne_bytes());
        assert_eq!(parse_associate(&short, ASSOC_REQUEST27_LEN).err(), Some(d::EINVAL_));
        let mut noname = req.clone();
        noname[net..net + 4].copy_from_slice(&0u32.to_ne_bytes());
        assert_eq!(parse_associate(&noname, ASSOC_REQUEST27_LEN).err(), Some(d::EINVAL_));

        // The hosted kRefusedSets: HOST_AP_MODE (25) and the virtual interfaces refused; AUTH_TYPE, POWER,
        // ASSOCIATE and FILTER_MONITOR_EVENTS (564, Droid-VM: refusing it makes wifid give the device up) accepted.
        assert!(refused_set(25) && refused_set(IOC_VIRTUAL_IF_CREATE) && refused_set(IOC_VIRTUAL_IF_STATE));
        assert!(refused_set(IOC_AWDL_SYNC_ENABLED) && refused_set(IOC_AWDL_OPER_MODE));
        assert!(!refused_set(IOC_AUTH_TYPE) && !refused_set(IOC_POWER) && !refused_set(IOC_ASSOCIATE));
        assert!(!refused_set(564) && !refused_set(-1) && !refused_set(5000));
        // Infrastructure en0 must NOT set AWDL capability bit 32 without a real Wonder AWDL engine, and virtual/AWDL
        // gets must be known and cleanly refused with EOPNOTSUPP so AirPlay uses infrastructure Bonjour/mDNS.
        assert_eq!(card_caps()[4] & 1, 0, "AWDL capability bit 32 must stay clear on infrastructure-only en0");
        let st = WifiState::decode(&state_bytes()).unwrap();
        for req in [IOC_VIRTUAL_IF_ROLE, IOC_VIRTUAL_IF_PARENT, IOC_AWDL_SYNC_ENABLED, IOC_AWDL_OPER_MODE] {
            assert!(known_get(req), "expected AWDL/virtual get req {req} to be known");
            assert_eq!(answer_get(req, &st), Answer::Err(d::EOPNOTSUPP_));
        }
        assert_eq!(vendor_code(b"com.apple"), KEV_VENDOR_APPLE);
        assert!(vendor_code(b"com.example") >= 1000);
        assert_eq!(filter_payload([1, 6, 1]), [1, 0, 0, 0, 6, 0, 0, 0, 1, 0, 0, 0]);
    }

    /// A stand-in for xnuhost's control: answers GET_STATE, GET_SCAN and the sets, records what it was asked,
    /// and writes one kernel event to the subscribed socket after a FILTER.
    fn fake_control(path: &str, asked: std::sync::Arc<Mutex<Vec<(u16, Vec<u8>)>>>) -> std::thread::JoinHandle<()> {
        let _ = std::fs::remove_file(path);
        // SAFETY: test-only listener.
        let lfd = unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0);
            let mut addr: libc::sockaddr_un = core::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            for (dst, src) in addr.sun_path.iter_mut().zip(path.as_bytes()) {
                *dst = *src as libc::c_char;
            }
            assert_eq!(libc::bind(fd, (&raw const addr).cast(), core::mem::size_of::<libc::sockaddr_un>() as u32), 0);
            assert_eq!(libc::listen(fd, 8), 0);
            OwnedFd::from_raw_fd(fd)
        };
        std::thread::spawn(move || {
            // Two connections: the command connection, then the event socket.
            for _ in 0..2 {
                // SAFETY: test-only accept.
                let c = unsafe { libc::accept(lfd.as_raw_fd(), core::ptr::null_mut(), core::ptr::null_mut()) };
                let asked = asked.clone();
                std::thread::spawn(move || {
                    let mut buf = vec![0u8; CTL_MAX_MSG];
                    let mut cleared = false;
                    loop {
                        // SAFETY: test-only receive.
                        let n = unsafe { libc::recv(c, buf.as_mut_ptr().cast(), buf.len(), 0) };
                        if n <= 0 {
                            // SAFETY: test-only close.
                            unsafe { libc::close(c) };
                            return;
                        }
                        let m = buf[..n as usize].to_vec();
                        let (op, seq) = (le_u16(&m, 0), le_u32(&m, 4));
                        asked.lock().unwrap().push((op, m[CTL_HDR_LEN..].to_vec()));
                        let reply: Option<(i32, Vec<u8>)> = match op {
                            CTL_OP_SUBSCRIBE => None,
                            CTL_OP_FILTER => {
                                let ev = [28u32, 1, 6, 1, 1, 10, 0x0030_6e65]
                                    .iter()
                                    .flat_map(|w| w.to_le_bytes())
                                    .collect::<Vec<u8>>();
                                // SAFETY: test-only send of one event.
                                unsafe { libc::send(c, ev.as_ptr().cast(), ev.len(), 0) };
                                None
                            }
                            CTL_OP_GET_STATE => Some((0, state_bytes())),
                            CTL_OP_SCAN_CLEAR => {
                                cleared = true;
                                Some((0, Vec::new()))
                            }
                            CTL_OP_GET_SCAN => {
                                let mut p = Vec::new();
                                let count = u32::from(!cleared);
                                for v in [4u32, count, 0, count] {
                                    p.extend_from_slice(&v.to_le_bytes());
                                }
                                if !cleared {
                                    p.resize(16 + CTL_SCAN_ENTRY_FIXED, 0);
                                    p[16..22].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
                                    p[22..27].copy_from_slice(b"\x04Home");
                                    p[16 + 49..16 + 53].copy_from_slice(&125u32.to_le_bytes());
                                }
                                Some((0, p))
                            }
                            CTL_OP_SCAN => Some((-libc::ENETDOWN, Vec::new())),
                            CTL_OP_JOIN => Some((-libc::ENXIO, Vec::new())),
                            _ => Some((0, Vec::new())),
                        };
                        if let Some((rc, payload)) = reply {
                            let mut r = Vec::new();
                            r.extend_from_slice(&(op | CTL_REPLY).to_le_bytes());
                            r.extend_from_slice(&0u16.to_le_bytes());
                            r.extend_from_slice(&seq.to_le_bytes());
                            r.extend_from_slice(&rc.to_le_bytes());
                            r.extend_from_slice(&payload);
                            // SAFETY: test-only send.
                            unsafe { libc::send(c, r.as_ptr().cast(), r.len(), 0) };
                        }
                    }
                });
            }
        })
    }

    #[test]
    fn mdns_event_callback_does_not_hold_the_resolver_lock_waiting_for_a_second_event() {
        let mut fd = [-1; 2];
        // SAFETY: private pair owned by the two OwnedFds below.
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fd.as_mut_ptr()) },
            0
        );
        // SAFETY: each descriptor was just created and is moved once.
        let [reader, peer] = fd.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        let fd = reader.as_raw_fd();
        assert!(configure_event_socket(fd, b"/usr/libexec/configd"));
        // SAFETY: fd is the test pair's reader.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_NONBLOCK, 0);
        assert!(configure_event_socket(fd, b"/usr/sbin/mDNSResponder"));
        // SAFETY: reader and peer are live and the buffers have the specified lengths.
        unsafe {
            assert_ne!(libc::fcntl(fd, libc::F_GETFL) & libc::O_NONBLOCK, 0);
            assert_eq!(libc::send(peer.as_raw_fd(), [7u8; 24].as_ptr().cast(), 24, 0), 24);
            let mut buf = [0u8; 284];
            assert_eq!(libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0), 24);
            assert_eq!(buf[..24], [7; 24]);
            assert_eq!(libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0), -1);
            assert_eq!(crate::sys::errno(), libc::EAGAIN);
            // A concurrent fork can briefly retain the peer even with
            // CLOEXEC. End the stream explicitly before checking EOF.
            assert_eq!(libc::shutdown(peer.as_raw_fd(), libc::SHUT_WR), 0);
            drop(peer);
            assert_eq!(libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0), 0);
        }
    }

    #[test]
    fn client_talks_to_the_control_and_event_sockets_get_filtered_events() {
        let _guard = CONTROL_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("oneios-ik-wifi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(CTL_SOCK_NAME).to_string_lossy().into_owned();
        let asked = std::sync::Arc::new(Mutex::new(Vec::new()));
        let server = fake_control(&path, asked.clone());
        set_sock_path_for_test(Some(path.clone()));

        // GET_STATE (once for a burst), and the sets: power, scan (-ENETDOWN -> Darwin ENETDOWN 50), join
        // (-ENXIO -> ENXIO), leave, cache clear.
        let fallback_used = std::cell::Cell::new(false);
        let st = state(|| {
            fallback_used.set(true);
            WifiState::default()
        });
        assert!(!fallback_used.get());
        assert_eq!((st.link, st.ssid.as_slice()), (LINK_UP, &b"Home"[..]));
        let _ = state(WifiState::default);
        // CoreWiFi subtracts TIMESTAMP from Darwin continuous time. Bracket the actual ioctl path
        // with guest ticks so a Linux uptime timestamp cannot pass even on a fast host.
        for (ty, age) in [(IOC_SCAN_RESULT, 125u64), (IOC_CURRENT_NETWORK, 0)] {
            let before = crate::commpage::absolute_time() * 125 / 3;
            let Answer::Out(record) = get(ty, &st) else { panic!("missing scan record") };
            let after = crate::commpage::absolute_time() * 125 / 3;
            let seen = u64::from_ne_bytes(record[0x8d0..0x8d8].try_into().unwrap());
            // The scan can predate this test process. CoreWiFi timestamps
            // saturate at boot, so bound the timestamp in that same domain.
            let age_ns = age * 1_000_000;
            let earliest = before.saturating_sub(age_ns);
            let latest = after.saturating_sub(age_ns);
            assert!((earliest..=latest).contains(&seen), "req {ty}: {seen} outside {earliest}..={latest}");
        }
        assert_eq!(get(IOC_SCAN_RESULT, &st), Answer::Err(d::EIO_));
        assert_eq!(set(IOC_POWER, &u32s(&[1, 1, 0, 0, 0, 0]), 24), Ok(()));
        assert_eq!(set(IOC_SCAN_REQ, &[], 0), Err(50));
        let mut req = vec![0u8; ASSOC_REQUEST27_LEN as usize];
        req[0..4].copy_from_slice(&1u32.to_ne_bytes());
        req[0x10..0x14].copy_from_slice(&4u32.to_ne_bytes());
        req[0x14..0x18].copy_from_slice(b"Cafe");
        assert_eq!(set(IOC_ASSOCIATE, &req, ASSOC_REQUEST27_LEN), Err(d::ENXIO_));
        assert_eq!(set(IOC_DISASSOCIATE, &[], 0), Ok(()));
        assert_eq!(set(IOC_SCANCACHE_CLEAR, &[], 0), Ok(()));
        assert_eq!(set(25, &[], 0), Err(d::EOPNOTSUPP_), "refused set: never sent");
        assert_eq!(set(564, &[0; 8], 8), Ok(()), "accepted without effect: never sent");
        // SCAN_RESULT: an empty list ends at once with EIO.
        assert_eq!(get(IOC_SCAN_RESULT, &st), Answer::Err(d::EIO_));

        let ops: Vec<u16> = asked.lock().unwrap().iter().map(|(op, _)| *op).collect();
        assert_eq!(
            ops,
            vec![
                CTL_OP_GET_STATE,
                CTL_OP_GET_SCAN,
                CTL_OP_CURRENT_BSS,
                CTL_OP_SET_POWER,
                CTL_OP_SCAN,
                CTL_OP_JOIN,
                CTL_OP_DISCONNECT,
                CTL_OP_SCAN_CLEAR,
                CTL_OP_GET_SCAN
            ]
        );
        let calls = asked.lock().unwrap().clone();
        assert_eq!(calls[3].1, vec![0], "power 0");
        assert_eq!(
            (calls[5].1[0], &calls[5].1[1..5], calls[5].1[105]),
            (4, &b"Cafe"[..], 1),
            "the join's wire request"
        );

        // A kernel-event socket: subscribed at once, then a filter brings the server's event.
        // Non-'e' ioctls (FIONBIO, FIONREAD, FIOCLEX, FIONCLEX, SIOCGIFMTU) must return None so bsd_if/bsd.rs
        // handle them (Boot #18 regression: returning EINVAL broke configd's FIONBIO on PF_SYSTEM/SYSPROTO_EVENT).
        let fd = open_event_socket().expect("event socket");
        assert!(is_event_socket(fd));
        for cmd in [0x8004_667e_u32, 0x4004_667f, 0x2000_6601, 0x2000_6602, 0xc020_6933] {
            assert_eq!(kev_ioctl(fd, cmd, 0), None, "non-'e' ioctl {cmd:#x} must fall through");
        }
        let mut out = Sys::default();
        assert!(!crate::bsd_if::net_ioctl(fd, 0x8004_667e, 0, &mut out), "FIONBIO must fall through net_ioctl");
        assert!(!crate::bsd_if::net_ioctl(fd, 0x4004_667f, 0, &mut out), "FIONREAD must fall through net_ioctl");
        assert_eq!(kev_ioctl(fd, 0x4004_65ff, 0), Some(Sys::fail(d::EINVAL_)), "unknown 'e' ioctl fails EINVAL");
        assert!(send_packet(fd, CTL_OP_FILTER, 0, &filter_payload([1, 6, 1])));
        let mut ev = [0u8; 64];
        // SAFETY: blocking receive of the fake's one event.
        let n = unsafe { libc::recv(fd, ev.as_mut_ptr().cast(), ev.len(), 0) };
        assert_eq!(n, 28);
        assert_eq!((le_u32(&ev, 0), le_u32(&ev, 8), le_u32(&ev, 20)), (28, 6, 10));
        fd_closed(fd);
        assert!(!is_event_socket(fd));
        // SAFETY: our test descriptor.
        unsafe { libc::close(fd) };

        assert!(!local_power(), "the power set is kept locally too");
        LOCAL_POWER.store(true, Ordering::Relaxed);
        set_sock_path_for_test(None);
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sock_path_resolves_scratch_parent_and_userclient_answers_driver_version() {
        let _guard = CONTROL_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("oneios-ik-wifi-uc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shm = std::ffi::CString::new(dir.join(".ikernel-shm").as_os_str().as_encoded_bytes()).unwrap();
        let path = dir.join(CTL_SOCK_NAME).to_string_lossy().into_owned();
        assert_eq!(socket_beside_shm(&shm, CTL_SOCK_NAME), Some(path.clone()));
        assert_eq!(socket_beside_shm(&shm, CTL_AWDL_SOCK_NAME), dir.join("awdl.sock").to_str().map(str::to_owned));
        set_sock_path_for_test(Some(path));

        let get = |req_type, req_len, out_cap| {
            let rq = Apple80211Req { req_type, req_len, ..Default::default() };
            userclient_request(false, &rq, &[], out_cap, WifiState::default)
        };
        let ver = get(IOC_DRIVER_VERSION, 0, 0x180).expect("driver ver");
        assert!(ver.starts_with(b"oneios-ikernel-wifi 2\0"), "bind sanity test reads driver version C-string");
        let caps = get(IOC_CARD_CAPABILITIES, 23, 23).expect("card caps");
        assert_eq!(caps.as_slice(), &card_caps());
        let power = Apple80211Req { req_type: IOC_POWER, req_len: 24, ..Default::default() };
        assert_eq!(userclient_request(true, &power, &u32s(&[1, 1, 1, 0, 0, 0]), 0, WifiState::default), Ok(Vec::new()));
        set_sock_path_for_test(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn awdl_control_routes_parent_lifecycle_and_preserves_create_reply() {
        let mut rq = Apple80211Req { req_type: IOC_VIRTUAL_IF_CREATE, req_len: 32, ..Default::default() };
        rq.req_if_name[..3].copy_from_slice(b"en0");
        let iface = awdl_interface(&rq, true).unwrap();
        assert!(matches!(iface, AwdlInterface::Parent));
        assert!(awdl_interface(&rq, false).is_none());

        let mut vif = [0; 32];
        vif[12..16].copy_from_slice(&6u32.to_le_bytes());
        let p2p = Apple80211Req { req_type: IOC_USERSPACE_P2P_OPTIONS, ..rq };
        assert!(matches!(awdl_interface(&p2p, true), Some(AwdlInterface::Parent)));
        assert!(awdl_interface(&p2p, false).is_none());
        let request = awdl_request_payload(iface, true, &rq, &vif).unwrap();
        assert_eq!(&request[..12], &[0, 1, 32, 0, 94, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&request[12..], &vif);
        assert_eq!(awdl_request_payload(iface, true, &rq, &vif[..31]), Err(d::EINVAL_));

        vif[4..10].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        vif[16..21].copy_from_slice(b"awdl0");
        let mut reply = vec![0; 4];
        reply.extend_from_slice(&vif);
        assert_eq!(awdl_reply((0, reply.clone()), 32), Ok((0, vif.to_vec())));
        assert_eq!(awdl_reply((0, reply), 31), Err(d::EIO_));
        assert_eq!(awdl_reply((-libc::ENXIO, Vec::new()), 32), Err(d::ENXIO_));
        assert_eq!(awdl_reply((-libc::EOPNOTSUPP, Vec::new()), 32), Err(d::EOPNOTSUPP_));

        rq.req_if_name[..5].copy_from_slice(b"awdl0");
        rq.req_type = IOC_VIRTUAL_IF_ROLE;
        rq.req_len = 0;
        let iface = awdl_interface(&rq, false).unwrap();
        let request = awdl_request_payload(iface, false, &rq, &[]).unwrap();
        assert_eq!(request, [1, 0, 0, 0, 96, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(awdl_reply((0, 6i32.to_le_bytes().to_vec()), 0), Ok((6, Vec::new())));
        rq.req_if_name[4] = b'1';
        assert!(awdl_interface(&rq, false).is_none());
    }
}
