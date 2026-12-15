// SPDX-License-Identifier: GPL-3.0-or-later

//! Darwin asynchronous file I/O for disk-backed media streams.
//! Fig submits normal files with SIGEV_NONE and waits on a list of control
//! block addresses. Copy the descriptor once, keep the offset independent of
//! the file position and keep a finished result until the client reaps it.
//! One lazy host worker per participating task preserves file/fsync ordering.
//! No guest callbacks. All transfers run outside the queue lock.

use crate::darwin as d;
use crate::gen::*;
use crate::lock::futex_call;
use crate::sys::{errno, FUTEX_WAIT_PRIVATE, FUTEX_WAKE_PRIVATE};
use crate::trap::{copy_in, Sys};
use crate::{bsd_fs, memobj, signals, vm};
use core::ffi::{c_int, c_void};
use core::mem::{size_of, zeroed};
use core::ptr;
use core::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const MAX_REQUESTS: usize = 8;
const ALL_DONE: u64 = 1;
const CANCELED: u64 = 2;
const NOT_CANCELED: u64 = 4;

// Darwin user64_aiocb. Explicit padding keeps all bytes plain integers.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Control {
    fd: i32,
    pad: u32,
    offset: i64,
    buf: u64,
    len: u64,
    priority: i32,
    pad2: u32,
    notify: i32,
    signo: i32,
    sigval: u64,
    callback: u64,
    attrs: u64,
    opcode: i32,
    pad3: u32,
}

const _: () = assert!(size_of::<Control>() == 80 && core::mem::offset_of!(Control, notify) == 40);

impl Control {
    fn read(address: u64) -> Result<Self, c_int> {
        let mut cb = Self::default();
        if !copy_in(ptr::addr_of_mut!(cb).cast(), address, size_of::<Control>()) {
            return Err(d::EFAULT_);
        }
        Ok(cb)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Read,
    Write,
    Sync,
    DataSync,
}

#[derive(Clone, Copy)]
enum State {
    Pending,
    Running,
    Done(Sys),
}

#[derive(Clone, Copy)]
struct Entry {
    key: u64,
    cb: Control,
    kind: Kind,
    order: u64,
    state: State,
}

impl Entry {
    fn perform(self) -> Sys {
        let Control { fd, buf, len, offset, .. } = self.cb;
        // SAFETY: the worker borrows a validated file until completion. The
        // kernel copies the checked guest range and reports invalid mappings.
        let result = unsafe {
            match self.kind {
                Kind::Read => {
                    memobj::prepare_write(buf, len);
                    libc::pread(fd, buf as *mut c_void, len as usize, offset)
                }
                Kind::Write => libc::pwrite(fd, buf as *const c_void, len as usize, offset),
                Kind::Sync => libc::fsync(fd) as isize,
                Kind::DataSync => libc::fdatasync(fd) as isize,
            }
        };
        if result < 0 {
            return Sys::fail(d::err(errno()));
        }
        if self.kind == Kind::Write && result > 0 {
            bsd_fs::revision::changed(fd);
        }
        Sys::ok(result as u64)
    }
}

struct Queue {
    entries: [Option<Entry>; MAX_REQUESTS],
    next: u64,
    worker: bool,
}

impl Queue {
    const fn new() -> Self {
        Self { entries: [None; MAX_REQUESTS], next: 0, worker: false }
    }

    fn enqueue(&mut self, key: u64, cb: Control, kind: Kind) -> Result<(), c_int> {
        if self.entries.iter().flatten().any(|e| e.key == key) {
            return Err(d::EAGAIN_);
        }
        let slot = self.entries.iter_mut().find(|e| e.is_none()).ok_or(d::EAGAIN_)?;
        *slot = Some(Entry { key, cb, kind, order: self.next, state: State::Pending });
        self.next = self.next.wrapping_add(1);
        Ok(())
    }

    fn take_next(&mut self) -> Option<(usize, Entry)> {
        let (i, job) = self
            .entries
            .iter_mut()
            .enumerate()
            .filter_map(|(i, slot)| Some((i, slot.as_mut()?)))
            .filter(|(_, e)| matches!(e.state, State::Pending))
            .min_by_key(|(_, e)| e.order)?;
        job.state = State::Running;
        Some((i, *job))
    }

