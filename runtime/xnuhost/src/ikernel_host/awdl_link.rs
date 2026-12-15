// SPDX-License-Identifier: MIT
//! Native AWDL uses a Linux Ethernet TAP and the same Wonder and protocol engines as hosted XNU.
use std::collections::{BTreeMap, VecDeque};
use std::ffi::{c_char, c_void, CStr};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use onebridges::proto::wire::Wire;
use onebridges::wifi::awdl::{awdl_data_token, tx_outcome, AwdlSession};
use onebridges::wifi::proto::{OwAwdlEnable, OwAwdlRx, OwAwdlTx, OW_AWDL_RX, OW_AWDL_RX_HAS_TSF};
use onebridges::wifi::wlan::PhoneWonder;
use onebridges::wifi::wonder::freq_ok;

use super::awdl_tap::{AwdlTap, FRAME_MAX};
use super::bt_link::RadioCoex;
use super::net_uplink::{listen_seqpacket, CTL_REPLY};
use xh_core::{loge, logi};

const OP: u16 = 17;
const SUBSCRIBE: u16 = 18;
const SYNC_STATE_CHANGED: u32 = 46;
const PEER_PRESENCE: u32 = 47;
const ACTION_FRAME_RX: u32 = 48;
const EVENTS_LIMIT: usize = 64;
const LIMIT: usize = 4096;
const MAX_CLIENTS: usize = 16;
const CREATE: i32 = 94;
const DELETE: i32 = 95;
const CAPS: i32 = 12;
const VIF_STATE: i32 = 503;
const P2P_OPTIONS: i32 = 389;

struct Request<'a> {
    parent: bool,
    set: bool,
    kind: i32,
    val: i32,
    len: usize,
    input: &'a [u8],
}

impl<'a> Request<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        let (hdr, input) = data.split_at_checked(12)?;
        let len = u16::from_le_bytes(hdr[2..4].try_into().ok()?) as usize;
        let set = hdr[1] == 1;
        if hdr[0] > 1 || hdr[1] > 1 || len > LIMIT || input.len() != if set { len } else { 0 } {
            return None;
        }
        Some(Self {
            parent: hdr[0] == 0,
            set,
            kind: i32::from_le_bytes(hdr[4..8].try_into().ok()?),
            val: i32::from_le_bytes(hdr[8..12].try_into().ok()?),
            len,
            input,
        })
    }
}

unsafe extern "C" {
    fn oneios_native_awdl_new(
        ctx: *mut c_void,
        mac: *const u8,
        channels: u16,
        infra: u16,
        country: *const u8,
        now: u64,
    ) -> *mut c_void;
    fn oneios_native_awdl_free(core: *mut c_void);
    fn oneios_native_awdl_request(
        core: *mut c_void,
        parent: i32,
        set: i32,
        kind: i32,
        val: *mut i32,
        data: *mut u8,
        len: *mut u32,
        capacity: u32,
        now: u64,
    ) -> i32;
    fn oneios_native_awdl_infra(core: *mut c_void, freq: u16, now: u64);
    fn oneios_native_awdl_timer(core: *mut c_void, now: u64) -> u64;
    fn oneios_native_awdl_output(core: *mut c_void, eth: *mut u8, len: usize, now: u64);
    fn oneios_native_awdl_rx(core: *mut c_void, frame: *const u8, len: usize, tsf: u64, freq: u16, rssi: i8, now: u64);
    fn oneios_native_awdl_done(core: *mut c_void, token: u16, outcome: i32, now: u64);
}

// The station belongs to the native network namespace. Its netdev counters
// cover both directions without touching each packet or waking another thread.
struct StationLoad {
    directory: PathBuf,
    counters: Option<(File, File)>,
    previous: Option<(u64, u64, u64)>,
}

impl StationLoad {
    fn reset(&mut self) {
        self.counters = None;
        self.previous = None;
    }

    fn read_bytes(file: &File) -> Option<u64> {
        let mut buf = [0u8; 32];
        let size = file.read_at(&mut buf, 0).ok()?;
        std::str::from_utf8(&buf[..size]).ok()?.strip_suffix('\n')?.parse().ok()
    }

    fn sample(&mut self) -> Option<(u64, u64)> {
        if self.counters.is_none() {
            let rx = File::open(self.directory.join("rx_bytes")).ok()?;
            let tx = File::open(self.directory.join("tx_bytes")).ok()?;
            self.counters = Some((rx, tx));
        }
        let (rx, tx) = self.counters.as_ref()?;
        Some((Self::read_bytes(rx)?, Self::read_bytes(tx)?))
    }

    fn busy(&mut self, now_us: u64) -> bool {
        let Some((rx, tx)) = self.sample() else {
            self.reset();
            return false;
        };
        let Some((then, old_rx, old_tx)) = self.previous.replace((now_us, rx, tx)) else {
            return false;
        };
        // The nominal interval is 1.049 s. Discard partial or stale samples
        // after an interrupted search and any reset of either counter.
        let elapsed = now_us.saturating_sub(then);
        if !(500_000..=2_000_000).contains(&elapsed) || rx < old_rx || tx < old_tx {
            return false;
        }
        // 2 Mbit/s across the station is one byte per four microseconds.
        (rx - old_rx).saturating_add(tx - old_tx) >= elapsed.div_ceil(4)
    }
}

