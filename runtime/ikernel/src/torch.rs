// SPDX-License-Identifier: GPL-3.0-or-later
//! Port of kernel/torch.cpp and kernel/torch.h from iDroid commit 2340844.

use core::ffi::{c_int, c_void, CStr};
use core::mem::{size_of, MaybeUninit};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::alloc::{alloc, dealloc, Layout};

use libc::{
    c_short, pollfd, EAGAIN, EINTR, EWOULDBLOCK, O_RDONLY, O_RDWR, O_WRONLY, POLLERR, POLLHUP, POLLIN, POLLNVAL,
    POLLOUT,
};

use crate::global::Global;
use crate::lock::{Hold, Lock};
use crate::sys::{errno, set_errno};
use crate::{shm, signals};

pub const kDevice: &CStr = c"/dev/idroid-torch";
pub const kRequestMagic: u32 = 0x52544449; // IDTR
pub const kStatusMagic: u32 = 0x53544449; // IDTS
pub const kRequestOff: u32 = 0;
pub const kRequestOn: u32 = 1;
pub const kRequestRelease: u32 = 2; // host link only

pub const kFlagAvailable: u32 = 1 << 0;
pub const kFlagOn: u32 = 1 << 1;
pub const kFlagHasFlash: u32 = 1 << 2;
pub const kFlagKnown: u32 = 1 << 3;
pub const kFlagBridgeEnabled: u32 = 1 << 4;
pub const kFlagsMask: u32 = kFlagAvailable | kFlagOn | kFlagHasFlash | kFlagKnown | kFlagBridgeEnabled;
pub const kMaxStrengthBound: u32 = 1024;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct Request {
    pub magic: u32,
    pub on: u32,
    pub level: f32,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct Status {
    pub magic: u32,
    pub flags: u32,
    pub max_strength: u32,
    pub level: f32,
}

const _: () = assert!(size_of::<Request>() == 12);
const _: () = assert!(size_of::<Status>() == 16);
const INITIAL_STATUS: Status = Status { magic: kStatusMagic, flags: 0, max_strength: 0, level: 0.0 };

#[repr(C)]
struct Shared {
    lock: shm::Lock,
    status_generation: AtomicU32,
    cmd_generation: AtomicU32,
    status: Status,
    bridge_enabled: bool,
    next_controller_id: u64,
    owner_id: u64,
    owner_host_pid: i32,
    has_desired: bool,
    desired_op: u32,
    desired_level: f32,
}

static SHARED: AtomicPtr<Shared> = AtomicPtr::new(ptr::null_mut());

#[repr(C)]
struct Device {
    id: u64,
    sock: c_int,
    wake_fd: c_int,
    accmode: c_int,
    sent_gen: u32,
    status_pending: bool,
    guest_dev: libc::dev_t,
    guest_ino: libc::ino_t,
    has_guest_stat: bool,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct InheritedId {
    dev: libc::dev_t,
    ino: libc::ino_t,
}

static DEVS_LOCK: Lock = Lock::new();
static DEVS: Global<Vec<*mut Device>> = Global::new(Vec::new());
static INHERITED_WRITABLE: Global<Vec<InheritedId>> = Global::new(Vec::new());
static HAS_WRITABLE_DEV: AtomicBool = AtomicBool::new(false);
static HAS_INHERITED_WRITABLE: AtomicBool = AtomicBool::new(false);
static WATCHING: Global<bool> = Global::new(false);
static EXITING: Global<bool> = Global::new(false);

unsafe fn refresh_has_writable_dev_locked() {
    let has = (*DEVS.get()).iter().any(|&d| (*d).accmode != O_RDONLY && (*d).has_guest_stat);
    HAS_WRITABLE_DEV.store(has, Ordering::Release);
}

fn request_from(controller_id: u64, host_pid: i32, on: bool, level: f32) {
    let shared = SHARED.load(Ordering::Acquire);
    if shared.is_null() {
        return;
    }
    let clamped = if on && level.is_finite() { level.clamp(0.0, 1.0) } else { 0.0 };
    let want_on = on && clamped > 0.0;
    unsafe {
        let generation = &(*shared).cmd_generation;
        {
            let _hold = shm::Hold::new(&(*shared).lock);
            (*shared).has_desired = true;
            (*shared).desired_op = if want_on { kRequestOn } else { kRequestOff };
            (*shared).desired_level = if want_on { clamped } else { 0.0 };
            (*shared).owner_id = if want_on { controller_id } else { 0 };
            (*shared).owner_host_pid = if want_on { host_pid } else { 0 };
            generation.fetch_add(1, Ordering::Release);
        }
        shm::futex_wake_all(generation);
    }
}

fn release_owner(controller_id: u64) {
    let shared = SHARED.load(Ordering::Acquire);
    if shared.is_null() || controller_id == 0 {
        return;
    }
    unsafe {
        let generation = &(*shared).cmd_generation;
        {
            let _hold = shm::Hold::new(&(*shared).lock);
            if (*shared).desired_op != kRequestOn || (*shared).owner_id != controller_id {
                return;
            }
            (*shared).has_desired = true;
            (*shared).desired_op = kRequestRelease;
            (*shared).desired_level = 0.0;
            (*shared).owner_id = 0;
            (*shared).owner_host_pid = 0;
            generation.fetch_add(1, Ordering::Release);
        }
        shm::futex_wake_all(generation);
    }
}

extern "C" fn status_watch_main(arg: *mut c_void) -> *mut c_void {
    let mut seen = arg as usize as u32;
    let shared = SHARED.load(Ordering::Acquire);
    unsafe {
        let generation = &(*shared).status_generation;
        loop {
            shm::wait(generation, seen, -1, None);
            let _hold = Hold::new(&DEVS_LOCK);
            let now = generation.load(Ordering::Acquire);
            if now == seen {
                continue;
            }
            seen = now;
            let one = 1u64;
            for &device in &*DEVS.get() {
                if (*device).wake_fd >= 0 {
                    libc::write((*device).wake_fd, ptr::from_ref(&one).cast(), size_of::<u64>());
                }
            }
        }
    }
}

fn write_status(sock: c_int, accmode: c_int, status: &Status) -> isize {
    let bytes = ptr::from_ref(status).cast();
    unsafe {
        if accmode == O_RDWR {
            libc::send(sock, bytes, size_of::<Status>(), libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
        } else {
            libc::write(sock, bytes, size_of::<Status>())
        }
    }
}

// The worker alone writes sent_gen and status_pending. Other threads read only device metadata.
unsafe fn send_status_if_newer(device: *mut Device) -> bool {
    let mut generation = 0;
    let status = current_status(Some(&mut generation));
    if generation == (*device).sent_gen {
        (*device).status_pending = false;
        return true;
    }
    let written = write_status((*device).sock, (*device).accmode, &status);
    if written < 0 {
        let err = errno();
        if err == EAGAIN || err == EWOULDBLOCK || err == EINTR {
            (*device).status_pending = true;
            return true;
        }
    }
    if written != size_of::<Status>() as isize {
        return false;
    }
    (*device).sent_gen = generation;
    (*device).status_pending = false;
    true
}

fn accept_request(id: u64, request: &Request) -> bool {
    if !valid_request(request) {
        logf!("ikernel: torch: invalid request");
        return false;
    }
    let _hold = Hold::new(&DEVS_LOCK);
    if unsafe { *EXITING.get() } {
        return false;
    }
    let on = request.on == kRequestOn;
    request_from(id, unsafe { libc::getpid() }, on && request.level > 0.0, if on { request.level } else { 0.0 });
    true
}

fn drain_requests(sock: c_int, id: u64) -> bool {
    let mut pending: Option<Request> = None;
    let keep_open = loop {
        let mut buf = [0u8; 64];
        let read = unsafe { libc::read(sock, buf.as_mut_ptr().cast(), buf.len()) };
        if read == 0 {
            break false;
        }
        if read < 0 {
            let err = errno();
            if err == EINTR {
                continue;
            }
            break err == EAGAIN || err == EWOULDBLOCK;
        }
        if read != size_of::<Request>() as isize {
            logf!("ikernel: torch: unexpected request size %zd", read);
            break false;
        }
        let request = unsafe { buf.as_ptr().cast::<Request>().read_unaligned() };
        if !valid_request(&request) {
            logf!("ikernel: torch: invalid request");
            break false;
        }
        pending = Some(request);
    };
    if let Some(request) = pending {
        if !accept_request(id, &request) {
            return false;
        }
    }
    keep_open
}

const CONTROL_SIZE: usize = unsafe { libc::CMSG_SPACE(size_of::<libc::ucred>() as _) } as usize;

#[repr(C)]
union CredentialsControl {
    header: libc::cmsghdr,
    bytes: [u8; CONTROL_SIZE],
}

fn recv_request(sock: c_int, id: u64) -> bool {
    let self_pid = unsafe { libc::getpid() };
    let mut pending: Option<Request> = None;
    let keep_open = loop {
        let mut buf = [0u8; 64];
        let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
        let mut control = CredentialsControl { bytes: [0; CONTROL_SIZE] };
        let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ptr::from_mut(&mut control).cast();
        msg.msg_controllen = CONTROL_SIZE as _;
        let read = unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_DONTWAIT) };
        if read == 0 {
            break false;
        }
        if read < 0 {
            let err = errno();
            if err == EINTR {
                continue;
            }
            break err == EAGAIN || err == EWOULDBLOCK;
        }

        let mut cred = None;
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(&msg);
            while !header.is_null() {
                if (*header).cmsg_level == libc::SOL_SOCKET
                    && (*header).cmsg_type == libc::SCM_CREDENTIALS
                    && (*header).cmsg_len >= libc::CMSG_LEN(size_of::<libc::ucred>() as _) as _
                {
                    cred = Some(libc::CMSG_DATA(header).cast::<libc::ucred>().read_unaligned());
                    break;
                }
                header = libc::CMSG_NXTHDR(&msg, header);
            }
        }
        let pid = cred.map_or(-1, |cred| cred.pid);
        if pid != self_pid {
            logf!("ikernel: torch: rejecting inherited write from pid %d (owner %d)", pid, self_pid);
            continue;
        }
        if read != size_of::<Request>() as isize {
            logf!("ikernel: torch: unexpected request size %zd", read);
            break false;
        }
        let request = unsafe { buf.as_ptr().cast::<Request>().read_unaligned() };
        if !valid_request(&request) {
            logf!("ikernel: torch: invalid request");
            break false;
        }
        pending = Some(request);
    };
    if let Some(request) = pending {
        if !accept_request(id, &request) {
            return false;
        }
    }
    keep_open
}

