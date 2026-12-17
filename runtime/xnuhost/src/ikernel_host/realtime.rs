// SPDX-License-Identifier: MIT
//! Realtime threads for iOS, bounded (owner decision 2026-12-12; `ikernel-realtime=1`, the default in this mode).
//!
//! iOS marks some threads realtime itself: Mach `THREAD_TIME_CONSTRAINT_POLICY` (CoreAudio's IO threads, Core
//! Animation's render and display-link threads) and the realtime form of QoS USER_INTERACTIVE (the HID event threads).
//! ikernel maps those, and only those, to `SCHED_FIFO` with [`fifo_priority`] (the Rust port's threads.rs / Mach
//! thread_policy calls it the same way). xnuhost grants and polices it, so the way back to One UI always works:
//!
//! - the ikernel process tree loses `CAP_SYS_NICE` (bounding, permitted, effective, inheritable and ambient sets) and
//!   gets `RLIMIT_RTPRIO` = [`BAND_MAX`]: no thread of it can go above the band, whatever it asks;
//! - `RLIMIT_RTTIME` = [`RTTIME_SOFT_US`] (SIGXCPU) and [`RTTIME_HARD_US`] (SIGKILL): a realtime thread that runs that
//!   long without blocking is stopped, so a spinning one can never hold a core;
//! - the kernel's RT throttling stays on: `/proc/sys/kernel/sched_rt_runtime_us` is read and checked at the start and
//!   never written. With throttling off (-1) the band is not granted (`RLIMIT_RTPRIO` 0);
//! - xnuhost's thread that guards the return (the supervisor: stop signals, the child's end, the teardown) runs at
//!   [`GUARD_PRIORITY`], above the band, and blocks in one poll; it is the only realtime thread of xnuhost's own;
//! - with `ikernel-realtime=0`, `RLIMIT_RTPRIO` is 0: no thread of iOS can be realtime, and the guard stays CFS;
//! - never on the side keys, never `/sys/power`, never a reboot: unchanged.
//!
//! Without `CAP_SYS_NICE` the `ikernel` and `ikernel-gpuhost` trees may still lower their nice to [`NICE_FLOOR`]
//! (`RLIMIT_NICE`), but this kernel refuses every `uclamp` change of their own (Boot #17:
//! `sched_setattr(uclamp.min=0) failed for launchd: errno 1`; CapEff `000001ffff7fffff`, bit 23 gone, against
//! xnuhost's `000001ffffffffff`). The capability stays dropped in both children: with `CAP_SYS_NICE` retained,
//! `RLIMIT_RTPRIO` (`BAND_MAX = 40`) would no longer bound the tree and a runaway guest thread could claim
//! `SCHED_FIFO` above [`GUARD_PRIORITY`] (50), breaking the safe-return guarantee. Instead, root `xnuhost` keeps
//! `CAP_SYS_NICE` and mirrors `uclamp.min` onto `SCHED_OTHER` threads (`KEEP_POLICY`, never realtime) in
//! `kgsl_boost.rs`'s `UiClamp`: 768 on compositor/shell/hot GPU display threads (`backboardd`, `SpringBoard`,
//! `reims-vgpu.wind`, `m2v-submit`, `m2v-complete`, `gpu-service`, `scanout-link`, `display-link`, or `nice <= -8`)
//! and 512 on interactive apps, `MercuryPosterEx`/`PosterBoard`, `ikernel-gpuhost` Vulkan/Metal threads, `CommCenter`,
//! or `nice <= -4`, restoring to 0 on idle, display off, and stop. [`uclamp_mirror_nice_reachable`] checks that the
//! nice tiers it reads are ones the children can set themselves.

