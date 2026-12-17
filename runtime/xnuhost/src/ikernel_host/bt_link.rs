// SPDX-License-Identifier: MIT
//! Host Bluetooth HCI link for `ikernel` (`<scratch>/bt.sock`, `SOCK_STREAM`, raw H4 framing).
//!
//! Reuses OneiOS's [`onebridges::bt`] HAL bridge (`hci_hidl` for HIDL 1.0/1.1 on Galaxy S24 Ultra and AIDL
//! `android.hardware.bluetooth.IBluetoothHci/default` on newer Android/Exynos devices; `hci_sim` in host tests).
//!
//! Wire protocol over `<scratch>/bt.sock`:
//! - Standard Bluetooth H4 packets in both directions:
//!   - `0x01` HCI Command: `[0x01, op_lo, op_hi, param_len, params...]` (guest -> host)
//!   - `0x02` HCI ACL Data: `[0x02, hdr_lo, hdr_hi, len_lo, len_hi, data...]` (bidirectional)
//!   - `0x03` HCI SCO Data: `[0x03, hdr_lo, hdr_hi, len, data...]` (bidirectional)
//!   - `0x04` HCI Event: `[0x04, code, param_len, params...]` (host -> guest)
//!   - `0x05` HCI ISO Data: `[0x05, hdr_lo, hdr_hi, len_lo, len_hi (14-bit), data...]` (bidirectional)
//!
//! Lifecycle guarantees (the way back to One UI always works):
//! - The Android Bluetooth HAL is opened lazily when `ikernel` connects (never held idle before `bluetoothd` needs it).
//! - An internal `HCI_Reset` (`0x0c03`) is sent on client open (its Command Complete is swallowed internally so the
//!   guest starts on a clean controller) and on client disconnect (stopping active LE scans/advertising/links) before
//!   closing the HAL.
//! - Reconnects cleanly if `bluetoothd` restarts; `stop()` / `Drop` wakes the poll loop via eventfd, closes the HAL so
//!   One UI regains Bluetooth immediately, and unlinks `bt.sock` and `bt.mac`.

use std::collections::{HashSet, VecDeque};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use onebridges::bt::hci::{self, Hci, HciFactory, HciState, H4_ACL, H4_COMMAND, H4_EVENT, H4_ISO, H4_SCO};
use onebridges::bt::{hci_hidl, hci_sim};
use xh_core::{loge, logi};

/// Samsung Galaxy S24 Ultra BD_ADDR file (18 bytes: ASCII MAC + NUL).
pub const DEFAULT_ADDR_PATH: &str = "/mnt/vendor/efs/bluetooth/bt_addr";
/// Deterministic locally-administered fallback BD_ADDR when the EFS file is absent.
pub const FALLBACK_BT_MAC: [u8; 6] = [0x02, 0xd2, 0x7a, 0x00, 0x00, 0x02];
/// Standard HCI Reset command payload (OGF 0x03, OCF 0x0003, 0 parameter bytes).
pub const HCI_RESET_CMD: [u8; 3] = [0x03, 0x0c, 0x00];
/// Maximum accepted H4 frame length (indicator + header + payload).
pub const H4_MAX_FRAME: usize = 4096;
/// Maximum queued controller->guest frames before oldest is dropped (protects host memory if guest stalls).
const RX_QUEUE_MAX: usize = 512;
const INIT_TRACE_MAX: usize = 16;
const DEFAULT_OPEN_TIMEOUT_MS: u64 = 15_000;
const RESET_WAIT_MS: u64 = 1_500;
const CLOSE_RESET_WAIT_MS: u64 = 250;

/// Header length (including the 1-byte H4 indicator) for a given packet indicator, or `0` if invalid.
pub const fn h4_header_len(kind: u8) -> usize {
    match kind {
        H4_COMMAND | H4_SCO => 4,
        H4_ACL | H4_ISO => 5,
        H4_EVENT => 3,
        _ => 0,
    }
}

/// Payload length encoded in an H4 packet header `hdr` (which starts with the H4 indicator byte).
pub fn h4_payload_len(hdr: &[u8]) -> Option<usize> {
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

/// Encodes one `(kind, payload)` pair into a wire H4 frame.
pub fn encode_h4(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + payload.len());
    out.push(kind);
    out.extend_from_slice(payload);
    out
}

/// Why the H4 parser discarded the current frame and resynchronized.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum H4FrameError {
    InvalidHeader,
    TooLarge,
}

/// Incremental H4 byte-stream parser (handles arbitrary TCP/Unix stream splits and coalesced frames).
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

    /// Pushes one byte. Returns `Ok(Some((kind, payload)))` when a full H4 frame completes,
    /// `Ok(None)` when more bytes are needed, or the reason for resynchronizing.
    pub fn push(&mut self, byte: u8) -> Result<Option<(u8, Vec<u8>)>, H4FrameError> {
        if self.buf.is_empty() {
            let hlen = h4_header_len(byte);
            if hlen == 0 {
                return Err(H4FrameError::InvalidHeader);
            }
            self.header_len = hlen;
            self.total_len = hlen;
        }
        self.buf.push(byte);
        if self.buf.len() == self.header_len {
            let Some(plen) = h4_payload_len(&self.buf) else {
                self.reset();
                return Err(H4FrameError::InvalidHeader);
            };
            let total = self.header_len.saturating_add(plen);
            if total > H4_MAX_FRAME {
                self.reset();
                return Err(H4FrameError::TooLarge);
            }
            self.total_len = total;
        }
        if self.buf.len() == self.total_len {
            let kind = self.buf[0];
            let payload = self.buf[1..].to_vec();
            self.reset();
            return Ok(Some((kind, payload)));
        }
        Ok(None)
    }

    /// Feeds a slice of bytes, returning `(completed_frames, dropped_invalid_bytes)`.
    pub fn feed(&mut self, bytes: &[u8]) -> (Vec<(u8, Vec<u8>)>, usize) {
        let mut frames = Vec::new();
        let mut errors = 0usize;
        for &b in bytes {
            match self.push(b) {
                Ok(Some(frame)) => frames.push(frame),
                Ok(None) => {}
                Err(_) => errors += 1,
            }
        }
        (frames, errors)
    }
}

