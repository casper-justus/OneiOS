// SPDX-License-Identifier: MIT
//! Host brightness & ambient-light-sensor (ALS) link for `ikernel` (`<scratch>/brightness.sock`, `AF_UNIX`, `SOCK_STREAM`).
//!
//! Wraps the session's shared `Arc<onebridges::brightness::Bright>` (opened by [`super::bridge::Bridge`] — never
//! double-opens sysfs and never calls `Bright::shutdown()`, so One UI's saved backlight value and touch/pen IC wake
//! restoration remain completely intact in [`super::bridge::Bridge::stop`]).
//!
//! Multiple concurrent guest processes (`backboardd`, `SpringBoard`, `Preferences`) may connect simultaneously; one
//! event-driven `poll(2)` loop serves all peers, verifies same-UID via `SO_PEERCRED`, drives `Bright::set()` on guest
//! `SET` requests with rate-limited logging, answers `GET` with live panel + ALS state, and pushes live ALS readings
//! via [`BrightnessServer::notify_als`] / [`BrightnessServer::notify_als_channels`].

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use onebridges::brightness::{self, Bright, FULL as BRIGHT_FULL};
use xh_core::{loge, logi};

/// Fixed 4-byte wire frame magic (`"OBL1"`, little-endian).
pub const MAGIC: [u8; 4] = *b"OBL1";
/// Fixed wire frame size in bytes (both directions).
pub const FRAME_LEN: usize = 24;

/// Guest -> Host: set panel backlight level (`level_u16`, `fade_ms`, `flags`).
pub const MSG_SET: u8 = 1;
/// Guest -> Host: query live panel + ALS state; host replies with [`MSG_STATE`].
pub const MSG_GET: u8 = 2;
/// Host -> Guest: live panel + ALS state snapshot.
pub const MSG_STATE: u8 = 3;
/// Host -> Guest: live ambient light sensor update pushed to subscribed peers.
pub const MSG_ALS: u8 = 4;
/// Guest -> Host: subscribe (`flags & 1 != 0`) or unsubscribe (`0`) to [`MSG_ALS`] pushes.
pub const MSG_SUBSCRIBE_ALS: u8 = 5;
/// Guest -> Host: optional display power sync (`payload[0] != 0` = on).
pub const MSG_POWER: u8 = 6;

/// [`MSG_SET`] flag: level is a linear fraction of `max_nits` (matching hosted `OB_BRIGHT_LINEAR`).
/// When clear, level is a perceived slider position (`0..=65535`) and `Bright` squares it on the panel curve.
pub const FLAG_LINEAR: u8 = 1 << 0;
/// [`MSG_SET`] flag: ask the host to reply with a [`MSG_STATE`] acknowledgement.
pub const FLAG_ACK: u8 = 1 << 1;

/// [`MSG_STATE`] flags.
pub const STATE_DISPLAY_ON: u8 = 1 << 0;
pub const STATE_HAS_PANEL: u8 = 1 << 1;
pub const STATE_HAS_ALS: u8 = 1 << 2;

/// Maximum fade duration accepted by `onebridges::brightness::Bright::set`.
const MAX_FADE_MS: u32 = 10_000;
/// Maximum simultaneous guest connections served by the `poll(2)` loop.
const MAX_PEERS: usize = 16;

/// Decoded guest `SET` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetReq {
    pub level_u16: u16,
    pub fade_ms: u16,
    pub linear: bool,
    pub ack: bool,
}

impl SetReq {
    pub fn encode(self) -> [u8; FRAME_LEN] {
        let mut f = [0u8; FRAME_LEN];
        f[0..4].copy_from_slice(&MAGIC);
        f[4] = MSG_SET;
        f[5] = (u8::from(self.linear) * FLAG_LINEAR) | (u8::from(self.ack) * FLAG_ACK);
        f[8..10].copy_from_slice(&self.level_u16.to_le_bytes());
        f[10..12].copy_from_slice(&self.fade_ms.to_le_bytes());
        f
    }