/// The band iOS's realtime threads get: SCHED_FIFO 1..=40.
pub const BAND_MIN: u32 = 1;
pub const BAND_MAX: u32 = 40;
/// xnuhost's return guard: above the band.
pub const GUARD_PRIORITY: u32 = 50;
/// RLIMIT_RTTIME: CPU time a realtime thread may take without a blocking call (microseconds). SIGXCPU at the soft
/// limit (ikernel demotes the thread), SIGKILL at the hard one.
pub const RTTIME_SOFT_US: u64 = 200_000;
pub const RTTIME_HARD_US: u64 = 1_000_000;
/// RLIMIT_NICE: iOS's threads may raise themselves to nice -8 (Android's URGENT_DISPLAY), as a foreground app's.
pub const NICE_FLOOR: i32 = -8;
/// linux/capability.h
pub const CAP_SYS_NICE_BIT: u32 = 23;
const CAP_SYS_NICE: u32 = CAP_SYS_NICE_BIT;

/// Reports whether a `/proc/<pid>/status` snapshot (or bare hex `CapEff` value) has `CAP_SYS_NICE` (bit 23) set.
pub fn cap_eff_has_sys_nice(status_or_hex: &str) -> Option<bool> {
    let hex = status_or_hex
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .map(str::trim)
        .unwrap_or_else(|| status_or_hex.trim());
    if hex.is_empty() {
        return None;
    }
    let mask = u64::from_str_radix(hex, 16).ok()?;
    Some((mask & (1u64 << CAP_SYS_NICE_BIT)) != 0)
}

/// Whether a nice value xnuhost mirrors into `uclamp.min` is one the ikernel tree can give itself under `policy`
/// (`RLIMIT_NICE` = 20 - the lowest nice, no `CAP_SYS_NICE`): otherwise the mirror would wait for a tier that never
/// comes.
pub fn uclamp_mirror_nice_reachable(policy: &Policy, nice: i32) -> bool {
    (-20..=19).contains(&nice) && i64::from(20 - nice) <= policy.nice_limit as i64
}

/// Linux `SCHED_OTHER` (normal CFS scheduling policy).
pub const SCHED_OTHER: u32 = 0;
/// Default unbounded `uclamp.max` ceiling.
pub const UCLAMP_MAX_UNBOUNDED: u32 = 1024;
/// Background-only `uclamp.max` ceilings applied under sustained thermal pressure (`thermal_link.rs`).
/// Keeps background iOS daemons (`nice >= 0`, `util_min == 0`) off high-voltage Prime/Big OPP so Samsung's kernel
/// thermal daemon has more headroom before throttling foreground `SpringBoard` / `backboardd`. Never touches
/// foreground/UI/compositor/GPU/audio/realtime/boosted threads or GPU clocks.
pub const BG_BACKOFF_MODERATE_UCLAMP_MAX: u32 = 512;
pub const BG_BACKOFF_HEAVY_UCLAMP_MAX: u32 = 320;
pub const BG_BACKOFF_TRAPPING_UCLAMP_MAX: u32 = 192;

/// Process `comm` names (15-byte Linux task names) that always remain uncapped under background thermal backoff
/// (including every process `kgsl_boost.rs`'s `UiClamp` may boost so `uclamp.max` never conflicts with `uclamp.min`).
pub const THERMAL_BG_PROTECTED_COMMS: [&str; 14] = [
    "backboardd",
    "SpringBoard",
    "WindowServer",
    "ikernel-gpuhost",
    "audiomxd",
    "mediaserverd",
    "launchd",
    "xnuhost",
    "UIKitSystem",
    "runningboardd",
    "CommCenter",
    "PosterBoard",
    "OneiOS",
    "ikernel",
];

/// Background-only `uclamp.max` ceiling for an Apple `OSThermalNotification` pressure level (`0..=50`).
/// Returns [`UCLAMP_MAX_UNBOUNDED`] (`1024`) for `NOMINAL` (`0`) and `LIGHT` (`10`).
pub fn thermal_bg_uclamp_max(level: u32) -> u32 {
    if level < 20 {
        UCLAMP_MAX_UNBOUNDED
    } else if level < 30 {
        BG_BACKOFF_MODERATE_UCLAMP_MAX
    } else if level < 40 {
        BG_BACKOFF_HEAVY_UCLAMP_MAX
    } else {
        BG_BACKOFF_TRAPPING_UCLAMP_MAX
    }
}

