// SPDX-License-Identifier: MIT
//! Starting a helper process with its end of a socket as descriptor 3 (the camera's and the encoder's helpers), with
//! posix_spawn as the C did: xnuhost holds gigabytes of locked guest RAM, and a fork would copy its page tables.
use std::ffi::{c_char, c_int, CString};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::time::{Duration, Instant};

extern "C" {
    static environ: *const *mut c_char;
    // bionic has them from API 28, glibc always; the libc crate declares them for glibc only.
    fn posix_spawn(
        pid: *mut libc::pid_t,
        path: *const c_char,
        actions: *const libc::c_void,
        attr: *const libc::c_void,
        argv: *const *mut c_char,
        envp: *const *mut c_char,
    ) -> c_int;
    fn posix_spawn_file_actions_init(actions: *mut libc::c_void) -> c_int;
    fn posix_spawn_file_actions_adddup2(actions: *mut libc::c_void, fd: c_int, to: c_int) -> c_int;
    fn posix_spawn_file_actions_destroy(actions: *mut libc::c_void) -> c_int;
    fn posix_spawnattr_init(attr: *mut libc::c_void) -> c_int;
    fn posix_spawnattr_setflags(attr: *mut libc::c_void, flags: libc::c_short) -> c_int;
    fn posix_spawnattr_setsigmask(attr: *mut libc::c_void, sigmask: *const libc::sigset_t) -> c_int;
    fn posix_spawnattr_destroy(attr: *mut libc::c_void) -> c_int;
}

/// POSIX_SPAWN_SETSIGMASK on both glibc and Android bionic (<spawn.h>).
const POSIX_SPAWN_SETSIGMASK: libc::c_short = 0x08;

/// Starts `path` with `args` after argv[0] (= `path`), this process's environment, an empty signal mask (so helpers
/// like oneios-encoder / oneios-camera never inherit xnuhost's blocked vCPU real-time signals), and `fd` as its
/// descriptor 3 (dup2 clears close-on-exec on the copy; every other descriptor of ours is close-on-exec). Its pid, or
/// the errno posix_spawn gave (ENOENT for a program that is not there).
pub fn spawn_with_fd3(path: &str, args: &[&str], fd: BorrowedFd<'_>) -> Result<libc::pid_t, i32> {
    let einval = |_| libc::EINVAL;
    let path_c = CString::new(path).map_err(einval)?;
    let args_c = args.iter().map(|a| CString::new(*a)).collect::<Result<Vec<_>, _>>().map_err(einval)?;
    let mut argv: Vec<*mut c_char> = std::iter::once(&path_c).chain(&args_c).map(|a| a.as_ptr().cast_mut()).collect();
    argv.push(std::ptr::null_mut());
    // posix_spawn_file_actions_t: 80 bytes in glibc, a pointer in bionic; this is room for either, aligned.
    let mut actions = [0u64; 16];
    let at = actions.as_mut_ptr().cast::<libc::c_void>();
    // posix_spawnattr_t: 336 bytes in glibc, a pointer in bionic; 48 u64s (384 bytes) holds either, aligned.
    let mut attr = [0u64; 48];
    let attr_p = attr.as_mut_ptr().cast::<libc::c_void>();
    let mut pid: libc::pid_t = 0;
    // SAFETY: the actions/attr objects live on the stack for the calls; argv is NULL-terminated over live CStrings;
    // the environment is the process's own; empty sigset unblocks all signals in the child.
    let rc = unsafe {
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        posix_spawn_file_actions_init(at);
        posix_spawn_file_actions_adddup2(at, fd.as_raw_fd(), 3);
        posix_spawnattr_init(attr_p);
        posix_spawnattr_setflags(attr_p, POSIX_SPAWN_SETSIGMASK);
        posix_spawnattr_setsigmask(attr_p, &empty);
        let rc = posix_spawn(&mut pid, path_c.as_ptr(), at, attr_p, argv.as_ptr(), environ);
        posix_spawnattr_destroy(attr_p);
        posix_spawn_file_actions_destroy(at);
        rc
    };
    if rc != 0 {
        return Err(rc);
    }
    Ok(pid)
}

/// Reaps `pid` if it has ended, without waiting (`waitpid(pid, NULL, WNOHANG)`).
pub fn reap_nowait(pid: libc::pid_t) {
    // SAFETY: a plain call on our own child.
    unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
}

