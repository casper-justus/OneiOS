// SPDX-License-Identifier: GPL-3.0-or-later

//! Check the files needed for the first exec without reserving guest memory or mapping the cache.

use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use super::{kCacheFile, kCacheHeaderSize, macho_header, rd_u32, shared_cache_dir, CacheDir, CacheMapping};
use crate::global::cbuf;
use crate::{macho, path, vm};

fn host_path(name: &CStr) -> &Path {
    Path::new(OsStr::from_bytes(name.to_bytes()))
}

fn open_regular(host: &CStr) -> io::Result<(File, u64)> {
    let path = host_path(host);
    // The guest resolver forwards /dev to host devices. Firmware files must be in the root.
    if !path.starts_with(host_path(path::root())) {
        return Err(io::Error::other("not in the firmware root"));
    }
    let file = File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path)?;
    let stat = file.metadata()?;
    if !stat.is_file() || stat.len() == 0 {
        return Err(io::Error::other("expected a nonempty regular file"));
    }
    Ok((file, stat.len()))
}

fn check_cache_file(dir: &CacheDir, name: &CStr) -> io::Result<(File, [u8; kCacheHeaderSize])> {
    let mut host = [0; path::kMax];
    if !dir.resolve_file(name, &mut host) {
        return Err(io::Error::other("cannot resolve guest link"));
    }
    let (file, len) = open_regular(cbuf(&host))?;
    let mut header = [0; kCacheHeaderSize];
    file.read_exact_at(&mut header, 0)?;
    if &header[..16] != b"dyld_v1  arm64e\0" {
        return Err(io::Error::other("invalid arm64e dyld cache header"));
    }
    let offset = u64::from(rd_u32(&header[0x10..]));
    let count = u64::from(rd_u32(&header[0x14..]));
    if offset < 0x18 || count == 0 || offset + 32 * count > len {
        return Err(io::Error::other("invalid dyld cache mapping table"));
    }
    // mmap requires both the guest address and the file offset to be page aligned.
    // SAFETY: sysconf has no pointer arguments.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    let mut record = [0; 32];
    for i in 0..count {
        file.read_exact_at(&mut record, offset + i * 32)?;
        let m = CacheMapping::parse(&record);
        if m.size == 0
            || !vm::range_in_guest(m.addr, m.size)
            || !(m.addr | m.file_off).is_multiple_of(page)
            || m.file_off > len
            || m.size > len - m.file_off
        {
            return Err(io::Error::other(format!("invalid or truncated dyld cache mapping {i}")));
        }
    }
    Ok((file, header))
}

fn check_cache(dir: &CacheDir) -> io::Result<()> {
    let (main, header) = check_cache_file(dir, kCacheFile)?;
    // dyld_cache_header: the first mapping follows the header. Older split
    // caches use numbered files, newer ones carry a suffix in each entry.
    let header_size = rd_u32(&header[0x10..]);
    if header_size <= 0x188 {
        return Ok(());
    }
    let offset = u64::from(rd_u32(&header[0x188..]));
    let count = u64::from(rd_u32(&header[0x18c..]));
    let stride = if header_size > 0x1c8 { 56 } else { 24 };
    if count != 0 && (offset < u64::from(header_size) || offset + count * stride > main.metadata()?.len()) {
        return Err(io::Error::other("invalid dyld subcache table"));
    }
    for i in 0..count {
        let mut entry = [0; 56];
        main.read_exact_at(&mut entry[..stride as usize], offset + i * stride)?;
        let suffix = if stride == 56 {
            let suffix = cbuf(&entry[24..]).to_bytes();
            if !suffix.starts_with(b".") || suffix.contains(&b'/') {
                return Err(io::Error::other("invalid dyld subcache suffix"));
            }
            suffix.to_vec()
        } else {
            format!(".{}", i + 1).into_bytes()
        };
        let name = CString::new([kCacheFile.to_bytes(), &suffix].concat())?;
        let (_, sub) =
            check_cache_file(dir, &name).map_err(|e| io::Error::other(format!("{}: {e}", name.to_string_lossy())))?;
        if entry[..16] != sub[0x58..0x68] {
            return Err(io::Error::other(format!("{}: mismatched subcache UUID", name.to_string_lossy())));
        }
    }
    Ok(())
}

/// Called once, only in the standalone --check-root process.
pub fn check_root(root: &CStr) -> Result<(), String> {
    if root.to_bytes().len() >= path::kMax || !host_path(root).is_dir() {
        return Err("expected an existing firmware directory".into());
    }
    path::set_root(root);
    let mut host = [0; path::kMax];
    for (guest, filetype) in [(c"/sbin/launchd", 2), (c"/usr/lib/dyld", 7)] {
        if path::resolve(guest, true, &mut host, None, None) != 0 {
            return Err(format!("cannot resolve {}", guest.to_string_lossy()));
        }
        let (file, len) = open_regular(cbuf(&host)).map_err(|e| format!("{}: {e}", guest.to_string_lossy()))?;
        if macho_header(file.as_raw_fd(), guest, filetype, len)
            .is_none_or(|(_, _, h)| h.ncmds == 0 || h.ncmds > h.sizeofcmds / macho::kCommandHeaderSize)
        {
            return Err(format!("{}: invalid arm64 Mach-O", guest.to_string_lossy()));
        }
    }
    let guest = shared_cache_dir();
    let name = guest.to_string_lossy();
    let dir = CacheDir::resolve(guest).ok_or_else(|| format!("cannot resolve cache directory {name}"))?;
    std::fs::read_dir(host_path(cbuf(&dir.host))).map_err(|e| format!("cache directory {name}: {e}"))?;
    check_cache(&dir).map_err(|e| format!("{name}/{}: {e}", kCacheFile.to_string_lossy()))
}