/// Whether a descendant thread may receive a background-only `uclamp.max` thermal ceiling.
/// Strictly limited to unboosted `SCHED_OTHER` background daemon threads (`nice >= 0`, `util_min == 0`) outside the
/// protected foreground/UI/compositor/GPU/audio/system process set.
pub fn is_thermal_bg_backoff_eligible(policy: u32, nice: i32, util_min: u32, proc_comm: &str) -> bool {
    policy == SCHED_OTHER
        && nice >= 0
        && util_min == 0
        && !THERMAL_BG_PROTECTED_COMMS.contains(&proc_comm)
        && !proc_comm.contains("PosterEx")
}

// Android libc does not expose this resource ID. Match the NDK's asm-generic/resource.h.
#[cfg(target_os = "android")]
const RLIMIT_RTTIME: libc::c_int = 15;
#[cfg(not(target_os = "android"))]
use libc::RLIMIT_RTTIME;

/// What a thread of iOS asks for, as ikernel sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadRequest {
    /// Mach THREAD_TIME_CONSTRAINT_POLICY: period, computation and constraint in nanoseconds.
    TimeConstraint { period_ns: u64, computation_ns: u64, constraint_ns: u64 },
    /// QoS USER_INTERACTIVE with the realtime flag (HID event threads).
    UserInteractiveRealtime,
    /// Anything else: CFS.
    Other,
}

/// The SCHED_FIFO priority for a request, None for CFS. Tighter constraints rank higher; every value is in the band.
/// - a time constraint of at most 5 ms (audio IO cycles): 40;
/// - any other time constraint (render server, display link: 8.3 ms at 120 Hz): 30;
/// - realtime USER_INTERACTIVE (HID): 20;
/// - a time constraint with no computation or a computation larger than its constraint is malformed: CFS.
pub fn fifo_priority(r: ThreadRequest) -> Option<u32> {
    let p = match r {
        ThreadRequest::TimeConstraint { period_ns: _, computation_ns, constraint_ns } => {
            if computation_ns == 0 || constraint_ns == 0 || computation_ns > constraint_ns {
                return None;
            }
            if constraint_ns <= 5_000_000 {
                40
            } else {
                30
            }
        }
        ThreadRequest::UserInteractiveRealtime => 20,
        ThreadRequest::Other => return None,
    };
    Some(p.clamp(BAND_MIN, BAND_MAX))
}

/// The kernel's RT throttling, as /proc/sys/kernel says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Throttle {
    pub runtime_us: i64,
    pub period_us: i64,
}

impl Throttle {
    pub fn read(root: &str) -> Option<Throttle> {
        let n = |f: &str| std::fs::read_to_string(format!("{root}/proc/sys/kernel/{f}")).ok()?.trim().parse().ok();
        Some(Throttle { runtime_us: n("sched_rt_runtime_us")?, period_us: n("sched_rt_period_us")? })
    }

    /// Throttling is on: realtime tasks leave the CPU for part of each period, so CFS (the switch, the return) runs.
    pub fn on(&self) -> bool {
        self.runtime_us >= 0 && self.period_us > 0 && self.runtime_us < self.period_us
    }
}

/// The limits the ikernel tree runs under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// RLIMIT_RTPRIO: 0 none.
    pub rtprio: u32,
    pub rttime_soft_us: u64,
    pub rttime_hard_us: u64,
    /// RLIMIT_NICE (20 - the lowest nice).
    pub nice_limit: u64,
    /// The guard thread's SCHED_FIFO priority, None: CFS.
    pub guard: Option<u32>,
}

