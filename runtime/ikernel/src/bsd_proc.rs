// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/bsd_proc.cpp (G1): proc_info (namespace idroid::trap). The queries about this process that libSystem,
//! libdispatch and Foundation make about themselves.

use core::ffi::c_int;
use core::sync::atomic::{AtomicI64, Ordering};

use crate::darwin as d;
use crate::global::cbuf;
use crate::loader;
use crate::proc;
use crate::trap::{Ctx, Sys};

fn exe_name(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&b| b == b'/') {
        Some(s) => &path[s + 1..],
        None => path,
    }
}

/// time_t g_start = time(nullptr): C++ dynamic initialization, so set by a constructor at load.
static g_start: AtomicI64 = AtomicI64::new(0);

extern "C" fn init_g_start() {
    // SAFETY: time(NULL) has no precondition.
    g_start.store(unsafe { libc::time(core::ptr::null_mut()) } as i64, Ordering::Relaxed);
}

#[used]
#[link_section = ".init_array"]
static INIT_G_START: extern "C" fn() = init_g_start;

/// copy_out(buf, cap, src, len) of bsd_proc.cpp's anonymous namespace.
fn copy_out(buf: u64, cap: u64, src: &[u8]) -> Sys {
    let len = src.len();
    if cap < len as u64 {
        return Sys::fail(d::ENOMEM_);
    }
    // SAFETY: as the C++: buf is the guest's buffer of cap bytes.
    unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), buf as usize as *mut u8, len) };
    Sys::ok(len as u64)
}

/// strncpy(dst, src, n) into a zeroed buffer.
fn strncpy(dst: &mut [u8], src: &[u8]) {
    let n = src.len().min(dst.len());
    dst[..n].copy_from_slice(&src[..n]);
}

fn put_u32s(b: &mut [u8], v: &[u32]) {
    for (i, x) in v.iter().enumerate() {
        b[i * 4..i * 4 + 4].copy_from_slice(&x.to_ne_bytes());
    }
}

/// proc_info_extended_id(callnum, pid, flavor, flags, ext_id, arg, buffer, buffersize): the
/// same queries, answered only if the pid still names the process the caller means
/// (PIF_COMPARE_IDVERSION 1: ext_id is its idversion; PIF_COMPARE_UNIQUEID 2: its unique
/// id). Here every process has idversion 1 and its pid as unique id.
pub fn proc_info_extended_id(c: &mut Ctx, a: &[u64]) -> Sys {
    let flags = a[3] as u32;
    if (flags & 3) == 3 {
        return Sys::fail(d::EINVAL_);
    }
    if a[0] as c_int == 2 {
        let pid = if a[1] as i32 != 0 { a[1] as i32 } else { proc::self_pid() };
        if ((flags & 1) != 0 && a[4] != 1) || ((flags & 2) != 0 && a[4] != pid as u64) {
            return Sys::fail(d::ESRCH_);
        }
    }
    let b: [u64; 6] = [a[0], a[1], a[2], a[5], a[6], a[7]];
    proc_info(c, &b)
}

