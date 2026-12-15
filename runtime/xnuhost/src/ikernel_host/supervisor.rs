// SPDX-License-Identifier: MIT
//! The children of this mode and their end: ikernel (which becomes launchd, and every iOS process descends from it)
//! and the GPU host. They are ordinary children: same mount namespace, same cgroup, the OOM score and nice they
//! inherit, never realtime beyond the band (realtime.rs). xnuhost is their child subreaper, so an iOS process whose
//! parent dies stays under xnuhost and is reaped and killed with the session.
//!
//! The wait is one blocking poll on a signalfd (SIGCHLD and the stop signals) and a timerfd (the graceful deadline):
//! nothing polls on a timer. The end:
//! - launchd ends on its own: the session ends (exit 0 when it exited 0, else 4, the panic code: the switch returns);
//! - the GPU host ends while accelerated iOS is still running: tear down the session and return with exit 4;
//! - the first stop signal: SIGTERM to launchd, `return-graceful-ms` for iOS to end; the second, or the deadline:
//!   SIGKILL to every descendant;
//! - always, at the end: SIGKILL to every descendant still there (the GPU host, the audio helper, orphans), each
//!   reaped.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use super::realtime::{self, Policy};

/// Timer slack (1 ns) applied to `ikernel` and `ikernel-gpuhost` before `execve` via `PR_SET_TIMERSLACK`.
/// Linux preserves timer slack across `execve`, `fork`, and `clone`, eliminating the 50 us default (and Android's
/// 500 us–2 ms background coalescing slack) that adds jitter to 120 Hz (8.33 ms) VSync and deadline pacing.
pub const CHILD_TIMER_SLACK_NS: libc::c_ulong = 1;

/// `linux/prctl.h`: ensure transparent huge pages (`MADV_HUGEPAGE` / shmem THP) are not disabled by a launcher flag.
const PR_SET_THP_DISABLE: libc::c_int = 41;

#[cfg(target_os = "android")]
const CPU_SET_LIMIT: usize = libc::CPU_SETSIZE;
#[cfg(not(target_os = "android"))]
const CPU_SET_LIMIT: usize = libc::CPU_SETSIZE as usize;

/// Parses a `/sys/devices/system/cpu/online` range string (e.g. `"0-7"` or `"0,2-3,7"`) into a Linux `cpu_set_t`.
fn parse_online_cpu_set(text: &str) -> Option<libc::cpu_set_t> {
    // SAFETY: zero-initialized cpu_set_t is valid for CPU_SET.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let mut count = 0usize;
    for part in text.trim().split(',').filter(|p| !p.is_empty()) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (Ok(a), Ok(b)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) else { continue };
        if a <= b && b < CPU_SET_LIMIT {
            for cpu in a..=b {
                // SAFETY: `cpu < CPU_SET_LIMIT`.
                unsafe {
                    if !libc::CPU_ISSET(cpu, &set) {
                        libc::CPU_SET(cpu, &mut set);
                        count += 1;
                    }
                }
            }
        }
    }
    (count > 0).then_some(set)
}

/// Reads `/sys/devices/system/cpu/online` before `fork()` (not async-signal-safe after fork) so every spawned child
/// starts with full online CPU affinity (all 8 cores on SM8650).
fn prepare_all_cpus_mask() -> Option<libc::cpu_set_t> {
    let text = std::fs::read_to_string("/sys/devices/system/cpu/online").ok()?;
    parse_online_cpu_set(&text)
}

/// Best-effort uncap of a memory/address-space rlimit in the freshly forked child (async-signal-safe).
/// Tries `RLIM_INFINITY` for soft+hard first, falling back to raising soft up to the existing hard limit on
/// unprivileged hosts so tests never fail with `EPERM`.
unsafe fn uncap_rlimit_best_effort(resource: libc::c_int) {
    let mut cur = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit fills `cur`.
    if unsafe { libc::getrlimit(resource as _, &mut cur) } != 0 {
        return;
    }
    if cur.rlim_cur == libc::RLIM_INFINITY && cur.rlim_max == libc::RLIM_INFINITY {
        return;
    }
    let inf = libc::rlimit { rlim_cur: libc::RLIM_INFINITY, rlim_max: libc::RLIM_INFINITY };
    // SAFETY: setrlimit reads `inf`.
    if unsafe { libc::setrlimit(resource as _, &inf) } == 0 {
        return;
    }
    if cur.rlim_cur < cur.rlim_max {
        let raised = libc::rlimit { rlim_cur: cur.rlim_max, rlim_max: cur.rlim_max };
        // SAFETY: setrlimit reads `raised`.
        let _ = unsafe { libc::setrlimit(resource as _, &raised) };
    }
}