impl Policy {
    /// `wanted`: ikernel-realtime; `throttle`: what /proc says (None unreadable: not granted).
    pub fn decide(wanted: bool, throttle: Option<Throttle>) -> Policy {
        let granted = wanted && throttle.is_some_and(|t| t.on());
        Policy {
            rtprio: if granted { BAND_MAX } else { 0 },
            rttime_soft_us: RTTIME_SOFT_US,
            rttime_hard_us: RTTIME_HARD_US,
            nice_limit: (20 - NICE_FLOOR) as u64,
            guard: granted.then_some(GUARD_PRIORITY),
        }
    }

    /// CFS-only limits for non-realtime helpers (`ikernel-gpuhost` / shader compilers): keeps `nice_limit` for
    /// `nice -8` UI priority, grants zero `RLIMIT_RTPRIO` (so no helper/Vulkan thread can enter `SCHED_FIFO`), and
    /// leaves `RLIMIT_RTTIME` unbounded so heavy Metal/Turnip shader compilation (e.g. Camera Cinematic mode) can
    /// never trigger `SIGXCPU` (signal 24).
    pub fn cfs_only(&self) -> Policy {
        Policy {
            rtprio: 0,
            rttime_soft_us: libc::RLIM_INFINITY,
            rttime_hard_us: libc::RLIM_INFINITY,
            nice_limit: self.nice_limit,
            guard: None,
        }
    }

    pub fn line(&self, throttle: Option<Throttle>) -> String {
        let rt = throttle.map_or_else(|| "unreadable".to_owned(), |t| format!("{}/{}", t.runtime_us, t.period_us));
        if self.rtprio == 0 {
            format!("ikernel: realtime off (rt_runtime={rt}): iOS's threads stay CFS")
        } else {
            format!(
                "ikernel: realtime band={}..{} rttime={}ms rt_runtime={rt} guard={}",
                BAND_MIN,
                self.rtprio,
                self.rttime_soft_us / 1000,
                self.guard.unwrap_or(0)
            )
        }
    }
}

/// In the child between fork and exec (async-signal-safe: system calls only): the limits set and CAP_SYS_NICE gone
/// for good. Returns the errno of the first call that failed.
///
/// # Safety
/// Only in a freshly forked child before exec.
pub unsafe fn apply_in_child(p: &Policy) -> Result<(), i32> {
    macro_rules! set {
        ($res:expr, $soft:expr, $hard:expr) => {{
            let l = libc::rlimit { rlim_cur: $soft as libc::rlim_t, rlim_max: $hard as libc::rlim_t };
            // SAFETY: setrlimit reads `l`.
            if unsafe { libc::setrlimit($res, &l) } != 0 {
                return Err(errno());
            }
        }};
    }
    set!(libc::RLIMIT_RTPRIO, p.rtprio, p.rtprio);
    set!(RLIMIT_RTTIME, p.rttime_soft_us, p.rttime_hard_us);
    set!(libc::RLIMIT_NICE, p.nice_limit, p.nice_limit);
    // SAFETY: prctl with integer arguments.
    unsafe {
        libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0);
        if libc::prctl(libc::PR_CAPBSET_DROP, CAP_SYS_NICE as libc::c_ulong, 0, 0, 0) != 0 {
            let e = errno();
            // EINVAL: no such capability on this kernel; anything else (EPERM without CAP_SETPCAP) is fine as long as
            // the process has no CAP_SYS_NICE to drop below, checked by capset.
            if e != libc::EINVAL && e != libc::EPERM {
                return Err(e);
            }
        }
    }
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let mut h = Header { version: 0x2008_0522, pid: 0 }; // _LINUX_CAPABILITY_VERSION_3
    let mut d = [Data { effective: 0, permitted: 0, inheritable: 0 }; 2];
    // SAFETY: capget fills `d` (two words for version 3).
    if unsafe { libc::syscall(libc::SYS_capget, &mut h as *mut Header, d.as_mut_ptr()) } != 0 {
        return Err(errno());
    }
    let bit = 1u32 << CAP_SYS_NICE;
    d[0].effective &= !bit;
    d[0].permitted &= !bit;
    d[0].inheritable &= !bit;
    // SAFETY: capset reads `d`.
    if unsafe { libc::syscall(libc::SYS_capset, &mut h as *mut Header, d.as_ptr()) } != 0 {
        return Err(errno());
    }
    Ok(())
}