unsafe fn run_device(device: *mut Device) {
    let mode = (*device).accmode;
    let sock = (*device).sock;
    let id = (*device).id;
    if mode == O_WRONLY {
        loop {
            let mut fd = pollfd { fd: sock, events: POLLIN, revents: 0 };
            if libc::poll(&mut fd, 1, -1) < 0 {
                if errno() == EINTR {
                    continue;
                }
                break;
            }
            if fd.revents & (POLLIN | POLLHUP | POLLERR) != 0 && !drain_requests(sock, id) {
                break;
            }
        }
        return;
    }

    if !send_status_if_newer(device) {
        return;
    }
    let wake_fd = (*device).wake_fd;
    loop {
        let mut events: c_short = if (*device).status_pending { POLLOUT } else { 0 };
        if mode == O_RDWR {
            events |= POLLIN;
        }
        let mut fds = [pollfd { fd: sock, events, revents: 0 }, pollfd { fd: wake_fd, events: POLLIN, revents: 0 }];
        if libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) < 0 {
            if errno() == EINTR {
                continue;
            }
            break;
        }
        let revents = fds[0].revents;
        if mode == O_RDONLY && revents & (POLLERR | POLLHUP | POLLNVAL) != 0 {
            break;
        }
        if fds[1].revents & POLLIN != 0 {
            let mut value = 0u64;
            while libc::read(wake_fd, ptr::from_mut(&mut value).cast(), size_of::<u64>()) > 0 {}
            if !send_status_if_newer(device) {
                break;
            }
        }
        if (*device).status_pending && revents & POLLOUT != 0 && !send_status_if_newer(device) {
            break;
        }
        if mode == O_RDWR && revents & (POLLIN | POLLHUP | POLLERR) != 0 && !recv_request(sock, id) {
            break;
        }
    }
}