    pub fn decode(frame: &[u8; FRAME_LEN]) -> Option<Self> {
        if frame[0..4] != MAGIC || frame[4] != MSG_SET {
            return None;
        }
        let flags = frame[5];
        Some(Self {
            level_u16: u16::from_le_bytes([frame[8], frame[9]]),
            fade_ms: u16::from_le_bytes([frame[10], frame[11]]),
            linear: (flags & FLAG_LINEAR) != 0,
            ack: (flags & FLAG_ACK) != 0,
        })
    }
}

/// Host `STATE` reply carrying live brightness, nits bounds, ALS millilux, and display power state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateReply {
    pub level_u16: u16,
    pub max_nits: u16,
    pub min_nits: u16,
    pub min_millinits: u32,
    pub als_millilux: u32,
    pub display_on: bool,
    pub has_panel: bool,
    pub has_als: bool,
}

impl StateReply {
    pub fn encode(self) -> [u8; FRAME_LEN] {
        let mut f = [0u8; FRAME_LEN];
        f[0..4].copy_from_slice(&MAGIC);
        f[4] = MSG_STATE;
        f[5] = (u8::from(self.display_on) * STATE_DISPLAY_ON)
            | (u8::from(self.has_panel) * STATE_HAS_PANEL)
            | (u8::from(self.has_als) * STATE_HAS_ALS);
        f[8..10].copy_from_slice(&self.level_u16.to_le_bytes());
        f[10..12].copy_from_slice(&self.max_nits.to_le_bytes());
        f[12..14].copy_from_slice(&self.min_nits.to_le_bytes());
        f[16..20].copy_from_slice(&self.als_millilux.to_le_bytes());
        f[20..24].copy_from_slice(&self.min_millinits.to_le_bytes());
        f
    }

    pub fn decode(frame: &[u8; FRAME_LEN]) -> Option<Self> {
        if frame[0..4] != MAGIC || frame[4] != MSG_STATE {
            return None;
        }
        let flags = frame[5];
        Some(Self {
            level_u16: u16::from_le_bytes([frame[8], frame[9]]),
            max_nits: u16::from_le_bytes([frame[10], frame[11]]),
            min_nits: u16::from_le_bytes([frame[12], frame[13]]),
            als_millilux: u32::from_le_bytes([frame[16], frame[17], frame[18], frame[19]]),
            min_millinits: u32::from_le_bytes([frame[20], frame[21], frame[22], frame[23]]),
            display_on: (flags & STATE_DISPLAY_ON) != 0,
            has_panel: (flags & STATE_HAS_PANEL) != 0,
            has_als: (flags & STATE_HAS_ALS) != 0,
        })
    }
}

/// Host -> Guest live ALS update frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlsUpdate {
    pub millilux: u32,
    pub clear: u32,
    pub ir: u32,
}

impl AlsUpdate {
    pub fn encode(self) -> [u8; FRAME_LEN] {
        let mut f = [0u8; FRAME_LEN];
        f[0..4].copy_from_slice(&MAGIC);
        f[4] = MSG_ALS;
        f[8..12].copy_from_slice(&self.millilux.to_le_bytes());
        f[12..16].copy_from_slice(&self.clear.to_le_bytes());
        f[16..20].copy_from_slice(&self.ir.to_le_bytes());
        f
    }

    pub fn decode(frame: &[u8; FRAME_LEN]) -> Option<Self> {
        if frame[0..4] != MAGIC || frame[4] != MSG_ALS {
            return None;
        }
        Some(Self {
            millilux: u32::from_le_bytes([frame[8], frame[9], frame[10], frame[11]]),
            clear: u32::from_le_bytes([frame[12], frame[13], frame[14], frame[15]]),
            ir: u32::from_le_bytes([frame[16], frame[17], frame[18], frame[19]]),
        })
    }
}

