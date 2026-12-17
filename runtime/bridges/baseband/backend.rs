// SPDX-License-Identifier: MIT
//! The native modem adapter is owned by one worker. Neither guest transmit nor virtio reset
//! waits for QRTR, sends binder calls, or joins a native reader while holding a virtio lock.
mod serving;
use super::call_audio::{self, Call, Route};
use super::Request;
use crate::hal::aidl::Connection;
use crate::proto::*;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
#[cfg(test)]
use std::time::Duration;

type RawFn = unsafe extern "C" fn(*mut c_void, *const u8, usize);
type DataFn = unsafe extern "C" fn(*mut c_void, u32, *const u8, usize);
type CallsFn = unsafe extern "C" fn(*mut c_void, i32, u32, *const RawCall);

#[repr(C)]
#[derive(Clone, Copy)]
struct RawCall {
    id: u8,
    state: u8,
    kind: u8,
    direction: u8,
    mode: u8,
}

unsafe extern "C" {
    fn oneios_qmux_new(
        interface: u32,
        simulated: bool,
        block_euicc_management: bool,
        out: RawFn,
        calls: CallsFn,
        nas_available: Option<unsafe extern "C" fn(*mut c_void, bool)>,
        ctx: *mut c_void,
    ) -> *mut c_void;
    fn oneios_qmux_push(p: *mut c_void, data: *const u8, len: usize);
    fn oneios_qmux_free(p: *mut c_void);
    fn oneios_data_new(out: DataFn, ctx: *mut c_void) -> *mut c_void;
    fn oneios_data_push(p: *mut c_void, unit: u32, data: *const u8, len: usize);
    fn oneios_data_free(p: *mut c_void);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PipeKind {
    Discovery,
    Guest(u32),
    Packets,
}

#[derive(Default)]
struct Nas {
    watcher: Option<bool>,
    guest: [bool; 2],
    registration: Option<(u64, std::time::Instant, u8)>,
}

impl Nas {
    fn up(&self) -> bool {
        // While powered, only the private QRTR lookup reports modem loss.
        // Guest sockets may observe the same removal a little later.
        self.watcher.unwrap_or(self.guest[0] || self.guest[1])
    }

    fn update(&mut self, kind: PipeKind, available: Option<bool>) {
        let owns_sample = match kind {
            PipeKind::Discovery => {
                self.watcher = available;
                true
            }
            PipeKind::Guest(iface) => {
                self.guest[(iface - OB_BB_IF_QMUX1) as usize] = available == Some(true);
                self.watcher.is_none() && iface == OB_BB_IF_QMUX1
            }
            PipeKind::Packets => return,
        };
        if owns_sample && available != Some(true) {
            self.registration = None;
        }
    }
}

struct Shared {
    nas: Mutex<Nas>,
    generation: AtomicU64,
    stopping: AtomicBool,
    send: super::Callback,
    calls: Mutex<[[Option<Call>; 2]; 2]>,
    wake: SyncSender<Event>,
}

impl Shared {
    fn report_nas(&self, kind: PipeKind, available: bool) {
        self.nas.lock().unwrap_or_else(|e| e.into_inner()).update(kind, Some(available));
        // A full queue also wakes the worker, which reads the latest value.
        let _ = self.wake.try_send(Event::Wake);
    }
}

struct Context {
    startup: Mutex<Option<SyncSender<Vec<u8>>>>,
    shared: Arc<Shared>,
    generation: u64,
    kind: PipeKind,
}
impl Context {
    fn live(&self) -> bool {
        !self.shared.stopping.load(Ordering::Acquire)
            && self.generation == self.shared.generation.load(Ordering::Acquire)
    }
    fn frame(&self, kind: u16, id: u32, bytes: &[u8]) {
        if self.live() && bytes.len() <= OB_MAX_PAYLOAD as usize - 4 {
            let mut msg = id.to_le_bytes().to_vec();
            msg.extend_from_slice(bytes);
            (self.shared.send)(self.generation, kind, &msg);
        }
    }
    fn pointer(&self) -> *mut c_void {
        std::ptr::from_ref(self).cast_mut().cast()
    }
}

unsafe extern "C" fn raw(ctx: *mut c_void, bytes: *const u8, len: usize) {
    // SAFETY: the allocated Context and native frame outlive this callback; the native reader is joined before drop.
    let (ctx, bytes) = unsafe { (&*ctx.cast::<Context>(), std::slice::from_raw_parts(bytes, len)) };
    match ctx.kind {
        PipeKind::Discovery => ctx.receive_startup(bytes),
        PipeKind::Guest(interface) => {
            if interface == OB_BB_IF_QMUX1 {
                ctx.observe_serving(bytes);
            }
            ctx.frame(OB_BB_DATA, interface, bytes);
        }
        PipeKind::Packets => {}
    }
}
unsafe extern "C" fn data(ctx: *mut c_void, unit: u32, bytes: *const u8, len: usize) {
    // SAFETY: the allocated Context and native packet outlive this callback; the native reader is joined before drop.
    let (ctx, bytes) = unsafe { (&*ctx.cast::<Context>(), std::slice::from_raw_parts(bytes, len)) };
    ctx.frame(OB_BB_PACKET, unit, bytes);
}
unsafe extern "C" fn calls(ctx: *mut c_void, sub: i32, count: u32, list: *const RawCall) {
    let Ok(sub @ 0..=1) = usize::try_from(sub) else { return };
    if count > 8 {
        return;
    }
    // SAFETY: the shim passes a live Context and its fixed eight-entry call array.
    let (ctx, list) = unsafe { (&*ctx.cast::<Context>(), std::slice::from_raw_parts(list, count as usize)) };
    let PipeKind::Guest(interface) = ctx.kind else { return };
    if ctx.live() {
        let mut states = ctx.shared.calls.lock().unwrap_or_else(|e| e.into_inner());
        states[(interface - OB_BB_IF_QMUX1) as usize][sub] =
            list.iter().find_map(|c| Call::from_modem(sub as u8, c.state, c.mode));
        let _ = ctx.shared.wake.try_send(Event::Wake);
    }
}

unsafe extern "C" fn nas_available(ctx: *mut c_void, available: bool) {
    // SAFETY: Pipe owns the context until the QRTR reader has joined. Never
    // call back into the proxy while the reader holds its lock.
    let ctx = unsafe { &*ctx.cast::<Context>() };
    if ctx.live() {
        ctx.shared.report_nas(ctx.kind, available);
    }
}

struct Pipe {
    raw: NonNull<c_void>,
    context: Box<Context>,
}
impl Pipe {
    fn open(
        shared: &Arc<Shared>,
        generation: u64,
        kind: PipeKind,
        simulated: bool,
        native_guest: bool,
    ) -> Option<Self> {
        let ctx = Box::new(Context { startup: Mutex::new(None), shared: shared.clone(), generation, kind });
        // SAFETY: the context lives in the Pipe until after free joins the C readers.
        let ptr = unsafe {
            if kind == PipeKind::Packets {
                oneios_data_new(data, ctx.pointer())
            } else {
                let interface = if let PipeKind::Guest(iface) = kind { iface } else { OB_BB_IF_QMUX1 };
                let watch = native_guest.then_some(nas_available as unsafe extern "C" fn(*mut c_void, bool));
                oneios_qmux_new(interface, simulated, native_guest, raw, calls, watch, ctx.pointer())
            }
        };
        // The initial discovery callback can run before native reader creation fails.
        let Some(raw) = NonNull::new(ptr) else {
            shared.nas.lock().unwrap_or_else(|e| e.into_inner()).update(kind, None);
            return None;
        };
        Some(Self { raw, context: ctx })
    }
    fn push(&self, unit: u32, bytes: &[u8]) {
        // SAFETY: the live Pipe owns this pointer and calls its matching API on its worker.
        unsafe {
            if self.context.kind == PipeKind::Packets {
                oneios_data_push(self.raw.as_ptr(), unit, bytes.as_ptr(), bytes.len());
            } else {
                oneios_qmux_push(self.raw.as_ptr(), bytes.as_ptr(), bytes.len());
            }
        }
    }
}
impl Drop for Pipe {
    fn drop(&mut self) {
        // SAFETY: free joins its readers before context is dropped; the owner drops once.
        unsafe {
            if self.context.kind == PipeKind::Packets {
                oneios_data_free(self.raw.as_ptr());
            } else {
                oneios_qmux_free(self.raw.as_ptr());
            }
        }
        // Clear availability only after the last callback from this pipe.
        self.context.shared.nas.lock().unwrap_or_else(|e| e.into_inner()).update(self.context.kind, None);
    }
}

enum Event {
    Packet(u64, u16, Vec<u8>),
    NativePower(u64, bool),
    Wake,
}
pub struct Backend {
    native_guest: bool,
    shared: Arc<Shared>,
    queue: SyncSender<Event>,
    worker: Mutex<Option<JoinHandle<()>>>,
}
impl Backend {
    pub fn start(simulated: bool, send: super::Callback) -> std::io::Result<Self> {
        Self::start_with_policy(simulated, false, send)
    }

    pub fn start_for_native_guest(simulated: bool, send: super::Callback) -> std::io::Result<Self> {
        Self::start_with_policy(simulated, true, send)
    }

    fn start_with_policy(simulated: bool, native_guest: bool, send: super::Callback) -> std::io::Result<Self> {
        let (queue, recv) = mpsc::sync_channel::<Event>(128);
        let shared = Arc::new(Shared {
            nas: Mutex::new(Nas::default()),
            generation: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            send,
            calls: Mutex::new([[None; 2]; 2]),
            wake: queue.clone(),
        });
        let state = shared.clone();
        let worker = thread::Builder::new().name("cellular-bridge".into()).spawn(move || {
            let mut generation = 0;
            let mut slots: [Option<Pipe>; 2] = [None, None];
            let mut watcher = None;
            let mut bootstrap_due = false;
            let mut reported_up = false;
            let mut ip = None::<Pipe>;
            let mut route = Route::default();
            let mut connection = None;
            let mut failed_audio = false;
            let mut update_audio = |desired| {
                if !simulated {
                    let result = route.update(desired, |c| {
                        if connection.is_none() {
                            connection = Connection::open(Some("/dev/binder"), None, None).ok();
                        }
                        connection
                            .as_ref()
                            .ok_or_else(|| crate::hal::aidl::CallError::from(-libc::ENODEV))
                            .and_then(|binder| call_audio::send_to_samsung(binder, c))
                    });
                    if result.is_err() && !failed_audio {
                        xh_core::loge!("cellular: call audio route failed; Android route cleanup requested");
                    }
                    failed_audio = result.is_err();
                }
            };
            while !state.stopping.load(Ordering::Acquire) {
                let message = recv.recv();
                if state.stopping.load(Ordering::Acquire) {
                    break;
                }
                let current = state.generation.load(Ordering::Acquire);
                if generation != current {
                    slots = [None, None];
                    watcher = None;
                    bootstrap_due = false;
                    reported_up = false;
                    ip = None;
                    update_audio(None);
                    generation = current;
                }
                let mut reply = None;
                if let Ok(Event::NativePower(epoch, on)) = message {
                    if epoch != generation {
                        continue;
                    }
                    if on && watcher.is_none() {
                        watcher = Pipe::open(&state, generation, PipeKind::Discovery, simulated, true);
                        bootstrap_due = watcher.is_some();
                    } else if !on {
                        watcher = None;
                        bootstrap_due = false;
                    }
                    reply = Some(watcher.is_some());
                } else if let Ok(Event::Packet(epoch, kind, payload)) = message {
                    if epoch != generation || state.stopping.load(Ordering::Acquire) {
                        continue;
                    }
                    match Request::parse(kind, &payload) {
                        Some(Request::LinkState) => reply = Some(slots.iter().any(Option::is_some)),
                        Some(Request::Open(interface)) => {
                            let slot = &mut slots[(interface - OB_BB_IF_QMUX1) as usize];
                            if slot.is_none() {
                                *slot =
                                    Pipe::open(&state, generation, PipeKind::Guest(interface), simulated, native_guest);
                            }
                            reply = Some(slot.is_some());
                        }
                        Some(Request::Close(interface)) => {
                            let index = (interface - OB_BB_IF_QMUX1) as usize;
                            slots[index] = None;
                            state.calls.lock().unwrap_or_else(|e| e.into_inner())[index] = [None; 2];
                        }
                        Some(Request::Qmux { interface, bytes }) => {
                            if let Some(slot) = &slots[(interface - OB_BB_IF_QMUX1) as usize] {
                                slot.push(0, bytes);
                            }
                        }
                        Some(Request::Packet { unit, ip: bytes }) if !simulated => {
                            if ip.is_none() {
                                ip = Pipe::open(&state, generation, PipeKind::Packets, false, native_guest);
                            }
                            if let Some(pipe) = &ip {
                                pipe.push(unit, bytes);
                            }
                        }
                        _ => {}
                    }
                }
                // Native power-on can open the transport before QRTR advertises
                // any services. Hosted XNU keeps its per-open replies.
                if native_guest {
                    // Never hold the NAS lock while waiting for reader callbacks.
                    if bootstrap_due && state.nas.lock().unwrap_or_else(|e| e.into_inner()).watcher == Some(true) {
                        bootstrap_due = false;
                        if watcher.as_ref().is_some_and(|p| p.bootstrap().is_err()) {
                            // Drop any unreleased private client. Keep watching
                            // discovery without retrying a failed request in a loop.
                            xh_core::loge!("baseband: QMUX startup incomplete, restarting NAS discovery only");
                            drop(watcher.take());
                            watcher = Pipe::open(&state, generation, PipeKind::Discovery, simulated, true);
                        }
                    }
                    let up = state.nas.lock().unwrap_or_else(|e| e.into_inner()).up();
                    if reply.is_some() || reported_up != up {
                        reply = Some(up);
                        reported_up = up;
                    }
                }
                if let Some(up) = reply {
                    let msg = ObBbState {
                        link: if up { OB_BB_LINK_UP } else { OB_BB_LINK_DOWN },
                        stage: if up { OB_BB_STAGE_AMSS } else { OB_BB_STAGE_DOWN },
                    };
                    (state.send)(generation, OB_BB_STATE, &msg.to_bytes());
                }
                let desired = state.calls.lock().unwrap_or_else(|e| e.into_inner()).iter().flatten().find_map(|c| *c);
                update_audio(desired);
            }
            drop(slots);
            drop(ip);
            update_audio(None);
        })?;
        Ok(Self { native_guest, shared, queue, worker: Mutex::new(Some(worker)) })
    }
    /// Request or release the native session's private NAS watcher. Queue
    /// acceptance does not establish link state or change modem power.
    pub fn try_set_native_power(&self, on: bool) -> bool {
        let generation = self.shared.generation.load(Ordering::Acquire);
        self.native_guest
            && !self.shared.stopping.load(Ordering::Acquire)
            && self.queue.try_send(Event::NativePower(generation, on)).is_ok()
    }
    pub fn push(&self, kind: u16, bytes: &[u8]) {
        let _ = self.try_push(kind, bytes);
    }
    pub fn try_push(&self, kind: u16, bytes: &[u8]) -> bool {
        let generation = self.shared.generation.load(Ordering::Acquire);
        !self.shared.stopping.load(Ordering::Acquire)
            && bytes.len() <= OB_MAX_PAYLOAD as usize
            && self.queue.try_send(Event::Packet(generation, kind, bytes.to_vec())).is_ok()
    }
    /// Read-only NAS serving status. Stale observations are unknown.
    pub fn registration(&self) -> Option<u8> {
        let (generation, time, reg) = self.shared.nas.lock().unwrap_or_else(|e| e.into_inner()).registration?;
        (self.current(generation) && time.elapsed() < std::time::Duration::from_secs(30)).then_some(reg)
    }
    pub fn current(&self, generation: u64) -> bool {
        !self.shared.stopping.load(Ordering::Acquire) && generation == self.shared.generation.load(Ordering::Acquire)
    }
    pub fn reset(&self) {
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        *self.shared.calls.lock().unwrap_or_else(|e| e.into_inner()) = [[None; 2]; 2];
        let _ = self.queue.try_send(Event::Wake);
    }
    pub fn close(&self) {
        self.shared.stopping.store(true, Ordering::Release);
        let _ = self.queue.try_send(Event::Wake);
        if let Some(worker) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = worker.join();
        }
    }
}
impl Drop for Backend {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulated_qmux_negotiation_uses_native_adapter_and_resets() {
        let (tx, rx) = mpsc::channel();
        let backend = Backend::start(
            true,
            Box::new(move |epoch, kind, body| {
                let _ = tx.send((epoch, kind, body.to_vec()));
            }),
        )
        .unwrap();
        assert!(!backend.try_set_native_power(true));
        backend.push(OB_BB_OPEN, &ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes());
        let (generation, kind, bytes) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(kind, OB_BB_STATE);
        assert_eq!(ObBbState::parse(&bytes).unwrap().link, OB_BB_LINK_UP);
        let mut input = ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes();
        // CTL Get Version Info, transaction 1, no TLVs. Goes only to the canned endpoint.
        input.extend_from_slice(&[1, 11, 0, 0, 0, 0, 0, 1, 0x21, 0, 0, 0]);
        backend.push(OB_BB_DATA, &input);
        let (epoch, kind, reply) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!((epoch, kind), (generation, OB_BB_DATA));
        assert_eq!(ObBbIf::parse(&reply).unwrap().iface, OB_BB_IF_QMUX1);
        assert_eq!(&reply[10..14], &[1, 1, 0x21, 0]);
        backend.reset();
        assert!(!backend.current(generation));
        backend.push(OB_BB_QUERY, &[]);
        let (epoch, kind, reply) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!((epoch, kind), (generation + 1, OB_BB_STATE));
        assert_eq!(ObBbState::parse(&reply).unwrap().link, OB_BB_LINK_DOWN);
        backend.close();
        assert!(!backend.current(epoch));
    }

