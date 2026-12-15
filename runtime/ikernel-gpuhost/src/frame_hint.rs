// SPDX-License-Identifier: GPL-3.0-or-later

//! Port of iDroid's `gpu/host/frame_hint.hpp` (tiann/iDroid 3bf37771): the host's part of each frame, timed against
//! the panel's refresh for Android's performance hints (APerformanceHint, API 33).
//!
//! A frame of the compositor's crosses this process in stages: its command buffers, which the library takes from the
//! guest, turns into Vulkan work and submits; their completion, which the guest's swap waits for; and the swap's
//! present, whose surface the window draws. Each stage is short, and each runs on a thread of this process that wakes
//! for it, on a CPU the kernel's governor keeps slow while each thread's load looks light. The compositor draws into
//! two surfaces, and starts a frame only once the frame two before is off its surface: where the stages add up to
//! more than a refresh, the next frame starts a refresh late.
//!
//! So this process keeps one hint session of its threads, the way a game's renderer does, and reports for each
//! present the window drew how long the frame took from the compositor's swap (ikernel's SwapEnd) to the window's
//! picture of it. The target is three quarters of the refresh period. After an idle gap the first report requests
//! extra headroom, while the log keeps the measured time.
//!
//! This is an ordinary session. Try every thread first, even on devices that advertise a smaller limit for graphics
//! pipeline sessions. After a refusal, try that count if smaller, then halve down to one. Prefer the thread
//! reporting the frame, then the window, other frame threads, host threads and finally library workers.
//!
//! Never hand over more than 32 ids, however many threads there are: a refusal is recoverable, but one vendor's
//! powerhal copies the ids into a 128-byte field (32 ids) without checking the count first, and a session of 45
//! overflowed it into a host kernel panic (#983). Over 32 the preferred order is tried truncated, and a refusal still
//! falls back as below.
//!
//! Guest processes come and go with their threads. Scan at most once every two seconds and retry only when the full
//! set changes, including after a refusal. API 34 can update a live session with setThreads. API 33 needs a new
//! session.

use std::ffi::c_void;
use std::sync::Mutex;

pub type GetManager = unsafe extern "C" fn() -> *mut c_void;
pub type CreateSession =
    unsafe extern "C" fn(manager: *mut c_void, tids: *const i32, size: usize, target_ns: i64) -> *mut c_void;
pub type UpdateTarget = unsafe extern "C" fn(session: *mut c_void, target_ns: i64) -> i32;
pub type ReportActual = unsafe extern "C" fn(session: *mut c_void, actual_ns: i64) -> i32;
pub type CloseSession = unsafe extern "C" fn(session: *mut c_void);
pub type SetThreads = unsafe extern "C" fn(session: *mut c_void, tids: *const i32, size: usize) -> i32;
pub type MaxThreads = unsafe extern "C" fn(manager: *mut c_void) -> i32;

/// Fallback order after the reporting thread (iDroid #1176).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ThreadKind {
    Reporter,
    Window,
    Frame,
    Host,
    Library,
}

/// The hint service's functions, this process's threads and clock, and thread roles:
/// the platform's below, a test's where it gives them.
#[derive(Clone, Copy, Default)]
pub struct Seams {
    pub threads: Option<fn() -> Vec<i32>>,
    pub now: Option<fn() -> i64>,
    pub self_: Option<fn() -> i32>,
    pub thread_kind: Option<fn(i32) -> ThreadKind>,
    pub create: Option<CreateSession>,
    pub update_target: Option<UpdateTarget>,
    pub report: Option<ReportActual>,
    pub close: Option<CloseSession>,
    pub set_threads: Option<SetThreads>,
    pub max_threads: Option<MaxThreads>,
}

const K_SECOND_NS: i64 = 1_000_000_000;
const K_THREAD_REFRESH_NS: i64 = 2 * K_SECOND_NS;
const K_IDLE_GAP_NS: i64 = 250_000_000;
/// the frames of a second the summary's median is of
const K_TIMES: usize = 256;
/// The most ids a session is ever handed (see the header): a vendor field of 128 bytes.
const K_MAX_SESSION_THREADS: usize = 32;