    fn status(&mut self, key: u64, reap: bool) -> Sys {
        let Some(slot) = self.entries.iter_mut().find(|s| s.is_some_and(|e| e.key == key)) else {
            return Sys::fail(d::EINVAL_);
        };
        match slot.unwrap().state {
            State::Done(result) if reap => {
                *slot = None;
                // Darwin reports the operation's errno through aio_error.
                // Reaping the completed request itself succeeds, even on I/O failure.
                if result.err == 0 {
                    result
                } else {
                    Sys::ok(u64::MAX)
                }
            }
            State::Done(result) => Sys::ok(result.err as u64),
            _ if reap => Sys::fail(d::EINPROGRESS_),
            _ => Sys::ok(d::EINPROGRESS_ as u64),
        }
    }

    // A running transfer owns its buffer until the host syscall returns.
    fn cancel(&mut self, fd: Option<c_int>, key: u64) -> Option<u64> {
        let mut result = None;
        for e in self.entries.iter_mut().flatten() {
            if fd.is_some_and(|fd| e.cb.fd != fd) || (key != 0 && e.key != key) {
                continue;
            }
            let state = match e.state {
                State::Pending => {
                    e.state = State::Done(Sys::fail(d::ECANCELED_));
                    CANCELED
                }
                State::Running => NOT_CANCELED,
                State::Done(_) => ALL_DONE,
            };
            result = Some(state.max(result.unwrap_or(0)));
        }
        result
    }