/// Encodes a `GET` request frame.
pub fn encode_get() -> [u8; FRAME_LEN] {
    let mut f = [0u8; FRAME_LEN];
    f[0..4].copy_from_slice(&MAGIC);
    f[4] = MSG_GET;
    f
}

/// Encodes a `SUBSCRIBE_ALS` request frame.
pub fn encode_subscribe_als(enable: bool) -> [u8; FRAME_LEN] {
    let mut f = [0u8; FRAME_LEN];
    f[0..4].copy_from_slice(&MAGIC);
    f[4] = MSG_SUBSCRIBE_ALS;
    f[5] = u8::from(enable);
    f
}

/// Computes `min_millinits` using the exact hosted `bridge_dev.rs` formula: floor's share of `max_nits`.
pub fn compute_min_millinits(max_nits: u32, floor: u32, ceiling: u32) -> u32 {
    if ceiling == 0 {
        return 0;
    }
    let mn = u64::from(max_nits) * 1000 * u64::from(floor) / u64::from(ceiling);
    u32::try_from(mn).unwrap_or(u32::MAX)
}

/// Rounds `level_u16` (`0..=65535`) to an integer percentage (`0..=100`).
pub fn level_to_percent(level_u16: u16) -> u32 {
    (u32::from(level_u16) * 100 + 32_767) / BRIGHT_FULL
}

/// Rate-limiter for guest `SET` logs so a 550 req/s Control Center slider drag emits concise updates without spam.
struct LogGate {
    last_level: Option<u16>,
    last_linear: bool,
    last_at: Instant,
}

impl LogGate {
    fn new() -> Self {
        Self { last_level: None, last_linear: false, last_at: Instant::now() }
    }

    /// Returns `true` when this `SET` represents a notable change worth logging.
    fn should_log(&mut self, level: u16, linear: bool, now: Instant) -> bool {
        let emit = match self.last_level {
            None => true,
            Some(prev) => {
                let delta = prev.abs_diff(level);
                let elapsed = now.saturating_duration_since(self.last_at);
                // Notable step (>= 5%) immediately, >= 1% every 200 ms, mode switch, or endpoints (0 / FULL) on change.
                (delta >= 3_277)
                    || (delta >= 655 && elapsed >= Duration::from_millis(200))
                    || (delta > 0 && (level == 0 || level == u16::MAX))
                    || (linear != self.last_linear && delta > 0)
                    || (delta > 0 && elapsed >= Duration::from_secs(2))
            }
        };
        if emit {
            self.last_level = Some(level);
            self.last_linear = linear;
            self.last_at = now;
        }
        emit
    }
}

fn bind_stream(path: &str) -> io::Result<OwnedFd> {
    let cpath = CString::new(path).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: zero-initializing sockaddr_un POD struct.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = cpath.as_bytes_with_nul();
    if bytes.len() > addr.sun_path.len() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    for (d, &s) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *d = s as libc::c_char;
    }
    // SAFETY: unlinks stale socket path, binds AF_UNIX SOCK_STREAM listener, restricts mode to 0600.
    unsafe {
        let _ = libc::unlink(cpath.as_ptr());
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len()) as libc::socklen_t;
        if libc::bind(owned.as_raw_fd(), (&raw const addr).cast(), len) != 0 {
            return Err(io::Error::last_os_error());
        }
        let _ = libc::chmod(cpath.as_ptr(), 0o600);
        if libc::listen(owned.as_raw_fd(), 8) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(owned)
    }
}

fn same_uid(fd: RawFd) -> bool {
    // SAFETY: getsockopt(SO_PEERCRED) fills ucred; getuid() has no preconditions.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) == 0
            && cred.uid == libc::getuid()
    }
}

fn make_eventfd() -> io::Result<OwnedFd> {
    // SAFETY: creates a non-blocking CLOEXEC eventfd.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh descriptor owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn wake_eventfd(fd: RawFd) {
    let one: u64 = 1;
    // SAFETY: writes 8-byte counter increment to our non-blocking eventfd.
    unsafe { libc::write(fd, (&raw const one).cast(), 8) };
}

