// SPDX-License-Identifier: GPL-3.0-or-later

//! Optional rootless jailbreak support (`/var/jb`), opt-in ElleKit tweak injection, and automatic
//! SpringBoard Safe Mode crash recovery for `ikernel`.
//!
//! Ported from upstream `tiann/iDroid#1381` (author `tqmane`, GPL-3.0-or-later) and adapted for
//! OneiOS's opt-in architecture:
//!
//! - **Strictly off by default**: stock `ikernel` boots stay completely untouched unless the user
//!   opts in via `ONEIOS_IKERNEL_JAILBREAK=1` (or `/var/jb/.oneios_jb_enabled`), and separately
//!   opts in to third-party tweak injection via `ONEIOS_IKERNEL_TWEAKS=1` (or
//!   `/var/jb/.oneios_tweaks_enabled`). Explicit `=0` environment overrides always win for rollback.
//! - **Automatic SpringBoard Safe Mode**: if SpringBoard crashes `SAFE_MODE_CRASH_THRESHOLD` (2)
//!   consecutive times within `SAFE_MODE_WINDOW_NS` (60 s) while ElleKit tweaks are injected,
//!   `ikernel` writes the Safe Mode marker and notice (including the backtrace-matched or loaded
//!   culprit `.dylib`) and suppresses `/var/jb` ElleKit injection on the next launch while keeping
//!   OneiOS's own system shims (such as Ultra Island) intact.
//! - **Tight security boundaries**:
//!   - `CS_STATUS` relaxation (`CS_DEBUGGED`, dropping `CS_HARD|CS_KILL|CS_RESTRICT|CS_REQUIRE_LV`)
//!     is restricted strictly to managed `tweak_injected` processes — never unrelated processes
//!     that set `DYLD_INSERT_LIBRARIES` or live under `/var/jb`.
//!   - No unconditional path-based setuid/root elevation in `ikernel`.
//!   - Root-owned `Library/dpkg` and `etc/apt/sources.list.d` checks prevent unprivileged writes.

use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU8, Ordering};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Environment gate enabling rootless `/var/jb` jailbreak features (`"1"` = on, `"0"` = force off).
pub const ENV_JAILBREAK: &str = "ONEIOS_IKERNEL_JAILBREAK";
/// Environment gate enabling opt-in ElleKit tweak injection (`"1"` = on, `"0"` = force off).
pub const ENV_TWEAKS: &str = "ONEIOS_IKERNEL_TWEAKS";

/// Guest marker enabling rootless `/var/jb` support when `ENV_JAILBREAK` is unset.
pub const MARKER_JAILBREAK_ENABLED: &str = "/var/jb/.oneios_jb_enabled";
/// Guest marker enabling opt-in ElleKit tweak injection when `ENV_TWEAKS` is unset.
pub const MARKER_TWEAKS_ENABLED: &str = "/var/jb/.oneios_tweaks_enabled";
/// Upstream iDroid compatibility marker for opt-in tweaks (only honored when jailbreak is enabled).
pub const MARKER_UPSTREAM_TWEAKS_ENABLED: &str = "/private/var/idroid/tweaks-enabled";

/// Guest marker written when SpringBoard Safe Mode is active.
pub const MARKER_SAFE_MODE: &str = "/var/jb/.oneios_safe_mode";
/// Upstream-compatible Safe Mode notice file consumed by host UI / logs.
pub const NOTICE_SAFE_MODE: &str = "/private/var/idroid/safe-mode.txt";

/// Additional ElleKit / Substrate Safe Mode sentinel files respected before injection.
pub const ELLEKIT_SAFE_MODE_MARKERS: [&str; 4] = [
    MARKER_SAFE_MODE,
    "/var/mobile/.eksafemode",
    "/var/jb/var/mobile/.eksafemode",
    "/var/jb/usr/lib/ellekit/.safemode",
];

/// Canonical SpringBoard executable path inside the iOS guest root.
pub const SPRINGBOARD_PATH: &str = "/System/Library/CoreServices/SpringBoard.app/SpringBoard";
/// OneiOS system shim for SpringBoard that remains active even when third-party tweaks are suppressed.
pub const ULTRA_ISLAND_DYLIB: &str = "/usr/local/lib/liboneios-ultra-island.dylib";

/// Rootless ElleKit injector dylib candidates (checked in priority order).
pub const ELLEKIT_INJECTORS: [&str; 2] =
    ["/var/jb/usr/lib/TweakInject.dylib", "/var/jb/usr/lib/ellekit/libinjector.dylib"];

/// Rootless tweak directories checked for installed `.dylib` tweaks before injecting ElleKit.
pub const TWEAK_DIRS: [&str; 2] = ["/var/jb/usr/lib/TweakInject", "/var/jb/Library/MobileSubstrate/DynamicLibraries"];

/// Default `PATH` environment value when jailbreak support is disabled (stock `ikernel`).
pub const STOCK_PATH_ENV: &str = "PATH=/usr/bin:/bin:/usr/sbin:/sbin";
/// `PATH` environment value when opt-in `/var/jb` jailbreak support is enabled.
pub const JAILBREAK_PATH_ENV: &str =
    "PATH=/var/jb/usr/bin:/var/jb/bin:/var/jb/usr/sbin:/var/jb/sbin:/usr/bin:/bin:/usr/sbin:/sbin";

/// Number of consecutive tweak-injected SpringBoard startup crashes before triggering Safe Mode.
pub const SAFE_MODE_CRASH_THRESHOLD: u32 = 2;
/// Startup window (60 seconds in nanoseconds) during which SpringBoard crashes count toward Safe Mode.
pub const SAFE_MODE_WINDOW_NS: i64 = 60 * 1_000_000_000;

/// Maximum length of the culprit tweak string stored in shared memory.
pub const CULPRIT_CAPACITY: usize = 256;

/// Darwin `CS_OPS_STATUS` bits modified for managed opt-in tweak injection targets.
pub const CS_HARD: u32 = 0x0000_0100;
pub const CS_KILL: u32 = 0x0000_0200;
pub const CS_RESTRICT: u32 = 0x0000_0800;
pub const CS_REQUIRE_LV: u32 = 0x0000_2000;
pub const CS_DEBUGGED: u32 = 0x1000_0000;
/// Base hardened platform flags used by `codesign::csops(CS_OPS_STATUS)`.
pub const CS_BASE_PLATFORM_FLAGS: u32 =
    0x1 | CS_HARD | CS_KILL | CS_RESTRICT | 0x1000 | CS_REQUIRE_LV | 0x4000 | 0x0200_0000 | 0x0400_0000 | 0x2000_0000;

/// Infrastructure and system dylibs excluded from culprit tweak attribution.
const INFRA_DYLIBS: [&str; 15] = [
    "TweakInject.dylib",
    "libinjector.dylib",
    "libellekit.dylib",
    "libsubstrate.dylib",
    "CydiaSubstrate.dylib",
    "MobileSafety.dylib",
    "libhooker.dylib",
    "libsubstitute.dylib",
    "Substitute.dylib",
    "SubstrateLoader.dylib",
    "SubstrateInserter.dylib",
    "libobjc-trampolines.dylib",
    "libSandy.dylib",
    "libSandySupport.dylib",
    "liboneios-ultra-island.dylib",
];