/// Configuration for [`BtServer`].
#[derive(Clone, Debug)]
pub struct BtConfig {
    /// Host-side Unix stream socket path (typically `<scratch>/bt.sock`).
    pub socket_path: String,
    /// Optional 6-byte raw MAC file written beside `socket_path` (`<scratch>/bt.mac`) so `ikernel`
    /// publishes the phone's real `local-mac-address` in `IODeviceTree:/bluetooth`.
    pub mac_file_path: Option<String>,
    /// Timeout waiting for Android BT HAL `initializationComplete` (ms).
    pub open_timeout_ms: u64,
    /// Send an internal `HCI_Reset` (`0x0c03`) on client connect before handing off to the guest.
    pub reset_on_open: bool,
    coex: Option<Arc<RadioCoex>>,
}

#[derive(Debug, Default)]
pub(super) struct RadioCoex {
    pub(super) infra: std::sync::atomic::AtomicU16,
    pub(super) awdl_active: AtomicBool,
}

unsafe extern "C" {
    fn oneios_native_bt_coex(active: i32, infra: u32, opcode: u16, params: *mut u8, length: u32);
}

impl RadioCoex {
    fn shape(&self, packet: &mut [u8]) {
        let [lo, hi, length, params @ ..] = packet else { return };
        let opcode = u16::from_le_bytes([*lo, *hi]);
        if !matches!(opcode, 0x200b | 0x2041) || usize::from(*length) != params.len() {
            return;
        }
        let active = self.awdl_active.load(Ordering::Acquire);
        let infra = self.infra.load(Ordering::Acquire);
        // SAFETY: The length matches the exclusive parameter slice. The C helper edits it in place
        // and retains no pointer.
        unsafe {
            oneios_native_bt_coex(i32::from(active), u32::from(infra), opcode, params.as_mut_ptr(), u32::from(*length))
        };
    }
}

impl BtConfig {
    pub fn new(socket_path: String) -> Self {
        let mac_file_path = Path::new(&socket_path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("bt.mac").display().to_string());
        Self { socket_path, mac_file_path, open_timeout_ms: DEFAULT_OPEN_TIMEOUT_MS, reset_on_open: true, coex: None }
    }
}

fn mac_text(a: &[u8; 6]) -> String {
    a.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

fn format_cmd_tag(kind: u8, payload: &[u8]) -> String {
    match kind {
        H4_COMMAND if payload.len() >= 2 => format!("{:04x}", u16::from_le_bytes([payload[0], payload[1]])),
        H4_ACL if payload.len() >= 2 => {
            format!("acl:{:04x}({})", u16::from_le_bytes([payload[0], payload[1]]) & 0x0fff, payload.len())
        }
        _ => format!("t{kind}({})", payload.len()),
    }
}

fn format_ev_tag(kind: u8, packet: &[u8]) -> String {
    match kind {
        H4_EVENT if packet.len() >= 6 && packet[0] == 0x0e => {
            let op = u16::from_le_bytes([packet[3], packet[4]]);
            format!("cc:{op:04x}={:02x}", packet[5])
        }
        H4_EVENT if packet.len() >= 6 && packet[0] == 0x0f => {
            let op = u16::from_le_bytes([packet[4], packet[5]]);
            format!("cs:{op:04x}={:02x}", packet[2])
        }
        H4_EVENT if packet.len() >= 3 && packet[0] == 0x3e => format!("le:{:02x}", packet[2]),
        H4_EVENT if !packet.is_empty() => format!("ev:{:02x}", packet[0]),
        H4_ACL if packet.len() >= 2 => {
            format!("acl:{:04x}({})", u16::from_le_bytes([packet[0], packet[1]]) & 0x0fff, packet.len())
        }
        _ => format!("t{kind}({})", packet.len()),
    }
}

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
    // SAFETY: unlinks stale socket path and creates/binds/listens on AF_UNIX SOCK_STREAM.
    unsafe {
        let _ = libc::unlink(cpath.as_ptr());
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len()) as libc::socklen_t;
        if libc::bind(owned.as_raw_fd(), (&raw const addr).cast(), len) != 0 || libc::listen(owned.as_raw_fd(), 4) != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(owned)
    }
}

