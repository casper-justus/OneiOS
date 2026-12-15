// SPDX-License-Identifier: GPL-3.0-or-later
//! Port of kernel/commpage.cpp and kernel/commpage.h from iDroid commit 2340844.

use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicU64, Ordering};
use std::ffi::{CStr, CString};
use std::io::Read;
use std::sync::OnceLock;

use crate::{sys::*, vm};

// mach_timebase_info: ticks * numer / denom = nanoseconds.
pub const kTimebaseNumer: u64 = 125;
pub const kTimebaseDenom: u64 = 3;
pub const kFrequency: u64 = 24_000_000;

unsafe fn put<T: Copy>(page: *mut u8, off: usize, value: T) {
    // SAFETY: the caller supplies a mapped writable field of size T.
    unsafe { page.add(off).cast::<T>().write_unaligned(value) };
}

#[cfg(target_arch = "aarch64")]
fn cntfrq() -> u64 {
    let frequency: u64;
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nomem, nostack)) };
    frequency
}

#[cfg(target_arch = "aarch64")]
fn cntvct() -> u64 {
    let counter: u64;
    unsafe { core::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) counter, options(nomem, nostack)) };
    counter
}

// Allow the crate's Linux host tests to build without the ARM counter registers.
#[cfg(not(target_arch = "aarch64"))]
fn cntfrq() -> u64 {
    1_000_000_000
}

#[cfg(not(target_arch = "aarch64"))]
fn cntvct() -> u64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * cntfrq() + now.tv_nsec as u64
}

static HOST_FREQUENCY: AtomicU64 = AtomicU64::new(0);
static BOOT_COUNTER: AtomicU64 = AtomicU64::new(0);

extern "C" fn init_counters() {
    HOST_FREQUENCY.store(cntfrq(), Ordering::Relaxed);
    BOOT_COUNTER.store(cntvct(), Ordering::Relaxed);
}

// Match the C++ static initialization before main.
#[used]
#[link_section = ".init_array"]
static INIT_COUNTERS: extern "C" fn() = init_counters;

/// Host HWCAPs to Darwin cpu_capabilities64.
fn capabilities(ncpu: c_int) -> u64 {
    let hw = unsafe { libc::getauxval(libc::AT_HWCAP) } as u64;
    let hw2 = unsafe { libc::getauxval(libc::AT_HWCAP2) } as u64;
    let mut caps = 0x100 /* AdvSIMD */ | 0x400 /* Vfp */ | 0x1000 /* Event */ | 0x2000 /* FMA */ |
        0x20 /* Cache64 */ | 0x80 /* FastThreadLocalStorage */ | 0x800 /* UCNormalMemory */;
    caps |= ((ncpu & 0xFF) as u64) << 16;
    if ncpu == 1 {
        caps |= 0x8000;
    }
    for (host_bit, guest_bit) in [
        (HWCAP_FPHP, 0x8),
        (HWCAP_ASIMDHP, 0x200),
        (HWCAP_ASIMDFHM, 0x4000),
        (HWCAP_AES, 0x01000000),
        (HWCAP_ATOMICS, 0x02000000),
        (HWCAP_CRC32, 0x04000000),
        (HWCAP_SHA512, 0x80000000),
        (HWCAP_SHA3, 0x100000000),
        (HWCAP_FCMA, 0x200000000),
        (HWCAP_FLAGM, 0x10000000000),
        (HWCAP_ASIMDDP, 0x40000000000),
        (HWCAP_ASIMDRDM, 0x80000000000),
        (HWCAP_SB, 0x200000000000),
        (HWCAP_LRCPC, 0x1000000000000),
        (HWCAP_ILRCPC, 0x2000000000000),
        (HWCAP_JSCVT, 0x4000000000000),
        (HWCAP_PACA, 0x8000000000000),
        (HWCAP_DCPOP, 0x10000000000000),
        (HWCAP_USCAT, 0x40000000000000),
        (HWCAP_DIT, 0x200000000000000),
    ] {
        if hw & host_bit != 0 {
            caps |= guest_bit;
        }
    }
    for (host_bit, guest_bit) in
        [(HWCAP2_FLAGM2, 0x20000000000), (HWCAP2_FRINT, 0x400000000000), (HWCAP2_DCPODP, 0x20000000000000)]
    {
        if hw2 & host_bit != 0 {
            caps |= guest_bit;
        }
    }
    caps
}

/// Keep the guest's 24 MHz clock contract at the counter boundary. In
/// particular the audio and haptics libraries keep their original constants.
pub fn absolute_time() -> u64 {
    let host_frequency = HOST_FREQUENCY.load(Ordering::Relaxed);
    let elapsed = cntvct().wrapping_sub(BOOT_COUNTER.load(Ordering::Relaxed));
    guest_ticks(elapsed, host_frequency)
}