/// Root-owned `/var/jb` directories (must stay `0755`, never writable by `mobile`).
pub const ROOT_OWNED_JB_DIRS: [&str; 12] = [
    "/var/jb/var/lib/apt",
    "/var/jb/var/lib/apt/lists",
    "/var/jb/var/lib/apt/lists/partial",
    "/var/jb/var/cache/apt",
    "/var/jb/var/cache/apt/archives",
    "/var/jb/var/cache/apt/archives/partial",
    "/var/jb/var/log/apt",
    "/var/jb/etc/apt/sources.list.d",
    "/var/jb/Library/dpkg",
    "/var/jb/Library/dpkg/info",
    "/var/jb/Library/dpkg/updates",
    "/var/jb/Library/dpkg/triggers",
];

/// Unprivileged `/var/jb` directories intentionally writable by `mobile` (Sileo cache and temp).
pub const MOBILE_WRITABLE_JB_DIRS: [&str; 3] =
    ["/var/jb/var/lib/apt/sileolists", "/var/jb/var/lib/apt/sileolists/partial", "/var/jb/tmp"];

/// Process-wide CLI opt-in flag for rootless jailbreak (`--jailbreak`; off by default).
static CLI_JAILBREAK_ENABLED: AtomicBool = AtomicBool::new(false);
/// Process-wide CLI opt-in flag for ElleKit tweak injection (`--tweaks`; off by default).
static CLI_TWEAKS_ENABLED: AtomicBool = AtomicBool::new(false);

/// Sets the CLI opt-in flag for rootless jailbreak support (called from `main.rs`).
pub fn set_jailbreak_enabled(enabled: bool) {
    CLI_JAILBREAK_ENABLED.store(enabled, Ordering::Release);
}

/// Sets the CLI opt-in flag for ElleKit tweak injection (called from `main.rs`).
pub fn set_tweaks_enabled(enabled: bool) {
    CLI_TWEAKS_ENABLED.store(enabled, Ordering::Release);
}

/// Effective opt-in gates for the current `ikernel` session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JailbreakGates {
    pub jailbreak_enabled: bool,
    pub tweaks_enabled: bool,
}

impl JailbreakGates {
    /// Resolves effective gates from CLI flags, live process environment variables, and guest root
    /// marker files. Stock behavior when nothing is opted in: both fields are `false`.
    pub fn resolve_current(root: &Path) -> Self {
        let env_jb = std::env::var(ENV_JAILBREAK).ok();
        let env_tw = std::env::var(ENV_TWEAKS).ok();
        resolve_gates(
            CLI_JAILBREAK_ENABLED.load(Ordering::Acquire),
            CLI_TWEAKS_ENABLED.load(Ordering::Acquire),
            env_jb.as_deref(),
            env_tw.as_deref(),
            root,
        )
    }
}

fn parse_env_override(val: Option<&str>) -> Option<bool> {
    match val.map(str::trim) {
        Some("1") | Some("true") | Some("yes") => Some(true),
        Some("0") | Some("false") | Some("no") => Some(false),
        _ => None,
    }
}

/// Pure gate resolver for CLI flags, environment variables, and guest root markers.
///
/// Precedence:
/// 1. Explicit `ONEIOS_IKERNEL_JAILBREAK=0` forces both jailbreak and tweaks OFF (emergency rollback).
/// 2. Jailbreak is ON if `ONEIOS_IKERNEL_JAILBREAK=1`, `cli_jb == true`, or `<root>/var/jb/.oneios_jb_enabled` exists.
/// 3. Tweaks require `jailbreak_enabled == true`, are forced OFF by `ONEIOS_IKERNEL_TWEAKS=0`, and are ON when
///    `ONEIOS_IKERNEL_TWEAKS=1`, `cli_tweaks == true`, or `<root>/var/jb/.oneios_tweaks_enabled` (or
///    `<root>/private/var/idroid/tweaks-enabled`) exists.
pub fn resolve_gates(
    cli_jb: bool,
    cli_tweaks: bool,
    env_jb: Option<&str>,
    env_tweaks: Option<&str>,
    root: &Path,
) -> JailbreakGates {
    let jb = match parse_env_override(env_jb) {
        Some(false) => false,
        Some(true) => true,
        None => cli_jb || guest_path_exists(root, MARKER_JAILBREAK_ENABLED),
    };
    if !jb {
        return JailbreakGates { jailbreak_enabled: false, tweaks_enabled: false };
    }
    let tweaks = match parse_env_override(env_tweaks) {
        Some(false) => false,
        Some(true) => true,
        None => {
            cli_tweaks
                || guest_path_exists(root, MARKER_TWEAKS_ENABLED)
                || guest_path_exists(root, MARKER_UPSTREAM_TWEAKS_ENABLED)
        }
    };
    JailbreakGates { jailbreak_enabled: jb, tweaks_enabled: tweaks }
}

/// Returns the default `PATH=` environment entry for `launchd` based on the jailbreak opt-in gate.
pub fn default_path_env(jailbreak_enabled: bool) -> &'static str {
    if jailbreak_enabled {
        JAILBREAK_PATH_ENV
    } else {
        STOCK_PATH_ENV
    }
}

/// Shared-memory-safe SpringBoard Safe Mode crash tracker.
///
/// `#[repr(C)]` with exclusively atomic fields so it can be embedded directly in `proc::Table`
/// (POSIX shared memory shared across `launchd` and forked/exec'd `SpringBoard` instances) without
/// taking any locks or relying on process-local state.
#[repr(C)]
pub struct SafeModeState {
    sb_tweak_crashes: AtomicU32,
    sb_last_exec_ns: AtomicI64,
    sb_safe_mode_active: AtomicBool,
    sb_culprit_exact: AtomicBool,
    sb_culprit_len: AtomicU32,
    sb_culprit: [AtomicU8; CULPRIT_CAPACITY],
}

impl Default for SafeModeState {
    fn default() -> Self {
        Self::new()
    }
}

impl SafeModeState {
    /// Creates a clean initial tracker state (zero crashes, Safe Mode inactive).
    pub const fn new() -> Self {
        const ZERO_U8: AtomicU8 = AtomicU8::new(0);
        Self {
            sb_tweak_crashes: AtomicU32::new(0),
            sb_last_exec_ns: AtomicI64::new(0),
            sb_safe_mode_active: AtomicBool::new(false),
            sb_culprit_exact: AtomicBool::new(false),
            sb_culprit_len: AtomicU32::new(0),
            sb_culprit: [ZERO_U8; CULPRIT_CAPACITY],
        }
    }

    pub fn crash_count(&self) -> u32 {
        self.sb_tweak_crashes.load(Ordering::Acquire)
    }

    pub fn is_safe_mode_active(&self) -> bool {
        self.sb_safe_mode_active.load(Ordering::Acquire)
    }

    pub fn last_exec_ns(&self) -> i64 {
        self.sb_last_exec_ns.load(Ordering::Acquire)
    }

    pub fn culprit(&self) -> (String, bool) {
        let exact = self.sb_culprit_exact.load(Ordering::Acquire);
        let len = (self.sb_culprit_len.load(Ordering::Acquire) as usize).min(CULPRIT_CAPACITY);
        let mut buf = Vec::with_capacity(len);
        for slot in &self.sb_culprit[..len] {
            let b = slot.load(Ordering::Acquire);
            if b == 0 {
                break;
            }
            buf.push(b);
        }
        (String::from_utf8_lossy(&buf).into_owned(), exact)
    }