/// This thread's errno (async-signal-safe: a read of a thread-local).
fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// The calling thread to SCHED_FIFO `priority` (the guard). Err: the errno.
pub fn set_this_thread_fifo(priority: u32) -> Result<(), i32> {
    let param = libc::sched_param { sched_priority: priority as i32 };
    // SAFETY: pid 0 is the calling thread; `param` is read.
    if unsafe { libc::sched_setscheduler(0, libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK, &param) } != 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_ios_marks_realtime_and_always_in_the_band() {
        let tc = |c, k| ThreadRequest::TimeConstraint { period_ns: 2_666_666, computation_ns: c, constraint_ns: k };
        assert_eq!(fifo_priority(tc(1_000_000, 2_666_666)), Some(40), "audio IO");
        assert_eq!(
            fifo_priority(ThreadRequest::TimeConstraint {
                period_ns: 8_333_333,
                computation_ns: 4_000_000,
                constraint_ns: 8_333_333
            }),
            Some(30),
            "render server at 120 Hz"
        );
        assert_eq!(fifo_priority(ThreadRequest::UserInteractiveRealtime), Some(20));
        assert_eq!(fifo_priority(ThreadRequest::Other), None);
        assert_eq!(fifo_priority(tc(0, 1)), None, "no computation: malformed");
        assert_eq!(fifo_priority(tc(3, 2)), None, "computation past the constraint: malformed");
        for c in [1, 1000, 5_000_000, 10_000_000, u64::MAX / 2] {
            let p = fifo_priority(tc(1, c)).unwrap();
            assert!((BAND_MIN..=BAND_MAX).contains(&p));
            assert!(p < GUARD_PRIORITY, "the return guard stays above iOS");
        }
    }

    #[test]
    fn limits_follow_the_switch_and_the_kernels_throttling() {
        let on = Throttle { runtime_us: 950_000, period_us: 1_000_000 };
        let p = Policy::decide(true, Some(on));
        assert_eq!(p.rtprio, 40);
        assert_eq!((p.rttime_soft_us, p.rttime_hard_us), (200_000, 1_000_000));
        assert_eq!(p.guard, Some(50));
        assert_eq!(p.nice_limit, 28);
        assert_eq!(p.line(Some(on)), "ikernel: realtime band=1..40 rttime=200ms rt_runtime=950000/1000000 guard=50");
        let off = Policy::decide(false, Some(on));
        assert_eq!((off.rtprio, off.guard), (0, None), "ikernel-realtime=0: the rollback");
        assert!(off.line(Some(on)).starts_with("ikernel: realtime off"));
        let unthrottled = Throttle { runtime_us: -1, period_us: 1_000_000 };
        assert!(!unthrottled.on());
        assert_eq!(Policy::decide(true, Some(unthrottled)).rtprio, 0, "never granted without RT throttling");
        assert_eq!(Policy::decide(true, None).rtprio, 0, "nor when /proc cannot be read");
        assert!(!Throttle { runtime_us: 1_000_000, period_us: 1_000_000 }.on());
        // RLIMIT_RTTIME applies even with the band off: a thread that got realtime otherwise is still bounded.
        assert_eq!(off.rttime_soft_us, RTTIME_SOFT_US);
        let cfs = p.cfs_only();
        assert_eq!(cfs.rtprio, 0);
        assert_eq!(cfs.guard, None);
        assert_eq!(cfs.nice_limit, p.nice_limit);
        assert_eq!((cfs.rttime_soft_us, cfs.rttime_hard_us), (libc::RLIM_INFINITY, libc::RLIM_INFINITY));
    }

    #[test]
    fn ui_tiers_reachable_without_cap_sys_nice_in_both_modes() {
        // ikernel's UI tiers (proc.rs UiSchedTier: -8 compositor/shell, -4 apps) must be settable by the tree itself,
        // with the band granted or not, since xnuhost's uclamp mirror keys on them.
        for p in [
            Policy::decide(true, Some(Throttle { runtime_us: 950_000, period_us: 1_000_000 })),
            Policy::decide(false, None),
        ] {
            assert!(uclamp_mirror_nice_reachable(&p, -8));
            assert!(uclamp_mirror_nice_reachable(&p, -4));
            assert!(uclamp_mirror_nice_reachable(&p, 0));
            assert!(!uclamp_mirror_nice_reachable(&p, -9), "below the floor needs CAP_SYS_NICE");
            assert!(!uclamp_mirror_nice_reachable(&p, -21));
        }
        assert_eq!(NICE_FLOOR, -8);
    }

    #[test]
    fn throttle_is_read_not_written() {
        let dir = std::env::temp_dir().join(format!("xnuhost-rt-{}", std::process::id()));
        let k = dir.join("proc/sys/kernel");
        std::fs::create_dir_all(&k).unwrap();
        std::fs::write(k.join("sched_rt_runtime_us"), "950000\n").unwrap();
        std::fs::write(k.join("sched_rt_period_us"), "1000000\n").unwrap();
        let root = dir.to_str().unwrap();
        assert_eq!(Throttle::read(root), Some(Throttle { runtime_us: 950_000, period_us: 1_000_000 }));
        assert_eq!(std::fs::read_to_string(k.join("sched_rt_runtime_us")).unwrap(), "950000\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn child_limits_take_effect() {
        // CI has no CAP_SYS_RESOURCE; its hard RTPRIO and NICE limits can both be zero. Lower the fixture's
        // requested limits to what this host can set. Production policy still fails if its limits cannot be set.
        let mut p = Policy::decide(true, Some(Throttle { runtime_us: 950_000, period_us: 1_000_000 }));
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: getrlimit fills a valid local struct.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_RTPRIO, &mut limit) }, 0);
        p.rtprio = p.rtprio.min(u32::try_from(limit.rlim_max).unwrap_or(u32::MAX));
        // SAFETY: as above.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NICE, &mut limit) }, 0);
        p.nice_limit = p.nice_limit.min(limit.rlim_max);
        // SAFETY: fork in a test; the child only makes system calls and _exits.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed: {}", std::io::Error::last_os_error());
        if pid == 0 {
            // SAFETY: the child before exec (it never execs).
            let ok = unsafe { apply_in_child(&p) }.is_ok();
            let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            // SAFETY: getrlimit fills `l`.
            let rtprio_ok = unsafe { libc::getrlimit(libc::RLIMIT_RTPRIO, &mut l) } == 0
                && (l.rlim_cur, l.rlim_max) == (p.rtprio as libc::rlim_t, p.rtprio as libc::rlim_t);
            // SAFETY: as above.
            let rttime_ok = unsafe { libc::getrlimit(RLIMIT_RTTIME, &mut l) } == 0
                && (l.rlim_cur, l.rlim_max) == (RTTIME_SOFT_US as libc::rlim_t, RTTIME_HARD_US as libc::rlim_t);
            // SAFETY: as above.
            let nice_ok = unsafe { libc::getrlimit(libc::RLIMIT_NICE, &mut l) } == 0
                && (l.rlim_cur, l.rlim_max) == (p.nice_limit as libc::rlim_t, p.nice_limit as libc::rlim_t);
            // A priority above the applied limit is refused (no CAP_SYS_NICE).
            let param = libc::sched_param { sched_priority: p.rtprio as i32 + 1 };
            // SAFETY: sched_setscheduler on this process.
            let above = unsafe { libc::sched_setscheduler(0, libc::SCHED_FIFO, &param) } == 0;
            // Verify bit 23 (CAP_SYS_NICE) is cleared in CapEff via /proc/self/status.
            let cap_cleared = std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|s| cap_eff_has_sys_nice(&s))
                .is_none_or(|has| !has);
            // SAFETY: _exit in the forked child.
            unsafe {
                libc::_exit(if ok && rtprio_ok && rttime_ok && nice_ok && !above && cap_cleared { 0 } else { 1 })
            };
        }
        let mut status = 0;
        // SAFETY: waits for our child.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0, "status {status:#x}");
    }

    #[test]
    fn cap_eff_parses_boot17_xnuhost_and_ikernel_masks() {
        // Boot #17 live masks: xnuhost kept CAP_SYS_NICE (bit 23), ikernel dropped it.
        assert_eq!(cap_eff_has_sys_nice("000001ffffffffff"), Some(true));
        assert_eq!(cap_eff_has_sys_nice("000001ffff7fffff"), Some(false));
        assert_eq!(cap_eff_has_sys_nice("Name:\tikernel\nCapEff:\t000001ffff7fffff\n"), Some(false));
        assert_eq!(cap_eff_has_sys_nice("Name:\txnuhost\nCapEff:\t000001ffffffffff\n"), Some(true));
        assert_eq!(cap_eff_has_sys_nice(""), None);
        assert_eq!(cap_eff_has_sys_nice("not-hex"), None);
    }

    #[test]
    fn thermal_bg_backoff_policy_never_caps_foreground_ui_gpu_or_realtime() {
        assert_eq!(thermal_bg_uclamp_max(0), UCLAMP_MAX_UNBOUNDED);
        assert_eq!(thermal_bg_uclamp_max(10), UCLAMP_MAX_UNBOUNDED);
        assert_eq!(thermal_bg_uclamp_max(20), BG_BACKOFF_MODERATE_UCLAMP_MAX);
        assert_eq!(thermal_bg_uclamp_max(30), BG_BACKOFF_HEAVY_UCLAMP_MAX);
        assert_eq!(thermal_bg_uclamp_max(40), BG_BACKOFF_TRAPPING_UCLAMP_MAX);
        assert_eq!(thermal_bg_uclamp_max(50), BG_BACKOFF_TRAPPING_UCLAMP_MAX);

        // Background daemons at nice >= 0 with no uclamp.min boost are eligible.
        assert!(is_thermal_bg_backoff_eligible(SCHED_OTHER, 0, 0, "searchd"));
        assert!(is_thermal_bg_backoff_eligible(SCHED_OTHER, 10, 0, "cameracaptured"));
        assert!(is_thermal_bg_backoff_eligible(SCHED_OTHER, 4, 0, "biomed"));

        // Realtime, negative nice (foreground apps -4 / compositor -8), boosted threads, and protected procs are never eligible.
        assert!(!is_thermal_bg_backoff_eligible(libc::SCHED_FIFO as u32, 0, 0, "searchd"));
        assert!(!is_thermal_bg_backoff_eligible(SCHED_OTHER, -4, 0, "MobileSafari"));
        assert!(!is_thermal_bg_backoff_eligible(SCHED_OTHER, -8, 0, "backboardd"));
        assert!(!is_thermal_bg_backoff_eligible(SCHED_OTHER, 0, 512, "searchd"));
        for protected in THERMAL_BG_PROTECTED_COMMS {
            assert!(
                !is_thermal_bg_backoff_eligible(SCHED_OTHER, 0, 0, protected),
                "{protected} must never be background-throttled"
            );
        }
        assert!(!is_thermal_bg_backoff_eligible(SCHED_OTHER, 4, 0, "MercuryPosterEx"));
    }
}