extern "C" fn device_main(arg: *mut c_void) -> *mut c_void {
    let device = arg.cast::<Device>();
    unsafe {
        // A closed read-only pipe must return EPIPE without terminating the process.
        let mut mask = MaybeUninit::uninit();
        libc::sigemptyset(mask.as_mut_ptr());
        libc::sigaddset(mask.as_mut_ptr(), libc::SIGPIPE);
        libc::pthread_sigmask(libc::SIG_BLOCK, mask.as_ptr(), ptr::null_mut());
        run_device(device);
        release_owner((*device).id);
        {
            let _hold = Hold::new(&DEVS_LOCK);
            (*DEVS.get()).retain(|&d| d != device);
            refresh_has_writable_dev_locked();
            close_device_fds((*device).sock, (*device).wake_fd);
        }
        dealloc(device.cast(), Layout::new::<Device>());
    }
    ptr::null_mut()
}

pub fn init() {
    let shared = shm::alloc(size_of::<Shared>()).cast::<Shared>();
    // The arena is populated once before the first fork.
    unsafe {
        shared.write(Shared {
            lock: shm::Lock::new(),
            status_generation: AtomicU32::new(0),
            cmd_generation: AtomicU32::new(0),
            status: INITIAL_STATUS,
            bridge_enabled: false,
            next_controller_id: 1,
            owner_id: 0,
            owner_host_pid: 0,
            has_desired: false,
            desired_op: kRequestOff,
            desired_level: 0.0,
        });
    }
    SHARED.store(shared, Ordering::Release);
}