    fn set_culprit(&self, name: &str, exact: bool) {
        if self.sb_culprit_exact.load(Ordering::Acquire) && !exact {
            return;
        }
        let bytes = name.as_bytes();
        let len = bytes.len().min(CULPRIT_CAPACITY - 1);
        for (i, &b) in bytes[..len].iter().enumerate() {
            self.sb_culprit[i].store(b, Ordering::Relaxed);
        }
        self.sb_culprit[len].store(0, Ordering::Relaxed);
        self.sb_culprit_len.store(len as u32, Ordering::Release);
        self.sb_culprit_exact.store(exact, Ordering::Release);
    }

    fn clear_culprit(&self) {
        self.sb_culprit_exact.store(false, Ordering::Release);
        self.sb_culprit_len.store(0, Ordering::Release);
        self.sb_culprit[0].store(0, Ordering::Release);
    }

    /// Resets in-memory crash counters and Safe Mode latch.
    pub fn reset_in_memory(&self) {
        self.sb_tweak_crashes.store(0, Ordering::Release);
        self.sb_last_exec_ns.store(0, Ordering::Release);
        self.sb_safe_mode_active.store(false, Ordering::Release);
        self.clear_culprit();
    }
}

/// Result of evaluating SpringBoard's crash tracker at `exec_image` time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SafeModeDecision {
    /// Proceed normally (either tweaks are off or crash threshold has not been reached).
    Normal,
    /// Threshold reached: Safe Mode marker and notice were written; suppress `/var/jb` ElleKit
    /// injection while preserving OneiOS's own system shims.
    SuppressTweaks { crashes: u32, culprit: String, exact: bool, log_line: String },
}

/// Result of reporting a SpringBoard exit/crash to `on_springboard_crash`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashOutcome {
    /// Not a tweak-injected SpringBoard or non-crash non-zero exit: tracker unchanged.
    Ignored,
    /// Crash inside the startup window counted toward Safe Mode.
    Counted { crashes: u32, threshold: u32, safe_mode_on_next_launch: bool },
    /// Process ran longer than `SAFE_MODE_WINDOW_NS` before crashing: counter reset.
    ResetAfterStableRun,
    /// Clean exit (`status == 0`): counter reset.
    ResetOnCleanExit,
}

/// Culprit tweak dylib attributed from a crash backtrace or loaded `/proc/self/maps`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TweakCulprit {
    /// Basename of the faulting `.dylib` (or comma-separated loaded tweaks if not on stack).
    pub name: String,
    /// `true` if matched directly against `pc`/`lr`/frame-pointer chain; `false` if loaded-list fallback.
    pub from_backtrace: bool,
    /// Frame index (0 = pc, 1 = lr, 2+ = caller frames) when `from_backtrace` is `true`.
    pub frame_index: Option<usize>,
}

/// Returns `true` for fatal crash signals matching upstream `tiann/iDroid#1381` (`proc.cpp`).
pub fn is_crash_signal(sig: i32) -> bool {
    matches!(sig, 4 | 5 | 6 | 10 | 11) // SIGILL, SIGTRAP, SIGABRT, SIGBUS, SIGSEGV
}

/// Records SpringBoard's exec timestamp and checks whether Safe Mode must trigger.
///
/// When `crashes >= SAFE_MODE_CRASH_THRESHOLD` and `tweaks_enabled` is true, atomically writes
/// both `/private/var/idroid/safe-mode.txt` and `/var/jb/.oneios_safe_mode` under `root` and
/// returns `SafeModeDecision::SuppressTweaks` with a ready-to-emit `ikernel: jailbreak: safe mode
/// triggered ...` log line.
pub fn on_springboard_exec(state: &SafeModeState, root: &Path, now_ns: i64, tweaks_enabled: bool) -> SafeModeDecision {
    if !tweaks_enabled {
        return SafeModeDecision::Normal;
    }
    state.sb_last_exec_ns.store(now_ns, Ordering::Release);
    let crashes = state.sb_tweak_crashes.load(Ordering::Acquire);
    if crashes < SAFE_MODE_CRASH_THRESHOLD {
        return SafeModeDecision::Normal;
    }
    state.sb_safe_mode_active.store(true, Ordering::Release);
    let (culprit_raw, exact) = state.culprit();
    let culprit = if culprit_raw.is_empty() { "unknown".to_owned() } else { culprit_raw };
    let _ = write_safe_mode_files(root, crashes, exact, &culprit);
    let log_line = format!(
        "ikernel: jailbreak: safe mode triggered (crashes={crashes}, culprit={culprit}, exact={}); \
         suppressing /var/jb ElleKit injection while keeping OneiOS system shims intact",
        u8::from(exact),
    );
    SafeModeDecision::SuppressTweaks { crashes, culprit, exact, log_line }
}

/// Accounts for a SpringBoard process termination (`status` is the raw wait status from `proc::on_exit`).
///
/// Mirrors PR #1381 `kernel/proc.cpp:on_exit`:
/// - Fatal crash signal (`SIGILL`/`SIGTRAP`/`SIGABRT`/`SIGBUS`/`SIGSEGV`) within 60 s increments
///   `sb_tweak_crashes`.
/// - Crash after >= 60 s of uptime or clean exit (`status == 0`) resets the consecutive crash
///   counter and stored culprit.
pub fn on_springboard_crash(
    state: &SafeModeState,
    exe: &str,
    tweak_injected: bool,
    wait_status: i32,
    now_ns: i64,
) -> CrashOutcome {
    if !tweak_injected || exe != SPRINGBOARD_PATH {
        return CrashOutcome::Ignored;
    }
    let sig = wait_status & 0x7f;
    if is_crash_signal(sig) {
        let started = state.sb_last_exec_ns.load(Ordering::Acquire);
        if started > 0 && now_ns >= started && (now_ns - started) < SAFE_MODE_WINDOW_NS {
            let count = state.sb_tweak_crashes.fetch_add(1, Ordering::AcqRel) + 1;
            CrashOutcome::Counted {
                crashes: count,
                threshold: SAFE_MODE_CRASH_THRESHOLD,
                safe_mode_on_next_launch: count >= SAFE_MODE_CRASH_THRESHOLD,
            }
        } else {
            state.sb_tweak_crashes.store(0, Ordering::Release);
            state.clear_culprit();
            CrashOutcome::ResetAfterStableRun
        }
    } else if wait_status == 0 {
        state.sb_tweak_crashes.store(0, Ordering::Release);
        state.clear_culprit();
        CrashOutcome::ResetOnCleanExit
    } else {
        CrashOutcome::Ignored
    }
}

/// Clears Safe Mode markers on disk and resets the shared-memory crash tracker so tweaks can load
/// again on the next SpringBoard launch (recovery after removing an incompatible tweak in Sileo).
pub fn reset_safe_mode(state: &SafeModeState, root: &Path) {
    state.reset_in_memory();
    for guest_path in [NOTICE_SAFE_MODE, MARKER_SAFE_MODE] {
        if let Some(host) = resolve_guest_path(root, guest_path) {
            let _ = fs::remove_file(host);
        }
    }
}