struct State {
    seams: Seams,
    loaded: bool,
    refused: bool,
    manager: *mut c_void,
    session: *mut c_void,
    /// the session's, sorted
    tids: Vec<i32>,
    /// this process's, as last read
    all: Vec<i32>,
    /// when they were last read
    threads_at: i64,
    last_report_at: i64,
    target_ns: i64,
    since: i64,
    times: Vec<i64>,
}

// The manager and session are the hint service's handles, used only under the lock.
unsafe impl Send for State {}

pub struct FrameHint {
    say: fn(&str),
    lock: Mutex<State>,
}

impl FrameHint {
    /// `say` writes a line of the host's log.
    pub fn new(say: fn(&str)) -> FrameHint {
        Self::with(say, Seams::default(), std::ptr::null_mut(), false)
    }

    /// A test's: the service and the process as `seams` gives them, with `manager` its own.
    pub fn with_seams(say: fn(&str), seams: Seams, manager: *mut c_void) -> FrameHint {
        Self::with(say, seams, manager, true)
    }

    fn with(say: fn(&str), seams: Seams, manager: *mut c_void, loaded: bool) -> FrameHint {
        let mut s = State {
            seams,
            loaded,
            refused: false,
            manager,
            session: std::ptr::null_mut(),
            tids: Vec::new(),
            all: Vec::new(),
            threads_at: -1,
            last_report_at: -1,
            target_ns: 0,
            since: 0,
            times: Vec::new(),
        };
        s.defaults();
        FrameHint { say, lock: Mutex::new(s) }
    }

    /// A frame the window drew, `actual_ns` after the compositor's swap, against a refresh of `period_ns`. Nothing for
    /// a time of none, or a frame that took a second or more (a guest that stood still, not a frame).
    pub fn report(&self, actual_ns: i64, period_ns: i64) {
        if actual_ns <= 0 || period_ns <= 0 || actual_ns >= K_SECOND_NS {
            return;
        }
        let say = self.say;
        let mut s = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if !s.load(say) {
            return;
        }
        let now = (s.seams.now.unwrap())();
        if s.threads_at < 0 || now - s.threads_at >= K_THREAD_REFRESH_NS {
            s.update_threads(now, say);
        }
        if s.session.is_null() {
            return;
        }
        let effective_target = (period_ns * 3) / 4;
        if effective_target != s.target_ns
            && unsafe { (s.seams.update_target.unwrap())(s.session, effective_target) } == 0
        {
            s.target_ns = effective_target;
        }
        let mut reported_ns = actual_ns;
        if s.last_report_at >= 0 && now - s.last_report_at > K_IDLE_GAP_NS {
            reported_ns = actual_ns.max(effective_target * 2);
        }
        s.last_report_at = now;
        unsafe { (s.seams.report.unwrap())(s.session, reported_ns) };
        s.note(now, actual_ns, say);
    }
}

fn now_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec * K_SECOND_NS + ts.tv_nsec
}

fn self_tid() -> i32 {
    unsafe { libc::syscall(libc::SYS_gettid) as i32 }
}

fn classify(comm: &[u8]) -> ThreadKind {
    if comm.starts_with(b"reims-vgpu.wind") {
        ThreadKind::Window
    } else if crate::host::is_hot_gpu_thread_comm(comm) {
        ThreadKind::Frame
    } else if comm.starts_with(b"reims-vgpu") {
        ThreadKind::Library
    } else {
        ThreadKind::Host
    }
}

fn thread_kind(tid: i32) -> ThreadKind {
    std::fs::read(format!("/proc/self/task/{tid}/comm")).map_or(ThreadKind::Host, |comm| classify(&comm))
}

/// This process's threads, in order.
fn process_threads() -> Vec<i32> {
    let mut tids = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else { return tids };
    for e in dir.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.as_bytes().first().is_some_and(|c| c.is_ascii_digit()) {
            tids.push(name.parse().unwrap_or(0));
        }
    }
    tids.sort();
    tids
}

impl State {
    /// What a test leaves out: the platform's own.
    fn defaults(&mut self) {
        self.seams.threads.get_or_insert(process_threads);
        self.seams.now.get_or_insert(now_ns);
        self.seams.self_.get_or_insert(self_tid);
        self.seams.thread_kind.get_or_insert(thread_kind);
    }