pub fn valid_status(s: &Status) -> bool {
    let level = s.level;
    if s.magic != kStatusMagic || s.flags & !kFlagsMask != 0 || s.max_strength > kMaxStrengthBound {
        return false;
    }
    if !(0.0..=1.0).contains(&level) {
        return false;
    }
    if s.flags & kFlagHasFlash == 0
        && (s.flags & (kFlagAvailable | kFlagOn) != 0 || s.max_strength != 0 || level != 0.0)
    {
        return false;
    }
    s.flags & kFlagOn != 0 || level == 0.0
}

pub fn valid_request(r: &Request) -> bool {
    let level = r.level;
    r.magic == kRequestMagic && (r.on == kRequestOff || r.on == kRequestOn) && (0.0..=1.0).contains(&level)
}

pub fn set_bridge_enabled() {
    let shared = SHARED.load(Ordering::Acquire);
    if shared.is_null() {
        return;
    }
    unsafe {
        let generation = &(*shared).status_generation;
        {
            let _hold = shm::Hold::new(&(*shared).lock);
            (*shared).bridge_enabled = true;
            (*shared).status.flags |= kFlagBridgeEnabled;
            generation.fetch_add(1, Ordering::Release);
        }
        shm::futex_wake_all(generation);
    }
}

fn status_eq(a: Status, b: Status) -> bool {
    let (a_magic, a_flags, a_max, a_level) = (a.magic, a.flags, a.max_strength, a.level);
    let (b_magic, b_flags, b_max, b_level) = (b.magic, b.flags, b.max_strength, b.level);
    a_magic == b_magic && a_flags == b_flags && a_max == b_max && a_level.to_bits() == b_level.to_bits()
}

pub fn report_status(s: &Status) {
    let shared = SHARED.load(Ordering::Acquire);
    if shared.is_null() || !valid_status(s) {
        return;
    }
    let mut normalized = *s;
    normalized.flags = (normalized.flags & !kFlagBridgeEnabled) | kFlagKnown;
    let first;
    let mut changed = false;
    unsafe {
        let generation = &(*shared).status_generation;
        {
            let _hold = shm::Hold::new(&(*shared).lock);
            if (*shared).bridge_enabled {
                normalized.flags |= kFlagBridgeEnabled;
            }
            let prev = (*shared).status;
            first = prev.flags & kFlagKnown == 0;
            if first || !status_eq(prev, normalized) {
                (*shared).status = normalized;
                generation.fetch_add(1, Ordering::Release);
                changed = true;
            }
        }
        if changed {
            shm::futex_wake_all(generation);
        }
    }
    if first {
        let flash = if normalized.flags & kFlagHasFlash != 0 { c"flash present" } else { c"no flash" };
        logf!(
            "ikernel: torch: %s, available=%u, on=%u, max_strength=%u",
            flash.as_ptr(),
            u32::from(normalized.flags & kFlagAvailable != 0),
            u32::from(normalized.flags & kFlagOn != 0),
            normalized.max_strength
        );
    }
}