/// Records a suspected culprit tweak `.dylib` for the Safe Mode notice (`signals.rs` hook).
///
/// Exact backtrace matches are preserved over fallback loaded-tweak lists.
pub fn note_tweak_culprit(state: &SafeModeState, exe: &str, tweak_injected: bool, culprit: &TweakCulprit) {
    if !tweak_injected || exe != SPRINGBOARD_PATH || culprit.name.is_empty() {
        return;
    }
    state.set_culprit(&culprit.name, culprit.from_backtrace);
}

/// Parses one line of Linux `/proc/self/maps` into `(start_addr, end_addr, mapped_path)`.
pub fn parse_proc_maps_line(line: &str) -> Option<(u64, u64, &str)> {
    let mut parts = line.split_ascii_whitespace();
    let range = parts.next()?;
    let (lo_hex, hi_hex) = range.split_once('-')?;
    let lo = u64::from_str_radix(lo_hex, 16).ok()?;
    let hi = u64::from_str_radix(hi_hex, 16).ok()?;
    let path_idx = line.find('/')?;
    Some((lo, hi, line[path_idx..].trim_end()))
}

/// Returns the `.dylib` basename if `mapped_path` is a third-party user tweak (excluding ElleKit /
/// Substrate infrastructure and OneiOS system shims).
pub fn is_tweak_dylib_path(mapped_path: &str) -> Option<&str> {
    if !mapped_path.contains("/MobileSubstrate/DynamicLibraries/") && !mapped_path.contains("/TweakInject/") {
        return None;
    }
    if !mapped_path.ends_with(".dylib") {
        return None;
    }
    let base = mapped_path.rsplit('/').next().unwrap_or(mapped_path);
    if base.len() <= 6 || INFRA_DYLIBS.contains(&base) {
        return None;
    }
    Some(base)
}

/// Identifies the most likely faulting third-party tweak `.dylib` from crash backtrace addresses
/// (`[pc, lr, fp_ret_0, ...]`) and the text of `/proc/self/maps`.
///
/// High PAC/TBI pointer bits are stripped (`& 0x0000_007F_FFFF_FFFF`) to match arm64 user mappings,
/// porting PR #1381 `kernel/signals.cpp:identify_tweak_culprit`.
pub fn identify_tweak_culprit_from_maps(addrs: &[u64], maps_text: &str) -> Option<TweakCulprit> {
    const VA_MASK: u64 = 0x0000_007F_FFFF_FFFF;
    let masked: Vec<u64> = addrs.iter().map(|&a| a & VA_MASK).collect();

    let mut best_idx: Option<usize> = None;
    let mut best_name = String::new();
    let mut loaded: Vec<&str> = Vec::new();
    let mut loaded_len = 0usize;

    for line in maps_text.lines() {
        let Some((lo, hi, path)) = parse_proc_maps_line(line) else {
            continue;
        };
        let Some(base) = is_tweak_dylib_path(path) else {
            continue;
        };
        for (i, &addr) in masked.iter().enumerate() {
            if addr >= lo && addr < hi && best_idx.map_or(true, |cur| i < cur) {
                best_idx = Some(i);
                best_name.clear();
                best_name.push_str(base);
                break;
            }
        }
        if !loaded.contains(&base) && loaded_len + base.len() + 3 < 240 {
            if !loaded.is_empty() {
                loaded_len += 2;
            }
            loaded_len += base.len();
            loaded.push(base);
        }
    }

    if let Some(idx) = best_idx {
        return Some(TweakCulprit { name: best_name, from_backtrace: true, frame_index: Some(idx) });
    }
    if !loaded.is_empty() {
        return Some(TweakCulprit { name: loaded.join(", "), from_backtrace: false, frame_index: None });
    }
    None
}

fn write_safe_mode_files(root: &Path, crashes: u32, exact: bool, culprit: &str) -> std::io::Result<()> {
    let payload = format!("crashes={crashes}\nexact={}\nculprit={culprit}\n", u8::from(exact));
    for guest_path in [NOTICE_SAFE_MODE, MARKER_SAFE_MODE] {
        if let Some(final_path) = resolve_guest_path(root, guest_path) {
            if let Some(parent) = final_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let part_path = final_path.with_extension("part");
            let mut file = fs::File::create(&part_path)?;
            file.write_all(payload.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&part_path, &final_path)?;
        }
    }
    Ok(())
}

/// Output of [`extra_dyld_inserts_for`] describing what `proc.rs` should merge into
/// `DYLD_INSERT_LIBRARIES` for a spawned/exec'd guest program.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DyldInsertPlan {
    /// Additional dylib paths to append to `DYLD_INSERT_LIBRARIES` (preserving existing entries).
    pub extra_dylibs: Vec<String>,
    /// `true` ONLY when `ikernel` actively injects the managed opt-in ElleKit injector.
    /// Used by `codesign.rs` to scope `CS_STATUS` relaxation strictly to managed targets.
    pub tweak_injected: bool,
    /// `true` when ElleKit injection would otherwise have applied but was blocked by Safe Mode.
    pub suppressed_by_safe_mode: bool,
}

/// Returns `true` if `exe` is an eligible target for opt-in ElleKit tweak injection
/// (SpringBoard or a foreground `.app/` bundle, excluding `.appex/` extensions).
pub fn is_tweak_target(exe: &str) -> bool {
    if exe == SPRINGBOARD_PATH {
        return true;
    }
    if !exe.contains(".app/") || exe.contains(".appex/") {
        return false;
    }
    const PREFIXES: [&str; 6] = [
        "/Applications/",
        "/System/Applications/",
        "/var/containers/Bundle/Application/",
        "/private/var/containers/Bundle/Application/",
        "/var/jb/Applications/",
        "/private/var/jb/Applications/",
    ];
    PREFIXES.iter().any(|p| exe.starts_with(p))
}

/// Computes the extra `DYLD_INSERT_LIBRARIES` entries for `exe` (`proc.rs` hook).
///
/// Key invariants:
/// - OneiOS's own system shim (`/usr/local/lib/liboneios-ultra-island.dylib` for SpringBoard) is
///   included whenever present in `root`, **even when Safe Mode suppresses third-party tweaks**.
/// - ElleKit injection (`/var/jb/usr/lib/TweakInject.dylib` or
///   `/var/jb/usr/lib/ellekit/libinjector.dylib`) is added **only** when:
///   1. Both `gates.jailbreak_enabled` and `gates.tweaks_enabled` are `true`,
///   2. `safe_mode_active` is `false`, `_SafeMode=1` / `_MSSafeMode=1` are absent from
///      `existing_env`, and no Safe Mode marker file exists under `root`,
///   3. `is_tweak_target(exe)` is `true`,
///   4. An ElleKit injector dylib exists in `root`, and
///   5. At least one `.dylib` tweak is present in `/var/jb/usr/lib/TweakInject` or
///      `/var/jb/Library/MobileSubstrate/DynamicLibraries`.
pub fn extra_dyld_inserts_for(
    exe: &str,
    root: &Path,
    existing_env: &[&str],
    gates: JailbreakGates,
    safe_mode_active: bool,
) -> DyldInsertPlan {
    let mut plan = DyldInsertPlan::default();

    // 1. OneiOS's own system shim stays intact regardless of jailbreak/Safe Mode state.
    if exe == SPRINGBOARD_PATH && guest_file_exists(root, ULTRA_ISLAND_DYLIB) {
        plan.extra_dylibs.push(ULTRA_ISLAND_DYLIB.to_owned());
    }

    // 2. Opt-in third-party ElleKit injection.
    if !gates.jailbreak_enabled || !gates.tweaks_enabled || !is_tweak_target(exe) {
        return plan;
    }

    let safe_mode_env = existing_env.iter().any(|&e| e == "_SafeMode=1" || e == "_MSSafeMode=1");
    let safe_mode_marker = ELLEKIT_SAFE_MODE_MARKERS.iter().any(|m| guest_path_exists(root, m));
    if safe_mode_active || safe_mode_env || safe_mode_marker {
        plan.suppressed_by_safe_mode = true;
        return plan;
    }

    let injector = ELLEKIT_INJECTORS.iter().copied().find(|p| guest_file_exists(root, p));
    let Some(injector) = injector else {
        return plan;
    };
    if !TWEAK_DIRS.iter().any(|dir| guest_dir_has_dylib(root, dir)) {
        return plan;
    }

    plan.extra_dylibs.push(injector.to_owned());
    plan.tweak_injected = true;
    plan
}