    pub(super) fn qmux_ctl_get_cid(txn: u8, service: u8) -> Vec<u8> {
        let mut f = ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes();
        // QMUX header (6 bytes: 0x01, len=15, flags=0, svc=0, cid=0) + CTL SDU (6) + TLV 0x01 (4)
        f.extend_from_slice(&[1, 15, 0, 0, 0, 0, 0, txn, 0x22, 0, 4, 0, 0x01, 1, 0, service]);
        f
    }

    fn qmux_svc_req(service: u8, cid: u8, txn: u16, msg: u16, tlvs: &[u8]) -> Vec<u8> {
        let mut f = ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes();
        let sdu_len = 7 + tlvs.len();
        let qmux_len = (5 + sdu_len) as u16;
        f.push(0x01);
        f.extend_from_slice(&qmux_len.to_le_bytes());
        f.extend_from_slice(&[0x00, service, cid, 0x00]);
        f.extend_from_slice(&txn.to_le_bytes());
        f.extend_from_slice(&msg.to_le_bytes());
        f.extend_from_slice(&(tlvs.len() as u16).to_le_bytes());
        f.extend_from_slice(tlvs);
        f
    }

    fn recv_qmux_data(rx: &mpsc::Receiver<(u64, u16, Vec<u8>)>) -> Vec<u8> {
        let (_, kind, body) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(kind, OB_BB_DATA);
        body[4..].to_vec()
    }