pub fn report_disconnect() {
    let shared = SHARED.load(Ordering::Acquire);
    if shared.is_null() {
        return;
    }
    unsafe {
        let generation = &(*shared).status_generation;
        {
            let _hold = shm::Hold::new(&(*shared).lock);
            (*shared).status.flags &= !(kFlagAvailable | kFlagOn);
            (*shared).status.level = 0.0;
            generation.fetch_add(1, Ordering::Release);
        }
        shm::futex_wake_all(generation);
    }
}

pub fn current_status(generation: Option<&mut u32>) -> Status {
    let shared = SHARED.load(Ordering::Acquire);
    if shared.is_null() {
        if let Some(generation) = generation {
            *generation = 0;
        }
        return INITIAL_STATUS;
    }
    unsafe {
        let _hold = shm::Hold::new(&(*shared).lock);
        if let Some(generation) = generation {
            *generation = (*shared).status_generation.load(Ordering::Acquire);
        }
        (*shared).status
    }
}

pub fn request(on: bool, level: f32) {
    request_from(0, 0, on, level);
}

pub fn on_process_exit() {
    let _hold = Hold::new(&DEVS_LOCK);
    unsafe {
        *EXITING.get() = true;
        release_process(libc::getpid());
    }
}

pub fn release_process(host_pid: i32) {
    let shared = SHARED.load(Ordering::Acquire);
    if shared.is_null() || host_pid <= 0 {
        return;
    }
    unsafe {
        let generation = &(*shared).cmd_generation;
        {
            let _hold = shm::Hold::new(&(*shared).lock);
            if (*shared).desired_op != kRequestOn || (*shared).owner_host_pid != host_pid {
                return;
            }
            (*shared).has_desired = true;
            (*shared).desired_op = kRequestRelease;
            (*shared).desired_level = 0.0;
            (*shared).owner_id = 0;
            (*shared).owner_host_pid = 0;
            generation.fetch_add(1, Ordering::Release);
        }
        shm::futex_wake_all(generation);
    }
}

pub fn desired(
    op: Option<&mut u32>,
    level: Option<&mut f32>,
    generation: Option<&mut u32>,
    owner_pid: Option<&mut i32>,
) -> bool {
    let shared = SHARED.load(Ordering::Acquire);
    let (has_desired, gen, request_op, request_level, pid) = if shared.is_null() {
        (false, 0, kRequestOff, 0.0, 0)
    } else {
        unsafe {
            let _hold = shm::Hold::new(&(*shared).lock);
            let gen = (*shared).cmd_generation.load(Ordering::Acquire);
            if (*shared).has_desired {
                (true, gen, (*shared).desired_op, (*shared).desired_level, (*shared).owner_host_pid)
            } else {
                (false, gen, kRequestOff, 0.0, 0)
            }
        }
    };
    if let Some(op) = op {
        *op = request_op;
    }
    if let Some(level) = level {
        *level = request_level;
    }
    if let Some(generation) = generation {
        *generation = gen;
    }
    if let Some(owner_pid) = owner_pid {
        *owner_pid = pid;
    }
    has_desired
}

pub fn cmd_generation() -> *const AtomicU32 {
    let shared = SHARED.load(Ordering::Acquire);
    if shared.is_null() {
        ptr::null()
    } else {
        unsafe { ptr::addr_of!((*shared).cmd_generation) }
    }
}

pub fn wake_cmd_watchers() {
    let generation = cmd_generation();
    if let Some(generation) = unsafe { generation.as_ref() } {
        generation.fetch_add(1, Ordering::Release);
        shm::futex_wake_all(generation);
    }
}