    fn ready(&self, keys: &[u64]) -> Result<bool, c_int> {
        let mut active = false;
        for e in self.entries.iter().flatten().filter(|e| keys.contains(&e.key)) {
            if matches!(e.state, State::Done(_)) {
                return Ok(true);
            }
            active = true;
        }
        if active {
            Ok(false)
        } else {
            Err(d::EINVAL_)
        }
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());
static SUBMITTED: AtomicI32 = AtomicI32::new(0);
static COMPLETED: AtomicI32 = AtomicI32::new(0);

fn queue() -> MutexGuard<'static, Queue> {
    QUEUE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn notify(word: &AtomicI32) {
    word.fetch_add(1, Ordering::Release);
    futex_call(word.as_ptr().cast(), FUTEX_WAKE_PRIVATE, c_int::MAX, ptr::null());
}

// Snapshot the epoch under the queue mutex. A change between unlocking
// and entering the futex makes the wait fail immediately with EAGAIN.
fn wait(word: &AtomicI32, observed: i32, timeout: Option<Duration>) -> Result<(), c_int> {
    let ts = timeout
        .map(|t| libc::timespec { tv_sec: t.as_secs().min(i64::MAX as u64) as i64, tv_nsec: t.subsec_nanos().into() });
    if futex_call(word.as_ptr().cast(), FUTEX_WAIT_PRIVATE, observed, ts.as_ref().map_or(ptr::null(), ptr::from_ref))
        == 0
    {
        return Ok(());
    }
    match errno() {
        libc::EAGAIN => Ok(()),
        libc::ETIMEDOUT => Err(d::EAGAIN_),
        other => Err(d::err(other)),
    }
}

extern "C" fn worker(_: *mut c_void) -> *mut c_void {
    #[cfg(not(test))]
    let mut reported = [false; 4];
    loop {
        let mut q = queue();
        if let Some((index, job)) = q.take_next() {
            drop(q);
            let result = job.perform();
            #[cfg(not(test))]
            if !core::mem::replace(&mut reported[job.kind as usize], true) {
                let op = match job.kind {
                    Kind::Read => c"read",
                    Kind::Write => c"write",
                    Kind::Sync => c"fsync",
                    Kind::DataSync => c"datasync",
                };
                logf!(
                    "ikernel: aio pid %d first %s result %llu error %d",
                    crate::proc::self_pid(),
                    op.as_ptr(),
                    result.v0,
                    result.err
                );
            }
            // Running entries can neither be cancelled nor reaped.
            queue().entries[index].as_mut().unwrap().state = State::Done(result);
            notify(&COMPLETED);
        } else {
            let epoch = SUBMITTED.load(Ordering::Relaxed);
            drop(q);
            let _ = wait(&SUBMITTED, epoch, None);
        }
    }
}

fn submit(key: u64, kind: Kind) -> Result<(), c_int> {
    let cb = Control::read(key)?;
    if cb.notify != 0 {
        // No signal or kqueue completion contract on this backend yet.
        return Err(d::ENOTSUP_);
    }
    if matches!(kind, Kind::Read | Kind::Write) {
        if cb.len > i32::MAX as u64 || cb.offset < 0 || cb.buf == 0 {
            return Err(d::EINVAL_);
        }
        if !vm::range_in_guest(cb.buf, cb.len) {
            return Err(d::EFAULT_);
        }
    }
    let mut q = queue();
    // Close and dup replacement serialize against validation and submission.
    // SAFETY: libc::stat is a C record of integer fields and padding.
    let mut st: libc::stat = unsafe { zeroed() };
    // SAFETY: F_GETFL takes no additional argument.
    let flags = unsafe { libc::fcntl(cb.fd, libc::F_GETFL) };
    if flags < 0
        || cb.fd == crate::log::kLogFd
        || flags & libc::O_PATH != 0
        || (flags & libc::O_ACCMODE) == if kind == Kind::Read { libc::O_WRONLY } else { libc::O_RDONLY }
        // SAFETY: st is writable and lives for the call.
        || unsafe { libc::fstat(cb.fd, &mut st) } != 0
    {
        return Err(d::EBADF_);
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(d::ESPIPE_);
    }
    if kind != Kind::Read && crate::torch::is_inherited_writable(cb.fd) {
        return Err(d::EPERM_);
    }
    if !q.worker {
        let mut tid = 0 as libc::pthread_t;
        if signals::create_host_thread(&mut tid, ptr::null(), worker, ptr::null_mut()) != 0 {
            return Err(d::EAGAIN_);
        }
        // SAFETY: new host worker, neither joined nor detached elsewhere.
        unsafe { libc::pthread_detach(tid) };
        q.worker = true;
    }
    q.enqueue(key, cb, kind)?;
    drop(q);
    notify(&SUBMITTED);
    Ok(())
}

fn suspend(list: u64, n: usize, timeout: u64) -> Result<(), c_int> {
    if !(1..=MAX_REQUESTS).contains(&n) {
        return Err(d::EINVAL_);
    }
    let deadline = if timeout == 0 {
        None
    } else {
        let mut ts = d::timespec_::default();
        if !copy_in(ptr::addr_of_mut!(ts).cast(), timeout, size_of::<d::timespec_>()) {
            return Err(d::EAGAIN_);
        }
        if ts.sec < 0 || !(0..1_000_000_000).contains(&ts.nsec) {
            return Err(d::EINVAL_);
        }
        Some((Instant::now(), Duration::new(ts.sec as u64, ts.nsec as u32)))
    };
    let mut keys = [0u64; MAX_REQUESTS];
    if !copy_in(keys.as_mut_ptr().cast(), list, n * size_of::<u64>()) {
        return Err(d::EAGAIN_);
    }
    loop {
        let epoch = COMPLETED.load(Ordering::Acquire);
        if queue().ready(&keys[..n])? {
            return Ok(());
        }
        let left = deadline.map(|(start, limit)| limit.saturating_sub(start.elapsed()));
        if left == Some(Duration::ZERO) {
            return Err(d::EAGAIN_);
        }
        wait(&COMPLETED, epoch, left)?;
    }
}

fn cancel(fd: c_int, key: u64) -> Result<u64, c_int> {
    if key != 0 && Control::read(key)?.fd != fd {
        return Err(d::EBADF_);
    }
    let mut q = queue();
    // SAFETY: F_GETFD has no third argument.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(d::EBADF_);
    }
    let result =
        if q.entries.iter().all(Option::is_none) { ALL_DONE } else { q.cancel(Some(fd), key).ok_or(d::EBADF_)? };
    drop(q);
    if result != ALL_DONE {
        notify(&COMPLETED);
    }
    Ok(result)
}

pub fn call(num: c_int, a: &[u64]) -> Sys {
    let result = match num {
        B_aio_read => submit(a[0], Kind::Read),
        B_aio_write => submit(a[0], Kind::Write),
        B_aio_fsync => match a[0] as i32 {
            0 | 0x80 => submit(a[1], Kind::Sync),
            0x400000 => submit(a[1], Kind::DataSync),
            _ => Err(d::EINVAL_),
        },
        B_aio_suspend | B_aio_suspend_nocancel => suspend(a[0], a[1] as usize, a[2]),
        B_aio_error | B_aio_return => return queue().status(a[0], num == B_aio_return),
        B_aio_cancel => return cancel(a[0] as i32, a[1]).map_or_else(Sys::fail, Sys::ok),
        _ => Err(d::ENOSYS_),
    };
    result.map_or_else(Sys::fail, |()| Sys::ok(0))
}

// Cancel work that has not started and let a running syscall finish before
// the fd can be reused, or before exec replaces the guest address space.
// A completed request remains visible after close, up to aio_return.
fn drain(fd: Option<c_int>) -> MutexGuard<'static, Queue> {
    loop {
        let mut q = queue();
        if !q.worker {
            return q;
        }
        let state = q.cancel(fd, 0);
        if matches!(state, Some(CANCELED | NOT_CANCELED)) {
            notify(&COMPLETED);
        }
        if state != Some(NOT_CANCELED) {
            return q;
        }
        let epoch = COMPLETED.load(Ordering::Relaxed);
        drop(q);
        let _ = wait(&COMPLETED, epoch, None);
    }
}