struct Radio {
    wonder: AwdlSession<PhoneWonder>,
    shared_phy: bool,
    load: StationLoad,
    tap: AwdlTap,
    mac: [u8; 6],
    infra: u16,
    channels: u16,
    completions: Vec<(u16, u8)>,
    peers: Vec<([u8; 6], bool, i8)>,
    events: Vec<Vec<u8>>,
    coex: Arc<RadioCoex>,
}

// C calls these synchronously, exclusively on the worker, with the stable Box<Radio> pointer.
#[unsafe(no_mangle)]
unsafe extern "C" fn native_awdl_radio_start(ctx: *mut Radio, air: *mut u8) -> i32 {
    // SAFETY: start passes the worker's live, exclusively borrowed radio for this callback.
    let radio = unsafe { &mut *ctx };
    let requested = if freq_ok(u32::from(radio.infra)) { radio.infra } else { 5745 };
    let state = radio.wonder.enable(&OwAwdlEnable { enable: 1, freq_mhz: requested, mac: radio.mac, pad: 0 });
    if state.running == 0 {
        return if state.error == 0 { libc::EIO } else { -state.error };
    }
    if state.mac == [0; 6] || state.mac[0] & 1 != 0 {
        radio.wonder.disable();
        return libc::EADDRNOTAVAIL;
    }
    // SAFETY: air is the C core's writable six-byte array, separate from the returned MAC.
    unsafe { std::ptr::copy_nonoverlapping(state.mac.as_ptr(), air, 6) };
    radio.coex.awdl_active.store(true, Ordering::Release);
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn native_awdl_radio_stop(ctx: *mut Radio) {
    // SAFETY: stop runs exclusively on the worker, including during clear before the radio is dropped.
    let radio = unsafe { &mut *ctx };
    radio.wonder.disable();
    radio.load.reset();
    radio.coex.awdl_active.store(false, Ordering::Release);
    radio.completions.clear();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn native_awdl_shared_phy(ctx: *mut Radio) -> i32 {
    // SAFETY: called during core creation with the worker's live boxed radio.
    i32::from(unsafe { (*ctx).shared_phy })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn native_awdl_station_busy(ctx: *mut Radio, now_us: u64) -> i32 {
    // SAFETY: The timer calls synchronously on the worker with its live radio exclusively borrowed.
    let radio = unsafe { &mut *ctx };
    i32::from(radio.load.busy(now_us))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn native_awdl_tune(ctx: *mut Radio, freq: u16, dwell_us: u32) {
    // SAFETY: The worker calls the timer with no outstanding borrows of its boxed radio.
    let radio = unsafe { &mut *ctx };
    if freq_ok(u32::from(freq)) && freq != radio.wonder.active_freq() {
        let _ = radio.wonder.set_channel_with_dwell(freq, dwell_us);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn native_awdl_transmit(
    ctx: *mut Radio,
    frame: *const u8,
    len: usize,
    freq: u16,
    dwell: u64,
    no_ack: i32,
) -> i32 {
    // SAFETY: tx lends the worker's radio exclusively and a separate readable core frame
    // of len bytes for the duration of this synchronous callback.
    let (radio, frame) = unsafe { (&mut *ctx, std::slice::from_raw_parts(frame, len)) };
    let freq = if freq_ok(u32::from(freq)) { freq } else { radio.wonder.active_freq() };
    let hdr = OwAwdlTx { freq_mhz: freq, flags: u16::from(no_ack != 0), stay_us: dwell.min(u32::MAX as u64) as u32 };
    // The shared sender retunes with the slot's remaining dwell and propagates failure.
    let result = radio.wonder.tx(&hdr, frame);
    if let Some(token) = awdl_data_token(frame) {
        // The core marks the frame in flight after returning from this callback.
        radio.completions.push((token, tx_outcome(result)));
        return 0;
    }
    result.err().unwrap_or(0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn native_awdl_deliver(ctx: *mut Radio, frame: *const u8, len: usize) {
    // SAFETY: deliver passes the worker's exclusive radio and the initialized prefix
    // of its own stack buffer, which remains live until this callback returns.
    let (radio, frame) = unsafe { (&mut *ctx, std::slice::from_raw_parts(frame, len)) };
    if link_local_frame(frame) {
        let _ = radio.tap.write_frame(frame);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn native_awdl_peer(ctx: *mut Radio, mac: *const [u8; 6], present: i32, rssi: i8) {
    // SAFETY: peer passes the worker's exclusive radio and a separate six-byte core
    // address. Copy the address before the callback returns.
    let (radio, mac) = unsafe { (&mut *ctx, *mac) };
    radio.peers.push((mac, present != 0, rssi));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn native_awdl_event(ctx: *mut Radio, id: u32, data: *const u8, len: u32) {
    // SAFETY: The worker owns the boxed radio and lends it exclusively to this event callback.
    let radio = unsafe { &mut *ctx };
    if len > 0xff0 || radio.events.len() >= EVENTS_LIMIT {
        return;
    }
    let mut packet = Vec::with_capacity(4 + len as usize);
    packet.extend_from_slice(&id.to_le_bytes());
    if len != 0 {
        // SAFETY: Nonempty events supply len readable bytes until the callback returns.
        packet.extend_from_slice(unsafe { std::slice::from_raw_parts(data, len as usize) });
    }
    radio.events.push(packet);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn native_awdl_log(_: *mut Radio, line: *const c_char) {
    // SAFETY: The core passes a NUL-terminated log line that lives through this callback.
    let line = unsafe { CStr::from_ptr(line) };
    logi!("ikernel: native awdl: {}", line.to_string_lossy());
}

// The core reports a reachable peer only once. A lost rtnetlink ACK must not leave
// discovery stuck until that peer moves out of range and comes back.
#[derive(Default)]
struct PeerRoutes {
    published: BTreeMap<[u8; 6], (u16, i8)>,
    pending: BTreeMap<[u8; 6], (Instant, i8)>,
    handle: u16,
}

impl PeerRoutes {
    fn update(
        &mut self,
        now: Instant,
        changes: impl Iterator<Item = ([u8; 6], bool, i8)>,
        mut install: impl FnMut([u8; 6], bool) -> io::Result<()>,
    ) -> Vec<[u8; 72]> {
        let mut events = Vec::new();
        for (mac, present, rssi) in changes {
            if present {
                if !self.published.contains_key(&mac) {
                    self.pending.insert(mac, (now, rssi));
                }
                continue;
            }
            // An add may have succeeded even if its ACK timed out. Cancel any retry
            // and issue the matching delete, but only withdraw a published peer.
            let pending = self.pending.remove(&mac).is_some();
            let published = self.published.remove(&mac).is_some();
            if pending || published {
                if let Err(error) = install(mac, false) {
                    loge!("ikernel: native awdl: peer neighbor removal failed: {error}");
                }
            }
            if published {
                self.handle = self.handle.wrapping_add(1).max(1);
                events.push(peer_event(mac, self.handle, false, rssi));
            }
        }
        self.pending.retain(|&mac, (due, rssi)| {
            if *due > now {
                return true;
            }
            if let Err(error) = install(mac, true) {
                if *due == now {
                    loge!("ikernel: native awdl: peer neighbor install failed, retrying: {error}");
                }
                *due = now + Duration::from_secs(1);
                return true;
            }
            self.handle = self.handle.wrapping_add(1).max(1);
            self.published.insert(mac, (self.handle, *rssi));
            events.push(peer_event(mac, self.handle, true, *rssi));
            false
        });
        events
    }
}

struct Worker {
    radio: Box<Radio>,
    core: Option<NonNull<c_void>>,
    started: Instant,
    powered: bool,
    country: [u8; 2],
    routes: PeerRoutes,
}

impl Worker {
    fn now(&self) -> u64 {
        self.started.elapsed().as_micros() as u64
    }

    fn clear(&mut self) {
        if let Some(core) = self.core.take() {
            // SAFETY: take removes the worker's sole live core before freeing it. Its boxed
            // radio stays alive through the synchronous shutdown callbacks.
            unsafe { oneios_native_awdl_free(core.as_ptr()) };
        }
    }

    fn update_peers(&mut self) -> Vec<[u8; 72]> {
        let radio = &mut *self.radio;
        self.routes.update(Instant::now(), radio.peers.drain(..), |mac, present| radio.tap.set_peer(mac, present))
    }

    fn station(&mut self, powered: bool, freq: u16) {
        self.powered = powered;
        if !powered {
            self.clear();
        }
        if self.radio.infra != freq {
            self.radio.infra = freq;
            self.radio.load.reset();
            if let Some(core) = self.core {
                // SAFETY: Only the worker accesses this live core, with the radio borrow above finished.
                unsafe { oneios_native_awdl_infra(core.as_ptr(), freq, self.now()) };
            }
        }
    }

    fn request(&mut self, request: Request<'_>) -> Result<(i32, Vec<u8>), i32> {
        let Request { parent, set, kind, mut val, len, input } = request;
        if parent && !set && kind == CAPS {
            let mut caps = vec![0; len.min(12)];
            if let Some(byte) = caps.get_mut(4) {
                *byte = 1;
            }
            return Ok((val, caps));
        }
        if !self.powered {
            return Err(libc::ENETDOWN);
        }
        if parent && set && kind == CREATE {
            if input.len() != 32 || input[..4] != [0; 4] || input[4] & 1 != 0 || input[12..16] != 6u32.to_le_bytes() {
                return Err(libc::EINVAL);
            }
            let mut data = input.to_vec();
            data[4..10].copy_from_slice(&self.radio.mac);
            data[16..].fill(0);
            data[16..21].copy_from_slice(b"awdl0");
            return Ok((val, data));
        }
        if set && kind == DELETE {
            if input.len() != 20 || input[..4] != 1u32.to_le_bytes() || !input[4..].starts_with(b"awdl0\0") {
                return Err(libc::EINVAL);
            }
            self.clear();
            return Ok((val, Vec::new()));
        }
        if parent && !matches!(kind, VIF_STATE | P2P_OPTIONS) {
            return Err(libc::EOPNOTSUPP);
        }
        // The TAP and its AirLink service already exist when wifip2pd enumerates
        // interfaces. It can bind and configure awdl0 without first creating it via en0.
        let now = self.now();
        if self.core.is_none() {
            let radio = &mut *self.radio;
            let mac = radio.mac;
            // SAFETY: new copies the six-byte MAC and two-byte country. The only retained Rust pointer
            // references the worker's boxed radio, which outlives the core (see clear and Drop).
            self.core = NonNull::new(unsafe {
                oneios_native_awdl_new(
                    (radio as *mut Radio).cast(),
                    mac.as_ptr(),
                    radio.channels,
                    radio.infra,
                    self.country.as_ptr(),
                    now,
                )
            });
        }
        let core = self.core.ok_or(libc::ENOMEM)?;
        let mut data = vec![0; len];
        data[..input.len()].copy_from_slice(input);
        let mut written = input.len() as u32;
        // SAFETY: The worker owns the live core. The writable buffer contains written input bytes
        // and the reported capacity is its length. C retains none of these output pointers.
        let rc = unsafe {
            oneios_native_awdl_request(
                core.as_ptr(),
                i32::from(parent),
                i32::from(set),
                kind,
                &mut val,
                data.as_mut_ptr(),
                &mut written,
                len as u32,
                now,
            )
        };
        if rc != 0 {
            return Err(rc);
        }
        data.truncate(if set { 0 } else { written as usize });
        Ok((val, data))
    }

    fn timer(&mut self) -> i32 {
        let Some(core) = self.core else { return -1 };
        let now = self.now();
        for (token, outcome) in self.radio.completions.drain(..) {
            // SAFETY: tx_done updates only core TX state, without borrowing the draining radio.
            // The token and outcome come from the core frame and tx_outcome above.
            unsafe { oneios_native_awdl_done(core.as_ptr(), token, i32::from(outcome), now) };
        }
        // SAFETY: The worker's core is live and the drain has ended before callbacks resume.
        let next = unsafe { oneios_native_awdl_timer(core.as_ptr(), now) };
        if !self.radio.completions.is_empty() {
            return 0;
        }
        if next == u64::MAX {
            return -1;
        }
        next.saturating_sub(self.now()).div_ceil(1000).clamp(1, i32::MAX as u64) as i32
    }

    fn read_tap(&mut self) {
        let mut frame = [0; FRAME_MAX];
        for _ in 0..32 {
            let Ok(n) = self.radio.tap.read_frame(&mut frame) else { break };
            if n == 0 {
                break;
            }
            if !link_local_frame(&frame[..n]) {
                continue;
            }
            // A real TAP packet must be able to wake a suspended passive search.
            // The adapter checks the guest's enabled state before transmission.
            if let Some(core) = self.core {
                // SAFETY: The live core may rewrite the n initialized TAP bytes during this call only.
                unsafe { oneios_native_awdl_output(core.as_ptr(), frame.as_mut_ptr(), n, self.now()) };
            }
        }
    }

    fn read_radio(&mut self) {
        let Some(core) = self.core else { return };
        let mut frame = [0; 8192];
        for _ in 0..32 {
            match self.radio.wonder.recv_once(0, &mut frame) {
                Ok(Some(packet)) => {
                    let Some((OW_AWDL_RX, payload)) = onebridges::wifi::awdl::parse_guest_control(&packet) else {
                        continue;
                    };
                    let Some((hdr, mpdu)) = payload.split_at_checked(OwAwdlRx::SIZE) else { continue };
                    let Some(rx) = OwAwdlRx::parse(hdr) else { continue };
                    let tsf = if rx.flags & OW_AWDL_RX_HAS_TSF != 0 { rx.tsf_us } else { 0 };
                    // SAFETY: The worker owns the core and packet, and rx borrows only the MPDU slice
                    // for the duration of this call.
                    unsafe {
                        oneios_native_awdl_rx(
                            core.as_ptr(),
                            mpdu.as_ptr(),
                            mpdu.len(),
                            tsf,
                            rx.freq_mhz,
                            rx.rssi_dbm,
                            self.now(),
                        );
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    loge!("ikernel: native awdl: Wonder receive failed ({error})");
                    self.clear();
                    break;
                }
            }
        }
    }
}

fn link_local_frame(frame: &[u8]) -> bool {
    let Some(ipv6) = frame.get(14..54).filter(|ip| frame[12..14] == [0x86, 0xdd] && ip[0] >> 4 == 6) else {
        return false;
    };
    let local = |addr: &[u8]| addr[0] == 0xfe && addr[1] & 0xc0 == 0x80;
    let source = &ipv6[8..24];
    let dest = &ipv6[24..40];
    let group = dest[0] == 0xff && dest[1] & 0xf == 2;
    (local(source) && (local(dest) || group)) || (source == [0; 16] && group && ipv6[6] == 58)
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.clear();
    }
}

pub(super) struct AwdlLink {
    pub(super) wake: Arc<OwnedFd>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    path: String,
}

impl AwdlLink {
    pub(super) fn start(
        station: &str,
        scratch: &str,
        mac: [u8; 6],
        country: [u8; 2],
        state: impl Fn() -> (bool, u16) + Send + 'static,
        coex: Arc<RadioCoex>,
        s24_ultra: bool,
    ) -> io::Result<Option<Self>> {
        let Some(ops) = PhoneWonder::open() else { return Ok(None) };
        let mut wonder = AwdlSession::new(ops, station, mac);
        let caps = wonder.probe();
        if caps.capable == 0 {
            return Ok(None);
        }
        let tap = AwdlTap::open(mac)?;
        // SAFETY: eventfd takes only an initial count and flags.
        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The successful eventfd call returned a fresh descriptor, owned here once.
        let wake = Arc::new(unsafe { OwnedFd::from_raw_fd(raw) });
        let stop = Arc::new(AtomicBool::new(false));
        let path = format!("{scratch}/awdl.sock");
        let listener = listen_seqpacket(&path)?;
        let radio = Box::new(Radio {
            wonder,
            shared_phy: s24_ultra,
            load: StationLoad {
                directory: PathBuf::from(format!("/sys/class/net/{station}/statistics")),
                counters: None,
                previous: None,
            },
            tap,
            mac,
            infra: 0,
            channels: (caps.channels_mask & 7) as u16,
            completions: Vec::new(),
            peers: Vec::new(),
            events: Vec::new(),
            coex,
        });
        let (wake_fd, stopping) = (wake.clone(), stop.clone());
        let thread = std::thread::Builder::new().name("ikernel-awdl".into()).spawn(move || {
            let mut worker = Worker {
                radio,
                core: None,
                started: Instant::now(),
                powered: false,
                country,
                routes: PeerRoutes::default(),
            };
            serve(&mut worker, listener, wake_fd, stopping, state);
        });
        match thread {
            Ok(thread) => {
                logi!("ikernel: native awdl: awdl0 TAP and {path} ready");
                Ok(Some(Self { wake, stop, thread: Some(thread), path }))
            }
            Err(error) => {
                let _ = std::fs::remove_file(path);
                Err(error)
            }
        }
    }
}

pub(super) fn wake(fd: RawFd) {
    let one = 1u64;
    // SAFETY: one supplies the full eight-byte eventfd counter for this write.
    unsafe { libc::write(fd, (&raw const one).cast(), size_of::<u64>()) };
}

impl Drop for AwdlLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        wake(self.wake.as_raw_fd());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn pollfd(fd: RawFd) -> libc::pollfd {
    libc::pollfd { fd, events: libc::POLLIN, revents: 0 }
}

fn peer_event(mac: [u8; 6], handle: u16, present: bool, rssi: i8) -> [u8; 72] {
    let mut event = [0; 72];
    event[..4].copy_from_slice(&PEER_PRESENCE.to_le_bytes());
    event[4..10].copy_from_slice(&mac);
    event[10..12].copy_from_slice(&handle.to_le_bytes());
    event[12..16].copy_from_slice(&u32::from(!present).to_le_bytes());
    event[16..20].copy_from_slice(&i32::from(rssi).to_le_bytes());
    event[20..24].copy_from_slice(&(if present { 100i32 } else { 0 }).to_le_bytes());
    event
}

fn send_packet(fd: RawFd, packet: &[u8]) -> io::Result<()> {
    let sent = xh_core::fd::retry(|| {
        // SAFETY: send reads at most the supplied slice length and does not retain the pointer.
        unsafe { libc::send(fd, packet.as_ptr().cast(), packet.len(), libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) }
    })?;
    if sent != packet.len() as isize {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(())
}

// The guest opens this stream once per AirLink monitor. Closing it on EAGAIN
// silently loses all subsequent peer and service events until the next open.
struct Subscriber {
    fd: OwnedFd,
    pending: VecDeque<Box<[u8]>>,
}

impl Subscriber {
    fn pollfd(&self) -> libc::pollfd {
        let mut poll = pollfd(self.fd.as_raw_fd());
        if !self.pending.is_empty() {
            poll.events |= libc::POLLOUT;
        }
        poll
    }

    fn ready(&mut self, revents: i16) -> bool {
        // After the handshake the stream is unidirectional.
        if revents & !libc::POLLOUT != 0 {
            return false;
        }
        if revents & libc::POLLOUT != 0 {
            while let Some(packet) = self.pending.front() {
                if let Err(error) = send_packet(self.fd.as_raw_fd(), packet) {
                    return error.kind() == io::ErrorKind::WouldBlock;
                }
                self.pending.pop_front();
            }
        }
        true
    }

    fn event(&mut self, packet: &[u8]) -> bool {
        if self.pending.is_empty() {
            match send_packet(self.fd.as_raw_fd(), packet) {
                Ok(()) => return true,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return false,
            }
        }
        // A sync notification tells the reader to query the current state.
        if packet == SYNC_STATE_CHANGED.to_le_bytes() && self.pending.iter().any(|p| p.as_ref() == packet) {
            return true;
        }
        if packet.starts_with(&PEER_PRESENCE.to_le_bytes()) && packet[12] == 1 {
            // A departed peer cannot supply queued services. If its arrival
            // never reached this reader, cancel that pair of transitions.
            let mut unseen = false;
            self.pending.retain(|p| {
                if p.get(4..10) != Some(&packet[4..10]) {
                    return true;
                }
                if p.starts_with(&PEER_PRESENCE.to_le_bytes()) && p[12] == 0 {
                    unseen = true;
                    return false;
                }
                !p.starts_with(&ACTION_FRAME_RX.to_le_bytes())
            });
            if unseen {
                return true;
            }
        }
        // Preserve the control state (at most 32 previous peers, 32 current,
        // one sync). Prefer fresh service frames over stale retransmissions.
        if self.pending.len() >= EVENTS_LIMIT {
            if let Some(i) = self.pending.iter().position(|p| p.starts_with(&ACTION_FRAME_RX.to_le_bytes())) {
                self.pending.remove(i);
            } else if packet.starts_with(&ACTION_FRAME_RX.to_le_bytes()) {
                return true;
            }
        }
        self.pending.push_back(packet.into());
        true
    }
}

fn send_events(subscribers: &mut Vec<Subscriber>, worker: &mut Worker) {
    for event in worker.update_peers() {
        subscribers.retain_mut(|s| s.event(&event));
    }
    for event in worker.radio.events.drain(..) {
        subscribers.retain_mut(|s| s.event(&event));
    }
}

fn serve(
    worker: &mut Worker,
    listener: OwnedFd,
    wake: Arc<OwnedFd>,
    stop: Arc<AtomicBool>,
    state: impl Fn() -> (bool, u16),
) {
    let mut clients = Vec::<(OwnedFd, Instant)>::with_capacity(MAX_CLIENTS);
    let mut subscribers = Vec::<Subscriber>::new();
    let mut fds = Vec::with_capacity(4 + MAX_CLIENTS);
    while !stop.load(Ordering::Acquire) {
        let (powered, freq) = state();
        worker.station(powered, freq);
        let timeout = worker.timer();
        send_events(&mut subscribers, worker);
        let timeout = clients
            .iter()
            .map(|(_, expires)| expires)
            .chain(worker.routes.pending.values().map(|(due, _)| due))
            .min()
            .map_or(timeout, |expires| {
                let due =
                    expires.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000).min(i32::MAX as u128)
                        as i32;
                if timeout < 0 {
                    due
                } else {
                    timeout.min(due)
                }
            });
        fds.clear();
        fds.extend([
            pollfd(wake.as_raw_fd()),
            pollfd(listener.as_raw_fd()),
            pollfd(worker.radio.tap.as_raw_fd()),
            pollfd(worker.radio.wonder.rx_handle().unwrap_or(-1)),
        ]);
        fds.extend(clients.iter().map(|(fd, _)| pollfd(fd.as_raw_fd())));
        fds.extend(subscribers.iter().map(Subscriber::pollfd));
        if let Err(error) = xh_core::fd::poll_slice(&mut fds, timeout, false) {
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            loge!("ikernel: native awdl: poll failed: {error}");
            break;
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        if fds[0].revents != 0 {
            let mut count = 0u64;
            // SAFETY: count is writable for the full eventfd counter and wake owns the descriptor.
            unsafe { libc::read(wake.as_raw_fd(), (&raw mut count).cast(), size_of::<u64>()) };
            let (powered, freq) = state();
            worker.station(powered, freq);
        }
        if fds[2].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            loge!("ikernel: native awdl: TAP became unavailable");
            break;
        }
        if fds[2].revents & libc::POLLIN != 0 {
            worker.read_tap();
        }
        if fds[3].revents != 0 {
            worker.read_radio();
        }
        let now = Instant::now();
        let (ready, subscriptions) = fds[4..].split_at(clients.len());
        let mut subscriptions = subscriptions.iter();
        subscribers.retain_mut(|s| subscriptions.next().is_some_and(|p| s.ready(p.revents)));
        send_events(&mut subscribers, worker);
        for (index, poll) in ready.iter().enumerate().rev() {
            if poll.revents & libc::POLLIN != 0 {
                let (fd, _) = clients.swap_remove(index);
                if let Some(subscriber) = respond(fd, worker) {
                    subscribers.push(subscriber);
                }
                send_events(&mut subscribers, worker);
            } else if poll.revents != 0 || clients[index].1 <= now {
                clients.swap_remove(index);
            }
        }
        if fds[1].revents & libc::POLLIN != 0 {
            for _ in 0..MAX_CLIENTS {
                // SAFETY: The listener is live and paired null pointers discard the peer address.
                let fd = unsafe {
                    libc::accept4(
                        listener.as_raw_fd(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                    )
                };
                if fd < 0 {
                    break;
                }
                // SAFETY: accept4 returned a fresh nonnegative descriptor with no other owner.
                let fd = unsafe { OwnedFd::from_raw_fd(fd) };
                if clients.len() + subscribers.len() < MAX_CLIENTS {
                    clients.push((fd, now + std::time::Duration::from_secs(2)));
                }
            }
        }
    }
}

fn respond(fd: OwnedFd, worker: &mut Worker) -> Option<Subscriber> {
    let mut data = [0u8; 8 + 12 + LIMIT];
    // SAFETY: data is writable for its full length. Check the MSG_TRUNC result before slicing.
    let n = unsafe {
        libc::recv(fd.as_raw_fd(), data.as_mut_ptr().cast(), data.len(), libc::MSG_TRUNC | libc::MSG_DONTWAIT)
    };
    if n < 8 || n as usize > data.len() {
        return None;
    }
    let op = u16::from_le_bytes(data[..2].try_into().unwrap());
    if op == SUBSCRIBE && n == 8 {
        return subscribe(fd, &data[4..8], &worker.routes.published);
    }
    if op != OP {
        return None;
    }
    let request = Request::parse(&data[8..n as usize]);
    let result = request.ok_or(libc::EINVAL).and_then(|req| worker.request(req));
    let mut reply = Vec::with_capacity(16 + LIMIT);
    reply.extend_from_slice(&(OP | CTL_REPLY).to_le_bytes());
    reply.extend_from_slice(&[0; 2]);
    reply.extend_from_slice(&data[4..8]);
    match result {
        Ok((val, body)) => {
            reply.extend_from_slice(&0i32.to_le_bytes());
            reply.extend_from_slice(&val.to_le_bytes());
            reply.extend_from_slice(&body);
        }
        Err(error) => reply.extend_from_slice(&(-error).to_le_bytes()),
    }
    let _ = send_packet(fd.as_raw_fd(), &reply);
    None
}

fn subscribe(fd: OwnedFd, seq: &[u8], peers: &BTreeMap<[u8; 6], (u16, i8)>) -> Option<Subscriber> {
    let mut ack = [0; 12];
    ack[..2].copy_from_slice(&(SUBSCRIBE | CTL_REPLY).to_le_bytes());
    ack[4..8].copy_from_slice(seq);
    send_packet(fd.as_raw_fd(), &ack).ok()?;
    let mut sub = Subscriber { fd, pending: VecDeque::new() };
    let live = sub.event(&SYNC_STATE_CHANGED.to_le_bytes())
        && peers.iter().all(|(&mac, &(handle, rssi))| sub.event(&peer_event(mac, handle, true, rssi)));
    live.then_some(sub)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn awdl_station_transfer_uses_counter_deltas_and_recovers_from_resets() {
        let directory = std::env::temp_dir().join(format!("oneios-awdl-load-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let rx = directory.join("rx_bytes");
        let tx = directory.join("tx_bytes");
        let mut load = StationLoad { directory, counters: None, previous: None };
        assert!(!load.busy(0));
        std::fs::write(&rx, "5000000000\n").unwrap();
        std::fs::write(&tx, "100000\n").unwrap();
        assert!(!load.busy(1_000_000));
        std::fs::write(&rx, "5000262144\n").unwrap();
        assert!(load.busy(2_048_576));
        assert!(!load.busy(3_048_576));
        std::fs::write(&tx, "349999\n").unwrap();
        assert!(!load.busy(4_048_576));
        std::fs::write(&tx, "600000\n").unwrap();
        assert!(load.busy(5_048_576));
        std::fs::write(&rx, "0\n").unwrap();
        std::fs::write(&tx, "900000\n").unwrap();
        assert!(!load.busy(6_048_576));
        std::fs::write(&rx, "4000000\n").unwrap();
        assert!(!load.busy(11_048_576));
        std::fs::write(&rx, "incomplete").unwrap();
        assert!(!load.busy(12_048_576));
        std::fs::write(&rx, "5000000\n").unwrap();
        assert!(!load.busy(13_048_576));
        std::fs::write(&rx, "5130000\n").unwrap();
        std::fs::write(&tx, "1030000\n").unwrap();
        assert!(load.busy(14_048_576));
        load.reset();
        std::fs::write(&rx, "6000000\n").unwrap();
        assert!(!load.busy(15_048_576));
        std::fs::remove_dir_all(load.directory).unwrap();
    }

    #[test]
    fn peer_route_retries_before_publication_and_cancels_on_loss() {
        let mut routes = PeerRoutes::default();
        let now = Instant::now();
        let mac = [2, 3, 4, 5, 6, 7];
        let found = [(mac, true, -42)];
        let lost = [(mac, false, -50)];
        let timeout = |_, _| Err(io::Error::from(io::ErrorKind::TimedOut));
        assert!(routes.update(now, found.into_iter(), timeout).is_empty());
        assert!(routes.published.is_empty());
        assert!(routes.update(now, std::iter::empty(), |_, _| panic!("early retry")).is_empty());
        let later = now + Duration::from_secs(1);
        let events = routes.update(later, std::iter::empty(), |addr, present| {
            assert_eq!((addr, present), (mac, true));
            Ok(())
        });
        assert_eq!(events, [peer_event(mac, 1, true, -42)]);
        assert_eq!(routes.published[&mac], (1, -42));
        assert!(routes.update(later, found.into_iter(), |_, _| panic!("duplicate")).is_empty());
        let events = routes.update(later, lost.into_iter(), |_, _| Ok(()));
        assert_eq!(events, [peer_event(mac, 2, false, -50)]);
        assert!(routes.update(later, found.into_iter(), timeout).is_empty());
        let mut deleted = false;
        assert!(routes
            .update(later + Duration::from_secs(1), lost.into_iter(), |addr, present| {
                assert_eq!((addr, present), (mac, false));
                deleted = true;
                Ok(())
            })
            .is_empty());
        assert!(deleted && routes.pending.is_empty() && routes.published.is_empty());
    }

    #[test]
    fn awdl_control_validates_direction_and_exact_packet_length() {
        let mut request = [0; 32];
        request[0] = 1;
        request[1] = 1;
        request[2..4].copy_from_slice(&20u16.to_le_bytes());
        request[4..8].copy_from_slice(&VIF_STATE.to_le_bytes());
        request[8..12].copy_from_slice(&(-7i32).to_le_bytes());
        let parsed = Request::parse(&request).unwrap();
        assert!(!parsed.parent && parsed.set);
        assert_eq!((parsed.kind, parsed.val, parsed.input.len()), (VIF_STATE, -7, 20));
        assert!(Request::parse(&request[..31]).is_none());
        request[1] = 0;
        assert!(Request::parse(&request).is_none());
        assert_eq!(Request::parse(&request[..12]).unwrap().len, 20);
        request[0] = 2;
        assert!(Request::parse(&request[..12]).is_none());
    }

    fn send_buffer(send: &OwnedFd, bytes: i32) {
        // SAFETY: setsockopt reads the live integer for the size of that integer.
        let rc = unsafe {
            libc::setsockopt(
                send.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const bytes).cast(),
                size_of_val(&bytes) as _,
            )
        };
        assert_eq!(rc, 0);
    }

    #[test]
    fn event_subscription_survives_pressure_while_replaying_peer_table() {
        use std::os::fd::AsFd;

        let (send, recv) = xh_core::fd::socket_pair(libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC).unwrap();
        send_buffer(&send, 1024);
        let peers = (1..=32u8).map(|n| ([2, 0, 0, 0, 0, n], (u16::from(n), -42))).collect();
        let mut sub = subscribe(send, &3u32.to_le_bytes(), &peers).unwrap();
        assert!(!sub.pending.is_empty());
        assert_ne!(sub.pollfd().events & libc::POLLOUT, 0);
        let delivered = 2 + peers.len() - sub.pending.len();
        let mut data = [0; 72];
        let mut receive = || {
            let packet = xh_core::fd::recv_with_fds(recv.as_fd(), &mut data, 0, libc::MSG_DONTWAIT).unwrap();
            assert!(!packet.truncated);
            data[..packet.length].to_vec()
        };
        let mut packets: Vec<_> = (0..delivered).map(|_| receive()).collect();
        send_buffer(&sub.fd, 65536);
        let ready = xh_core::fd::poll_one(sub.fd.as_fd(), sub.pollfd().events, 0, true).unwrap();
        assert_ne!(ready & libc::POLLOUT, 0);
        assert!(sub.ready(ready));
        assert_eq!(sub.pollfd().events, libc::POLLIN);
        let loss = peer_event([2, 0, 0, 0, 0, 32], 33, false, -50);
        assert!(sub.event(&loss));
        packets.extend((delivered..3 + peers.len()).map(|_| receive()));
        assert_eq!(packets[0], [18, 128, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(packets[1], SYNC_STATE_CHANGED.to_le_bytes());
        for ((&mac, &(handle, rssi)), packet) in peers.iter().zip(&packets[2..]) {
            assert_eq!(packet.as_slice(), peer_event(mac, handle, true, rssi));
        }
        assert_eq!(packets.last().unwrap().as_slice(), loss);
        drop(recv);
        assert!(!sub.event(&loss));
    }

    #[test]
    fn deferred_actions_keep_control_and_drop_departed_peer() {
        let (fd, _recv) = xh_core::fd::socket_pair(libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC).unwrap();
        let sync = SYNC_STATE_CHANGED.to_le_bytes();
        let mut sub = Subscriber { fd, pending: VecDeque::from([Box::<[u8]>::from(sync)]) };
        let mac = [2, 0, 0, 0, 0, 4];
        let admitted = peer_event(mac, 4, true, -40);
        let retired = peer_event(mac, 5, false, -40);
        let mut service = [0u8; 12];
        service[..4].copy_from_slice(&ACTION_FRAME_RX.to_le_bytes());
        service[4..10].copy_from_slice(&mac);
        assert!(sub.event(&admitted));
        for n in 0..(EVENTS_LIMIT * 2) {
            service[10..12].copy_from_slice(&(n as u16).to_le_bytes());
            assert!(sub.event(&service));
            assert!(sub.event(&sync));
        }
        assert_eq!(sub.pending.len(), EVENTS_LIMIT);
        assert_eq!(sub.pending[0].as_ref(), sync);
        assert_eq!(sub.pending[1].as_ref(), admitted);
        assert_eq!(sub.pending.back().unwrap().as_ref(), service);
        assert!(sub.event(&retired));
        assert_eq!(sub.pending.len(), 1);
        assert!(sub.event(&retired)); // A loss already visible to this reader must be delivered.
        assert_eq!(sub.pending[1].as_ref(), retired);
        assert!(!sub.ready(libc::POLLHUP));
    }

    #[test]
    fn event_subscription_acks_then_replays_route_ready_peers() {
        use std::os::fd::AsFd;

        let (send, recv) = xh_core::fd::socket_pair(libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC).unwrap();
        let addr = [2, 4, 6, 8, 10, 12];
        let peers = BTreeMap::from([(addr, (5, -42))]);
        let _sub = subscribe(send, &3u32.to_le_bytes(), &peers).unwrap();
        let mut data = [0; 72];
        let mut receive = || {
            let packet = xh_core::fd::recv_with_fds(recv.as_fd(), &mut data, 0, libc::MSG_DONTWAIT).unwrap();
            assert!(!packet.truncated);
            data[..packet.length].to_vec()
        };
        assert_eq!(receive(), [18, 128, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(receive(), SYNC_STATE_CHANGED.to_le_bytes());
        let event = receive();
        assert_eq!(event.len(), 72);
        assert_eq!(&event[4..12], &[2, 4, 6, 8, 10, 12, 5, 0]);
        assert_eq!(&event[12..16], &0u32.to_le_bytes());
        assert_eq!(&event[16..20], &(-42i32).to_le_bytes());
    }

    #[test]
    fn awdl_data_admits_scoped_ipv6_and_neighbor_discovery() {
        let mut frame = [0u8; 54];
        frame[12..14].copy_from_slice(&[0x86, 0xdd]);
        frame[14] = 0x60;
        frame[22..24].copy_from_slice(&[0xfe, 0x80]);
        frame[38..40].copy_from_slice(&[0xff, 2]);
        assert!(link_local_frame(&frame));
        frame[22..24].fill(0);
        assert!(!link_local_frame(&frame));
        frame[20] = 58;
        assert!(link_local_frame(&frame));
        frame[39] = 5;
        assert!(!link_local_frame(&frame));
        assert!(!link_local_frame(&frame[..53]));
    }
}