fn start_detached(main: extern "C" fn(*mut c_void) -> *mut c_void, arg: *mut c_void) -> c_int {
    unsafe {
        let mut attr = MaybeUninit::uninit();
        let err = libc::pthread_attr_init(attr.as_mut_ptr());
        if err != 0 {
            return err;
        }
        let err = libc::pthread_attr_setdetachstate(attr.as_mut_ptr(), libc::PTHREAD_CREATE_DETACHED);
        let result = if err == 0 {
            let mut thread = MaybeUninit::uninit();
            signals::create_host_thread(thread.as_mut_ptr(), attr.as_ptr(), main, arg)
        } else {
            err
        };
        libc::pthread_attr_destroy(attr.as_mut_ptr());
        result
    }
}

unsafe fn close_device_fds(sock: c_int, wake: c_int) {
    libc::close(sock);
    if wake >= 0 {
        libc::close(wake);
    }
}

fn open_device_failed(worker: c_int, guest: c_int, wake: c_int, err: c_int) -> c_int {
    unsafe {
        if wake >= 0 {
            libc::close(wake);
        }
        libc::close(worker);
        libc::close(guest);
    }
    set_errno(err);
    -1
}

pub fn open_device(accmode: c_int, cloexec: bool, nonblock: bool) -> c_int {
    let shared = SHARED.load(Ordering::Acquire);
    if shared.is_null() {
        set_errno(libc::ENXIO);
        return -1;
    }
    if !matches!(accmode, O_RDONLY | O_WRONLY | O_RDWR) {
        set_errno(libc::EINVAL);
        return -1;
    }

    // Hold the fork lock from descriptor creation through registration or rollback.
    let _hold = Hold::new(&DEVS_LOCK);
    unsafe {
        if *EXITING.get() {
            set_errno(libc::ENXIO);
            return -1;
        }
        let mut pair = [0; 2];
        let (worker, guest) = if accmode == O_RDWR {
            if libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) != 0 {
                return -1;
            }
            let one: c_int = 1;
            if libc::setsockopt(
                pair[0],
                libc::SOL_SOCKET,
                libc::SO_PASSCRED,
                ptr::from_ref(&one).cast(),
                size_of::<c_int>() as _,
            ) != 0
            {
                return open_device_failed(pair[0], pair[1], -1, errno());
            }
            (pair[0], pair[1])
        } else {
            // Packet-mode pipes preserve record framing on one-way opens.
            if libc::pipe2(pair.as_mut_ptr(), libc::O_CLOEXEC | libc::O_DIRECT) != 0 {
                return -1;
            }
            if accmode == O_RDONLY {
                (pair[1], pair[0])
            } else {
                (pair[0], pair[1])
            }
        };
        libc::fcntl(worker, libc::F_SETFL, libc::fcntl(worker, libc::F_GETFL) | libc::O_NONBLOCK);
        if nonblock {
            libc::fcntl(guest, libc::F_SETFL, libc::fcntl(guest, libc::F_GETFL) | libc::O_NONBLOCK);
        }
        if !cloexec {
            libc::fcntl(guest, libc::F_SETFD, 0);
        }

        let stat = descriptor_id(guest);
        if let Some(stat) = stat {
            let inherited = &mut *INHERITED_WRITABLE.get();
            if !inherited.is_empty() {
                inherited.retain(|&item| item != stat);
                if inherited.is_empty() {
                    HAS_INHERITED_WRITABLE.store(false, Ordering::Release);
                }
            }
        }

        let mut wake = -1;
        let mut initial_gen = 0;
        if accmode != O_WRONLY {
            wake = libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK);
            if wake < 0 {
                return open_device_failed(worker, guest, wake, errno());
            }
            // Deliver status before returning so an immediate nonblocking read succeeds.
            let initial = current_status(Some(&mut initial_gen));
            if write_status(worker, accmode, &initial) != size_of::<Status>() as isize {
                return open_device_failed(worker, guest, wake, errno());
            }
        }
        let id = {
            let _hold = shm::Hold::new(&(*shared).lock);
            let id = (*shared).next_controller_id;
            (*shared).next_controller_id = id.wrapping_add(1);
            id
        };
        let device = alloc(Layout::new::<Device>()).cast::<Device>();
        if device.is_null() {
            return open_device_failed(worker, guest, wake, libc::ENOMEM);
        }
        device.write(Device {
            id,
            sock: worker,
            wake_fd: wake,
            accmode,
            sent_gen: initial_gen,
            status_pending: false,
            guest_dev: stat.map_or(0, |st| st.dev),
            guest_ino: stat.map_or(0, |st| st.ino),
            has_guest_stat: stat.is_some(),
        });
        let mut err = 0;
        if accmode != O_WRONLY && !*WATCHING.get() {
            err = start_detached(status_watch_main, initial_gen as usize as *mut c_void);
            if err == 0 {
                *WATCHING.get() = true;
            }
        }
        if err == 0 {
            (*DEVS.get()).push(device);
            err = start_detached(device_main, device.cast());
            if err != 0 {
                (*DEVS.get()).pop();
            } else {
                refresh_has_writable_dev_locked();
            }
        }
        if err != 0 {
            dealloc(device.cast(), Layout::new::<Device>());
            return open_device_failed(worker, guest, wake, err);
        }
        guest
    }
}