/// Merges `inserts` into an existing `DYLD_INSERT_LIBRARIES` value (colon-separated) without
/// duplicating any entry or reordering existing items.
pub fn merge_dyld_insert_libraries(existing: Option<&str>, inserts: &[&str]) -> Option<String> {
    let mut parts: Vec<&str> = existing.unwrap_or("").split(':').filter(|s| !s.is_empty()).collect();
    for &dylib in inserts {
        if !dylib.is_empty() && !parts.contains(&dylib) {
            parts.push(dylib);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(":"))
    }
}

/// Parsed `#!` shebang command (porting PR #1381 `kernel/proc.cpp` script execution support).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShebangCommand {
    pub interpreter: String,
    pub optional_arg: Option<String>,
}

/// Parses a `#!` header and resolves `/bin/sh`, `/bin/bash`, or `/usr/bin/env` to their
/// `/var/jb/...` equivalents when the stock path is absent and `jailbreak_enabled` is `true`.
pub fn resolve_shebang(header: &[u8], root: &Path, jailbreak_enabled: bool) -> Option<ShebangCommand> {
    if header.len() < 2 || header[0] != b'#' || header[1] != b'!' {
        return None;
    }
    let line_end = header.iter().position(|&b| b == b'\n' || b == b'\r' || b == 0).unwrap_or(header.len());
    let rest = std::str::from_utf8(&header[2..line_end]).ok()?.trim_start_matches([' ', '\t']);
    if rest.is_empty() {
        return None;
    }
    let mut split = rest.splitn(2, [' ', '\t']);
    let interp = split.next()?;
    if interp.is_empty() || !interp.starts_with('/') {
        return None;
    }
    let opt = split.next().map(|s| s.trim_matches([' ', '\t'])).filter(|s| !s.is_empty()).map(str::to_owned);

    let mut resolved = interp.to_owned();
    if jailbreak_enabled && !guest_file_exists(root, interp) {
        let fallback = match interp {
            "/bin/sh" => Some("/var/jb/bin/sh"),
            "/bin/bash" => Some("/var/jb/bin/bash"),
            "/usr/bin/env" => Some("/var/jb/usr/bin/env"),
            _ => None,
        };
        if let Some(fb) = fallback.filter(|p| guest_file_exists(root, p)) {
            resolved = fb.to_owned();
        }
    }
    Some(ShebangCommand { interpreter: resolved, optional_arg: opt })
}

/// Normalizes a guest path by collapsing duplicate slashes, verifying it is absolute, and rejecting
/// any `..` traversal component or NUL byte.
pub fn normalize_safe_guest_path(path: &str) -> Option<String> {
    if !path.starts_with('/') || path.as_bytes().contains(&0) {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return None,
            other => parts.push(other),
        }
    }
    let mut out = String::from("/");
    out.push_str(&parts.join("/"));
    Some(out)
}

/// Strips a leading `/private` prefix from `/private/var/...` or `/private/tmp/...` for canonical
/// guest path matching.
fn strip_private_var(norm: &str) -> &str {
    if norm == "/private/var" || norm.starts_with("/private/var/") {
        &norm["/private".len()..]
    } else if norm == "/private/tmp" || norm.starts_with("/private/tmp/") {
        &norm["/private".len()..]
    } else {
        norm
    }
}

/// Returns `true` if `path` is a clean, traversal-free guest path inside `/var/jb` or
/// `/private/var/jb`.
pub fn is_var_jb_path(path: &str) -> bool {
    let Some(norm) = normalize_safe_guest_path(path) else {
        return false;
    };
    let canonical = strip_private_var(&norm);
    canonical == "/var/jb" || canonical.starts_with("/var/jb/")
}

/// Returns `true` if unsigned/ad-hoc Mach-O execution under `/var/jb` is permitted (`codesign.rs`
/// hook). Always returns `false` when `jailbreak_enabled` is `false` or the path escapes `/var/jb`.
pub fn allow_unsigned_var_jb(path: &str, jailbreak_enabled: bool) -> bool {
    jailbreak_enabled && is_var_jb_path(path)
}

/// Computes `csops(CS_OPS_STATUS)` flags (`codesign.rs` hook, porting PR #1381 `kernel/codesign.cpp`).
///
/// Only processes actively marked `tweak_injected` by `ikernel` drop `CS_HARD | CS_KILL |
/// CS_RESTRICT | CS_REQUIRE_LV` and gain `CS_DEBUGGED`. All other processes — including binaries
/// under `/var/jb` and processes that set `DYLD_INSERT_LIBRARIES` themselves — keep `base_flags`
/// unmodified.
pub fn cs_status_flags(base_flags: u32, tweak_injected: bool) -> u32 {
    if tweak_injected {
        (base_flags & !(CS_HARD | CS_KILL | CS_RESTRICT | CS_REQUIRE_LV)) | CS_DEBUGGED
    } else {
        base_flags
    }
}

/// Returns `true` if `bsd_fs.rs` may permit non-root `chown`/`fchownat` metadata updates inside
/// `/var/jb` when `jailbreak_enabled` is active (porting PR #1381 `kernel/bsd_fs.cpp:964`).
///
/// Rejects paths containing `..` traversal and never permits non-root ownership changes on
/// root-owned `Library/dpkg` or `etc/apt/sources.list.d` metadata directories.
pub fn allow_var_jb_chown(path: &str, jailbreak_enabled: bool) -> bool {
    if !jailbreak_enabled {
        return false;
    }
    let Some(norm) = normalize_safe_guest_path(path) else {
        return false;
    };
    let canonical = strip_private_var(&norm);
    if !canonical.starts_with("/var/jb/") {
        return false;
    }
    // Keep dpkg/APT package-manager policy directories protected from unprivileged chown.
    !is_root_owned_jb_path(canonical)
}

/// Returns `true` if `guest_path` lies inside one of the root-owned `0755` dpkg/APT directories
/// (`Library/dpkg`, `etc/apt/sources.list.d`, `var/lib/apt/lists`, `var/cache/apt`, `var/log/apt`).
pub fn is_root_owned_jb_path(guest_path: &str) -> bool {
    let Some(norm) = normalize_safe_guest_path(guest_path) else {
        return false;
    };
    let canonical = strip_private_var(&norm);
    if is_mobile_writable_jb_path(canonical) {
        return false;
    }
    ROOT_OWNED_JB_DIRS.iter().any(|&dir| canonical == dir || canonical.starts_with(&format!("{dir}/")))
}