fn guest_ticks(elapsed: u64, host_frequency: u64) -> u64 {
    // Reduce common counter ratios before multiplying. Keep the fractional
    // ticks and the same modulo-2^64 result even after a counter wrap.
    match host_frequency {
        kFrequency => return elapsed,
        19_200_000 => return elapsed.wrapping_add(elapsed >> 2),
        38_400_000 => return (elapsed >> 3) * 5 + (((elapsed & 7) * 5) >> 3),
        _ => {}
    }
    (elapsed / host_frequency)
        .wrapping_mul(kFrequency)
        .wrapping_add((elapsed % host_frequency).wrapping_mul(kFrequency) / host_frequency)
}

/// The fractional part fits in 32 bits after conversion, even for a distant deadline.
/// Read clocks round down. A relative wait must not expire before the last tick.
pub fn tick_time(ticks: u64, round_up: bool) -> libc::timespec {
    let numerator = (ticks % kFrequency) * kTimebaseNumer;
    let nanos = if round_up { numerator.div_ceil(kTimebaseDenom) } else { numerator / kTimebaseDenom };
    libc::timespec { tv_sec: (ticks / kFrequency) as _, tv_nsec: nanos as _ }
}

pub fn calendar_time() -> Option<libc::timespec> {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: now is a writable timespec. CLOCK_REALTIME includes host wall-clock corrections.
    (unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut now) } == 0).then_some(now)
}

/// Bound the wall sample by two reads of the same counter used by mach_absolute_time.
fn bracket() -> Option<(libc::timespec, u64, u64)> {
    let start = absolute_time();
    let wall = calendar_time()?;
    let span = absolute_time().checked_sub(start)?;
    Some((wall, start + span / 2, span))
}

pub fn wall_sample() -> Option<(libc::timespec, u64)> {
    bracket().map(|(wall, ticks, _)| (wall, ticks))
}

struct BootSession {
    wall_us: u64,
    uuid: CString,
}

static SESSION: OnceLock<BootSession> = OnceLock::new();

fn new_session() -> Option<BootSession> {
    let mut id = [0u8; 16];
    std::fs::File::open("/dev/urandom").ok()?.read_exact(&mut id).ok()?;
    id[6] = (id[6] & 0x0f) | 0x40;
    id[8] = (id[8] & 0x3f) | 0x80;
    let uuid = u128::from_be_bytes(id);
    let uuid = CString::new(format!(
        "{:08X}-{:04X}-{:04X}-{:04X}-{:012X}",
        uuid >> 96,
        (uuid >> 80) as u16,
        (uuid >> 64) as u16,
        (uuid >> 48) as u16,
        uuid & 0xffff_ffff_ffff
    ))
    .ok()?;
    // Pick the tightest correlation once, before the first fork. A slow startup
    // or a preemption in one sample must not shift every process's boot epoch.
    let (wall, ticks, _) = (0..3).filter_map(|_| bracket()).min_by_key(|sample| sample.2)?;
    let elapsed = tick_time(ticks, false);
    let ns = (i128::from(wall.tv_sec) - i128::from(elapsed.tv_sec)) * 1_000_000_000 + i128::from(wall.tv_nsec)
        - i128::from(elapsed.tv_nsec);
    Some(BootSession { wall_us: u64::try_from(ns.div_euclid(1_000)).ok()?, uuid })
}

fn session() -> &'static BootSession {
    SESSION.get_or_init(|| new_session().unwrap_or_else(|| fatal!("cannot initialize boot session clock")))
}

pub fn init_session() {
    let _ = session();
}

pub fn boot_wall_us() -> u64 {
    session().wall_us
}

pub fn boot_session_uuid() -> &'static CStr {
    &session().uuid
}