fn descriptor_id(fd: c_int) -> Option<InheritedId> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    unsafe {
        if libc::fstat(fd, st.as_mut_ptr()) != 0 {
            return None;
        }
        let st = st.assume_init();
        Some(InheritedId { dev: st.st_dev, ino: st.st_ino })
    }
}

pub fn is_inherited_writable(fd: c_int) -> bool {
    if fd < 0 || !HAS_INHERITED_WRITABLE.load(Ordering::Acquire) {
        return false;
    }
    let Some(id) = descriptor_id(fd) else {
        return false;
    };
    let _hold = Hold::new(&DEVS_LOCK);
    unsafe { (*INHERITED_WRITABLE.get()).contains(&id) }
}

pub fn is_writable_fd(fd: c_int) -> bool {
    if fd < 0 || (!HAS_WRITABLE_DEV.load(Ordering::Acquire) && !HAS_INHERITED_WRITABLE.load(Ordering::Acquire)) {
        return false;
    }
    let Some(id) = descriptor_id(fd) else {
        return false;
    };
    let _hold = Hold::new(&DEVS_LOCK);
    unsafe {
        (*DEVS.get()).iter().any(|&d| {
            (*d).accmode != O_RDONLY && (*d).has_guest_stat && (*d).guest_dev == id.dev && (*d).guest_ino == id.ino
        }) || (*INHERITED_WRITABLE.get()).contains(&id)
    }
}

pub fn before_fork() {
    DEVS_LOCK.lock();
}