    /// Whether the hint service's functions and manager are here: looked up once.
    fn load(&mut self, say: fn(&str)) -> bool {
        if self.loaded {
            return !self.manager.is_null();
        }
        self.loaded = true;
        unsafe {
            let lib = libc::dlopen(c"libandroid.so".as_ptr(), libc::RTLD_NOW);
            if lib.is_null() {
                return false;
            }
            let sym = |name: &std::ffi::CStr| libc::dlsym(lib, name.as_ptr());
            let get_manager = sym(c"APerformanceHint_getManager");
            macro_rules! f {
                ($name:expr, $t:ty) => {{
                    let p = sym($name);
                    if p.is_null() {
                        None
                    } else {
                        Some(std::mem::transmute::<*mut c_void, $t>(p))
                    }
                }};
            }
            self.seams.create = f!(c"APerformanceHint_createSession", CreateSession);
            self.seams.update_target = f!(c"APerformanceHint_updateTargetWorkDuration", UpdateTarget);
            self.seams.report = f!(c"APerformanceHint_reportActualWorkDuration", ReportActual);
            self.seams.close = f!(c"APerformanceHint_closeSession", CloseSession);
            self.seams.set_threads = f!(c"APerformanceHint_setThreads", SetThreads);
            // Introduced in API 36.
            self.seams.max_threads = f!(c"APerformanceHint_getMaxGraphicsPipelineThreadsCount", MaxThreads);
            if get_manager.is_null()
                || self.seams.create.is_none()
                || self.seams.update_target.is_none()
                || self.seams.report.is_none()
                || self.seams.close.is_none()
            {
                say("the frame hint: this Android has no performance hints");
                return false;
            }
            // APerformanceHint_getManager() calls AServiceManager_waitForService("performance_hint"), which blocks
            // forever on Binder when system_server is stopped (OneiOS takeover mode). Probe non-blockingly first.
            let binder_lib = libc::dlopen(c"libbinder_ndk.so".as_ptr(), libc::RTLD_NOW);
            if !binder_lib.is_null() {
                let check = libc::dlsym(binder_lib, c"AServiceManager_checkService".as_ptr());
                let dec = libc::dlsym(binder_lib, c"AIBinder_decStrong".as_ptr());
                if !check.is_null() {
                    let check_fn: unsafe extern "C" fn(*const std::ffi::c_char) -> *mut c_void =
                        std::mem::transmute(check);
                    let svc = check_fn(c"performance_hint".as_ptr());
                    if svc.is_null() {
                        say("the frame hint: performance_hint service is not running");
                        return false;
                    }
                    if !dec.is_null() {
                        let dec_fn: unsafe extern "C" fn(*mut c_void) = std::mem::transmute(dec);
                        dec_fn(svc);
                    }
                }
            }
            let get_manager = std::mem::transmute::<*mut c_void, GetManager>(get_manager);
            self.manager = get_manager();
        }
        if self.manager.is_null() {
            say("the frame hint: no performance hint manager");
            return false;
        }
        true
    }

    /// An optional fallback size for a refused session.
    fn platform_limit(&self) -> usize {
        let Some(max_threads) = self.seams.max_threads else { return 0 };
        if self.manager.is_null() {
            return 0;
        }
        let max = unsafe { max_threads(self.manager) };
        if max > 0 {
            max as usize
        } else {
            0
        }
    }

    /// Rank threads only on fallback. Within each group keep current members ahead of new arrivals, so a new host
    /// thread can replace a library worker without displacing a peer.
    fn preferred(&self) -> Vec<i32> {
        let mut chosen = self.all.clone();
        let reporter = (self.seams.self_.unwrap())();
        let kind = self.seams.thread_kind.unwrap();
        // Cache the key so each other thread needs only one comm read. Preserve TID order for ties.
        chosen.sort_by_cached_key(|&tid| {
            let role = if tid == reporter { ThreadKind::Reporter } else { kind(tid) };
            (role, self.tids.binary_search(&tid).is_err())
        });
        chosen
    }

