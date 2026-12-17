// SPDX-License-Identifier: GPL-3.0-or-later
//! Port of kernel/battery.cpp and kernel/battery.h from iDroid commit 2340844.

use core::ffi::c_void;
use core::mem::{size_of, MaybeUninit};
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::global::Global;
use crate::lock::{Hold, Lock};
use crate::{ipc, shm, signals};

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Report {
    pub percent: i32,
    pub status: i32,
    pub plugged: i32,
    pub present: i32,
    pub temperature: i32,
    pub voltage: i32,
    pub current: i32,
    pub charge: i32,
    pub cycles: i32,
}

const _: () = assert!(size_of::<Report>() == 36);
pub const kStatusCharging: i32 = 2;
pub const kStatusFull: i32 = 5;

#[repr(C)]
struct Shared {
    lock: shm::Lock,
    generation: AtomicU32,
    report: Report,
    full_charge: i64,
}

static SHARED: AtomicPtr<Shared> = AtomicPtr::new(ptr::null_mut());

const kOSNotificationMessageID: u32 = 53;
const kIOServiceMessageNotificationType: u32 = 160;
const kIOPMMessageBatteryStatusHasChanged: u32 = 0xe0024100;

// OSNotificationHeader64 followed by IOServiceInterestContent64.
#[repr(C, packed)]
struct InterestBody {
    content_size: u32,
    notification_type: u32,
    refs: [u64; 8],
    message: u32,
    argument: u64,
}

const _: () = assert!(size_of::<InterestBody>() == 84);

#[repr(C)]
struct Client {
    notifier: u64,
    generation: u32,
    refs: [u64; 8],
}

static CLIENTS_LOCK: Lock = Lock::new();
static CLIENTS: Global<Vec<Client>> = Global::new(Vec::new());
static WATCHING: Global<bool> = Global::new(false);

extern "C" fn watch_main(arg: *mut c_void) -> *mut c_void {
    let mut seen = arg as usize as u32;
    let shared = SHARED.load(Ordering::Acquire);
    // The arena survives this thread. CLIENTS is accessed under CLIENTS_LOCK.
    unsafe {
        let generation = &(*shared).generation;
        loop {
            shm::wait(generation, seen, -1, None);
            let _hold = Hold::new(&CLIENTS_LOCK);
            let now = generation.load(Ordering::Acquire);
            if now == seen {
                continue;
            }
            seen = now;
            (*CLIENTS.get()).retain_mut(|client| {
                if client.generation == now {
                    return true;
                }
                client.generation = now;
                let body = InterestBody {
                    content_size: (size_of::<u32>() + size_of::<u64>()) as u32,
                    notification_type: kIOServiceMessageNotificationType,
                    refs: client.refs,
                    message: kIOPMMessageBatteryStatusHasChanged,
                    argument: 0,
                };
                ipc::io_interest_notify(
                    client.notifier,
                    kOSNotificationMessageID,
                    ptr::from_ref(&body).cast(),
                    size_of::<InterestBody>() as u32,
                )
            });
        }
    }
}

pub fn init() {
    let shared = shm::alloc(size_of::<Shared>()).cast::<Shared>();
    // Called once before the first fork or report.
    unsafe {
        shared.write(Shared {
            lock: shm::Lock::new(),
            generation: AtomicU32::new(0),
            report: Report::default(),
            full_charge: 0,
        });
    }
    SHARED.store(shared, Ordering::Release);
}

pub fn wait_for_report() -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    let shared = SHARED.load(Ordering::Acquire);
    let generation = unsafe { &(*shared).generation };
    while generation.load(Ordering::Acquire) == 0 {
        let left = deadline.saturating_duration_since(Instant::now()).as_nanos() as i64;
        if left == 0 {
            return false;
        }
        shm::wait(generation, 0, left, None);
    }
    true
}

pub fn report(reading: &Report) {
    let shared = SHARED.load(Ordering::Acquire);
    let first;
    // The arena stores one reading for all processes. The shared lock protects its payload.
    unsafe {
        let generation = &(*shared).generation;
        {
            let _hold = shm::Hold::new(&(*shared).lock);
            first = generation.load(Ordering::Relaxed) == 0;
            (*shared).report = *reading;
            if reading.charge > 0 && reading.percent > 0 {
                (*shared).full_charge = i64::from(reading.charge) * 100 / i64::from(reading.percent);
            }
            generation.fetch_add(1, Ordering::Release);
        }
        shm::futex_wake_all(generation);
    }
    if first {
        let power = if reading.plugged != 0 { c"external power" } else { c"on battery" };
        logf!(
            "ikernel: battery: %d%%, %s, status %d, %d mV, %d mA, %d mAh, %d cycles",
            reading.percent,
            power.as_ptr(),
            reading.status,
            reading.voltage,
            reading.current,
            reading.charge,
            reading.cycles
        );
    }
}

pub fn current(out: &mut Report, full_charge: &mut i64) -> bool {
    let shared = SHARED.load(Ordering::Acquire);
    unsafe {
        let _hold = shm::Hold::new(&(*shared).lock);
        if (*shared).generation.load(Ordering::Relaxed) == 0 {
            return false;
        }
        *out = (*shared).report;
        *full_charge = (*shared).full_charge;
    }
    true
}

pub fn add_interest(port: u32, refs: &[u64; 8], service_node: u64) -> u64 {
    let _hold = Hold::new(&CLIENTS_LOCK);
    let shared = SHARED.load(Ordering::Acquire);
    let generation = unsafe { (*shared).generation.load(Ordering::Acquire) };
    let notifier = ipc::io_interest_create(port, service_node);
    if notifier == 0 {
        return 0;
    }
    // CLIENTS_LOCK keeps the watcher from inspecting CLIENTS before registration completes.
    if unsafe { !*WATCHING.get() } {
        let mut thread = MaybeUninit::uninit();
        let err = signals::create_host_thread(
            thread.as_mut_ptr(),
            ptr::null(),
            watch_main,
            generation as usize as *mut c_void,
        );
        if err != 0 {
            logf!("ikernel: no thread for the battery (errno %d)", err);
            ipc::io_interest_cancel(notifier);
            return 0;
        }
        unsafe {
            libc::pthread_detach(thread.assume_init());
            *WATCHING.get() = true;
        }
    }
    unsafe {
        (*CLIENTS.get()).push(Client { notifier, generation, refs: *refs });
    }
    notifier
}

pub fn before_fork() {
    CLIENTS_LOCK.lock();
}

pub fn after_fork(child: bool) {
    if child {
        // before_fork left the process-local lock held in both processes.
        unsafe {
            (*CLIENTS.get()).clear();
            *WATCHING.get() = false;
        }
    }
    CLIENTS_LOCK.unlock();
}