/// Returns `true` if `guest_path` lies inside the explicitly mobile-writable Sileo cache or `/var/jb/tmp`.
pub fn is_mobile_writable_jb_path(guest_path: &str) -> bool {
    let Some(norm) = normalize_safe_guest_path(guest_path) else {
        return false;
    };
    let canonical = strip_private_var(&norm);
    MOBILE_WRITABLE_JB_DIRS.iter().any(|&dir| canonical == dir || canonical.starts_with(&format!("{dir}/")))
}

/// Returns whether `ikernel` allows path-based setuid/root elevation under `/var/jb`.
///
/// Always `false` (matching PR #1381): privileged package-manager commands must go through a
/// peer-authenticated `AF_UNIX` (`LOCAL_PEERPID`) guest daemon, never ambient kernel path elevation.
pub fn allow_jb_setuid(_guest_path: &str) -> bool {
    false
}

/// Decodes a pair of Darwin arm64 `struct timeval` values (`int64_t tv_sec; int32_t tv_usec;
/// int32_t pad;` = 16 bytes each) for `B_utimes` / `B_futimes` (`bsd_fs.rs` hook, porting PR #1381
/// `kernel/bsd_fs.cpp:988`).
///
/// Unlike Linux arm64 (`int64_t tv_usec`), Darwin's 4-byte padding after `tv_usec` may hold
/// arbitrary stack bytes; reading `tv_usec` as `i64` causes spurious `EINVAL` in `dpkg` and `tar`.
pub fn decode_darwin_timeval_pair(raw: &[u8; 32]) -> Result<[(i64, i32); 2], ()> {
    let sec0 = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
    let usec0 = i32::from_ne_bytes(raw[8..12].try_into().unwrap());
    let sec1 = i64::from_ne_bytes(raw[16..24].try_into().unwrap());
    let usec1 = i32::from_ne_bytes(raw[24..28].try_into().unwrap());
    if !(0..1_000_000).contains(&usec0) || !(0..1_000_000).contains(&usec1) {
        return Err(());
    }
    Ok([(sec0, usec0), (sec1, usec1)])
}

/// Resolves a guest path under `root`, mapping `/var/...` to `<root>/private/var/...` when
/// `<root>/private/var` exists (matching Darwin's `/var -> private/var` layout) and rejecting `..`.
pub fn resolve_guest_path(root: &Path, guest_path: &str) -> Option<PathBuf> {
    let norm = normalize_safe_guest_path(guest_path)?;
    let rel = norm.trim_start_matches('/');
    if rel.is_empty() {
        return Some(root.to_path_buf());
    }
    if rel == "var" || rel.starts_with("var/") {
        let priv_candidate = root.join("private").join(rel);
        if priv_candidate.exists() || root.join("private/var").is_dir() {
            return Some(priv_candidate);
        }
    }
    Some(root.join(rel))
}

fn guest_path_exists(root: &Path, guest_path: &str) -> bool {
    if let Some(p) = resolve_guest_path(root, guest_path) {
        if p.exists() {
            return true;
        }
    }
    // Also check direct `<root>/<rel>` if `/var` was materialized without `/private/var`.
    if let Some(norm) = normalize_safe_guest_path(guest_path) {
        let direct = root.join(norm.trim_start_matches('/'));
        if direct.exists() {
            return true;
        }
    }
    false
}

fn guest_file_exists(root: &Path, guest_path: &str) -> bool {
    if let Some(p) = resolve_guest_path(root, guest_path) {
        if p.is_file() {
            return true;
        }
    }
    if let Some(norm) = normalize_safe_guest_path(guest_path) {
        let direct = root.join(norm.trim_start_matches('/'));
        if direct.is_file() {
            return true;
        }
    }
    false
}