pub fn replacing(fd: c_int) -> impl Drop {
    drain(Some(fd))
}

pub fn exec() {
    let mut q = drain(None);
    q.entries.fill(None);
}

pub struct ForkGuard(MutexGuard<'static, Queue>);

pub fn before_fork() -> ForkGuard {
    ForkGuard(queue())
}

impl ForkGuard {
    pub fn fork(mut self) -> (libc::pid_t, c_int) {
        // SAFETY: called by proc::fork_guest after preparing all other helpers.
        let child = unsafe { libc::fork() };
        let saved_errno = errno();
        if child == 0 {
            // The child inherited neither the parent's requests nor its worker.
            *self.0 = Queue::new();
        }
        (child, saved_errno)
    }
}

#[cfg(test)]
mod tests {
    use crate::darwin as d;
    use crate::gen::*;
    use crate::trap::{bsd, Ctx, Sys};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::ptr;

    // Use real guest-range pointers, including in the control blocks and suspend list.
    struct Page(u64);

    impl Page {
        fn new() -> Self {
            // SAFETY: the address is a hint, never MAP_FIXED.
            let p = unsafe {
                libc::mmap(
                    0x8a8000000usize as *mut _,
                    16384,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_ANONYMOUS | libc::MAP_PRIVATE,
                    -1,
                    0,
                )
            };
            let page = Self(p as u64);
            assert!(crate::vm::range_in_guest(page.0, 16384));
            page
        }

        fn put(&self, at: u64, words: &[u64]) -> u64 {
            assert!(at + std::mem::size_of_val(words) as u64 <= 16384 && at.is_multiple_of(8));
            let addr = self.0 + at;
            // SAFETY: page owns the whole checked, aligned range.
            unsafe { ptr::copy_nonoverlapping(words.as_ptr(), addr as *mut u64, words.len()) };
            addr
        }
    }

    impl Drop for Page {
        fn drop(&mut self) {
            // SAFETY: releases our anonymous test mapping after all operations finish.
            unsafe { libc::munmap(self.0 as *mut _, 16384) };
        }
    }

    fn call(n: i32, args: &[u64]) -> Sys {
        let mut c = Ctx { uc: ptr::null_mut(), th: ptr::null_mut() };
        bsd(&mut c, n, args)
    }

    #[test]
    fn overlapping_cache_requests_preserve_order_and_cancel_only_pending_work() {
        use super::{Control, Kind, Queue, State, ALL_DONE, CANCELED, MAX_REQUESTS, NOT_CANCELED};
        let mut q = Queue::new();
        let cb = Control { fd: 12, ..Control::default() };
        q.enqueue(1, cb, Kind::Write).unwrap();
        q.enqueue(2, cb, Kind::Sync).unwrap();
        q.enqueue(3, Control { fd: 13, ..cb }, Kind::Read).unwrap();
        assert_eq!(q.ready(&[0, 1, 2]), Ok(false));
        assert_eq!(q.ready(&[0, 4]), Err(d::EINVAL_));
        let (i, first) = q.take_next().unwrap();
        assert_eq!(first.key, 1);
        assert_eq!(q.status(1, false), Sys::ok(d::EINPROGRESS_ as u64));
        assert_eq!(q.status(1, true), Sys::fail(d::EINPROGRESS_));
        assert_eq!(q.cancel(Some(12), 3), None);
        assert_eq!(q.cancel(Some(12), 0), Some(NOT_CANCELED));
        assert_eq!(q.ready(&[0, 1, 2]), Ok(true));
        assert_eq!(q.status(2, false), Sys::ok(d::ECANCELED_ as u64));
        assert_eq!(q.cancel(Some(12), 2), Some(ALL_DONE));
        assert_eq!(q.status(2, true), Sys::ok(u64::MAX));
        assert_eq!(q.status(2, true), Sys::fail(d::EINVAL_));
        q.entries[i].as_mut().unwrap().state = State::Done(Sys::ok(4096));
        assert_eq!(q.status(1, true), Sys::ok(4096));
        for key in 4..4 + MAX_REQUESTS as u64 - 1 {
            q.enqueue(key, cb, Kind::Read).unwrap();
        }
        assert_eq!(q.enqueue(12, cb, Kind::Read), Err(d::EAGAIN_));
        assert_eq!(q.take_next().unwrap().1.key, 3);
        assert_eq!(q.cancel(Some(12), 0), Some(CANCELED));
        assert!(q.take_next().is_none());
    }

    #[test]
    fn fig_cache_writes_suspends_and_reuses_the_same_request_for_a_read() {
        let page = Page::new();
        // SAFETY: static file name and valid options. We own the returned descriptor.
        let fd = unsafe { libc::memfd_create(c"fig-cache".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: memfd_create returned a fresh descriptor.
        let file = unsafe { OwnedFd::from_raw_fd(fd) };
        let data = page.put(256, &[0xdeadbeefbead1234, 0xf3e1]);
        let cb = page.put(0, &[file.as_raw_fd() as u64, 123, data, 16, 0, 0, 0, 0, 0, 0]);
        let list = page.put(128, &[0, cb]);
        let timeout = page.put(160, &[1, 0]);
        assert_eq!(call(B_aio_read, &[0]), Sys::fail(d::EFAULT_));
        assert_eq!(call(B_aio_suspend, &[list, 0, timeout]), Sys::fail(d::EINVAL_));
        let invalid_timeout = page.put(192, &[0, 1_000_000_000]);
        assert_eq!(call(B_aio_suspend, &[list, 2, invalid_timeout]), Sys::fail(d::EINVAL_));
        page.put(40, &[1]);
        assert_eq!(call(B_aio_read, &[cb]), Sys::fail(d::ENOTSUP_));
        page.put(40, &[0]);
        page.put(8, &[u64::MAX]);
        assert_eq!(call(B_aio_read, &[cb]), Sys::fail(d::EINVAL_));
        page.put(8, &[123]);
        assert_eq!(call(B_aio_write, &[cb]), Sys::ok(0));
        assert_eq!(call(B_aio_suspend, &[list, 2, timeout]), Sys::ok(0));
        assert_eq!(call(B_aio_write, &[cb]), Sys::fail(d::EAGAIN_));
        assert_eq!(call(B_aio_error, &[cb]), Sys::ok(0));
        assert_eq!(call(B_aio_return, &[cb]), Sys::ok(16));
        assert_eq!(call(B_aio_return, &[cb]), Sys::fail(d::EINVAL_));
        page.put(256, &[0, 0, 0x55]);
        assert_eq!(call(B_aio_read, &[cb]), Sys::ok(0));
        assert_eq!(call(B_aio_suspend_nocancel, &[list, 2, timeout]), Sys::ok(0));
        assert_eq!(call(B_aio_return, &[cb]), Sys::ok(16));
        // SAFETY: result was reaped, worker no longer references this aligned buffer.
        assert_eq!(unsafe { *(data as *const [u64; 3]) }, [0xdeadbeefbead1234, 0xf3e1, 0x55]);
        // SAFETY: fd remains owned by file for the whole test.
        assert_eq!(unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) }, 0);
        assert_eq!(call(B_aio_fsync, &[0x80, cb]), Sys::ok(0));
        assert_eq!(call(B_aio_suspend, &[list, 2, timeout]), Sys::ok(0));
        assert_eq!(call(B_aio_return, &[cb]), Sys::ok(0));
        page.put(8, &[139]);
        assert_eq!(call(B_aio_read, &[cb]), Sys::ok(0));
        assert_eq!(call(B_aio_suspend, &[list, 2, timeout]), Sys::ok(0));
        assert_eq!(call(B_aio_return, &[cb]), Sys::ok(0));
    }
}