fn drain_eventfd(fd: RawFd) {
    let mut val: u64 = 0;
    // SAFETY: reads 8-byte counter from our non-blocking eventfd.
    unsafe { libc::read(fd, (&raw mut val).cast(), 8) };
}

fn send_frame(fd: RawFd, frame: &[u8; FRAME_LEN]) -> bool {
    let mut off = 0usize;
    while off < FRAME_LEN {
        // SAFETY: sends remaining frame bytes with MSG_NOSIGNAL so peer disconnect never raises SIGPIPE.
        let n = unsafe {
            libc::send(fd, frame.as_ptr().add(off).cast(), FRAME_LEN - off, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT)
        };
        if n > 0 {
            off += n as usize;
        } else if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        } else {
            return false;
        }
    }
    true
}

struct SharedAls {
    millilux: AtomicU32,
    clear: AtomicU32,
    ir: AtomicU32,
    seen: AtomicBool,
}

impl SharedAls {
    fn new() -> Self {
        Self {
            millilux: AtomicU32::new(0),
            clear: AtomicU32::new(0),
            ir: AtomicU32::new(0),
            seen: AtomicBool::new(false),
        }
    }

    fn snapshot(&self) -> AlsUpdate {
        AlsUpdate {
            millilux: self.millilux.load(Ordering::Relaxed),
            clear: self.clear.load(Ordering::Relaxed),
            ir: self.ir.load(Ordering::Relaxed),
        }
    }
}

struct Peer {
    fd: OwnedFd,
    rx_buf: [u8; FRAME_LEN],
    rx_len: usize,
    als_subscribed: bool,
}

impl Peer {
    fn new(fd: OwnedFd) -> Self {
        Self { fd, rx_buf: [0u8; FRAME_LEN], rx_len: 0, als_subscribed: false }
    }
}

/// Active `<scratch>/brightness.sock` Unix-socket server backed by a shared `Arc<Bright>`.
///
/// Dropping or calling [`BrightnessServer::stop`] stops the listener thread and removes the socket file,
/// without shutting down `Bright` (leaving One UI backlight restoration to [`super::bridge::Bridge::stop`]).
pub struct BrightnessServer {
    path: String,
    stop_efd: OwnedFd,
    als_efd: OwnedFd,
    stopped: Arc<AtomicBool>,
    als: Arc<SharedAls>,
    bright: Arc<Bright>,
    thread: Option<JoinHandle<()>>,
}

impl BrightnessServer {
    /// Starts listening on `path` (`<scratch>/brightness.sock`) using the session's shared `Arc<Bright>`.
    pub fn start(path: String, bright: Arc<Bright>) -> Option<Self> {
        let listener = match bind_stream(&path) {
            Ok(fd) => fd,
            Err(e) => {
                loge!("ikernel: brightness: cannot listen on {}: {}", path, e);
                return None;
            }
        };
        let stop_efd = match make_eventfd() {
            Ok(fd) => fd,
            Err(e) => {
                loge!("ikernel: brightness: stop eventfd: {}", e);
                return None;
            }
        };
        let als_efd = match make_eventfd() {
            Ok(fd) => fd,
            Err(e) => {
                loge!("ikernel: brightness: als eventfd: {}", e);
                return None;
            }
        };
        let Ok(stop_rx) = stop_efd.try_clone() else { return None };
        let Ok(als_rx) = als_efd.try_clone() else { return None };

        let stopped = Arc::new(AtomicBool::new(false));
        let als = Arc::new(SharedAls::new());
        let info = bright.info();
        logi!(
            "ikernel: brightness: listening on {} (max_nits={}, panel={}, als={})",
            path,
            info.max_nits,
            info.panel,
            info.als
        );

        let stopped_t = Arc::clone(&stopped);
        let als_t = Arc::clone(&als);
        let bright_t = Arc::clone(&bright);
        let path_t = path.clone();
        let thread = match std::thread::Builder::new()
            .name("xh-ik-bright".into())
            .spawn(move || serve_loop(listener, stop_rx, als_rx, stopped_t, als_t, bright_t, &path_t))
        {
            Ok(t) => t,
            Err(e) => {
                loge!("ikernel: brightness: thread spawn failed: {}", e);
                if let Ok(cpath) = CString::new(path.as_str()) {
                    // SAFETY: unlinks the socket we just bound on spawn failure.
                    unsafe { libc::unlink(cpath.as_ptr()) };
                }
                return None;
            }
        };

        Some(Self { path, stop_efd, als_efd, stopped, als, bright, thread: Some(thread) })
    }

