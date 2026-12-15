// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/lock.h. A small lock for kernel tables, usable from the trap handler (guest code never
//! holds it, so a guest thread cannot be interrupted while holding it).

use core::ffi::{c_int, c_long, c_void};
use core::sync::atomic::{AtomicI32, Ordering};

use crate::sys::errno;

pub fn futex_call(addr: *const c_void, op: c_int, val: c_int, ts: *const libc::timespec) -> c_long {
    // SAFETY: futex(2) only reads the word at addr and *ts.
    unsafe { libc::syscall(libc::SYS_futex, addr, op, val, ts, core::ptr::null::<c_void>(), 0) }
}

pub struct Lock {
    s_: AtomicI32,
}

impl Default for Lock {
    fn default() -> Self {
        Self::new()
    }
}

impl Lock {
    pub const fn new() -> Self {
        Self { s_: AtomicI32::new(0) }
    }

    pub fn lock(&self) {
        let mut c = match self.s_.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed) {
            Ok(_) => return,
            Err(c) => c,
        };
        if c != 2 {
            c = self.s_.swap(2, Ordering::Acquire);
        }
        let mut waits = 0;
        while c != 0 {
            // Waits are bounded only for diagnosis: a lock held for seconds is a kernel bug.
            let ts = libc::timespec { tv_sec: 5, tv_nsec: 0 };
            if futex_call(self.s_.as_ptr().cast(), crate::sys::FUTEX_WAIT_PRIVATE, 2, &ts) != 0
                && errno() == libc::ETIMEDOUT
            {
                waits += 1;
                if waits == 1 {
                    // SAFETY: gettid has no precondition.
                    let tid = unsafe { libc::gettid() };
                    logf!(
                        "ikernel: kernel lock %p held > 5 s (waiter tid %d)",
                        self as *const Lock as *const c_void,
                        tid as c_int
                    );
                }
            }
            c = self.s_.swap(2, Ordering::Acquire);
        }
    }

    pub fn unlock(&self) {
        if self.s_.swap(0, Ordering::Release) == 2 {
            futex_call(self.s_.as_ptr().cast(), crate::sys::FUTEX_WAKE_PRIVATE, 1, core::ptr::null());
        }
    }
}

/// struct Hold: holds the lock for its scope.
pub struct Hold<'a> {
    pub l_: &'a Lock,
}

impl<'a> Hold<'a> {
    pub fn new(l: &'a Lock) -> Self {
        l.lock();
        Self { l_: l }
    }
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        self.l_.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn lock_excludes_and_wakes() {
        struct Shared {
            lock: Lock,
            n: core::cell::UnsafeCell<u64>,
        }
        // SAFETY: n is only touched under lock.
        unsafe impl Sync for Shared {}
        let s = Arc::new(Shared { lock: Lock::new(), n: core::cell::UnsafeCell::new(0) });
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let s = s.clone();
                std::thread::spawn(move || {
                    for _ in 0..20000 {
                        let _h = Hold::new(&s.lock);
                        // SAFETY: under the lock.
                        unsafe { *s.n.get() += 1 };
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        // SAFETY: every thread is done.
        assert_eq!(unsafe { *s.n.get() }, 8 * 20000);
        assert_eq!(s.lock.s_.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn hold_releases_on_drop() {
        let l = Lock::new();
        {
            let _h = Hold::new(&l);
            assert_eq!(l.s_.load(Ordering::Relaxed), 1);
        }
        assert_eq!(l.s_.load(Ordering::Relaxed), 0);
    }
}