fn same_uid(fd: RawFd) -> bool {
    // SAFETY: getsockopt(SO_PEERCRED) fills ucred with the peer's credentials.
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
    // SAFETY: fd was just returned by eventfd(2) and is exclusively owned here.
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

fn write_all_fd(fd: RawFd, stop_fd: RawFd, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        // SAFETY: non-blocking send on an open stream socket.
        let n = unsafe { libc::send(fd, data.as_ptr().cast(), data.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                let mut fds = [
                    libc::pollfd { fd, events: libc::POLLOUT, revents: 0 },
                    libc::pollfd { fd: stop_fd, events: libc::POLLIN, revents: 0 },
                ];
                // SAFETY: waits for socket capacity or server stop, whichever occurs first.
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if (ready > 0 && fds[1].revents == 0 && fds[0].revents == libc::POLLOUT)
                    || (ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted)
                {
                    continue;
                }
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

fn write_mac_file(path: &str, mac: [u8; 6]) {
    if let Err(e) = std::fs::write(path, mac) {
        loge!("ikernel: bt: cannot write {}: {}", path, e);
    }
}

/// Active `<scratch>/bt.sock` listener backed by [`onebridges::bt`].
pub struct BtServer {
    cfg: BtConfig,
    address: [u8; 6],
    stop: OwnedFd,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl BtServer {
    /// Probes the phone's Bluetooth HAL (HIDL 1.1/1.0 or AIDL) — or uses the in-process simulator when
    /// `use_sim` is true — and starts listening on `socket_path`. Returns `None` when no HAL is available.
    pub(super) fn start(socket_path: String, use_sim: bool, coex: Option<Arc<RadioCoex>>) -> Option<Self> {
        let mut cfg = BtConfig::new(socket_path);
        if use_sim {
            let address = FALLBACK_BT_MAC;
            hci_sim::set_address(address);
            return Self::start_with(cfg, hci_sim::open_sim, address, "sim");
        }
        cfg.coex = coex;
        let hal = hci_hidl::probe();
        if hal <= 0 {
            logi!("ikernel: bt: off (no Bluetooth HAL registered; probe={})", hal);
            return None;
        }
        let label = match hal {
            11 => "HAL 1.1",
            10 => "HAL 1.0",
            hci_hidl::PROBE_AIDL => "HAL AIDL",
            _ => "HAL",
        };
        let from_efs = hci::bt_address(DEFAULT_ADDR_PATH);
        let address = from_efs.unwrap_or(FALLBACK_BT_MAC);
        if from_efs.is_none() {
            logi!("ikernel: bt: {} not read; using fallback address {}", DEFAULT_ADDR_PATH, mac_text(&address));
        }
        Self::start_with(cfg, hci_hidl::open_hidl, address, label)
    }

    /// Starts listening with an explicit [`HciFactory`] and BD_ADDR (used by [`Self::start`] and unit tests).
    pub fn start_with(
        cfg: BtConfig,
        factory: HciFactory,
        address: [u8; 6],
        backend_label: &'static str,
    ) -> Option<Self> {
        let listener = match bind_stream(&cfg.socket_path) {
            Ok(fd) => fd,
            Err(e) => {
                loge!("ikernel: bt: cannot listen on {}: {}", cfg.socket_path, e);
                return None;
            }
        };
        let stop = match make_eventfd() {
            Ok(fd) => fd,
            Err(e) => {
                loge!("ikernel: bt: eventfd: {}", e);
                return None;
            }
        };
        let Ok(stop_rx) = stop.try_clone() else {
            return None;
        };
        if let Some(mac_path) = &cfg.mac_file_path {
            write_mac_file(mac_path, address);
        }
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_t = stopped.clone();
        let cfg_t = cfg.clone();
        logi!(
            "ikernel: bt: listening on {} ({}, address {}); HAL opened lazily on client connect",
            cfg.socket_path,
            backend_label,
            mac_text(&address)
        );
        let thread = std::thread::Builder::new()
            .name("xh-ik-bt".into())
            .spawn(move || serve_loop(listener, stop_rx, stopped_t, factory, cfg_t))
            .map_err(|e| loge!("ikernel: bt: worker thread: {}", e))
            .ok()?;
        Some(Self { cfg, address, stop, stopped, thread: Some(thread) })
    }

    /// The Bluetooth controller BD_ADDR advertised to `ikernel`.
    pub fn address(&self) -> [u8; 6] {
        self.address
    }

    /// Stops the listener, closes any active HAL session so One UI regains Bluetooth immediately,
    /// and removes the socket and MAC files. Safe to call more than once.
    pub fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        wake_eventfd(self.stop.as_raw_fd());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Ok(cpath) = CString::new(self.cfg.socket_path.as_str()) {
            // SAFETY: unlinks our socket path on shutdown.
            unsafe { libc::unlink(cpath.as_ptr()) };
        }
        if let Some(mac_path) = &self.cfg.mac_file_path {
            let _ = std::fs::remove_file(mac_path);
        }
    }
}

impl Drop for BtServer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct PeerShared {
    state: HciState,
    accepting_rx: bool,
    swallow_reset: bool,
    reset_done: bool,
    active_handles: HashSet<u16>,
    rx_queue: VecDeque<Vec<u8>>,
    rx_dropped: u64,
    pre_reset_dropped: u64,
    diag_acl_dropped: u64,
    first_diag_acl: Option<(u16, usize)>,
    ev_trace: Vec<String>,
}

impl Default for PeerShared {
    fn default() -> Self {
        Self {
            state: HciState::Off,
            accepting_rx: false,
            swallow_reset: false,
            reset_done: false,
            active_handles: HashSet::new(),
            rx_queue: VecDeque::new(),
            rx_dropped: 0,
            pre_reset_dropped: 0,
            diag_acl_dropped: 0,
            first_diag_acl: None,
            ev_trace: Vec::new(),
        }
    }
}

fn serve_loop(listener: OwnedFd, stop: OwnedFd, stopped: Arc<AtomicBool>, factory: HciFactory, cfg: BtConfig) {
    while !stopped.load(Ordering::Acquire) {
        let mut fds = [
            libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: blocks in poll(2) until a guest client connects or stop fires.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if r <= 0 {
            continue;
        }
        if fds[1].revents != 0 || stopped.load(Ordering::Acquire) {
            break;
        }
        // SAFETY: accepts one SOCK_STREAM peer with SOCK_CLOEXEC.
        let peer_fd = unsafe {
            libc::accept4(listener.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC)
        };
        if peer_fd < 0 {
            continue;
        }
        // SAFETY: fresh descriptor owned by this function.
        let peer = unsafe { OwnedFd::from_raw_fd(peer_fd) };
        if !same_uid(peer.as_raw_fd()) {
            continue;
        }
        serve_peer(peer, &stop, &stopped, factory, &cfg);
    }
    logi!("ikernel: bt: stopped ({})", cfg.socket_path);
}

fn wait_for_peer_event(wake_fd: RawFd, stop_fd: RawFd, deadline: Instant) -> bool {
    let mut fds = [
        libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: stop_fd, events: libc::POLLIN, revents: 0 },
    ];
    loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        let timeout = rem.as_millis().saturating_add(1).min(i32::MAX as u128) as i32;
        // SAFETY: waits on the HAL eventfd and optional stop eventfd until the deadline.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if ready > 0 && fds[1].revents == 0 && fds[0].revents & libc::POLLIN != 0 {
            drain_eventfd(wake_fd);
            return true;
        }
        return false;
    }
}

fn send_internal_reset(hci: &Hci, shared: &Mutex<PeerShared>, wake_fd: RawFd, stop_fd: RawFd, wait_ms: u64) -> bool {
    {
        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
        st.swallow_reset = true;
        st.reset_done = false;
    }
    if hci.send(H4_COMMAND, &HCI_RESET_CMD).is_err() {
        shared.lock().unwrap_or_else(|e| e.into_inner()).swallow_reset = false;
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        {
            let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
            if !st.swallow_reset || st.state != HciState::On {
                st.swallow_reset = false;
                return st.reset_done;
            }
        }
        if !wait_for_peer_event(wake_fd, stop_fd, deadline) {
            let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
            st.swallow_reset = false;
            return st.reset_done;
        };
    }
}

fn serve_peer(peer: OwnedFd, stop: &OwnedFd, stopped: &AtomicBool, factory: HciFactory, cfg: &BtConfig) {
    let Ok(rx_wake) = make_eventfd() else {
        return;
    };
    let rx_wake_fd = rx_wake.as_raw_fd();
    let stop_fd = stop.as_raw_fd();
    let shared = Arc::new(Mutex::new(PeerShared::default()));

    let shared_rx = shared.clone();
    let rx_fn = Box::new(move |kind: u8, packet: &[u8]| {
        let mut st = shared_rx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(status) = hci::reset_status(packet).filter(|_| kind == H4_EVENT && st.swallow_reset) {
            st.swallow_reset = false;
            st.reset_done = status == 0;
            drop(st);
            wake_eventfd(rx_wake_fd);
            return;
        }
        if !st.accepting_rx {
            st.pre_reset_dropped += 1;
            return;
        }
        // Filter unsolicited controller diagnostic ACL packets (e.g. WCN785x handle 0x0000 or 0x0edc) on
        // inactive connection handles so bluetoothd never chokes on vendor debug frames.
        if kind == H4_ACL && packet.len() >= 4 {
            let handle = u16::from_le_bytes([packet[0], packet[1]]) & 0x0fff;
            if !st.active_handles.contains(&handle) {
                st.diag_acl_dropped += 1;
                if st.first_diag_acl.is_none() {
                    st.first_diag_acl = Some((handle, packet.len()));
                }
                return;
            }
        }
        if kind == H4_EVENT {
            hci::track_connection_handles(&mut st.active_handles, packet);
        }
        if st.ev_trace.len() < INIT_TRACE_MAX {
            st.ev_trace.push(format_ev_tag(kind, packet));
        }
        if st.rx_queue.len() >= RX_QUEUE_MAX {
            st.rx_queue.pop_front();
            st.rx_dropped += 1;
        }
        st.rx_queue.push_back(encode_h4(kind, packet));
        drop(st);
        wake_eventfd(rx_wake_fd);
    });

    let shared_st = shared.clone();
    let state_fn = Box::new(move |state: HciState| {
        shared_st.lock().unwrap_or_else(|e| e.into_inner()).state = state;
        wake_eventfd(rx_wake_fd);
    });

    let Some(hci) = factory(rx_fn, state_fn) else {
        loge!("ikernel: bt: failed to construct HCI controller");
        return;
    };
    if let Err(rc) = hci.open() {
        loge!("ikernel: bt: HCI open failed ({})", rc);
        hci.close();
        return;
    }

    let deadline = Instant::now() + Duration::from_millis(cfg.open_timeout_ms);
    let state = loop {
        let state = shared.lock().unwrap_or_else(|e| e.into_inner()).state;
        if state != HciState::Off || !wait_for_peer_event(rx_wake_fd, stop_fd, deadline) {
            break state;
        }
    };
    if state != HciState::On {
        loge!("ikernel: bt: controller did not become ready (state {:?})", state);
        hci.close();
        return;
    }
    if cfg.reset_on_open && !send_internal_reset(&hci, &shared, rx_wake_fd, stop_fd, RESET_WAIT_MS) {
        loge!("ikernel: bt: initial HCI Reset failed or was interrupted");
        reset_and_close(&hci, &shared, rx_wake_fd);
        return;
    }
    logi!("ikernel: bt: guest client connected; controller ready");
    {
        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
        st.rx_queue.clear();
        st.active_handles.clear();
        st.accepting_rx = true;
    }

    let mut framer = H4Framer::new();
    let mut read_buf = [0u8; 4096];
    let mut bad_bytes: u64 = 0;
    let mut guest_cmds: u64 = 0;
    let mut cmd_trace: Vec<String> = Vec::with_capacity(INIT_TRACE_MAX);
    let mut init_logged = false;

    while !stopped.load(Ordering::Acquire) {
        // Flush any controller->guest frames already queued before sleeping in poll.
        if !flush_rx_queue(peer.as_raw_fd(), stop_fd, stopped, &shared) {
            break;
        }
        if shared.lock().unwrap_or_else(|e| e.into_inner()).state != HciState::On {
            loge!("ikernel: bt: controller left On state; disconnecting guest client");
            break;
        }

        let mut fds = [
            libc::pollfd { fd: peer.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: rx_wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: blocks until guest sends H4 bytes, controller delivers an event, or stop fires.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 3, -1) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[2].revents != 0 || stopped.load(Ordering::Acquire) {
            break;
        }
        if fds[1].revents != 0 {
            drain_eventfd(rx_wake.as_raw_fd());
            if !flush_rx_queue(peer.as_raw_fd(), stop_fd, stopped, &shared) {
                break;
            }
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 && fds[0].revents & libc::POLLIN == 0
        {
            break;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            // SAFETY: reads guest H4 stream bytes into stack buffer.
            let n = unsafe { libc::read(peer.as_raw_fd(), read_buf.as_mut_ptr().cast(), read_buf.len()) };
            if n <= 0 {
                if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let (frames, errs) = framer.feed(&read_buf[..n as usize]);
            if errs != 0 {
                let prev = bad_bytes;
                bad_bytes += errs as u64;
                if prev == 0 {
                    loge!("ikernel: bt: dropped {} invalid H4 byte(s) from guest stream", errs);
                }
            }
            for (kind, mut payload) in frames {
                if kind == H4_COMMAND && payload.len() >= 2 {
                    guest_cmds += 1;
                    if let Some(coex) = &cfg.coex {
                        coex.shape(&mut payload);
                    }
                }
                if cmd_trace.len() < INIT_TRACE_MAX {
                    cmd_trace.push(format_cmd_tag(kind, &payload));
                }
                if let Err(rc) = hci.send(kind, &payload) {
                    if rc == -libc::ENOTCONN {
                        break;
                    }
                    loge!("ikernel: bt: hci.send(kind={}, len={}) failed ({})", kind, payload.len(), rc);
                }
                if !init_logged && guest_cmds == INIT_TRACE_MAX as u64 {
                    init_logged = true;
                    let (evs, diag_dropped, pre_dropped) = {
                        let st = shared.lock().unwrap_or_else(|e| e.into_inner());
                        (st.ev_trace.join(","), st.diag_acl_dropped, st.pre_reset_dropped)
                    };
                    logi!(
                        "ikernel: bt: init ok ({} cmds=[{}]; evs=[{}]; diag-acl-dropped {}, pre-reset-dropped {})",
                        guest_cmds,
                        cmd_trace.join(","),
                        evs,
                        diag_dropped,
                        pre_dropped
                    );
                }
            }
        }
    }

    reset_and_close(&hci, &shared, rx_wake_fd);
    let (sent, recv, dropped) = hci.counters();
    let (rx_q_dropped, diag_dropped, first_diag, pre_dropped, ev_summary) = {
        let st = shared.lock().unwrap_or_else(|e| e.into_inner());
        (st.rx_dropped, st.diag_acl_dropped, st.first_diag_acl, st.pre_reset_dropped, st.ev_trace.join(","))
    };
    if !init_logged {
        let diag_note = match first_diag {
            Some((h, len)) => format!("{diag_dropped} (first 0x{h:04x}/{len}B)"),
            None => format!("{diag_dropped}"),
        };
        logi!(
            "ikernel: bt: guest client disconnected (sent {}, guest-cmds {}, recv {}, dropped {}, rxq-dropped {}, diag-acl-dropped {}, pre-reset-dropped {}; cmds=[{}], evs=[{}]); HAL closed",
            sent,
            guest_cmds,
            recv,
            dropped,
            rx_q_dropped,
            diag_note,
            pre_dropped,
            cmd_trace.join(","),
            ev_summary
        );
    } else {
        logi!(
            "ikernel: bt: guest client disconnected (sent {}, guest-cmds {}, recv {}, dropped {}, rxq-dropped {}, diag-acl-dropped {}); HAL closed",
            sent,
            guest_cmds,
            recv,
            dropped,
            rx_q_dropped,
            diag_dropped
        );
    }
}

fn reset_and_close(hci: &Hci, shared: &Mutex<PeerShared>, wake_fd: RawFd) {
    shared.lock().unwrap_or_else(|e| e.into_inner()).accepting_rx = false;
    if hci.state() == HciState::On && !send_internal_reset(hci, shared, wake_fd, -1, CLOSE_RESET_WAIT_MS) {
        loge!("ikernel: bt: HCI Reset not confirmed before HAL close");
    }
    hci.close();
}

fn flush_rx_queue(peer_fd: RawFd, stop_fd: RawFd, stopped: &AtomicBool, shared: &Mutex<PeerShared>) -> bool {
    while !stopped.load(Ordering::Acquire) {
        let next = shared.lock().unwrap_or_else(|e| e.into_inner()).rx_queue.pop_front();
        let Some(frame) = next else {
            return true;
        };
        if !write_all_fd(peer_fd, stop_fd, &frame) {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use onebridges::bt::hci::{HciBackend, RxFn, StateFn};
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::Weak;

    #[test]
    fn h4_framer_reports_bad_headers_and_resynchronizes_after_oversize() {
        let mut f = H4Framer::new();
        assert_eq!(f.push(0xff), Err(H4FrameError::InvalidHeader));
        for byte in [H4_ACL, 0x40, 0, 0xff] {
            assert_eq!(f.push(byte), Ok(None));
        }
        assert_eq!(f.push(0xff), Err(H4FrameError::TooLarge));
        let (frames, errors) = f.feed(&[H4_COMMAND, 0x03, 0x0c, 0]);
        assert_eq!(errors, 0);
        assert_eq!(frames, [(H4_COMMAND, HCI_RESET_CMD.to_vec())]);
    }

    #[test]
    fn h4_framer_parses_all_packet_types_and_splits() {
        let mut f = H4Framer::new();
        // HCI Command (Reset: 0x0c03, len 0) + ACL (handle 0x0040, len 2) + Event (CC for Reset)
        // + SCO (handle 0x0001, len 1) + ISO (handle 0x0002, len 2) + 2 invalid bytes before Reset.
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0x99, 0x00]); // invalid indicators
        stream.extend_from_slice(&[H4_COMMAND, 0x03, 0x0c, 0x00]);
        stream.extend_from_slice(&[H4_ACL, 0x40, 0x00, 0x02, 0x00, 0xaa, 0xbb]);
        stream.extend_from_slice(&[H4_EVENT, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]);
        stream.extend_from_slice(&[H4_SCO, 0x01, 0x00, 0x01, 0x55]);
        stream.extend_from_slice(&[H4_ISO, 0x02, 0x00, 0x02, 0x40, 0xde, 0xad]);

        let mut got = Vec::new();
        let mut errs = 0;
        for chunk in stream.chunks(1) {
            let (frames, e) = f.feed(chunk);
            got.extend(frames);
            errs += e;
        }
        assert_eq!(errs, 2);
        assert_eq!(got.len(), 5);
        assert_eq!(got[0], (H4_COMMAND, vec![0x03, 0x0c, 0x00]));
        assert_eq!(got[1], (H4_ACL, vec![0x40, 0x00, 0x02, 0x00, 0xaa, 0xbb]));
        assert_eq!(got[2], (H4_EVENT, vec![0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]));
        assert_eq!(got[3], (H4_SCO, vec![0x01, 0x00, 0x01, 0x55]));
        assert_eq!(got[4], (H4_ISO, vec![0x02, 0x00, 0x02, 0x40, 0xde, 0xad]));
    }

    fn read_one_h4_event(stream: &mut UnixStream) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 3];
        stream.read_exact(&mut hdr).unwrap();
        assert_eq!(hdr[0], H4_EVENT);
        let plen = hdr[2] as usize;
        let mut payload = vec![0u8; 2 + plen];
        payload[0] = hdr[1];
        payload[1] = hdr[2];
        if plen > 0 {
            stream.read_exact(&mut payload[2..]).unwrap();
        }
        (hdr[0], payload)
    }

    #[test]
    fn bt_server_forwards_hci_commands_and_handles_reconnect() {
        let dir = std::env::temp_dir().join(format!("oneios-ik-bt-sim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("bt.sock");
        let mac = [0xa4, 0xa4, 0x90, 0x4a, 0x53, 0x2f];
        hci_sim::set_address(mac);

        let cfg = BtConfig::new(sock_path.display().to_string());
        let mut srv = BtServer::start_with(cfg.clone(), hci_sim::open_sim, mac, "sim").unwrap();
        assert_eq!(srv.address(), mac);
        assert_eq!(std::fs::read(dir.join("bt.mac")).unwrap(), mac);

        // First client: HCI_Reset + Read_BD_ADDR.
        {
            let mut client = UnixStream::connect(&sock_path).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            client.write_all(&[H4_COMMAND, 0x03, 0x0c, 0x00]).unwrap();
            let (kind, ev) = read_one_h4_event(&mut client);
            assert_eq!(kind, H4_EVENT);
            assert_eq!(ev[0], 0x0e);
            assert_eq!(&ev[3..6], &[0x03, 0x0c, 0x00]);

            // Read_BD_ADDR (0x1009)
            client.write_all(&[H4_COMMAND, 0x09, 0x10, 0x00]).unwrap();
            let (_, ev) = read_one_h4_event(&mut client);
            assert_eq!(&ev[3..6], &[0x09, 0x10, 0x00]);
            // Bluetooth wire order is little-endian (LSB first).
            let mut expected_le = mac;
            expected_le.reverse();
            assert_eq!(&ev[6..12], &expected_le);
        }

        // Second client (reconnect after disconnect): Read_Local_Version_Information (0x1001).
        {
            let mut client = UnixStream::connect(&sock_path).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            client.write_all(&[H4_COMMAND, 0x01, 0x10, 0x00]).unwrap();
            let (_, ev) = read_one_h4_event(&mut client);
            assert_eq!(&ev[3..6], &[0x01, 0x10, 0x00]);
        }

        srv.stop();
        assert!(!sock_path.exists());
        assert!(!dir.join("bt.mac").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bt_server_resets_on_open_and_close_and_closes_hal() {
        static OPS: Mutex<Vec<String>> = Mutex::new(Vec::new());
        OPS.lock().unwrap().clear();

        struct TraceBackend {
            hci: Weak<Hci>,
        }

        impl HciBackend for TraceBackend {
            fn open(&self) -> Result<(), i32> {
                OPS.lock().unwrap().push("open".into());
                if let Some(h) = self.hci.upgrade() {
                    h.set_state(HciState::On);
                }
                Ok(())
            }
            fn send(&self, kind: u8, packet: &[u8]) -> Result<(), i32> {
                let op = if kind == H4_COMMAND && packet.len() >= 2 {
                    u16::from_le_bytes([packet[0], packet[1]])
                } else {
                    0
                };
                OPS.lock().unwrap().push(format!("send:{kind}:{op:#06x}"));
                if let Some(h) = self.hci.upgrade() {
                    if kind == H4_COMMAND && packet.len() >= 2 {
                        h.deliver(H4_EVENT, &[0x0e, 0x04, 0x01, packet[0], packet[1], 0x00]);
                    }
                }
                Ok(())
            }
            fn close(&self) {
                OPS.lock().unwrap().push("close".into());
            }
        }

        fn open_trace(rx: RxFn, state: StateFn) -> Option<Arc<Hci>> {
            Some(Hci::new(|w| TraceBackend { hci: w }, Some(rx), Some(state)))
        }

        let dir = std::env::temp_dir().join(format!("oneios-ik-bt-trace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("bt.sock");

        let mut srv =
            BtServer::start_with(BtConfig::new(sock_path.display().to_string()), open_trace, FALLBACK_BT_MAC, "trace")
                .unwrap();

        let mut client = UnixStream::connect(&sock_path).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        // The open-time HCI Reset completion must stay internal.
        client.write_all(&[H4_COMMAND, 0x03, 0x10, 0x00]).unwrap();
        let (_, ev) = read_one_h4_event(&mut client);
        assert_eq!(&ev[3..6], &[0x03, 0x10, 0x00]);

        // Exercise shutdown with the client still connected.
        srv.stop();
        assert_eq!(client.read(&mut [0; 1]).unwrap(), 0);
        let ops = OPS.lock().unwrap().clone();
        assert_eq!(
            ops,
            vec!["open", "send:1:0x0c03", "send:1:0x1003", "send:1:0x0c03", "close"],
            "expected open -> reset -> guest cmd -> close reset -> HAL close"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn read_one_h4_frame(stream: &mut UnixStream) -> (u8, Vec<u8>) {
        let mut kind_b = [0u8; 1];
        stream.read_exact(&mut kind_b).unwrap();
        let kind = kind_b[0];
        let hlen = h4_header_len(kind);
        assert!(hlen > 0, "unexpected H4 indicator {kind}");
        let mut hdr = vec![0u8; hlen];
        hdr[0] = kind;
        stream.read_exact(&mut hdr[1..]).unwrap();
        let plen = h4_payload_len(&hdr).unwrap();
        let mut payload = vec![0u8; (hlen - 1) + plen];
        payload[..hlen - 1].copy_from_slice(&hdr[1..]);
        if plen > 0 {
            stream.read_exact(&mut payload[hlen - 1..]).unwrap();
        }
        (kind, payload)
    }

    #[test]
    fn bt_server_preserves_version_and_handles_airdrop_advertising_and_scan() {
        #[derive(Default)]
        struct Radio {
            configured: bool,
            random_address: Option<[u8; 6]>,
        }

        struct StrictAdvBackend {
            hci: Weak<Hci>,
            radio: Mutex<Radio>,
        }

        const ADDRESS: [u8; 6] = [1, 2, 3, 4, 5, 0xc6];
        const VERSION: [u8; 8] = [12, 0x34, 0x12, 12, 0x1d, 0, 0x78, 0x56];

        impl HciBackend for StrictAdvBackend {
            fn open(&self) -> Result<(), i32> {
                self.hci.upgrade().unwrap().set_state(HciState::On);
                Ok(())
            }

            fn send(&self, kind: u8, cmd: &[u8]) -> Result<(), i32> {
                assert_eq!(kind, H4_COMMAND);
                let mut reply = vec![0x0e, 4, 1, cmd[0], cmd[1], 0];
                {
                    let mut radio = self.radio.lock().unwrap();
                    match u16::from_le_bytes([cmd[0], cmd[1]]) {
                        0x0c03 => *radio = Radio::default(),
                        0x1001 => reply.extend_from_slice(&VERSION),
                        0x1002 => reply.resize(70, 0),
                        0x2041 => reply[5] = 0x01, // Controller only supports legacy scan.
                        0x200b => assert_eq!(&cmd[3..], &[1, 0x30, 0, 0x10, 0, 0, 0]),
                        0x200c => assert_eq!(&cmd[3..], &[1, 0]), // 0xfce2 bypass applied on the guest side.
                        0x2035 => {
                            assert_eq!(cmd[3], 2);
                            if radio.configured {
                                radio.random_address = Some(cmd[4..].try_into().unwrap());
                            } else {
                                reply[5] = 0x42;
                            }
                        }
                        0x2036 => {
                            assert_eq!((cmd.len(), cmd[3], cmd[13]), (28, 2, 1));
                            radio.configured = true;
                            reply.push(20);
                        }
                        0x2039 => {
                            assert_eq!(&cmd[3..], &[1, 1, 2, 0, 0, 0]);
                            assert_eq!(radio.random_address, Some(ADDRESS));
                        }
                        op => panic!("unexpected controller command {op:#06x}"),
                    }
                }
                reply[1] = (reply.len() - 2) as u8;
                self.hci.upgrade().unwrap().deliver(H4_EVENT, &reply);
                Ok(())
            }

            fn close(&self) {}
        }

        fn open_strict_adv(rx: RxFn, state: StateFn) -> Option<Arc<Hci>> {
            Some(Hci::new(|hci| StrictAdvBackend { hci, radio: Mutex::default() }, Some(rx), Some(state)))
        }

        let dir = std::env::temp_dir().join(format!("oneios-ik-bt-adv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("bt.sock");
        let cfg = BtConfig::new(sock_path.display().to_string());
        let srv = BtServer::start_with(cfg, open_strict_adv, FALLBACK_BT_MAC, "strict-adv").unwrap();
        let mut client = UnixStream::connect(&sock_path).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut exchange = |cmd: &[u8], expected_status: u8| {
            client.write_all(&encode_h4(H4_COMMAND, cmd)).unwrap();
            let (_, ev) = read_one_h4_event(&mut client);
            assert_eq!(&ev[3..6], &[cmd[0], cmd[1], expected_status]);
            ev
        };

        exchange(&HCI_RESET_CMD, 0);
        let version = exchange(&[0x01, 0x10, 0], 0);
        assert_eq!(&version[6..], &VERSION);
        exchange(&[0x02, 0x10, 0], 0);
        let mut random_addr = vec![0x35, 0x20, 7, 2];
        random_addr.extend_from_slice(&ADDRESS);
        exchange(&random_addr, 0x42);
        let mut adv_params = [0; 28];
        adv_params[..4].copy_from_slice(&[0x36, 0x20, 25, 2]);
        adv_params[13] = 1;
        assert_eq!(exchange(&adv_params, 0)[6], 20);
        // The internal replay applied the address and its completion never went to the guest.
        exchange(&[0x39, 0x20, 6, 1, 1, 2, 0, 0, 0], 0);
        exchange(&[0x41, 0x20, 8, 0, 0, 1, 1, 0x30, 0, 0x10, 0], 0);
        exchange(&[0x42, 0x20, 6, 1, 0, 0, 0, 0, 0], 0);

        drop(srv);
        assert_eq!(client.read(&mut [0; 1]).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bt_server_filters_unsolicited_wcn785x_diag_acl_and_passes_active_acl() {
        struct WcnDiagBackend {
            hci: Weak<Hci>,
        }

        impl HciBackend for WcnDiagBackend {
            fn open(&self) -> Result<(), i32> {
                if let Some(h) = self.hci.upgrade() {
                    h.set_state(HciState::On);
                    // Unsolicited pre-reset WCN785x 28-byte ACL packets (handle 0x0000 and Qualcomm diag 0x0edc).
                    let mut diag0 = vec![0x00u8, 0x20, 24, 0];
                    diag0.resize(28, 0xaa);
                    let mut diag_qca = vec![0xdcu8, 0x2e, 24, 0];
                    diag_qca.resize(28, 0xbb);
                    h.deliver(H4_ACL, &diag0);
                    h.deliver(H4_ACL, &diag_qca);
                }
                Ok(())
            }
            fn send(&self, kind: u8, packet: &[u8]) -> Result<(), i32> {
                if let Some(h) = self.hci.upgrade() {
                    if kind == H4_COMMAND && packet.len() >= 2 {
                        let op = u16::from_le_bytes([packet[0], packet[1]]);
                        // Inject unsolicited inactive ACL packets right before answering Read_Local_Version (0x1001).
                        if op == 0x1001 {
                            let mut diag0 = vec![0x00u8, 0x20, 4, 0, 1, 2, 3, 4];
                            let mut diag_qca = vec![0xdcu8, 0x2e, 4, 0, 5, 6, 7, 8];
                            h.deliver(H4_ACL, &diag0);
                            h.deliver(H4_ACL, &diag_qca);
                            diag0.clear();
                            diag_qca.clear();
                        }
                        h.deliver(H4_EVENT, &[0x0e, 0x04, 0x01, packet[0], packet[1], 0x00]);
                        // On 0x1002, simulate an LE Connection Complete (handle 0x0040), active ACL, then disconnect,
                        // then a stale ACL on 0x0040 (must be dropped) and a trailing event marker (0x1003 CC).
                        if op == 0x1002 {
                            let mut le_conn = vec![0x3eu8, 19, 0x01, 0x00, 0x40, 0x00];
                            le_conn.resize(21, 0);
                            h.deliver(H4_EVENT, &le_conn);
                            h.deliver(H4_ACL, &[0x40, 0x20, 0x02, 0x00, 0xca, 0xfe]);
                            h.deliver(H4_EVENT, &[0x05, 0x04, 0x00, 0x40, 0x00, 0x13]);
                            h.deliver(H4_ACL, &[0x40, 0x20, 0x02, 0x00, 0xde, 0xad]);
                            // inactive again -> filtered
                        }
                    }
                }
                Ok(())
            }
            fn close(&self) {}
        }

        fn open_wcn(rx: RxFn, state: StateFn) -> Option<Arc<Hci>> {
            Some(Hci::new(|w| WcnDiagBackend { hci: w }, Some(rx), Some(state)))
        }

        let dir = std::env::temp_dir().join(format!("oneios-ik-bt-diag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("bt.sock");

        let mut srv =
            BtServer::start_with(BtConfig::new(sock_path.display().to_string()), open_wcn, FALLBACK_BT_MAC, "wcn-diag")
                .unwrap();

        {
            let mut client = UnixStream::connect(&sock_path).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();

            // 1. HCI_Reset -> must receive ONLY its CC (pre-reset diag ACLs dropped).
            client.write_all(&[H4_COMMAND, 0x03, 0x0c, 0x00]).unwrap();
            let (k, ev) = read_one_h4_frame(&mut client);
            assert_eq!((k, ev[0], &ev[3..6]), (H4_EVENT, 0x0e, &[0x03, 0x0c, 0x00][..]));

            // 2. Read_Local_Version (0x1001) -> post-reset diag ACLs (0x0000 and 0x0edc) must be filtered out!
            client.write_all(&[H4_COMMAND, 0x01, 0x10, 0x00]).unwrap();
            let (k, ev) = read_one_h4_frame(&mut client);
            assert_eq!((k, ev[0], &ev[3..6]), (H4_EVENT, 0x0e, &[0x01, 0x10, 0x00][..]));

            // 3. 0x1002 -> CC, LE Connection Complete (0x0040), active ACL (0xcafe), Disconnection Complete.
            client.write_all(&[H4_COMMAND, 0x02, 0x10, 0x00]).unwrap();
            let (k, ev) = read_one_h4_frame(&mut client);
            assert_eq!((k, ev[0], &ev[3..6]), (H4_EVENT, 0x0e, &[0x02, 0x10, 0x00][..]));
            let (k, ev) = read_one_h4_frame(&mut client);
            assert_eq!((k, ev[0], ev[2]), (H4_EVENT, 0x3e, 0x01));
            let (k, acl) = read_one_h4_frame(&mut client);
            assert_eq!((k, &acl[..]), (H4_ACL, &[0x40, 0x20, 0x02, 0x00, 0xca, 0xfe][..]));
            let (k, ev) = read_one_h4_frame(&mut client);
            assert_eq!((k, ev[0]), (H4_EVENT, 0x05));

            // 4. Subsequent command proves the stale post-disconnect ACL (0xdead) was dropped cleanly.
            client.write_all(&[H4_COMMAND, 0x03, 0x10, 0x00]).unwrap();
            let (k, ev) = read_one_h4_frame(&mut client);
            assert_eq!((k, ev[0], &ev[3..6]), (H4_EVENT, 0x0e, &[0x03, 0x10, 0x00][..]));
        }

        srv.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_awdl_uses_hosted_scan_coexistence_limits() {
        let coex = RadioCoex::default();
        let command = [0x0b, 0x20, 7, 0, 64, 0, 48, 0, 0, 0];
        let mut scan = command;
        coex.shape(&mut scan);
        assert_eq!(scan, command);
        coex.awdl_active.store(true, Ordering::Release);
        coex.shape(&mut scan);
        assert_eq!(&scan[4..8], &[64, 0, 16, 0]);
        coex.infra.store(2437, Ordering::Release);
        let mut extended = [0x41, 0x20, 13, 1, 0, 5, 0, 64, 0, 48, 0, 1, 48, 0, 48, 0];
        coex.shape(&mut extended);
        assert_eq!(&extended[7..11], &[160, 0, 16, 0]);
        assert_eq!(&extended[12..16], &[80, 0, 16, 0]);
    }
}