/// Applies non-realtime performance and resource tuning in the freshly forked child before `execve`
/// (strictly async-signal-safe raw syscalls):
/// - `PR_SET_TIMERSLACK = 1` ns (inherited across `execve`, `fork`, `clone` for 120 Hz pacing);
/// - `PR_SET_THP_DISABLE = 0` (allows 2 MiB transparent huge pages);
/// - full online CPU affinity mask (all cores, intersected by kernel with cpuset);
/// - best-effort uncap of `RLIMIT_AS`, `RLIMIT_DATA`, and `RLIMIT_MEMLOCK` (zero artificial RAM caps).
unsafe fn apply_child_tuning(cpu_mask: Option<&libc::cpu_set_t>) {
    // SAFETY: prctl with integer arguments.
    unsafe {
        libc::prctl(libc::PR_SET_TIMERSLACK, CHILD_TIMER_SLACK_NS, 0, 0, 0);
        libc::prctl(PR_SET_THP_DISABLE, 0, 0, 0, 0);
    }
    if let Some(mask) = cpu_mask {
        // SAFETY: sched_setaffinity reads `mask` for the calling process (0).
        unsafe {
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), mask);
        }
    }
    // SAFETY: async-signal-safe getrlimit/setrlimit calls.
    unsafe {
        uncap_rlimit_best_effort(libc::RLIMIT_AS as libc::c_int);
        uncap_rlimit_best_effort(libc::RLIMIT_DATA as libc::c_int);
        uncap_rlimit_best_effort(libc::RLIMIT_MEMLOCK as libc::c_int);
    }
}

/// A child of ours: its pid and the read end of its stdout + stderr.
#[derive(Debug)]
pub struct Child {
    pub pid: libc::pid_t,
    pub log: OwnedFd,
}

fn cstrings(v: &[String]) -> io::Result<Vec<CString>> {
    v.iter().map(|s| CString::new(s.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))).collect()
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills two descriptors.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both are fresh descriptors of ours.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Starts `argv` (argv[0] is the path) with `env`, stdout and stderr to a pipe of ours, stdin /dev/null, the realtime
/// policy's limits, a death signal when xnuhost ends, and the signal mask cleared (xnuhost blocks the stop signals).
pub fn spawn(argv: &[String], env: &[String], policy: &Policy) -> io::Result<Child> {
    if argv.is_empty() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let args = cstrings(argv)?;
    let envs = cstrings(env)?;
    let mut argp: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
    argp.push(std::ptr::null());
    let mut envp: Vec<*const libc::c_char> = envs.iter().map(|a| a.as_ptr()).collect();
    envp.push(std::ptr::null());
    let devnull = CString::new("/dev/null").unwrap();
    let (read, write) = pipe()?;
    let (w, parent) = (write.as_raw_fd(), std::process::id() as libc::pid_t);
    let policy = *policy;
    let cpu_mask = prepare_all_cpus_mask();
    // SAFETY: fork; the child makes only async-signal-safe calls until execve or _exit.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // SAFETY: the child before exec: system calls on our own descriptors and memory prepared before the fork.
        unsafe {
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::pthread_sigmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT, libc::SIGPIPE, libc::SIGCHLD] {
                libc::signal(sig, libc::SIG_DFL);
            }
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0);
            if libc::getppid() != parent {
                libc::_exit(127); // xnuhost ended between fork and here
            }
            apply_child_tuning(cpu_mask.as_ref());
            if realtime::apply_in_child(&policy).is_err() {
                libc::_exit(126);
            }
            let null = libc::open(devnull.as_ptr(), libc::O_RDONLY);
            if null < 0 || libc::dup2(null, 0) < 0 || libc::dup2(w, 1) < 0 || libc::dup2(w, 2) < 0 {
                libc::_exit(125);
            }
            libc::execve(argp[0], argp.as_ptr(), envp.as_ptr());
            libc::_exit(127);
        }
    }
    drop(write);
    Ok(Child { pid, log: read })
}