fn guest_dir_has_dylib(root: &Path, guest_dir: &str) -> bool {
    let Some(dir) = resolve_guest_path(root, guest_dir) else {
        return false;
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if name.len() > 6 && name.ends_with(".dylib") {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("oneios-jb-test-{tag}-{}-{nanos}-{n}", std::process::id()));
            fs::create_dir_all(dir.join("private/var/jb")).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, data: &[u8]) {
            let full = self.0.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, data).unwrap();
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn opt_in_gates_default_off_and_respect_overrides() {
        let root = TempRoot::new("gates");
        // Stock default: both off.
        assert_eq!(resolve_gates(false, false, None, None, &root.0), JailbreakGates::default());
        assert_eq!(default_path_env(false), STOCK_PATH_ENV);

        // Tweaks alone cannot activate when jailbreak is off.
        assert_eq!(
            resolve_gates(false, true, None, Some("1"), &root.0),
            JailbreakGates { jailbreak_enabled: false, tweaks_enabled: false }
        );

        // Enabling jailbreak leaves tweaks OFF by default.
        assert_eq!(
            resolve_gates(false, false, Some("1"), None, &root.0),
            JailbreakGates { jailbreak_enabled: true, tweaks_enabled: false }
        );
        assert_eq!(default_path_env(true), JAILBREAK_PATH_ENV);

        // Marker files opt in cleanly when env is unset.
        root.write("private/var/jb/.oneios_jb_enabled", b"1\n");
        assert_eq!(
            resolve_gates(false, false, None, None, &root.0),
            JailbreakGates { jailbreak_enabled: true, tweaks_enabled: false }
        );
        root.write("private/var/jb/.oneios_tweaks_enabled", b"1\n");
        assert_eq!(
            resolve_gates(false, false, None, None, &root.0),
            JailbreakGates { jailbreak_enabled: true, tweaks_enabled: true }
        );

        // Explicit env=0 overrides marker files for rollback.
        assert_eq!(
            resolve_gates(true, true, None, Some("0"), &root.0),
            JailbreakGates { jailbreak_enabled: true, tweaks_enabled: false }
        );
        assert_eq!(
            resolve_gates(true, true, Some("0"), Some("1"), &root.0),
            JailbreakGates { jailbreak_enabled: false, tweaks_enabled: false }
        );
    }

    #[test]
    fn safe_mode_triggers_after_threshold_and_recovers_on_reset() {
        let root = TempRoot::new("safemode");
        let state = SafeModeState::new();
        let t0 = 10_000_000_000i64;

        // First launch: normal.
        assert_eq!(on_springboard_exec(&state, &root.0, t0, true), SafeModeDecision::Normal);

        // Crash #1 within 60 s: recorded, not yet safe mode.
        note_tweak_culprit(
            &state,
            SPRINGBOARD_PATH,
            true,
            &TweakCulprit { name: "BadTweak.dylib".into(), from_backtrace: true, frame_index: Some(0) },
        );
        assert_eq!(
            on_springboard_crash(&state, SPRINGBOARD_PATH, true, 11 /* SIGSEGV */, t0 + 5_000_000_000),
            CrashOutcome::Counted { crashes: 1, threshold: 2, safe_mode_on_next_launch: false }
        );

        // Second launch: still normal (1/2).
        let t1 = t0 + 10_000_000_000;
        assert_eq!(on_springboard_exec(&state, &root.0, t1, true), SafeModeDecision::Normal);

        // Loaded-list fallback must NOT overwrite exact backtrace culprit.
        note_tweak_culprit(
            &state,
            SPRINGBOARD_PATH,
            true,
            &TweakCulprit { name: "OtherTweak.dylib".into(), from_backtrace: false, frame_index: None },
        );

        // Crash #2 within 60 s: crosses threshold.
        assert_eq!(
            on_springboard_crash(&state, SPRINGBOARD_PATH, true, 6 /* SIGABRT */, t1 + 3_000_000_000),
            CrashOutcome::Counted { crashes: 2, threshold: 2, safe_mode_on_next_launch: true }
        );

        // Third launch: Safe Mode triggers, writes notice + marker, emits expected log line.
        let decision = on_springboard_exec(&state, &root.0, t1 + 8_000_000_000, true);
        match decision {
            SafeModeDecision::SuppressTweaks { crashes, culprit, exact, log_line } => {
                assert_eq!(crashes, 2);
                assert_eq!(culprit, "BadTweak.dylib");
                assert!(exact);
                assert!(log_line.contains("ikernel: jailbreak: safe mode triggered"));
                assert!(log_line.contains("BadTweak.dylib"));
            }
            SafeModeDecision::Normal => panic!("expected SafeModeDecision::SuppressTweaks"),
        }
        assert!(state.is_safe_mode_active());
        let notice = fs::read_to_string(root.0.join("private/var/idroid/safe-mode.txt")).unwrap();
        assert!(notice.contains("crashes=2\nexact=1\nculprit=BadTweak.dylib\n"));
        assert!(root.0.join("private/var/jb/.oneios_safe_mode").is_file());

        // Recovery reset clears memory state and disk markers.
        reset_safe_mode(&state, &root.0);
        assert_eq!(state.crash_count(), 0);
        assert!(!state.is_safe_mode_active());
        assert!(!root.0.join("private/var/idroid/safe-mode.txt").exists());
        assert!(!root.0.join("private/var/jb/.oneios_safe_mode").exists());
        assert_eq!(on_springboard_exec(&state, &root.0, t1 + 20_000_000_000, true), SafeModeDecision::Normal);
    }

    #[test]
    fn stable_run_or_clean_exit_resets_crash_counter() {
        let root = TempRoot::new("stable");
        let state = SafeModeState::new();
        let t0 = 5_000_000_000i64;
        on_springboard_exec(&state, &root.0, t0, true);
        assert_eq!(
            on_springboard_crash(&state, SPRINGBOARD_PATH, true, 11, t0 + 1_000_000_000),
            CrashOutcome::Counted { crashes: 1, threshold: 2, safe_mode_on_next_launch: false }
        );
        // Crash after 90 seconds of stability resets instead of triggering Safe Mode.
        assert_eq!(
            on_springboard_crash(&state, SPRINGBOARD_PATH, true, 11, t0 + 90_000_000_000),
            CrashOutcome::ResetAfterStableRun
        );
        assert_eq!(state.crash_count(), 0);

        // Clean exit also resets.
        on_springboard_exec(&state, &root.0, t0 + 100_000_000_000, true);
        on_springboard_crash(&state, SPRINGBOARD_PATH, true, 11, t0 + 102_000_000_000);
        assert_eq!(state.crash_count(), 1);
        assert_eq!(
            on_springboard_crash(&state, SPRINGBOARD_PATH, true, 0, t0 + 105_000_000_000),
            CrashOutcome::ResetOnCleanExit
        );
        assert_eq!(state.crash_count(), 0);

        // Non-injected or non-SpringBoard processes are ignored.
        assert_eq!(
            on_springboard_crash(&state, SPRINGBOARD_PATH, false, 11, t0 + 106_000_000_000),
            CrashOutcome::Ignored
        );
        assert_eq!(
            on_springboard_crash(&state, "/Applications/Calculator.app/Calculator", true, 11, t0 + 106_000_000_000),
            CrashOutcome::Ignored
        );
    }

    #[test]
    fn ellekit_injection_rules_preserve_ultra_island_and_respect_safe_mode() {
        let root = TempRoot::new("inject");
        root.write("usr/local/lib/liboneios-ultra-island.dylib", b"shim");
        root.write("private/var/jb/usr/lib/TweakInject.dylib", b"injector");
        root.write("private/var/jb/Library/MobileSubstrate/DynamicLibraries/Demo.dylib", b"tweak");

        let off = JailbreakGates::default();
        let jb_only = JailbreakGates { jailbreak_enabled: true, tweaks_enabled: false };
        let both = JailbreakGates { jailbreak_enabled: true, tweaks_enabled: true };

        // Stock boot: Ultra Island still injects into SpringBoard; ElleKit does NOT.
        let p_off = extra_dyld_inserts_for(SPRINGBOARD_PATH, &root.0, &[], off, false);
        assert_eq!(p_off.extra_dylibs, vec![ULTRA_ISLAND_DYLIB]);
        assert!(!p_off.tweak_injected);

        // Jailbreak enabled without tweaks: still no ElleKit.
        let p_jb = extra_dyld_inserts_for(SPRINGBOARD_PATH, &root.0, &[], jb_only, false);
        assert_eq!(p_jb.extra_dylibs, vec![ULTRA_ISLAND_DYLIB]);
        assert!(!p_jb.tweak_injected);

        // Both enabled: Ultra Island + ElleKit injected for SpringBoard and UIKit apps, NOT daemons or appex.
        let p_both = extra_dyld_inserts_for(SPRINGBOARD_PATH, &root.0, &[], both, false);
        assert_eq!(p_both.extra_dylibs, vec![ULTRA_ISLAND_DYLIB, "/var/jb/usr/lib/TweakInject.dylib"]);
        assert!(p_both.tweak_injected);

        let p_app = extra_dyld_inserts_for("/var/jb/Applications/Sileo.app/Sileo", &root.0, &[], both, false);
        assert_eq!(p_app.extra_dylibs, vec!["/var/jb/usr/lib/TweakInject.dylib"]);
        assert!(p_app.tweak_injected);

        let p_daemon = extra_dyld_inserts_for("/usr/libexec/backboardd", &root.0, &[], both, false);
        assert!(p_daemon.extra_dylibs.is_empty());
        assert!(!p_daemon.tweak_injected);

        let p_appex =
            extra_dyld_inserts_for("/Applications/Foo.app/PlugIns/Widget.appex/Widget", &root.0, &[], both, false);
        assert!(p_appex.extra_dylibs.is_empty());
        assert!(!p_appex.tweak_injected);

        // Safe Mode suppresses ElleKit but keeps OneiOS Ultra Island intact!
        let p_sm = extra_dyld_inserts_for(SPRINGBOARD_PATH, &root.0, &[], both, true);
        assert_eq!(p_sm.extra_dylibs, vec![ULTRA_ISLAND_DYLIB]);
        assert!(!p_sm.tweak_injected);
        assert!(p_sm.suppressed_by_safe_mode);

        // _SafeMode=1 env suppresses ElleKit too.
        let p_env_sm = extra_dyld_inserts_for(SPRINGBOARD_PATH, &root.0, &["_SafeMode=1"], both, false);
        assert_eq!(p_env_sm.extra_dylibs, vec![ULTRA_ISLAND_DYLIB]);
        assert!(!p_env_sm.tweak_injected);
        assert!(p_env_sm.suppressed_by_safe_mode);

        // Deduplicated merge preserves order.
        let merged = merge_dyld_insert_libraries(
            Some("/usr/lib/foo.dylib"),
            &[ULTRA_ISLAND_DYLIB, "/var/jb/usr/lib/TweakInject.dylib", ULTRA_ISLAND_DYLIB],
        );
        assert_eq!(
            merged.as_deref(),
            Some("/usr/lib/foo.dylib:/usr/local/lib/liboneios-ultra-island.dylib:/var/jb/usr/lib/TweakInject.dylib")
        );
        assert_eq!(merge_dyld_insert_libraries(None, &[]), None);
    }

    #[test]
    fn ellekit_requires_present_tweak_dylib_and_supports_libinjector_fallback() {
        let root = TempRoot::new("fallback-injector");
        root.write("private/var/jb/usr/lib/ellekit/libinjector.dylib", b"fallback-injector");
        let both = JailbreakGates { jailbreak_enabled: true, tweaks_enabled: true };

        // No user tweak .dylib installed yet -> do NOT inject ElleKit.
        let p_empty = extra_dyld_inserts_for(SPRINGBOARD_PATH, &root.0, &[], both, false);
        assert!(p_empty.extra_dylibs.is_empty());
        assert!(!p_empty.tweak_injected);

        // Once a user tweak exists under /var/jb/usr/lib/TweakInject, libinjector.dylib activates.
        root.write("private/var/jb/usr/lib/TweakInject/Hello.dylib", b"tweak");
        let p_active = extra_dyld_inserts_for(SPRINGBOARD_PATH, &root.0, &[], both, false);
        assert_eq!(p_active.extra_dylibs, vec!["/var/jb/usr/lib/ellekit/libinjector.dylib"]);
        assert!(p_active.tweak_injected);

        // ElleKit's own .eksafemode marker suppresses injection.
        root.write("private/var/jb/var/mobile/.eksafemode", b"");
        let p_ek = extra_dyld_inserts_for(SPRINGBOARD_PATH, &root.0, &[], both, false);
        assert!(p_ek.extra_dylibs.is_empty());
        assert!(!p_ek.tweak_injected);
        assert!(p_ek.suppressed_by_safe_mode);
    }

    #[test]
    fn culprit_attribution_matches_backtrace_and_excludes_infra() {
        let maps = "\
100000000-100020000 r-xp 00000000 00:00 0 /data/root/private/var/jb/usr/lib/TweakInject/TweakInject.dylib\n\
100100000-100120000 r-xp 00000000 00:00 0 /data/root/private/var/jb/Library/MobileSubstrate/DynamicLibraries/Alpha.dylib\n\
100200000-100220000 r-xp 00000000 00:00 0 /data/root/private/var/jb/Library/MobileSubstrate/DynamicLibraries/Faulty.dylib\n\
100300000-100320000 r-xp 00000000 00:00 0 /data/root/usr/local/lib/liboneios-ultra-island.dylib\n";

        // PAC-signed PC inside Faulty.dylib (frame 0) beats Alpha.dylib (frame 2).
        let exact = identify_tweak_culprit_from_maps(&[0xab00_0001_0020_1234, 0x1000_0100, 0x1001_0500], maps).unwrap();
        assert_eq!(exact.name, "Faulty.dylib");
        assert!(exact.from_backtrace);
        assert_eq!(exact.frame_index, Some(0));

        // No stack match -> falls back to loaded third-party tweaks, excluding infra/Ultra Island.
        let fallback = identify_tweak_culprit_from_maps(&[0x1000_0100, 0x1003_0040], maps).unwrap();
        assert_eq!(fallback.name, "Alpha.dylib, Faulty.dylib");
        assert!(!fallback.from_backtrace);
        assert_eq!(fallback.frame_index, None);
    }

    #[test]
    fn codesign_paths_shebang_and_utimes_helpers() {
        let root = TempRoot::new("helpers");
        root.write("private/var/jb/bin/sh", b"#!/bin/sh\n");

        // Codesign status relaxation is scoped strictly to managed tweak_injected processes.
        assert_eq!(cs_status_flags(CS_BASE_PLATFORM_FLAGS, false), CS_BASE_PLATFORM_FLAGS);
        let relaxed = cs_status_flags(CS_BASE_PLATFORM_FLAGS, true);
        assert_ne!(relaxed & CS_DEBUGGED, 0);
        assert_eq!(relaxed & (CS_HARD | CS_KILL | CS_RESTRICT | CS_REQUIRE_LV), 0);

        // Path-safety checks reject traversal and enforce opt-in.
        assert!(!allow_unsigned_var_jb("/var/jb/usr/bin/dpkg", false));
        assert!(allow_unsigned_var_jb("/var/jb/usr/bin/dpkg", true));
        assert!(allow_unsigned_var_jb("/private/var/jb/Applications/Sileo.app/Sileo", true));
        assert!(!allow_unsigned_var_jb("/var/jb/../usr/bin/id", true));
        assert!(!allow_unsigned_var_jb("/var/jb2/bin/sh", true));
        assert!(!allow_jb_setuid("/var/jb/Applications/Sileo.app/giveMeRoot"));

        // Root-owned dpkg/APT dirs vs mobile-writable cache dirs.
        assert!(is_root_owned_jb_path("/var/jb/Library/dpkg/status"));
        assert!(is_root_owned_jb_path("/private/var/jb/etc/apt/sources.list.d/sileo.sources"));
        assert!(!is_root_owned_jb_path("/var/jb/var/lib/apt/sileolists/Packages"));
        assert!(is_mobile_writable_jb_path("/var/jb/var/lib/apt/sileolists/Packages"));
        assert!(is_mobile_writable_jb_path("/var/jb/tmp/scratch"));
        assert!(!allow_var_jb_chown("/var/jb/Library/dpkg/status", true));
        assert!(allow_var_jb_chown("/var/jb/tmp/work", true));
        assert!(!allow_var_jb_chown("/var/jb/tmp/work", false));

        // Shebang fallback resolves /bin/sh -> /var/jb/bin/sh only when jailbreak is enabled.
        let sb_on = resolve_shebang(b"#!/bin/sh -e\necho hi\n", &root.0, true).unwrap();
        assert_eq!(sb_on, ShebangCommand { interpreter: "/var/jb/bin/sh".into(), optional_arg: Some("-e".into()) });
        let sb_off = resolve_shebang(b"#!/bin/sh -e\necho hi\n", &root.0, false).unwrap();
        assert_eq!(sb_off, ShebangCommand { interpreter: "/bin/sh".into(), optional_arg: Some("-e".into()) });

        // Darwin 32-bit tv_usec decoding ignores garbage in upper 4 padding bytes.
        let mut raw = [0u8; 32];
        raw[0..8].copy_from_slice(&1_700_000_000i64.to_ne_bytes());
        raw[8..12].copy_from_slice(&123_456i32.to_ne_bytes());
        raw[12..16].copy_from_slice(&0xDEAD_BEEFu32.to_ne_bytes());
        raw[16..24].copy_from_slice(&1_700_000_005i64.to_ne_bytes());
        raw[24..28].copy_from_slice(&654_321i32.to_ne_bytes());
        raw[28..32].copy_from_slice(&0xCAFE_BABEu32.to_ne_bytes());
        assert_eq!(decode_darwin_timeval_pair(&raw), Ok([(1_700_000_000, 123_456), (1_700_000_005, 654_321)]));

        raw[8..12].copy_from_slice(&1_000_000i32.to_ne_bytes());
        assert_eq!(decode_darwin_timeval_pair(&raw), Err(()));
    }
}
