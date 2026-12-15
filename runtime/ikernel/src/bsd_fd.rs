// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/bsd_fd.h, kernel/bsd_fd.cpp (G1): file-descriptor BSD calls, kept apart from the arm64 trap layer
//! so host tests can run them (namespace idroid::bsd_fd).
//!
//! getdirentries64: Linux getdents64 entries repacked as Darwin's struct dirent (8-byte
//! records, 64-bit inode), and the directory offset bookkeeping of XNU's
//! getdirentries_common.

use core::ffi::c_int;

use crate::darwin as d;
use crate::sys::errno;

/// struct linux_dirent64's fixed head: d_ino, d_off, d_reclen, d_type, then d_name.
const kDirentNameOff: usize = 19;

/// getdirentries64(2): reads fd's directory entries into out (out.len() is the C++ cap), each packed as
/// Darwin's struct dirent (64-bit inode). base, when given, is set to the directory
/// offset the block starts at - XNU's basep, which libc's telldir cookies are fixed up
/// from. Returns the byte count, or -1 with *err a Darwin errno.
pub fn getdirentries64(fd: c_int, out: &mut [u8], base: Option<&mut i64>, err: &mut c_int) -> i64 {
    let cap = out.len();
    // Where the block starts: XNU's getdirentries_common returns loff, the offset before
    // the read, in basep (getdirentries(2): "the position of the block read").
    // SAFETY: plain system calls; buf is a local of the size passed.
    unsafe {
        let start = libc::lseek(fd, 0, libc::SEEK_CUR);
        if start < 0 {
            *err = d::err(errno());
            return -1;
        }
        let mut buf = [0u8; 8192];
        let mut used = 0usize;
        loop {
            let mut pos = libc::lseek(fd, 0, libc::SEEK_CUR);
            let want = if buf.len() < cap { buf.len() } else { cap };
            let n = libc::syscall(libc::SYS_getdents64, fd, buf.as_mut_ptr(), want) as isize;
            if n < 0 {
                *err = d::err(errno());
                return -1;
            }
            if n == 0 {
                break;
            }
            let n = n as usize;
            let mut i = 0usize;
            let mut full = false;
            while i < n {
                let e = &buf[i..n];
                let ino = u64::from_ne_bytes(e[0..8].try_into().unwrap());
                let off = i64::from_ne_bytes(e[8..16].try_into().unwrap());
                let d_reclen = u16::from_ne_bytes(e[16..18].try_into().unwrap()) as usize;
                let d_type = e[18];
                let name = &e[kDirentNameOff..d_reclen.min(e.len())];
                let namlen = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                // Darwin's record: d_ino, d_seekoff, d_reclen, d_namlen, d_type, d_name, 8-aligned.
                let rec = (8 + 8 + 2 + 2 + 1 + namlen + 1 + 7) & !7usize;
                if used + rec > cap {
                    libc::lseek(fd, pos, libc::SEEK_SET); // resume at this entry next time
                    full = true;
                    break;
                }
                let r = &mut out[used..used + rec];
                let seek = off as u64;
                let reclen = rec as u16;
                let nl = namlen as u16;
                r[0..8].copy_from_slice(&ino.to_ne_bytes());
                r[8..16].copy_from_slice(&seek.to_ne_bytes());
                r[16..18].copy_from_slice(&reclen.to_ne_bytes());
                r[18..20].copy_from_slice(&nl.to_ne_bytes());
                r[20] = d_type;
                r[21..21 + namlen].copy_from_slice(&name[..namlen]);
                r[21 + namlen] = 0;
                used += rec;
                pos = off;
                i += d_reclen;
            }
            if full || used != 0 {
                if !full {
                    libc::lseek(fd, pos, libc::SEEK_SET);
                }
                break;
            }
        }
        if let Some(b) = base {
            *b = start;
        }
        used as i64
    }
}