/// The stop signals xnuhost takes (session.rs's set) and SIGCHLD, blocked in the calling thread (and every thread it
/// starts after) and read from the returned signalfd.
pub fn signal_fd() -> io::Result<OwnedFd> {
    // SAFETY: a local set, then this thread's mask and a new signalfd.
    unsafe {
        let mut s: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut s);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT, libc::SIGCHLD] {
            libc::sigaddset(&mut s, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &s, std::ptr::null_mut());
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let fd = libc::signalfd(-1, &s, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// xnuhost becomes the child subreaper of everything it starts.
pub fn become_subreaper() -> io::Result<()> {
    // SAFETY: prctl with integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// How the session's wait ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// launchd (the first child) ended: its wait status.
    Exited(i32),
    /// The GPU host ended while launchd still needed it.
    GpuHostExited { pid: libc::pid_t, status: i32 },
    /// The stop signals and the deadline ended it.
    Stopped,
}

/// The exit code for an end (oneos/interface.md 5: any exit is a return; 0 is iOS's own shutdown).
pub fn exit_code(end: End) -> i32 {
    match end {
        End::Stopped => 0,
        End::Exited(status) if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 => 0,
        End::Exited(_) | End::GpuHostExited { .. } => crate::session::EXIT_PANIC,
    }
}

/// A wait status as text: "exit N" or "signal N".
pub fn status_text(status: i32) -> String {
    if libc::WIFEXITED(status) {
        format!("exit {}", libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        format!("signal {}", libc::WTERMSIG(status))
    } else {
        format!("status {status:#x}")
    }
}

/// What the wait does on each event (pure: the tests drive it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StopState {
    pub asked: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopAction {
    /// SIGTERM to launchd and arm the deadline.
    Graceful,
    /// SIGKILL to everything now.
    KillNow,
}

impl StopState {
    pub fn on_signal(&mut self, graceful_ms: u32) -> StopAction {
        self.asked += 1;
        if self.asked == 1 && graceful_ms > 0 {
            StopAction::Graceful
        } else {
            StopAction::KillNow
        }
    }

    /// SIGCHLD can cover several children. Drain the whole batch so launchd's own exit wins in either
    /// order. During a requested stop, losing the GPU must not cut short the graceful shutdown.
    fn after_reap(
        &self,
        first: libc::pid_t,
        gpu_pid: Option<libc::pid_t>,
        exits: impl IntoIterator<Item = (libc::pid_t, i32)>,
    ) -> Option<End> {
        let mut launchd = None;
        let mut gpu = None;
        for (pid, status) in exits {
            if pid == first {
                launchd = Some(if self.asked > 0 { End::Stopped } else { End::Exited(status) });
            } else if Some(pid) == gpu_pid && self.asked == 0 {
                gpu = Some(End::GpuHostExited { pid, status });
            }
        }
        launchd.or(gpu)
    }
}

fn timer_fd() -> io::Result<OwnedFd> {
    // SAFETY: a new timerfd.
    let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC | libc::TFD_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn arm(timer: RawFd, ms: u32) {
    let spec = libc::itimerspec {
        it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
        it_value: libc::timespec { tv_sec: (ms / 1000) as libc::time_t, tv_nsec: ((ms % 1000) * 1_000_000) as _ },
    };
    // SAFETY: timerfd_settime reads `spec`.
    unsafe { libc::timerfd_settime(timer, 0, &spec, std::ptr::null_mut()) };
}

/// Take the next waitable child without blocking.
fn reap_one() -> Option<(libc::pid_t, i32)> {
    loop {
        let mut status = 0;
        // SAFETY: waitpid for any child, without waiting.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid > 0 {
            return Some((pid, status));
        }
        if pid == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return None;
        }
    }
}

/// Blocks until launchd ends, the required GPU host exits, or the stop signals and deadline end the session.
/// `on_stop` runs at the first stop signal (the adapters' graceful part).
pub fn wait(
    signals: &OwnedFd,
    first: libc::pid_t,
    gpu_pid: Option<libc::pid_t>,
    graceful_ms: u32,
    on_stop: &dyn Fn(),
) -> io::Result<End> {
    let timer = timer_fd()?;
    let mut state = StopState::default();
    loop {
        let mut fds = [
            libc::pollfd { fd: signals.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: timer.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: two valid pollfds; blocks until one is ready.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[1].revents != 0 {
            xh_core::logi!("ikernel: the graceful stop's {} ms are over: killing iOS's processes", graceful_ms);
            return Ok(End::Stopped);
        }
        // SAFETY: signalfd_siginfo is plain integers; all zeros is a valid value.
        let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::signalfd_siginfo>();
        loop {
            // SAFETY: reads one siginfo into `info`.
            let n = unsafe { libc::read(signals.as_raw_fd(), (&mut info as *mut libc::signalfd_siginfo).cast(), size) };
            if n != size as isize {
                break;
            }
            let sig = info.ssi_signo as i32;
            if sig == libc::SIGCHLD {
                continue;
            }
            match state.on_signal(graceful_ms) {
                StopAction::Graceful => {
                    xh_core::logi!("ikernel: stop asked (signal {sig}): SIGTERM to launchd, up to {graceful_ms} ms");
                    on_stop();
                    // SAFETY: kill of our child.
                    unsafe { libc::kill(first, libc::SIGTERM) };
                    arm(timer.as_raw_fd(), graceful_ms);
                }
                StopAction::KillNow => {
                    xh_core::logi!("ikernel: stop asked (signal {sig}): stopping now");
                    if state.asked == 1 {
                        on_stop();
                    }
                    return Ok(End::Stopped);
                }
            }
        }
        if let Some(end) = state.after_reap(first, gpu_pid, std::iter::from_fn(reap_one)) {
            return Ok(end);
        }
    }
}

/// The pids whose parent chain leads to `root` (from a /proc listing: pid -> ppid).
pub fn descendants(root: libc::pid_t, parents: &[(libc::pid_t, libc::pid_t)]) -> Vec<libc::pid_t> {
    let mut out = Vec::new();
    let mut frontier = vec![root];
    while let Some(p) = frontier.pop() {
        for &(pid, ppid) in parents {
            if ppid == p && pid != root && !out.contains(&pid) {
                out.push(pid);
                frontier.push(pid);
            }
        }
    }
    out
}

/// /proc's pid -> ppid table.
fn proc_parents() -> Vec<(libc::pid_t, libc::pid_t)> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    dir.filter_map(|e| {
        let name = e.ok()?.file_name();
        let pid: libc::pid_t = name.to_str()?.parse().ok()?;
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // "pid (comm) S ppid ...": comm may hold spaces and parentheses; the last ')' ends it.
        let rest = &stat[stat.rfind(')')? + 2..];
        let ppid = rest.split(' ').nth(1)?.parse().ok()?;
        Some((pid, ppid))
    })
    .collect()
}

/// SIGKILL to every descendant of xnuhost, then each one reaped (blocking waits: a killed process ends; the fork's
/// SIGKILL is the backstop under everything). Returns how many were killed.
pub fn kill_all() -> usize {
    let me = std::process::id() as libc::pid_t;
    let mut killed = 0;
    // New children can appear while the first ones die (a fork in flight): until a pass finds none.
    loop {
        let pids = descendants(me, &proc_parents());
        if pids.is_empty() {
            break;
        }
        for &pid in &pids {
            // SAFETY: kill of a descendant of ours (subreaper: they cannot leave our tree).
            if unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
                killed += 1;
            }
        }
        loop {
            let mut status = 0;
            // SAFETY: waits for any child of ours.
            let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
            if pid < 0 {
                break; // ECHILD: none left
            }
        }
    }
    killed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_signals_graceful_then_now() {
        let mut s = StopState::default();
        assert_eq!(s.on_signal(3000), StopAction::Graceful);
        assert_eq!(s.on_signal(3000), StopAction::KillNow);
        let mut none = StopState::default();
        assert_eq!(none.on_signal(0), StopAction::KillNow, "return-graceful-ms=0: at once");
    }

    #[test]
    fn exit_codes_mean_return() {
        assert_eq!(exit_code(End::Stopped), 0);
        assert_eq!(exit_code(End::Exited(0)), 0);
        assert_eq!(exit_code(End::Exited(1 << 8)), crate::session::EXIT_PANIC);
        assert_eq!(exit_code(End::Exited(libc::SIGSEGV)), crate::session::EXIT_PANIC);
        assert_eq!(status_text(3 << 8), "exit 3");
        assert_eq!(status_text(libc::SIGKILL), "signal 9");
    }

    #[test]
    fn losing_the_required_gpu_host_ends_the_session_even_on_exit_zero() {
        let running = StopState::default();
        for status in [libc::SIGKILL, 1 << 8, 0] {
            let end = running.after_reap(10, Some(11), [(12, 0), (11, status), (13, 0)]).unwrap();
            assert_eq!(end, End::GpuHostExited { pid: 11, status });
            assert_eq!(exit_code(end), crate::session::EXIT_PANIC);
        }
        assert_eq!(running.after_reap(10, None, [(11, libc::SIGKILL)]), None);
        assert_eq!(running.after_reap(10, Some(11), [(12, libc::SIGKILL)]), None);
    }

    #[test]
    fn normal_shutdown_takes_precedence_over_gpu_exit() {
        let mut state = StopState::default();
        let gpu = (11, libc::SIGKILL);
        let launchd = (10, 0);
        for exits in [[gpu, launchd], [launchd, gpu]] {
            assert_eq!(state.after_reap(10, Some(11), exits), Some(End::Exited(0)));
        }
        assert_eq!(state.on_signal(3000), StopAction::Graceful);
        assert_eq!(state.after_reap(10, Some(11), [gpu]), None);
        assert_eq!(state.after_reap(10, Some(11), [(10, libc::SIGTERM)]), Some(End::Stopped));
    }

    #[test]
    fn descendants_follow_the_whole_tree() {
        let t = [(10, 1), (11, 10), (12, 11), (13, 10), (20, 1), (21, 20), (14, 13)];
        let mut d = descendants(10, &t);
        d.sort();
        assert_eq!(d, [11, 12, 13, 14]);
        assert!(descendants(99, &t).is_empty());
    }

    #[test]
    fn a_child_runs_logs_and_is_killed_with_its_children() {
        // This test needs process supervision, not permission to raise the inherited nice limit on CI.
        let policy = Policy { nice_limit: 0, ..Policy::decide(false, None) };
        let argv = ["/bin/sh", "-c", "echo hello from the child; sleep 30 & echo $!; wait"].map(String::from);
        let child = spawn(&argv, &["PATH=/bin:/usr/bin".to_owned()], &policy).expect("spawn");
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        // the two lines the child writes (blocking reads of its pipe)
        let mut newlines = 0;
        while newlines < 2 {
            // SAFETY: reads one byte from our pipe.
            let n = unsafe { libc::read(child.log.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
            assert_eq!(n, 1);
            if byte[0] == b'\n' {
                newlines += 1;
            }
            line.push(byte[0]);
        }
        let text = String::from_utf8(line).unwrap();
        assert!(text.starts_with("hello from the child\n"));
        let grandchild: libc::pid_t = text.lines().nth(1).unwrap().parse().unwrap();
        let parents = proc_parents();
        assert!(descendants(std::process::id() as i32, &parents).contains(&grandchild));
        // Only this test's tree: kill the child and the grandchild directly (kill_all would take the test harness's
        // other children too).
        for pid in [grandchild, child.pid] {
            // SAFETY: our own test processes.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let mut status = 0;
        // SAFETY: reaps our child.
        assert_eq!(unsafe { libc::waitpid(child.pid, &mut status, 0) }, child.pid);
        assert!(libc::WIFSIGNALED(status));
    }

    #[test]
    fn parse_online_cpu_set_handles_ranges_and_lists() {
        let mask = parse_online_cpu_set("0-7\n").expect("8-core SM8650 mask");
        // SAFETY: CPU_COUNT/CPU_ISSET read the valid local cpu_set_t.
        unsafe {
            assert_eq!(libc::CPU_COUNT(&mask), 8);
            for cpu in 0..8 {
                assert!(libc::CPU_ISSET(cpu, &mask));
            }
            assert!(!libc::CPU_ISSET(8, &mask));
        }
        let sparse = parse_online_cpu_set("0,2-3,7").expect("sparse mask");
        // SAFETY: CPU_COUNT/CPU_ISSET read the valid local cpu_set_t.
        unsafe {
            assert_eq!(libc::CPU_COUNT(&sparse), 4);
            assert!(libc::CPU_ISSET(0, &sparse));
            assert!(!libc::CPU_ISSET(1, &sparse));
            assert!(libc::CPU_ISSET(2, &sparse));
            assert!(libc::CPU_ISSET(3, &sparse));
            assert!(libc::CPU_ISSET(7, &sparse));
        }
        assert!(parse_online_cpu_set("").is_none());
        assert!(parse_online_cpu_set("5-2,bad").is_none());
    }

    #[test]
    fn spawned_child_inherits_1ns_timer_slack_and_full_cpu_affinity() {
        let policy = Policy { nice_limit: 0, ..Policy::decide(false, None) };
        let argv = ["/bin/sh", "-c", "cat /proc/self/timerslack_ns; grep '^Cpus_allowed_list:' /proc/self/status"]
            .map(String::from);
        let child = spawn(&argv, &["PATH=/bin:/usr/bin".to_owned()], &policy).expect("spawn");
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            // SAFETY: reads from our pipe fd.
            let n = unsafe { libc::read(child.log.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
        let mut status = 0;
        // SAFETY: reaps our child.
        assert_eq!(unsafe { libc::waitpid(child.pid, &mut status, 0) }, child.pid);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0, "status {status:#x}");
        let text = String::from_utf8(out).unwrap();
        let mut lines = text.lines();
        let slack: u64 = lines.next().expect("timerslack_ns line").trim().parse().expect("u64 slack");
        assert_eq!(slack, CHILD_TIMER_SLACK_NS, "1 ns timer slack must survive execve");
        let cpus_line = lines.next().expect("Cpus_allowed_list line");
        assert!(cpus_line.starts_with("Cpus_allowed_list:"), "got {cpus_line}");
    }
}