/// proc_info(callnum, pid, flavor, arg, buffer, buffersize)
pub fn proc_info(_c: &mut Ctx, a: &[u64]) -> Sys {
    let call = a[0] as c_int;
    let mut pid = a[1] as c_int;
    let flavor = a[2] as c_int;
    let buf = a[4];
    let cap = a[5];
    let mut self_ = proc::self_pid();
    let mut target_ppid: i32 = 0;
    let mut target_path = [0u8; 512];
    if call == 2 {
        // Any process in the table: answers are about it (`self` below means the target).
        let t = if pid != 0 { pid } else { self_ };
        if !proc::path_of(t, &mut target_path) {
            return Sys::fail(d::ESRCH_);
        }
        target_ppid = proc::ppid_of(t);
        self_ = t;
        pid = t;
    }
    let tpath = cbuf(&target_path).to_bytes();
    match call {
        1 => {
            // LISTPIDS
            if buf == 0 {
                return Sys::ok(4 * 64);
            }
            let p: i32 = self_;
            copy_out(buf, cap, &p.to_ne_bytes())
        }
        2 => {
            // PIDINFO
            if pid != self_ && pid != 0 {
                return Sys::fail(d::ESRCH_);
            }
            let mut cr = proc::Cred::default();
            proc::cred_of_pid(pid, &mut cr); // the target's ids
            match flavor {
                3 => {
                    // PROC_PIDTBSDINFO
                    let mut b = [0u8; 136];
                    let v: [u32; 12] = [
                        0x10, /*LP64*/
                        2,    /*SRUN*/
                        0,
                        self_ as u32,
                        target_ppid as u32,
                        cr.euid,
                        cr.egid,
                        cr.ruid,
                        cr.rgid,
                        cr.svuid,
                        cr.svgid,
                        0,
                    ];
                    put_u32s(&mut b[..48], &v);
                    strncpy(&mut b[48..64], exe_name(tpath));
                    strncpy(&mut b[64..96], exe_name(tpath));
                    let pgid = self_ as u32;
                    b[100..104].copy_from_slice(&pgid.to_ne_bytes());
                    let start = g_start.load(Ordering::Relaxed) as u64;
                    b[120..128].copy_from_slice(&start.to_ne_bytes());
                    copy_out(buf, cap, &b)
                }
                13 => {
                    // PROC_PIDT_SHORTBSDINFO
                    let mut b = [0u8; 64];
                    let v: [u32; 4] = [self_ as u32, target_ppid as u32, self_ as u32, 2];
                    put_u32s(&mut b[..16], &v);
                    strncpy(&mut b[16..32], exe_name(tpath));
                    let tail: [u32; 7] = [0x10 /*LP64*/, cr.euid, cr.egid, cr.ruid, cr.rgid, cr.svuid, cr.svgid];
                    put_u32s(&mut b[32..60], &tail);
                    copy_out(buf, cap, &b)
                }
                11 => {
                    // PROC_PIDPATHINFO: copies the NUL-terminated path and returns 0
                    let len = tpath.len() + 1;
                    if cap < len as u64 {
                        return Sys::fail(d::ENOMEM_);
                    }
                    // SAFETY: the guest's buffer of cap bytes; target_path holds the NUL at tpath.len().
                    unsafe { core::ptr::copy_nonoverlapping(target_path.as_ptr(), buf as usize as *mut u8, len) };
                    Sys::ok(0)
                }
                18 => {
                    // PROC_PIDT_BSDINFOWITHUNIQID: proc_bsdinfo + proc_uniqidentifierinfo
                    let mut b = [0u8; 192];
                    let v: [u32; 11] = [
                        0x10,
                        2,
                        0,
                        self_ as u32,
                        target_ppid as u32,
                        cr.euid,
                        cr.egid,
                        cr.ruid,
                        cr.rgid,
                        cr.svuid,
                        cr.svgid,
                    ];
                    put_u32s(&mut b[..44], &v);
                    strncpy(&mut b[48..64], exe_name(tpath));
                    strncpy(&mut b[64..96], exe_name(tpath));
                    let start = g_start.load(Ordering::Relaxed) as u64;
                    let uniq = self_ as u64;
                    b[120..128].copy_from_slice(&start.to_ne_bytes());
                    b[136 + 16..136 + 24].copy_from_slice(&uniq.to_ne_bytes());
                    copy_out(buf, cap, &b)
                }
                17 => {
                    // PROC_PIDUNIQIDENTIFIERINFO: uuid, uniqueid, puniqueid, idversion
                    let mut b = [0u8; 56];
                    let uniq = self_ as u64;
                    let puniq: u64 = 1;
                    b[16..24].copy_from_slice(&uniq.to_ne_bytes());
                    b[24..32].copy_from_slice(&puniq.to_ne_bytes());
                    let idv: i32 = 1;
                    b[32..36].copy_from_slice(&idv.to_ne_bytes());
                    copy_out(buf, cap, &b)
                }
                4 => {
                    // PROC_PIDTASKINFO: virtual/resident size, times, counts
                    let mut b = [0u8; 96];
                    let vsz: u64 = 1 << 32;
                    let rsz: u64 = 64 << 20;
                    b[0..8].copy_from_slice(&vsz.to_ne_bytes());
                    b[8..16].copy_from_slice(&rsz.to_ne_bytes());
                    copy_out(buf, cap, &b)
                }
                30 => {
                    // PROC_PIDPLATFORMINFO: the platform the binary was built for
                    let platform: u32 = loader::g_platform.load(Ordering::Relaxed);
                    copy_out(buf, cap, &platform.to_ne_bytes())
                }
                20 => {
                    // PROC_PIDCOALITIONINFO: resource and jetsam coalition ids, then reserved
                    let v: [u64; 5] = [1, 2, 0, 0, 0];
                    let mut b = [0u8; 40];
                    for (i, x) in v.iter().enumerate() {
                        b[i * 8..i * 8 + 8].copy_from_slice(&x.to_ne_bytes());
                    }
                    copy_out(buf, cap, &b)
                }
                24 | 25 => {
                    // PROC_PIDEXITREASONINFO / BASICINFO: packed, with an optional
                    // caller-owned kcdata address. No variable data is retained.
                    let mut b = [0u8; 32];
                    let len = if flavor == 24 { 32 } else { 24 };
                    if cap < len as u64 {
                        return Sys::fail(d::ENOMEM_);
                    }
                    let reason = match proc::child_exit_reason(pid) {
                        Ok(r) => r,
                        Err(e) => return Sys::fail(e),
                    };
                    if flavor == 24 {
                        if !crate::trap::copy_in(b.as_mut_ptr().cast(), buf, len) {
                            return Sys::fail(d::EFAULT_);
                        }
                        if b[24..] == [0; 8] {
                            return Sys::fail(d::ENOMEM_);
                        }
                    }
                    b[..4].copy_from_slice(&reason.namespace.to_ne_bytes());
                    b[4..12].copy_from_slice(&reason.code.to_ne_bytes());
                    b[12..20].copy_from_slice(&reason.flags.to_ne_bytes());
                    b[20..24].fill(0);
                    if !crate::trap::copy_out(buf, b.as_ptr().cast(), len) {
                        return Sys::fail(d::EFAULT_);
                    }
                    Sys::ok(len as u64)
                }
                _ => {
                    ilog!(kMissing, "proc_info pidinfo flavor %d", flavor);
                    Sys::fail(d::ENOTSUP_)
                }
            }
        }
        9 => {
            // PIDRUSAGE (proc_pid_rusage): rusage_info_v0..v6, all zero
            const kSizes: [u32; 7] = [96, 144, 160, 248, 296, 304, 464];
            if !(0..=6).contains(&flavor) {
                return Sys::fail(d::EINVAL_);
            }
            if !proc::path_of(pid, &mut []) {
                return Sys::fail(d::ESRCH_);
            }
            // SAFETY: as the C++: the guest's buffer.
            unsafe { core::ptr::write_bytes(buf as usize as *mut u8, 0, kSizes[flavor as usize] as usize) };
            Sys::ok(0)
        }
        // SETCONTROL, DIRTYCONTROL, SET_DYLD_IMAGES, UDATA_INFO
        5 | 8 | 0xf | 0xe => Sys::ok(0),
        _ => {
            ilog!(kMissing, "proc_info call %d flavor %d", call, flavor);
            Sys::fail(d::ENOTSUP_)
        }
    }
}