    /// Publishes a live ambient light reading (millilux) to the server's state and wakes any subscribed guests.
    pub fn notify_als(&self, millilux: u32) {
        self.notify_als_channels(millilux, 0, 0);
    }

    /// Publishes a live ambient light reading with optional raw clear/IR channels.
    pub fn notify_als_channels(&self, millilux: u32, clear: u32, ir: u32) {
        self.als.millilux.store(millilux, Ordering::Relaxed);
        self.als.clear.store(clear, Ordering::Relaxed);
        self.als.ir.store(ir, Ordering::Relaxed);
        self.als.seen.store(true, Ordering::Release);
        wake_eventfd(self.als_efd.as_raw_fd());
    }

    /// Returns the latest observed ALS illuminance in millilux.
    pub fn last_als_millilux(&self) -> u32 {
        self.als.millilux.load(Ordering::Relaxed)
    }

    /// Returns a snapshot of the current host brightness + ALS state.
    pub fn state_snapshot(&self) -> StateReply {
        build_state(&self.bright, &self.als)
    }

    /// Stops the server thread and removes the socket path. Idempotent; never shuts down the shared [`Bright`].
    pub fn stop(&mut self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            wake_eventfd(self.stop_efd.as_raw_fd());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Ok(cpath) = CString::new(self.path.as_str()) {
            // SAFETY: unlinks our socket path on shutdown.
            unsafe { libc::unlink(cpath.as_ptr()) };
        }
    }
}

impl Drop for BrightnessServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn build_state(bright: &Bright, als: &SharedAls) -> StateReply {
    let info = bright.info();
    let min_millinits = compute_min_millinits(info.max_nits, info.floor, info.ceiling);
    let min_nits_u32 = if min_millinits == 0 { 0 } else { min_millinits.div_ceil(1000) };
    StateReply {
        level_u16: bright.level().min(BRIGHT_FULL) as u16,
        max_nits: info.max_nits.min(u32::from(u16::MAX)) as u16,
        min_nits: min_nits_u32.min(u32::from(u16::MAX)) as u16,
        min_millinits,
        als_millilux: als.millilux.load(Ordering::Relaxed),
        display_on: brightness::display_on(),
        has_panel: info.panel,
        has_als: info.als || als.seen.load(Ordering::Acquire),
    }
}