pub fn after_fork(child: bool) {
    if child {
        // The child inherits the held lock and descriptors, but has no worker threads.
        unsafe {
            let inherited = &mut *INHERITED_WRITABLE.get();
            for device in (*DEVS.get()).drain(..) {
                if matches!((*device).accmode, O_RDWR | O_WRONLY) && (*device).has_guest_stat {
                    let id = InheritedId { dev: (*device).guest_dev, ino: (*device).guest_ino };
                    if !inherited.contains(&id) {
                        inherited.push(id);
                    }
                }
                close_device_fds((*device).sock, (*device).wake_fd);
                dealloc(device.cast(), Layout::new::<Device>());
            }
            HAS_WRITABLE_DEV.store(false, Ordering::Release);
            if !inherited.is_empty() {
                HAS_INHERITED_WRITABLE.store(true, Ordering::Release);
            }
            *WATCHING.get() = false;
            *EXITING.get() = false;
        }
    }
    DEVS_LOCK.unlock();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_test_torch() {
        shm::init();
        init();
        let _hold = Hold::new(&DEVS_LOCK);
        unsafe { *EXITING.get() = false };
    }

    #[test]
    fn report_status_deduplicates_identical_updates_after_known() {
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        init_test_torch();

        let st = Status {
            magic: kStatusMagic,
            flags: kFlagKnown | kFlagHasFlash | kFlagAvailable | kFlagOn,
            max_strength: 500,
            level: 0.75,
        };
        report_status(&st);
        let mut g1 = 0u32;
        let _ = current_status(Some(&mut g1));
        assert_eq!(g1, 1);

        // Identical status must not bump status_generation or wake watchers redundantly.
        report_status(&st);
        let mut g2 = 0u32;
        let _ = current_status(Some(&mut g2));
        assert_eq!(g2, 1);

        // A real level change bumps generation cleanly.
        let st2 = Status { level: 0.50, ..st };
        report_status(&st2);
        let mut g3 = 0u32;
        let cur = current_status(Some(&mut g3));
        assert_eq!(g3, 2);
        let cur_level = cur.level;
        assert!((cur_level - 0.50).abs() < 1e-6);
    }

    #[test]
    fn recv_request_coalesces_burst_and_applies_off_before_eof() {
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        init_test_torch();

        let mut pair = [0 as c_int; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) },
            0
        );
        let one: c_int = 1;
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    pair[0],
                    libc::SOL_SOCKET,
                    libc::SO_PASSCRED,
                    ptr::from_ref(&one).cast(),
                    size_of::<c_int>() as _,
                )
            },
            0
        );

        let send_req = |fd: c_int, on: u32, level: f32| {
            let req = Request { magic: kRequestMagic, on, level };
            assert_eq!(
                unsafe { libc::send(fd, ptr::from_ref(&req).cast(), size_of::<Request>(), 0) },
                size_of::<Request>() as isize
            );
        };

        // Queue three rapid requests and verify a single coalesced generation bump for the final value.
        send_req(pair[1], kRequestOn, 0.25);
        send_req(pair[1], kRequestOn, 0.50);
        send_req(pair[1], kRequestOn, 0.90);
        assert!(recv_request(pair[0], 7));

        let (mut op, mut level, mut gen) = (0u32, 0.0f32, 0u32);
        assert!(desired(Some(&mut op), Some(&mut level), Some(&mut gen), None));
        assert_eq!(op, kRequestOn);
        assert!((level - 0.90).abs() < 1e-6);
        assert_eq!(gen, 1);

        // Send OFF followed immediately by close(fd) (as provider.m does): OFF must be applied before EOF.
        send_req(pair[1], kRequestOff, 0.0);
        unsafe { libc::close(pair[1]) };
        assert!(!recv_request(pair[0], 7));
        assert!(desired(Some(&mut op), Some(&mut level), Some(&mut gen), None));
        assert_eq!(op, kRequestOff);
        assert_eq!(level, 0.0);
        assert_eq!(gen, 2);

        unsafe { libc::close(pair[0]) };
    }

    #[test]
    fn drain_requests_coalesces_pipe_burst_and_preserves_off_before_eof() {
        let _guard = shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        init_test_torch();

        let mut pair = [0 as c_int; 2];
        assert_eq!(unsafe { libc::pipe2(pair.as_mut_ptr(), libc::O_CLOEXEC | libc::O_DIRECT | libc::O_NONBLOCK) }, 0);
        let write_req = |fd: c_int, on: u32, level: f32| {
            let req = Request { magic: kRequestMagic, on, level };
            assert_eq!(
                unsafe { libc::write(fd, ptr::from_ref(&req).cast(), size_of::<Request>()) },
                size_of::<Request>() as isize
            );
        };

        write_req(pair[1], kRequestOn, 0.30);
        write_req(pair[1], kRequestOn, 0.70);
        assert!(drain_requests(pair[0], 9));
        let (mut op, mut level, mut gen) = (0u32, 0.0f32, 0u32);
        assert!(desired(Some(&mut op), Some(&mut level), Some(&mut gen), None));
        assert_eq!(op, kRequestOn);
        assert!((level - 0.70).abs() < 1e-6);
        assert_eq!(gen, 1);

        write_req(pair[1], kRequestOff, 0.0);
        unsafe { libc::close(pair[1]) };
        assert!(!drain_requests(pair[0], 9));
        assert!(desired(Some(&mut op), Some(&mut level), Some(&mut gen), None));
        assert_eq!(op, kRequestOff);
        assert_eq!(gen, 2);

        unsafe { libc::close(pair[0]) };
    }
}