    /// A refused setThreads leaves the previous session in place.
    fn try_threads(&mut self, want: &[i32], count: usize, say: fn(&str)) -> bool {
        if !self.session.is_null() {
            if unsafe { (self.seams.set_threads.unwrap())(self.session, want.as_ptr(), count) } != 0 {
                return false;
            }
        } else {
            let target = if self.target_ns != 0 { self.target_ns } else { K_SECOND_NS / 60 };
            self.session = unsafe { (self.seams.create.unwrap())(self.manager, want.as_ptr(), count, target) };
            if self.session.is_null() {
                return false;
            }
        }
        self.tids = want[..count].to_vec();
        self.tids.sort();
        self.refused = false;
        if count < want.len() {
            say(&format!("the frame hint: the session takes {} of the {} threads", count, want.len()));
        }
        true
    }

    fn update_threads(&mut self, now: i64, say: fn(&str)) {
        self.threads_at = now;
        let all = (self.seams.threads.unwrap())();
        if all.is_empty() || all == self.all {
            return;
        }
        self.all = all;
        if !self.session.is_null() && self.all == self.tids {
            return;
        }
        if !self.session.is_null() && self.seams.set_threads.is_none() {
            unsafe { (self.seams.close.unwrap())(self.session) };
            self.session = std::ptr::null_mut();
        }

        let mut n = self.all.len();
        let mut ranked = Vec::new();
        if n > K_MAX_SESSION_THREADS {
            ranked = self.preferred();
            n = K_MAX_SESSION_THREADS;
            if self.try_threads(&ranked, n, say) {
                return;
            }
        } else {
            let all = self.all.clone();
            if self.try_threads(&all, n, say) {
                return;
            }
        }
        let first = n; // the largest count actually handed over, for the refusal line
        if n > 1 {
            if ranked.is_empty() {
                ranked = self.preferred();
            }
            let cap = self.platform_limit();
            while n > 1 {
                n = if cap != 0 && cap < n { cap } else { n.div_ceil(2) };
                if self.try_threads(&ranked, n, say) {
                    return;
                }
            }
        }
        if self.session.is_null() {
            self.tids.clear();
        }
        self.refused(first, say);
    }

    /// The log's one line for a refused session, for as long as none is taken.
    fn refused(&mut self, asked: usize, say: fn(&str)) {
        if self.refused {
            return;
        }
        self.refused = true;
        say(&format!("the frame hint: the session of {asked} threads was refused"));
    }