fn handle_frame(
    peer: &mut Peer,
    frame: &[u8; FRAME_LEN],
    bright: &Bright,
    als: &SharedAls,
    log_gate: &mut LogGate,
) -> bool {
    if frame[0..4] != MAGIC {
        return false;
    }
    match frame[4] {
        MSG_SET => {
            if let Some(req) = SetReq::decode(frame) {
                let level = u32::from(req.level_u16).min(BRIGHT_FULL);
                let fade = u32::from(req.fade_ms).min(MAX_FADE_MS);
                bright.set_native(level, req.linear, fade);
                if log_gate.should_log(req.level_u16, req.linear, Instant::now()) {
                    let pct = level_to_percent(req.level_u16);
                    if req.linear {
                        logi!(
                            "ikernel: brightness: guest set {}% (level={}, fade={} ms, linear)",
                            pct,
                            req.level_u16,
                            fade
                        );
                    } else {
                        logi!("ikernel: brightness: guest set {}% (level={}, fade={} ms)", pct, req.level_u16, fade);
                    }
                }
                if req.ack {
                    let reply = build_state(bright, als).encode();
                    return send_frame(peer.fd.as_raw_fd(), &reply);
                }
            }
            true
        }
        MSG_GET => {
            let reply = build_state(bright, als).encode();
            send_frame(peer.fd.as_raw_fd(), &reply)
        }
        MSG_SUBSCRIBE_ALS => {
            peer.als_subscribed = (frame[5] & 1) != 0;
            if peer.als_subscribed && als.seen.load(Ordering::Acquire) {
                let pkt = als.snapshot().encode();
                return send_frame(peer.fd.as_raw_fd(), &pkt);
            }
            true
        }
        MSG_POWER => {
            bright.display_power(
                onebridges::brightness::DisplayPower::from_wire(frame[8]),
                Some("ikernel brightness.sock"),
            );
            true
        }
        _ => true,
    }
}

