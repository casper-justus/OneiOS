// SPDX-License-Identifier: GPL-3.0-or-later

//! Return unused bionic pages even when no shader is compiling. The kernel
//! coalesces PSI notifications to one per tracking window. No frame callbacks.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

#[cfg(target_os = "android")]
pub(super) fn start() {
    use std::io::Write;
    let result = (|| -> io::Result<()> {
        let mut psi = std::fs::OpenOptions::new().read(true).write(true).open("/proc/pressure/memory")?;
        // 100 ms of memory stalls in two seconds. The 2 s window also works
        // without CAP_SYS_RESOURCE. Each trigger is scoped to its open fd.
        psi.write_all(b"some 100000 2000000\0")?;
        std::thread::Builder::new().name("gpu-reclaim".into()).spawn(move || {
            use std::os::fd::AsFd;
            super::say("memory pressure: PSI reclaim armed");
            while let Ok(()) = wait(psi.as_fd()) {
                if !std::fs::read_to_string("/proc/meminfo").is_ok_and(|info| low_memory(&info)) {
                    continue;
                }
                // Android malloc.h, API 28. Only release free allocator pages,
                // never discard live Vulkan objects or change the decay policy.
                const M_PURGE: i32 = -101;
                unsafe extern "C" {
                    fn mallopt(option: i32, value: i32) -> i32;
                }
                // SAFETY: bionic ignores the integer argument for M_PURGE.
                if unsafe { mallopt(M_PURGE, 0) } != 1 {
                    super::say("memory pressure: bionic rejected M_PURGE");
                    break;
                }
                super::say("memory pressure: purged unused heap pages");
            }
        })?;
        Ok(())
    })();
    if let Err(error) = result {
        super::say(&format!("memory pressure: PSI reclaim unavailable ({error})"));
    }
}

fn wait(fd: BorrowedFd<'_>) -> io::Result<()> {
    let mut event = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLPRI, revents: 0 };
    loop {
        // SAFETY: one writable entry, backed by a descriptor borrowed for the call.
        if unsafe { libc::poll(&mut event, 1, -1) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if event.revents != libc::POLLPRI {
            return Err(io::Error::other("PSI trigger closed"));
        }
        return Ok(());
    }
}

// Match iKernel's first jetsam tier. A PSI wakeup can be stale by the time
// the worker runs. Never treat a missing sample as an exhausted phone.
fn low_memory(info: &str) -> bool {
    let kib = |key| {
        let mut fields = info.lines().find_map(|line| line.strip_prefix(key))?.split_whitespace();
        let value = fields.next()?.parse::<u64>().ok()?;
        (fields.next()? == "kB").then_some(u128::from(value))
    };
    kib("MemAvailable:").zip(kib("MemTotal:")).is_some_and(|(free, total)| free * 100 < total * 12)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_headroom_after_pressure_notification() {
        for free in [584184, 466108] {
            assert!(low_memory(&format!("MemTotal: 11350576 kB\nMemFree: 42 kB\nMemAvailable: {free} kB")));
        }
        assert!(!low_memory("MemTotal: 1000 kB\nMemAvailable: 120 kB"));
        assert!(!low_memory("MemTotal: 1000 kB\nMemFree: 1 kB"));
        assert!(!low_memory("MemTotal: 1000 kB\nMemAvailable: 10 MB"));
    }

    #[test]
    fn hangup_stops_the_worker() {
        use std::os::fd::AsFd;
        let (read, write) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(write);
        assert!(wait(read.as_fd()).is_err());
    }
}