    /// Once a second while frames are reported: how many, their median and longest time, and the target.
    fn note(&mut self, now: i64, actual_ns: i64, say: fn(&str)) {
        if self.times.len() < K_TIMES {
            self.times.push(actual_ns);
        }
        if self.since == 0 {
            self.since = now;
        }
        if now - self.since < K_SECOND_NS {
            return;
        }
        self.times.sort();
        say(&format!(
            "the frame hint: {} frames in {:.2} s took {:.1} ms from swap to picture at the median (longest {:.1}) \
             against {:.2} ms; {} threads",
            self.times.len(),
            (now - self.since) as f64 / 1e9,
            self.times[self.times.len() / 2] as f64 / 1e6,
            *self.times.last().unwrap() as f64 / 1e6,
            self.target_ns as f64 / 1e6,
            self.tids.len()
        ));
        self.times.clear();
        self.since = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as M;

    // One test at a time drives these: the seams are plain functions.
    static SERIAL: M<()> = M::new(());
    static FAKE: M<Fake> = M::new(Fake::new());

    struct Fake {
        threads: Vec<i32>,
        workers: Vec<i32>,
        self_: i32,
        now: i64,
        cap: i32,
        refuse_above: usize,
        creates: usize,
        sets: usize,
        closes: usize,
        scans: usize,
        targets: Vec<i64>,
        reports: Vec<i64>,
        asked: Vec<usize>,
        made: Vec<Vec<i32>>,
        set_to: Vec<Vec<i32>>,
        log: Vec<String>,
    }

    impl Fake {
        const fn new() -> Self {
            Self {
                threads: Vec::new(),
                workers: Vec::new(),
                self_: 0,
                now: 0,
                cap: 0,
                refuse_above: usize::MAX,
                creates: 0,
                sets: 0,
                closes: 0,
                scans: 0,
                targets: Vec::new(),
                reports: Vec::new(),
                asked: Vec::new(),
                made: Vec::new(),
                set_to: Vec::new(),
                log: Vec::new(),
            }
        }

        fn reset(&mut self) {
            *self = Self::new();
        }

        fn logged(&self, text: &str) -> usize {
            self.log.iter().filter(|l| l.contains(text)).count()
        }
    }

    fn say(s: &str) {
        FAKE.lock().unwrap().log.push(s.to_string());
    }
    fn seam_threads() -> Vec<i32> {
        let mut f = FAKE.lock().unwrap();
        f.scans += 1;
        f.threads.clone()
    }
    fn seam_now() -> i64 {
        FAKE.lock().unwrap().now
    }
    fn seam_self() -> i32 {
        FAKE.lock().unwrap().self_
    }
    fn seam_kind(tid: i32) -> ThreadKind {
        if FAKE.lock().unwrap().workers.contains(&tid) {
            ThreadKind::Library
        } else {
            ThreadKind::Host
        }
    }
    unsafe extern "C" fn seam_create(_m: *mut c_void, tids: *const i32, n: usize, _target: i64) -> *mut c_void {
        let mut f = FAKE.lock().unwrap();
        f.creates += 1;
        f.asked.push(n);
        f.made.push(std::slice::from_raw_parts(tids, n).to_vec());
        if n > f.refuse_above {
            std::ptr::null_mut()
        } else {
            8 as *mut c_void
        }
    }
    unsafe extern "C" fn seam_update(_s: *mut c_void, t: i64) -> i32 {
        FAKE.lock().unwrap().targets.push(t);
        0
    }
    unsafe extern "C" fn seam_report(_s: *mut c_void, a: i64) -> i32 {
        FAKE.lock().unwrap().reports.push(a);
        0
    }
    unsafe extern "C" fn seam_close(_s: *mut c_void) {
        FAKE.lock().unwrap().closes += 1;
    }
    unsafe extern "C" fn seam_set_threads(_s: *mut c_void, tids: *const i32, n: usize) -> i32 {
        let mut f = FAKE.lock().unwrap();
        f.sets += 1;
        f.set_to.push(std::slice::from_raw_parts(tids, n).to_vec());
        if n > f.refuse_above {
            -1
        } else {
            0
        }
    }
    unsafe extern "C" fn seam_max_threads(_m: *mut c_void) -> i32 {
        FAKE.lock().unwrap().cap
    }

    fn test_seams() -> Seams {
        Seams {
            threads: Some(seam_threads),
            now: Some(seam_now),
            self_: Some(seam_self),
            thread_kind: Some(seam_kind),
            create: Some(seam_create),
            update_target: Some(seam_update),
            report: Some(seam_report),
            close: Some(seam_close),
            set_threads: Some(seam_set_threads),
            max_threads: Some(seam_max_threads),
        }
    }

    fn second(hint: &FrameHint) {
        FAKE.lock().unwrap().now += K_SECOND_NS;
        hint.report(5_000_000, 8_333_333);
    }

    #[test]
    fn reports_against_three_quarters_and_pads_after_idle() {
        let _g = SERIAL.lock().unwrap();
        {
            let mut f = FAKE.lock().unwrap();
            f.reset();
            f.threads = (1..=10).collect();
            f.now = 1;
        }
        let h = FrameHint::with_seams(say, test_seams(), std::ptr::dangling_mut::<c_void>());
        h.report(4_000_000, 8_333_333);
        {
            let f = FAKE.lock().unwrap();
            assert_eq!(f.asked, vec![10]);
            assert_eq!(f.targets, vec![6_249_999]);
            assert_eq!(f.reports, vec![4_000_000]);
        }
        FAKE.lock().unwrap().now = 1 + 300_000_000;
        h.report(4_000_000, 8_333_333);
        assert_eq!(FAKE.lock().unwrap().reports.last().copied(), Some(2 * 6_249_999));
        // A second or more is not a frame.
        h.report(K_SECOND_NS, 8_333_333);
        assert_eq!(FAKE.lock().unwrap().reports.len(), 2);
    }

    #[test]
    fn a_refused_session_halves_down() {
        let _g = SERIAL.lock().unwrap();
        {
            let mut f = FAKE.lock().unwrap();
            f.reset();
            f.threads = (1..=10).collect();
            f.workers = (6..=10).collect();
            f.self_ = 7;
            f.refuse_above = 3;
            f.now = 1;
        }
        let h = FrameHint::with_seams(say, test_seams(), std::ptr::dangling_mut::<c_void>());
        h.report(4_000_000, 8_333_333);
        // 10 refused, then 5, then 3.
        {
            let f = FAKE.lock().unwrap();
            assert_eq!(f.asked, vec![10, 5, 3]);
            assert_eq!(f.logged("the frame hint: the session takes 3 of the 10 threads"), 1);
        }
        let s = h.lock.lock().unwrap();
        // self (7) first, then the host's own threads.
        assert_eq!(s.tids, vec![1, 2, 7]);
    }

    #[test]
    fn thread_cap_limits_session_and_set_threads_to_32() {
        let _g = SERIAL.lock().unwrap();
        {
            let mut f = FAKE.lock().unwrap();
            f.reset();
            f.self_ = 130;
            f.threads = (101..=145).collect(); // 45 threads, none refused
        }
        let hint = FrameHint::with_seams(say, test_seams(), std::ptr::dangling_mut::<c_void>());
        second(&hint);
        {
            let f = FAKE.lock().unwrap();
            assert_eq!(f.asked, vec![32], "never more than 32 ids are handed over");
            assert_eq!(f.made[0].len(), 32);
            assert_eq!(f.made[0][0], 130, "reporter's thread comes first");
            assert_eq!(f.made[0].last().copied(), Some(132), "host's threads follow in order");
            assert_eq!(f.logged("takes 32 of the 45 threads"), 1, "one line for the truncated session");
        }
        FAKE.lock().unwrap().threads.extend(146..=150);
        second(&hint);
        second(&hint);
        let f = FAKE.lock().unwrap();
        assert_eq!(f.sets, 1);
        assert_eq!(f.set_to[0].len(), 32, "a grown set is still capped at 32 through setThreads");
    }

    #[test]
    fn capped_session_keeps_window_and_frame_threads_before_workers() {
        let _g = SERIAL.lock().unwrap();
        {
            let mut f = FAKE.lock().unwrap();
            f.reset();
            f.threads = (1..=9).collect();
            f.self_ = 7;
            f.cap = 5;
            f.refuse_above = 5;
        }
        let mut seams = test_seams();
        seams.thread_kind = Some(|tid| {
            classify(match tid {
                1 | 7 => b"reims-vgpu.grap",
                3 => b"m2v-submit",
                5 => b"gpu-service",
                6 => b"scanout-link",
                8 => b"m2v-complete",
                9 => b"reims-vgpu.wind\n",
                _ => b"host",
            })
        });
        let hint = FrameHint::with_seams(say, seams, std::ptr::dangling_mut::<c_void>());
        second(&hint);
        assert_eq!(FAKE.lock().unwrap().made[1], [7, 9, 3, 5, 6]);
    }

    #[test]
    fn cap_after_refusal_tries_32_then_advertised_cap() {
        let _g = SERIAL.lock().unwrap();
        {
            let mut f = FAKE.lock().unwrap();
            f.reset();
            f.self_ = 130;
            f.cap = 5;
            f.refuse_above = 5;
            f.threads = (101..=146).collect();
        }
        let hint = FrameHint::with_seams(say, test_seams(), std::ptr::dangling_mut::<c_void>());
        second(&hint);
        let f = FAKE.lock().unwrap();
        assert_eq!(f.asked, vec![32, 5], "try the advertised five after 32 of the 46 were refused");
        assert_eq!(f.made.len(), 2);
        assert_eq!(f.made[1].len(), 5);
        assert_eq!(f.made[1][0], 130, "takes the thread reporting the frame first");
        assert_eq!(f.logged("refused"), 0, "no final refusal");
    }

    #[test]
    fn refusal_over_cap_logs_32_threads() {
        let _g = SERIAL.lock().unwrap();
        {
            let mut f = FAKE.lock().unwrap();
            f.reset();
            f.self_ = 130;
            f.refuse_above = 0;
            f.threads = (101..=145).collect();
        }
        let hint = FrameHint::with_seams(say, test_seams(), std::ptr::dangling_mut::<c_void>());
        second(&hint);
        let f = FAKE.lock().unwrap();
        assert_eq!(f.asked, vec![32, 16, 8, 4, 2, 1]);
        assert_eq!(f.logged("the session of 32 threads was refused"), 1);
    }
}