fn drain_peer(peer: &mut Peer, bright: &Bright, als: &SharedAls, log_gate: &mut LogGate) -> bool {
    let mut tmp = [0u8; FRAME_LEN * 8];
    loop {
        // SAFETY: non-blocking read from peer socket into tmp.
        let n = unsafe { libc::read(peer.fd.as_raw_fd(), tmp.as_mut_ptr().cast(), tmp.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                return true;
            }
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if n == 0 {
            return false;
        }
        let mut pos = 0usize;
        let len = n as usize;
        while pos < len {
            let take = (FRAME_LEN - peer.rx_len).min(len - pos);
            peer.rx_buf[peer.rx_len..peer.rx_len + take].copy_from_slice(&tmp[pos..pos + take]);
            peer.rx_len += take;
            pos += take;
            if peer.rx_len == FRAME_LEN {
                let frame = peer.rx_buf;
                peer.rx_len = 0;
                if !handle_frame(peer, &frame, bright, als, log_gate) {
                    return false;
                }
            }
        }
    }
}

fn accept_pending(listener: RawFd, peers: &mut Vec<Peer>) {
    loop {
        // SAFETY: non-blocking accept4 with SOCK_CLOEXEC | SOCK_NONBLOCK.
        let fd = unsafe {
            libc::accept4(
                listener,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        // SAFETY: fresh accepted descriptor owned here.
        let peer_fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if !same_uid(peer_fd.as_raw_fd()) {
            continue;
        }
        if peers.len() >= MAX_PEERS {
            peers.remove(0);
        }
        peers.push(Peer::new(peer_fd));
    }
}

fn serve_loop(
    listener: OwnedFd,
    stop: OwnedFd,
    als_wake: OwnedFd,
    stopped: Arc<AtomicBool>,
    als: Arc<SharedAls>,
    bright: Arc<Bright>,
    path: &str,
) {
    let mut peers: Vec<Peer> = Vec::new();
    let mut pollfds: Vec<libc::pollfd> = Vec::with_capacity(3 + MAX_PEERS);
    let mut log_gate = LogGate::new();

    while !stopped.load(Ordering::Acquire) {
        pollfds.clear();
        pollfds.push(libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        pollfds.push(libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        pollfds.push(libc::pollfd { fd: als_wake.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        for peer in &peers {
            pollfds.push(libc::pollfd { fd: peer.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }

        // SAFETY: pollfds is valid for its length and blocks event-driven until I/O, ALS push, or stop.
        let r = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, -1) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if r == 0 {
            continue;
        }
        if pollfds[1].revents != 0 || stopped.load(Ordering::Acquire) {
            break;
        }
        if pollfds[0].revents & libc::POLLIN != 0 {
            accept_pending(listener.as_raw_fd(), &mut peers);
        }
        let push_als = pollfds[2].revents & libc::POLLIN != 0;
        if push_als {
            drain_eventfd(als_wake.as_raw_fd());
        }

        // Process peer reads (using pollfds[3..], which corresponds to peers prior to any new accepts).
        let polled_peers = pollfds.len().saturating_sub(3);
        let mut keep = vec![true; peers.len()];
        for idx in 0..polled_peers {
            let rev = pollfds[3 + idx].revents;
            if rev & (libc::POLLERR | libc::POLLNVAL) != 0 {
                keep[idx] = false;
            } else if rev & (libc::POLLIN | libc::POLLHUP) != 0 {
                keep[idx] = drain_peer(&mut peers[idx], &bright, &als, &mut log_gate);
            }
        }
        if push_als && als.seen.load(Ordering::Acquire) {
            let pkt = als.snapshot().encode();
            for (idx, peer) in peers.iter().enumerate() {
                if keep[idx] && peer.als_subscribed && !send_frame(peer.fd.as_raw_fd(), &pkt) {
                    keep[idx] = false;
                }
            }
        }
        let mut i = 0;
        peers.retain(|_| {
            let k = keep[i];
            i += 1;
            k
        });
    }
    logi!("ikernel: brightness: stopped ({})", path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("oneios-ik-bright-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_frame(stream: &mut UnixStream) -> [u8; FRAME_LEN] {
        let mut buf = [0u8; FRAME_LEN];
        stream.read_exact(&mut buf).unwrap();
        buf
    }

    #[test]
    fn wire_roundtrip_set_get_state_als() {
        let set = SetReq { level_u16: 43_690, fade_ms: 250, linear: true, ack: true };
        let raw = set.encode();
        assert_eq!(SetReq::decode(&raw), Some(set));

        let state = StateReply {
            level_u16: 32_768,
            max_nits: 500,
            min_nits: 1,
            min_millinits: 20,
            als_millilux: 123_456,
            display_on: true,
            has_panel: true,
            has_als: true,
        };
        assert_eq!(StateReply::decode(&state.encode()), Some(state));

        let als = AlsUpdate { millilux: 350_000, clear: 420, ir: 17 };
        assert_eq!(AlsUpdate::decode(&als.encode()), Some(als));

        assert_eq!(level_to_percent(0), 0);
        assert_eq!(level_to_percent(32_768), 50);
        assert_eq!(level_to_percent(u16::MAX), 100);
        assert_eq!(compute_min_millinits(500, 1, 25_500), 19);
    }

    #[test]
    fn brightness_server_set_get_als_push_and_oneui_restore() {
        let dir = temp_dir("e2e");
        let panel = dir.join("backlight/panel");
        std::fs::create_dir_all(&panel).unwrap();
        std::fs::write(panel.join("max_brightness"), "51000\n").unwrap();
        std::fs::write(panel.join("brightness"), "9000\n").unwrap();

        let (tx, rx) = mpsc::channel::<(String, String)>();
        let bo = brightness::Options {
            backlight_dir: Some(dir.join("backlight")),
            device_model: Some("SM-S928B".into()),
            touch_dir: Some(dir.join("no-sec")),
            als_external: Some("test-ssc-als".into()),
            trace: Some(Arc::new(move |what, val| {
                let _ = tx.send((what.to_owned(), val.to_owned()));
            })),
            ..brightness::Options::default()
        };
        let bright = Arc::new(Bright::open(&bo).expect("fake panel opens"));
        let sock_path = dir.join("brightness.sock");
        let mut srv = BrightnessServer::start(sock_path.display().to_string(), Arc::clone(&bright)).unwrap();

        // Client 1: GET initial state & subscribe to ALS pushes.
        let mut c1 = UnixStream::connect(&sock_path).unwrap();
        c1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        c1.write_all(&encode_get()).unwrap();
        let st = StateReply::decode(&read_frame(&mut c1)).unwrap();
        assert_eq!(st.max_nits, 500);
        assert!(st.has_panel && st.has_als && st.display_on);
        assert_eq!(st.als_millilux, 0);

        c1.write_all(&encode_subscribe_als(true)).unwrap();

        // Replay the two Boot 34 lock levels. The next trace must be the final
        // level alone, then the full-brightness request below.
        bright.set_native(19148, true, 0);
        bright.set_native(1575, true, 0);
        let (what, value) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(what, "panel");
        assert_eq!(value.parse::<u32>().unwrap(), brightness::map(1575, true, 1, 25500));

        // Client 2 connects concurrently while c1 stays open, sets linear full (ceiling = 25500).
        let mut c2 = UnixStream::connect(&sock_path).unwrap();
        c2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        c2.write_all(&SetReq { level_u16: u16::MAX, fade_ms: 0, linear: true, ack: true }.encode()).unwrap();
        let _ack = StateReply::decode(&read_frame(&mut c2)).unwrap();

        // Wait deterministically on the Bright trace channel (no sleep / no polling loop).
        // Note: Bright's panel worker invokes trace() right before file.write_at(), so the trace event
        // proves the exact target value computed by Bright, and the next write/shutdown proves disk sync.
        let (what, val) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(what, "panel");
        assert_eq!(val, "25500");

        // Set perceived 50% (squared -> ~25% of ceiling = ~6376) with fade_ms=0.
        c2.write_all(&SetReq { level_u16: 32_768, fade_ms: 0, linear: false, ack: false }.encode()).unwrap();
        let (what2, val2) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(what2, "panel");
        let v2: u32 = val2.parse().unwrap();
        assert!((6_300..=6_450).contains(&v2), "perceived 50% squared should be ~6376, got {v2}");

        // Push live ALS update -> c1 receives push frame AND c2 GET sees updated als_millilux.
        srv.notify_als_channels(350_000, 350, 12);
        let pushed = AlsUpdate::decode(&read_frame(&mut c1)).unwrap();
        assert_eq!(pushed, AlsUpdate { millilux: 350_000, clear: 350, ir: 12 });

        c2.write_all(&encode_get()).unwrap();
        let st2 = StateReply::decode(&read_frame(&mut c2)).unwrap();
        assert_eq!(st2.als_millilux, 350_000);

        // Stopping BrightnessServer removes the socket and leaves Bright alive (does NOT trigger One UI restore).
        drop(c1);
        drop(c2);
        srv.stop();
        assert!(!sock_path.exists());
        assert!(rx.try_recv().is_err(), "BrightnessServer::stop() must not write One UI restore value");

        // Bridge::stop() calls bright.shutdown() -> joins panel worker and restores One UI's saved 9000!
        bright.shutdown();
        let (restore_what, restore_val) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(restore_what, "panel");
        assert_eq!(restore_val, "9000");
        assert_eq!(std::fs::read_to_string(panel.join("brightness")).unwrap().trim(), "9000");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rate_limited_logger_suppresses_drag_spam() {
        let mut gate = LogGate::new();
        let t0 = Instant::now();
        let mut logged = 0usize;
        // Simulate 550 rapid requests over 1 second moving smoothly across 5000..15000.
        for i in 0..550u32 {
            let level = (5_000 + i * 18) as u16;
            let now = t0 + Duration::from_millis(u64::from(i) * 2);
            if gate.should_log(level, false, now) {
                logged += 1;
            }
        }
        assert!((2..=10).contains(&logged), "expected concise drag logs, got {logged}");
    }

    #[test]
    fn peer_uid_check_accepts_same_uid_socketpair() {
        let mut fds = [-1i32; 2];
        // SAFETY: creates a local AF_UNIX socketpair for SO_PEERCRED test.
        let rc =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0);
        // SAFETY: freshly created descriptors owned here.
        let (a, b) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        assert!(same_uid(a.as_raw_fd()));
        assert!(same_uid(b.as_raw_fd()));
    }
}