/// Maps and fills both commpages. Call after vm::reserve_all().
pub fn install() {
    for addr in [vm::kCommpage, vm::kCommpageRo] {
        // SAFETY: vm::reserve_all reserves both commpage addresses.
        let page = unsafe {
            libc::mmap(
                addr as *mut c_void,
                vm::kPage as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if page == libc::MAP_FAILED {
            fatal!("commpage map failed");
        }
        vm::mark(addr, vm::kPage, true);
    }
    let rw = vm::kCommpage as *mut u8;
    let ro = vm::kCommpageRo as *mut u8;
    let ncpu = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) } as c_int;
    let caps = capabilities(ncpu);
    let mut si: libc::sysinfo = unsafe { core::mem::zeroed() };
    unsafe { libc::sysinfo(&mut si) };
    let mem = (si.totalram as u64).wrapping_mul(si.mem_unit as u64);

    // SAFETY: both pages are mapped writable and all fields are within their bounds.
    unsafe {
        for page in [rw, ro] {
            let signature = b"commpage 64-bit\0\0";
            core::ptr::copy_nonoverlapping(signature.as_ptr(), page, signature.len());
            put::<u64>(page, 0x010, caps);
            put::<u16>(page, 0x01E, 3); // _COMM_PAGE_THIS_VERSION
            put::<u32>(page, 0x020, caps as u32);
            put::<u8>(page, 0x022, ncpu as u8);
            put::<u8>(page, 0x024, 14); // user page shift 32
            put::<u8>(page, 0x025, 14); // user page shift 64
            put::<u16>(page, 0x026, 64); // cache line
            put::<u8>(page, 0x02F, 1); // clusters
            put::<u8>(page, 0x034, ncpu as u8);
            put::<u8>(page, 0x035, ncpu as u8);
            put::<u8>(page, 0x036, ncpu as u8);
            put::<u8>(page, 0x037, 14); // kernel page shift
            put::<u64>(page, 0x038, mem);
            put::<u32>(page, 0x080, 0xda33d83d); // CPUFAMILY_ARM_BLIZZARD_AVALANCHE (A15)
            put::<u32>(page, 0x084, 0); // dev firmware
        }

        // The guest can read the hardware counter directly when its frequency matches the A15 timebase.
        let direct = HOST_FREQUENCY.load(Ordering::Relaxed) == kFrequency;
        put::<u64>(rw, 0x088, if direct { BOOT_COUNTER.load(Ordering::Relaxed).wrapping_neg() } else { 0 });
        put::<u8>(rw, 0x090, direct as u8); // USER_TIMEBASE_SPEC or USER_TIMEBASE_NONE
        put::<u8>(rw, 0x091, 0); // no continuous hw clock
        put::<u64>(rw, 0x098, 0); // continuous == absolute (no sleep)
        put::<u64>(rw, 0x0A0, boot_wall_us());
        put::<u8>(rw, 0x0C8, 0); // no approximate time
        libc::mprotect(ro.cast(), vm::kPage as usize, libc::PROT_READ);
        libc::mprotect(rw.cast(), vm::kPage as usize, libc::PROT_READ); // the kernel remaps to write
    }

    ilog!(
        kLoad,
        "commpage caps %#llx ncpu %d mem %llu timebase %llu/%llu",
        caps as libc::c_ulonglong,
        ncpu,
        mem as libc::c_ulonglong,
        kTimebaseNumer as libc::c_ulonglong,
        kTimebaseDenom as libc::c_ulonglong,
    );
}
#[cfg(test)]
mod clock_tests {
    use super::*;

    #[test]
    fn reduced_counter_ratios_match_wide_arithmetic() {
        for freq in [19_200_000, 38_400_000] {
            for offset in 0..32 {
                for cycles in [offset, u64::MAX / 5 + offset, u64::MAX - offset] {
                    let expected = u128::from(cycles) * u128::from(kFrequency) / u128::from(freq);
                    assert_eq!(guest_ticks(cycles, freq), expected as u64);
                }
            }
        }
    }

    #[test]
    fn counter_scaling_and_direct_page_have_one_zero_point() {
        for freq in [13_000_000, 19_200_000, kFrequency, 38_400_000, 1_000_000_000] {
            for cycles in [0, 1, freq - 1, freq, freq + 1, freq * 86_400 * 90 + 401] {
                assert_eq!(
                    u128::from(guest_ticks(cycles, freq)),
                    u128::from(cycles) * u128::from(kFrequency) / u128::from(freq)
                );
            }
        }
        let origin = 145_233_119_900_u64;
        let elapsed = 89_240;
        assert_eq!((origin + elapsed).wrapping_add(origin.wrapping_neg()), guest_ticks(elapsed, kFrequency));
    }

    #[test]
    fn clock_and_wait_rounding_never_wrap() {
        for ticks in [0, 1, 2, 3, kFrequency - 1, kFrequency, kFrequency + 1, u64::MAX] {
            for up in [false, true] {
                let time = tick_time(ticks, up);
                assert!((0..1_000_000_000).contains(&time.tv_nsec));
                let ns = time.tv_sec as u128 * 1_000_000_000 + time.tv_nsec as u128;
                let numer = u128::from(ticks) * 125;
                assert_eq!(ns, if up { numer.div_ceil(3) } else { numer / 3 });
            }
        }
    }

    #[test]
    fn one_wall_anchor_and_identifier_per_session() {
        init_session();
        let id = boot_session_uuid();
        let us = boot_wall_us();
        assert_eq!(id.to_bytes().len(), 36);
        assert_eq!(id.to_bytes()[14], b'4');
        assert!(b"89AB".contains(&id.to_bytes()[19]));
        assert_ne!(new_session().unwrap().uuid.as_c_str(), id);
        let before = absolute_time();
        let (wall, ticks) = wall_sample().unwrap();
        assert!((before..=absolute_time()).contains(&ticks));
        let wall_us = wall.tv_sec as u64 * 1_000_000 + wall.tv_nsec as u64 / 1_000;
        assert!(wall_us.abs_diff(us + ticks / 24) < 100_000);
        assert_eq!(boot_wall_us(), us);
        assert_eq!(boot_session_uuid(), id);
    }
}