fn try_reap(pid: libc::pid_t) -> bool {
    let mut status: libc::c_int = 0;
    loop {
        // SAFETY: non-blocking waitpid on our own child process.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r < 0 {
            let err = xh_core::sys::errno();
            if err == libc::EINTR {
                continue;
            }
            // ECHILD means it is already gone / reaped.
            return err == libc::ECHILD;
        }
        return r == pid;
    }
}

/// Linux `pidfd_open(2)` syscall number (universal 434 on x86_64 and aarch64 since Linux 5.3).
const SYS_PIDFD_OPEN: libc::c_long = 434;

/// Waits for child `pid` to exit cleanly via `pidfd_open(2)` + `poll(2)` (event-driven, zero polling),
/// escalating to `SIGTERM` after `graceful` and `SIGKILL` after `term_grace`, then reaps it with `waitpid(2)`
/// so Android camera HAL sessions and helper processes never leak.
pub fn reap_graceful(pid: libc::pid_t, graceful: Duration, term_grace: Duration) {
    if pid <= 0 || try_reap(pid) {
        return;
    }
    // SAFETY: pidfd_open(pid, 0) returns a fresh pollable fd for our un-reaped child or -1.
    let pfd = unsafe { libc::syscall(SYS_PIDFD_OPEN, pid, 0 as libc::c_uint) as libc::c_int };
    if pfd >= 0 {
        let wait_exit = |timeout: Duration| -> bool {
            let deadline = Instant::now() + timeout;
            loop {
                if try_reap(pid) {
                    return true;
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return try_reap(pid);
                }
                let mut fds = libc::pollfd { fd: pfd, events: libc::POLLIN, revents: 0 };
                let ms = rem.as_millis().clamp(1, i32::MAX as u128) as i32;
                // SAFETY: valid pollfd on our pidfd.
                let r = unsafe { libc::poll(&mut fds, 1, ms) };
                if r < 0 && xh_core::sys::errno() == libc::EINTR {
                    continue;
                }
                if r > 0 {
                    // pidfd signaled exit; reap immediately (blocking waitpid cannot hang once pidfd is readable).
                    let mut status: libc::c_int = 0;
                    // SAFETY: our own exited child process.
                    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 && xh_core::sys::errno() == libc::EINTR {}
                    return true;
                }
                return try_reap(pid);
            }
        };
        let exited = if wait_exit(graceful) {
            true
        } else {
            // SAFETY: our un-reaped child process.
            unsafe { libc::kill(pid, libc::SIGTERM) };
            wait_exit(term_grace)
        };
        if !exited {
            // SAFETY: wedged helper process; force-kill so HAL sessions cannot stay locked.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            let _ = wait_exit(Duration::from_secs(2));
        }
        // SAFETY: closes our pidfd.
        unsafe { libc::close(pfd) };
        let _ = try_reap(pid);
        return;
    }
    if try_reap(pid) {
        return;
    }
    // Fallback when pidfd_open is unavailable (kernel < 5.3 or restricted seccomp).
    // SAFETY: our un-reaped child process.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
        libc::kill(pid, libc::SIGKILL);
        let mut status: libc::c_int = 0;
        while libc::waitpid(pid, &mut status, 0) < 0 && xh_core::sys::errno() == libc::EINTR {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;

    #[test]
    fn reap_graceful_kills_and_reaps_wedged_child_ignoring_sigterm() {
        let (ours, theirs) = xh_core::fd::socket_pair(libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC).unwrap();
        // Spawn a child that traps SIGTERM and blocks reading fd 0/3 until SIGKILL arrives.
        let pid = spawn_with_fd3("/bin/sh", &["-c", "trap '' TERM; while read _; do :; done <&3"], theirs.as_fd())
            .expect("spawn /bin/sh");
        drop(theirs);
        // Keep `ours` open so fd 3 does not hit EOF; child ignores SIGTERM, so reap_graceful must escalate to SIGKILL.
        let _keep_open = ours;
        let start = Instant::now();
        reap_graceful(pid, Duration::from_millis(50), Duration::from_millis(50));
        // Must have completed well under 2 s and left no live or zombie child.
        assert!(start.elapsed() < Duration::from_secs(2));
        // SAFETY: kill(pid, 0) checks process existence.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(xh_core::sys::errno(), libc::ESRCH);
    }
}