    fn qmi_result_code(qmux_frame: &[u8]) -> (u16, u16) {
        // QMUX header = 6 bytes, service SDU header = 7 bytes; TLV 0x02 is first in responses.
        let tlvs = &qmux_frame[13..];
        assert_eq!(tlvs[0], 0x02);
        let res = u16::from_le_bytes([tlvs[3], tlvs[4]]);
        let err = u16::from_le_bytes([tlvs[5], tlvs[6]]);
        (res, err)
    }

    fn tlv(id: u8, data: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        out.extend_from_slice(&(data.len() as u16).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn powered_native_link_survives_guest_closes_but_releases_both_client_tables() {
        let (tx, rx) = mpsc::channel();
        let backend = Backend::start_for_native_guest(
            true,
            Box::new(move |_, kind, payload| {
                let _ = tx.send((kind, payload.to_vec()));
            }),
        )
        .unwrap();
        let recv = || rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let up =
            || assert_eq!(recv(), (OB_BB_STATE, ObBbState { link: OB_BB_LINK_UP, stage: OB_BB_STAGE_AMSS }.to_bytes()));
        let down = || {
            assert_eq!(recv(), (OB_BB_STATE, ObBbState { link: OB_BB_LINK_DOWN, stage: OB_BB_STAGE_DOWN }.to_bytes()))
        };
        let sample = || backend.shared.nas.lock().unwrap().registration;
        assert!(backend.try_set_native_power(true));
        up();
        let original = sample().unwrap();
        assert!(backend.try_set_native_power(true));
        up();
        // Boot 37 opened both channels, sent the first frame on interface 5,
        // then closed both without requesting power-off. Repeat in reverse.
        for order in [[OB_BB_IF_QMUX2, OB_BB_IF_QMUX1], [OB_BB_IF_QMUX1, OB_BB_IF_QMUX2]] {
            for iface in order {
                let prefix = ObBbIf { iface }.to_bytes();
                assert!(backend.try_push(OB_BB_OPEN, &prefix));
                up();
                // Same transaction and service in each independent client table.
                let mut alloc = qmux_ctl_get_cid(1, 3);
                alloc[..4].copy_from_slice(&prefix);
                assert!(backend.try_push(OB_BB_DATA, &alloc));
                let (kind, body) = recv();
                assert_eq!(kind, OB_BB_DATA);
                assert_eq!(&body[..4], &prefix);
                assert_eq!(&body[10..14], &[1, 1, 0x22, 0]);
                assert_eq!(&body[23..], &[1, 2, 0, 3, 1]);
            }
            for iface in order {
                assert!(backend.try_push(OB_BB_CLOSE, &ObBbIf { iface }.to_bytes()));
            }
            assert!(backend.try_push(OB_BB_QUERY, &[]));
            up();
            assert_eq!(sample(), Some(original), "guest churn must not refresh the private sample");
        }
        assert!(backend.try_set_native_power(false));
        down();
        assert_eq!(sample(), None);
        backend.close();
        assert!(!backend.try_set_native_power(true));
    }

    #[test]
    fn private_nas_removal_wins_over_stale_guest_discovery() {
        let (tx, rx) = mpsc::channel();
        let backend = Backend::start_for_native_guest(
            true,
            Box::new(move |_, kind, payload| {
                assert_eq!(kind, OB_BB_STATE);
                let _ = tx.send(ObBbState::parse(payload).unwrap().link);
            }),
        )
        .unwrap();
        let link = || rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(backend.try_set_native_power(true));
        assert_eq!(link(), OB_BB_LINK_UP);
        assert!(backend.try_push(OB_BB_OPEN, &ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes()));
        assert_eq!(link(), OB_BB_LINK_UP);
        assert_eq!(backend.registration(), Some(1));
        // Inject the same notification as the QRTR name service callback.
        backend.shared.report_nas(PipeKind::Discovery, false);
        assert_eq!(link(), OB_BB_LINK_DOWN);
        assert_eq!(backend.registration(), None);
        backend.shared.report_nas(PipeKind::Discovery, true);
        assert_eq!(link(), OB_BB_LINK_UP);
        assert_eq!(backend.registration(), None, "discovery alone cannot restore a serving sample");
        backend.reset();
        assert!(backend.try_push(OB_BB_QUERY, &[]));
        assert_eq!(link(), OB_BB_LINK_DOWN);
    }

    #[test]
    fn simulated_dms_uim_nas_wds_and_es10_readonly_policy_with_channel_cleanup() {
        unsafe extern "C" {
            fn br_bb_sim_uim_open_count() -> u32;
            fn br_bb_sim_uim_close_count() -> u32;
        }
        // SAFETY: these simulator accessors only load process-wide atomic counters.
        let counts = || unsafe { (br_bb_sim_uim_open_count(), br_bb_sim_uim_close_count()) };
        let (open_before, close_before) = counts();

        let (tx, rx) = mpsc::channel();
        let backend = Backend::start(
            true,
            Box::new(move |epoch, kind, body| {
                let _ = tx.send((epoch, kind, body.to_vec()));
            }),
        )
        .unwrap();

        backend.push(OB_BB_OPEN, &ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes());
        let (_, kind, bytes) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(kind, OB_BB_STATE);
        assert_eq!(ObBbState::parse(&bytes).unwrap().stage, OB_BB_STAGE_AMSS);

        // Allocate CIDs for DMS (2), UIM (11), NAS (3), WDS (1).
        let alloc = |txn: u8, svc: u8| -> u8 {
            backend.push(OB_BB_DATA, &qmux_ctl_get_cid(txn, svc));
            let f = recv_qmux_data(&rx);
            assert_eq!(f[4], 0); // CTL
                                 // CTL response: header(6) + TLV 0x02(7) + TLV 0x01(5: id, len2, svc, cid)
            assert_eq!(f[22], svc);
            f[23]
        };
        let dms_cid = alloc(1, 2);
        let uim_cid = alloc(2, 11);
        let nas_cid = alloc(3, 3);
        let wds_cid = alloc(4, 1);

        // 1. DMS GetDeviceSerialNumbers (0x25) -> 3GPP test TAC IMEI.
        backend.push(OB_BB_DATA, &qmux_svc_req(2, dms_cid, 1, 0x25, &[]));
        let dms_sn = recv_qmux_data(&rx);
        assert_eq!(qmi_result_code(&dms_sn), (0, 0));
        assert!(dms_sn.windows(15).any(|w| w == b"004999010640000"));

        // 2. NAS GetServingSystem (0x24) + GetSignalInfo (0x4f).
        backend.push(OB_BB_DATA, &qmux_svc_req(3, nas_cid, 2, 0x24, &[]));
        let nas_ss = recv_qmux_data(&rx);
        assert_eq!(qmi_result_code(&nas_ss), (0, 0));
        assert!(nas_ss.windows(10).any(|w| w == b"OneiOS-sim"));

        backend.push(OB_BB_DATA, &qmux_svc_req(3, nas_cid, 3, 0x4f, &[]));
        assert_eq!(qmi_result_code(&recv_qmux_data(&rx)), (0, 0));

        // 3. WDS StartNetworkInterface (0x20) -> packet handle 1.
        backend.push(OB_BB_DATA, &qmux_svc_req(1, wds_cid, 4, 0x20, &[]));
        let wds_start = recv_qmux_data(&rx);
        assert_eq!(qmi_result_code(&wds_start), (0, 0));

        // 4. UIM GetSlotsStatus (0x47).
        backend.push(OB_BB_DATA, &qmux_svc_req(11, uim_cid, 5, 0x47, &[]));
        assert_eq!(qmi_result_code(&recv_qmux_data(&rx)), (0, 0));

        // 5. Raw SEND_APDU before opening an ISD-R channel MUST be denied.
        let mut apdu_get_eid = Vec::new();
        apdu_get_eid.extend_from_slice(&tlv(0x01, &[1]));
        let raw_eid = [8u8, 0, 0x81, 0xe2, 0x91, 0x00, 0x03, 0xbf, 0x3e, 0x00];
        apdu_get_eid.extend_from_slice(&tlv(0x02, &raw_eid));
        apdu_get_eid.extend_from_slice(&tlv(0x10, &[1]));
        backend.push(OB_BB_DATA, &qmux_svc_req(11, uim_cid, 6, 0x3b, &apdu_get_eid));
        let denied_before_open = recv_qmux_data(&rx);
        assert_eq!(qmi_result_code(&denied_before_open).0, 1);

        // 6. Open ISD-R logical channel via UIM 0x42.
        let isdr =
            [16u8, 0xa0, 0x00, 0x00, 0x05, 0x59, 0x10, 0x10, 0xff, 0xff, 0xff, 0xff, 0x89, 0x00, 0x00, 0x01, 0x00];
        let mut open_tlvs = Vec::new();
        open_tlvs.extend_from_slice(&tlv(0x01, &[1]));
        open_tlvs.extend_from_slice(&tlv(0x10, &isdr));
        backend.push(OB_BB_DATA, &qmux_svc_req(11, uim_cid, 7, 0x42, &open_tlvs));
        let open_resp = recv_qmux_data(&rx);
        assert_eq!(qmi_result_code(&open_resp), (0, 0));

        // 7. Read-only ES10c GetEID (BF 3E) and GetProfilesInfo (BF 2D) are now allowed.
        backend.push(OB_BB_DATA, &qmux_svc_req(11, uim_cid, 8, 0x3b, &apdu_get_eid));
        let eid_resp = recv_qmux_data(&rx);
        assert_eq!(qmi_result_code(&eid_resp), (0, 0));
        assert!(eid_resp.windows(2).any(|w| w == [0xbf, 0x3e]));

        let mut apdu_get_prof = Vec::new();
        apdu_get_prof.extend_from_slice(&tlv(0x01, &[1]));
        let raw_prof = [8u8, 0, 0x81, 0xe2, 0x91, 0x00, 0x03, 0xbf, 0x2d, 0x00];
        apdu_get_prof.extend_from_slice(&tlv(0x02, &raw_prof));
        apdu_get_prof.extend_from_slice(&tlv(0x10, &[1]));
        backend.push(OB_BB_DATA, &qmux_svc_req(11, uim_cid, 9, 0x3b, &apdu_get_prof));
        let prof_resp = recv_qmux_data(&rx);
        assert_eq!(qmi_result_code(&prof_resp), (0, 0));
        assert!(prof_resp.windows(2).any(|w| w == [0xbf, 0x2d]));

        // 8. Destructive/write ES10c commands (BF 31 EnableProfile, BF 34 MemoryReset) and
        // concatenated payloads MUST remain strictly denied even on the open ISD-R channel.
        for bad_apdu in [
            &[8u8, 0, 0x81, 0xe2, 0x91, 0x00, 0x03, 0xbf, 0x31, 0x00][..],
            &[8u8, 0, 0x81, 0xe2, 0x91, 0x00, 0x03, 0xbf, 0x34, 0x00][..],
            &[11u8, 0, 0x81, 0xe2, 0x91, 0x00, 0x06, 0xbf, 0x3e, 0x00, 0xbf, 0x34, 0x00][..],
            &[5u8, 0, 0x01, 0x20, 0x00, 0x01, 0x00][..], // VERIFY PIN
        ] {
            let mut tlvs = Vec::new();
            tlvs.extend_from_slice(&tlv(0x01, &[1]));
            tlvs.extend_from_slice(&tlv(0x02, bad_apdu));
            tlvs.extend_from_slice(&tlv(0x10, &[1]));
            backend.push(OB_BB_DATA, &qmux_svc_req(11, uim_cid, 10, 0x3b, &tlvs));
            let resp = recv_qmux_data(&rx);
            assert_eq!(qmi_result_code(&resp).0, 1, "write/PIN APDU must be denied");
        }

        // 9. Closing backend without guest explicitly closing the ISD-R channel MUST auto-close it
        // on the modem so One UI never inherits a leaked eUICC logical channel.
        backend.close();
        let (open_after, close_after) = counts();
        assert!(open_after > open_before, "expected simulated UIM open channel");
        assert!(close_after > close_before, "expected qmux_proxy_destroy to auto-close leaked UIM channel");
    }
}
