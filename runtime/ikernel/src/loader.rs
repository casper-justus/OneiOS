// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/loader.h, kernel/loader.cpp (G7). Builds a guest process image: the shared cache, the commpages, the main
//! executable and the initial stack dyld expects (KernelArgs).

use core::ffi::{c_char, c_int, c_ulonglong, c_void, CStr};
use core::mem::{offset_of, size_of};
use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicU32, Ordering};

use crate::global::{cbuf, copy_cstr, Global};
use crate::signals::ThreadHost;
use crate::sys::{errno, mcontext_t, ucontext_t};
use crate::{darwin, gpu, identity, macho, path, trap, vm};

pub(crate) mod preflight;
pub(crate) mod radio;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct SharedCache {
    pub base: u64, // mapped address of the first subcache header
    pub size: u64, // shared region size (end of the last mapping - base)
    pub uuid: [u8; 16],
    pub dyld_entry: u64, // dyldInCacheEntry
    pub dyld_mh: u64,    // dyldInCacheMH
    pub dev: u64,
    pub ino: u64,
    pub dynamic_offset: u64,
    pub dynamic_size: u64,
}

impl SharedCache {
    pub const fn new() -> Self {
        Self {
            base: 0,
            size: 0,
            uuid: [0; 16],
            dyld_entry: 0,
            dyld_mh: 0,
            dev: 0,
            ino: 0,
            dynamic_offset: 0,
            dynamic_size: 0,
        }
    }
}

pub static g_cache: Global<SharedCache> = Global::new(SharedCache::new());
/// LC_BUILD_VERSION platform: 1 macOS, 2 iOS (PLATFORM_IOS by default; updated from LC_BUILD_VERSION).
pub static g_platform: AtomicU32 = AtomicU32::new(2);

#[inline]
pub fn is_macos() -> bool {
    g_platform.load(Ordering::Relaxed) == 1
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Image {
    pub mh: u64,    // address of the image's mach_header_64
    pub entry: u64, // LC_UNIXTHREAD pc (dyld), slid
    pub dev: u64,
    pub ino: u64,
    pub platform: u32, // LC_BUILD_VERSION platform (default PLATFORM_IOS)
}

impl Default for Image {
    fn default() -> Self {
        Self { mh: 0, entry: 0, dev: 0, ino: 0, platform: 2 }
    }
}

// ---- internal state ------------------------------------------------------------------------------------------------

struct CacheMapping {
    addr: u64,
    size: u64,
    file_off: u64,
    max_prot: u32,
    init_prot: u32,
}

impl CacheMapping {
    fn parse(m: &[u8; 32]) -> Self {
        Self {
            addr: rd_u64(m),
            size: rd_u64(&m[8..]),
            file_off: rd_u64(&m[16..]),
            max_prot: rd_u32(&m[24..]),
            init_prot: rd_u32(&m[28..]),
        }
    }
}

// Pre-parsed shared cache layout captured during the first full map_shared_cache() and
// inherited across fork(). Read-only/RX subcache segments + the read-only dynamic region
// stay mapped across exec_image(); only the writable segments (3 .dylddata files on iOS
// 27) are remapped fresh per process.
const kMaxWrFiles: usize = 64;
const kMaxWrMaps: usize = 256;
const kMaxRoRanges: usize = 256;

#[derive(Clone, Copy)]
struct WrMap {
    addr: u64,
    size: u64,
    file_off: u64,
    init_prot: u32,
    file_idx: usize,
}

impl WrMap {
    const ZERO: Self = Self { addr: 0, size: 0, file_off: 0, init_prot: 0, file_idx: 0 };
}

static g_cache_dir: Global<[u8; 256]> = Global::new([0; 256]);
static g_cache_guest_path: Global<[u8; 320]> = Global::new([0; 320]);
const kCacheFile: &CStr = c"dyld_shared_cache_arm64e";
const kCacheHeaderSize: usize = 0x200;

// The cache's main file as the guest names it: in g_cache_dir, wherever that is.
fn cache_guest_path() -> &'static CStr {
    // SAFETY: called during single-threaded exec/loader setup, matching C++'s static buffer.
    unsafe {
        let p = &mut *g_cache_guest_path.get();
        let dir = &*g_cache_dir.get();
        libc::snprintf(
            p.as_mut_ptr().cast(),
            p.len(),
            c"%s/%s".as_ptr(),
            dir.as_ptr().cast::<c_char>(),
            kCacheFile.as_ptr(),
        );
        cbuf(p)
    }
}

static g_wr_files: Global<[[u8; path::kMax]; kMaxWrFiles]> = Global::new([[0; path::kMax]; kMaxWrFiles]);
static g_nwr_files: Global<usize> = Global::new(0);
static g_wr_maps: Global<[WrMap; kMaxWrMaps]> = Global::new([WrMap::ZERO; kMaxWrMaps]);
static g_nwr_maps: Global<usize> = Global::new(0);
static g_ro_ranges: Global<[vm::Range; kMaxRoRanges]> = Global::new([vm::Range { lo: 0, hi: 0 }; kMaxRoRanges]);
static g_nro_ranges: Global<usize> = Global::new(0);
static g_cache_ready: Global<bool> = Global::new(false);
static g_cache_overflow: Global<bool> = Global::new(false);

#[inline]
fn errstr() -> *const c_char {
    // SAFETY: strerror returns a static string for the current thread's errno.
    unsafe { libc::strerror(errno()) }
}

#[inline]
fn rd_u32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

#[inline]
fn rd_u64(p: &[u8]) -> u64 {
    u64::from_le_bytes([p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]])
}

#[inline]
fn be32(p: &[u8]) -> u32 {
    u32::from_be_bytes([p[0], p[1], p[2], p[3]])
}

#[inline]
fn be64(p: &[u8]) -> u64 {
    u64::from_be_bytes([p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]])
}

// TODO(base): share clear_cache from vm.rs when exported.
/// __builtin___clear_cache on arm64: cleans the data cache to the point of unification and invalidates the
/// instruction cache over [beg, end).
#[cfg(target_arch = "aarch64")]
fn clear_cache(beg: u64, end: u64) {
    let ctr: u64;
    // SAFETY: CTR_EL0 is readable at EL0 on Linux; dc cvau / ic ivau on mapped user addresses.
    unsafe {
        core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack));
        let dline = 4u64 << ((ctr >> 16) & 15);
        let iline = 4u64 << (ctr & 15);
        if (ctr >> 28) & 1 == 0 {
            let mut a = beg & !(dline - 1);
            while a < end {
                core::arch::asm!("dc cvau, {}", in(reg) a, options(nostack));
                a += dline;
            }
        }
        core::arch::asm!("dsb ish", options(nostack));
        if (ctr >> 29) & 1 == 0 {
            let mut a = beg & !(iline - 1);
            while a < end {
                core::arch::asm!("ic ivau, {}", in(reg) a, options(nostack));
                a += iline;
            }
            core::arch::asm!("dsb ish", options(nostack));
        }
        core::arch::asm!("isb", options(nostack));
    }
}

#[cfg(not(target_arch = "aarch64"))]
fn clear_cache(_beg: u64, _end: u64) {}

#[cfg(target_arch = "aarch64")]
fn fast_svc_entry_addr() -> u64 {
    crate::signals::idroid_fast_svc_entry as *const () as usize as u64
}

#[cfg(not(target_arch = "aarch64"))]
fn fast_svc_entry_addr() -> u64 {
    0
}

fn is_cache_file(name: &[u8]) -> bool {
    if !name.starts_with(kCacheFile.to_bytes()) {
        return false;
    }
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else {
        return true;
    };
    let ext = &name[dot..];
    ext != b".atlas" && ext != b".symbols" && ext != b".map" && ext != b".json"
}

fn to_host_prot(p: u32) -> c_int {
    let mut r: c_int = 0;
    if (p & 1) != 0 {
        r |= libc::PROT_READ;
    }
    if (p & 2) != 0 {
        r |= libc::PROT_WRITE;
    }
    if (p & 4) != 0 {
        r |= libc::PROT_EXEC;
    }
    r
}

fn map_cache_file(host_path: &CStr, first: bool) {
    // SAFETY: host_path is a valid NUL-terminated path.
    let fd = unsafe { libc::open(host_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        fatal!("open %s: %s", host_path.as_ptr(), errstr());
    }
    let mut hdr = [0u8; kCacheHeaderSize];
    // SAFETY: reads 0x200 bytes from open fd into hdr.
    let n = unsafe { libc::pread(fd, hdr.as_mut_ptr().cast(), hdr.len(), 0) };
    if n != hdr.len() as isize || &hdr[..7] != b"dyld_v1" {
        // SAFETY: closes fd owned by this function.
        unsafe { libc::close(fd) };
        return;
    }
    let mut wr_file_idx: isize = -1;
    let moff = rd_u32(&hdr[0x10..]);
    let mcount = rd_u32(&hdr[0x14..]);
    let bytes = host_path.to_bytes_with_nul();
    let base_name = match bytes.iter().rposition(|&b| b == b'/') {
        Some(i) => bytes[i + 1..].as_ptr().cast::<c_char>(),
        None => host_path.as_ptr(),
    };
    for i in 0..mcount {
        let mut m = [0u8; 32];
        // SAFETY: reads 32-byte mapping record from open fd.
        let rn =
            unsafe { libc::pread(fd, m.as_mut_ptr().cast(), m.len(), (moff as u64 + i as u64 * 32) as libc::off_t) };
        if rn != m.len() as isize {
            fatal!("short read %s", host_path.as_ptr());
        }
        let cm = CacheMapping::parse(&m);
        if !vm::range_in_guest(cm.addr, cm.size) {
            fatal!("cache mapping %#llx outside the guest", cm.addr as c_ulonglong);
        }
        // __TPRO_CONST and __DATA_CONST start read-only; dyld makes them writable with
        // mprotect when it must. TPRO hardware is not there: dyld is told so (no
        // dyld_hw_tpro in apple[]).
        // SAFETY: cm.addr..cm.addr+cm.size was verified to lie within the reserved guest range.
        let r = unsafe {
            libc::mmap(
                cm.addr as *mut c_void,
                cm.size as usize,
                to_host_prot(cm.init_prot),
                libc::MAP_PRIVATE | libc::MAP_FIXED,
                fd,
                cm.file_off as libc::off_t,
            )
        };
        if r == libc::MAP_FAILED {
            fatal!("map %s @%#llx: %s", host_path.as_ptr(), cm.addr as c_ulonglong, errstr());
        }
        vm::mark(cm.addr, cm.size, true);
        // SAFETY: single-threaded cache setup updates process-wide cache globals.
        unsafe {
            let cache = &mut *g_cache.get();
            if first && (cache.base == 0 || cm.addr < cache.base) {
                cache.base = cm.addr;
            }
            if (cm.addr & (vm::kPage - 1)) != 0 || (cm.size & (vm::kPage - 1)) != 0 {
                *g_cache_overflow.get() = true;
            } else if (cm.max_prot & 2) != 0 || (cm.init_prot & 2) != 0 {
                if wr_file_idx < 0 {
                    let nwr_files = &mut *g_nwr_files.get();
                    if *nwr_files < kMaxWrFiles {
                        wr_file_idx = *nwr_files as isize;
                        *nwr_files += 1;
                        copy_cstr(&mut (&mut *g_wr_files.get())[wr_file_idx as usize], host_path.to_bytes());
                    } else {
                        *g_cache_overflow.get() = true;
                    }
                }
                let nwr_maps = &mut *g_nwr_maps.get();
                if wr_file_idx >= 0 && *nwr_maps < kMaxWrMaps {
                    (&mut *g_wr_maps.get())[*nwr_maps] = WrMap {
                        addr: cm.addr,
                        size: cm.size,
                        file_off: cm.file_off,
                        init_prot: cm.init_prot,
                        file_idx: wr_file_idx as usize,
                    };
                    *nwr_maps += 1;
                } else {
                    *g_cache_overflow.get() = true;
                }
            } else {
                let nro_ranges = &mut *g_nro_ranges.get();
                if *nro_ranges < kMaxRoRanges {
                    (&mut *g_ro_ranges.get())[*nro_ranges] =
                        vm::Range { lo: cm.addr, hi: cm.addr + vm::round_up(cm.size) };
                    *nro_ranges += 1;
                } else {
                    *g_cache_overflow.get() = true;
                }
            }
        }
        ilog!(
            kLoad,
            "cache %s: %#llx+%#llx prot %u",
            base_name,
            cm.addr as c_ulonglong,
            cm.size as c_ulonglong,
            cm.init_prot
        );
    }
    if first {
        // SAFETY: single-threaded cache setup populates g_cache from the main header and fstat.
        unsafe {
            let cache = &mut *g_cache.get();
            cache.uuid.copy_from_slice(&hdr[0x58..0x68]);
            // dyldInCacheMH / dyldInCacheEntry (dyld_cache_header offsets 0x78/0x80, dyld-1378)
            cache.dyld_mh = rd_u64(&hdr[0x78..]);
            cache.dyld_entry = rd_u64(&hdr[0x80..]);
            cache.size = rd_u64(&hdr[0xE8..]); // sharedRegionSize
            cache.dynamic_offset = rd_u64(&hdr[0x1F0..]);
            cache.dynamic_size = rd_u64(&hdr[0x1F8..]);
            let mut st: libc::stat = core::mem::zeroed();
            libc::fstat(fd, &mut st);
            // As the guest's stat reports it: dyld compares the two.
            cache.dev = u64::from(trap::volume_dev(host_path) as u32);
            cache.ino = st.st_ino as u64;
        }
    }
    // SAFETY: closes fd owned by this function.
    unsafe { libc::close(fd) };
}

// The cache's dynamic region: on iOS launchd's dyld builds it and the kernel copies it
// next to the cache. Layout (dyld-1378 DynamicRegion, v3): magic[16], FileIdTuple
// {fsid_t, fsobj_id_t}, u32 osCryptexPathOffset, u32 cachePathOffset, u64 pad,
// u128 systemWideFunctionVariantFlags, u128 processorFunctionVariantFlags; strings after.
fn make_dynamic_region(guest_dir: &CStr) {
    // SAFETY: g_cache is populated by map_cache_file before make_dynamic_region runs.
    let cache = unsafe { *g_cache.get() };
    if cache.dynamic_offset == 0 || cache.dynamic_size == 0 {
        return;
    }
    let addr = cache.base + cache.dynamic_offset;
    let len = vm::round_up(cache.dynamic_size);
    // SAFETY: maps anonymous memory at the dynamic region address within the reserved guest range.
    let mapped = unsafe {
        libc::mmap(
            addr as *mut c_void,
            len as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        fatal!("dynamic region: %s", errstr());
    }
    vm::mark(addr, len, true);
    let p = addr as *mut u8;
    let cgp = cache_guest_path();
    // SAFETY: p points to the freshly mapped writable dynamic region of `len` bytes.
    unsafe {
        ptr::copy_nonoverlapping(c"dyld_data    v3".to_bytes_with_nul().as_ptr(), p, 16);
        let fsid: [u32; 2] = [cache.dev as u32, 0];
        let objid: [u32; 2] = [cache.ino as u32, (cache.ino >> 32) as u32];
        ptr::copy_nonoverlapping(fsid.as_ptr().cast::<u8>(), p.add(16), 8);
        ptr::copy_nonoverlapping(objid.as_ptr().cast::<u8>(), p.add(24), 8);
        // The OS cryptex's path is empty where the cache is on the System volume (watchOS).
        const kCryptex: &CStr = c"/System/Cryptexes/OS";
        let cryptex = guest_dir.to_bytes().starts_with(kCryptex.to_bytes());
        let cryptex_off: u32 = 80;
        ptr::copy_nonoverlapping((&raw const cryptex_off).cast::<u8>(), p.add(32), 4);
        if cryptex {
            let b = kCryptex.to_bytes_with_nul();
            ptr::copy_nonoverlapping(b.as_ptr(), p.add(cryptex_off as usize), b.len());
        } else {
            *p.add(cryptex_off as usize) = 0;
        }
        let cache_off: u32 = 256;
        ptr::copy_nonoverlapping((&raw const cache_off).cast::<u8>(), p.add(36), 4);
        let cgp_bytes = cgp.to_bytes_with_nul();
        ptr::copy_nonoverlapping(cgp_bytes.as_ptr(), p.add(cache_off as usize), cgp_bytes.len());
        libc::mprotect(p.cast(), len as usize, libc::PROT_READ);
    }
    register_file(cache.dev, cache.ino, cgp);
}

// Where there is a GPU, the window server composites with Metal as it does on a phone:
// the two functions of QuartzCore that fwprep turned to the CPU renderer in the cache's
// file (codePatches in tools/fwprep/cache.go) get their first instructions back, in this
// process's copy of the pages. A word that is neither the patch's nor the original's is
// another cache: left alone.
fn restore_metal_compositor() {
    struct Word {
        addr: u64,
        patched: u32,
        original: u32,
    }
    const kWords: [Word; 3] = [
        Word { addr: 0x184301BB4, patched: 0x140DBE09, original: 0xD503237F }, // AccelServer::renderer: b sw_renderer / pacibsp
        Word { addr: 0x1846BA540, patched: 0xD2800000, original: 0xD503237F }, // CAMetalContextCreate: mov x0, #0 / pacibsp
        Word { addr: 0x1846BA544, patched: 0xD65F03C0, original: 0xA9BE4FF4 }, //   ret / stp x20, x19, [sp, #-0x20]!
    ];
    for w in &kWords {
        if !vm::range_in_guest(w.addr, 4) {
            logf!("ikernel: the cache's QuartzCore is not the one known: the window server stays on the CPU");
            return;
        }
        // SAFETY: w.addr is an aligned address in the mapped shared cache.
        let cur = unsafe { *(w.addr as *const u32) };
        if cur != w.patched && cur != w.original {
            logf!("ikernel: the cache's QuartzCore is not the one known: the window server stays on the CPU");
            return;
        }
    }
    for w in &kWords {
        // SAFETY: as above.
        let cur = unsafe { *(w.addr as *const u32) };
        if cur != w.original && !vm::write_code(w.addr, (&raw const w.original).cast(), 4) {
            fatal!("cache code at %#llx: %s", w.addr as c_ulonglong, errstr());
        }
    }
}

// The same for a cache whose patches fwprep keeps a list of its own for (a watch's: the
// window server's two, and the face gallery left empty): fwprep wrote what its patches
// replaced into a file beside the cache when it prepared this firmware (restoreFile in
// tools/fwprep/cache.go: "uuid HEX", then "ADDRESS WORD" a line), and those words go back, in
// this process's copy of the pages. Nothing of the firmware is in ikernel for it. The file
// must be this cache's, by the UUID in the cache's header; a root without one (prepared
// before fwprep kept it) stays as it is, drawn on the CPU. Where the window server is kept
// from the GPU (--gpu-not backboardd: a GPU that draws for the apps alone), the words are
// those of fwprep's second file, which has all but the window server's (appsRestoreFile).
fn restore_replaced_words(host_dir: &CStr) {
    let mut p = [0u8; path::kMax];
    let fname = if gpu::kept_from(c"backboardd") { c"idroid-restore-apps" } else { c"idroid-restore" };
    // SAFETY: formats NUL-terminated path into p and opens the file.
    let fd = unsafe {
        libc::snprintf(p.as_mut_ptr().cast(), p.len(), c"%s/%s".as_ptr(), host_dir.as_ptr(), fname.as_ptr());
        libc::open(p.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC)
    };
    if fd < 0 {
        logf!("ikernel: no %s: the window server stays on the CPU", p.as_ptr().cast::<c_char>());
        return;
    }
    let mut text = [0u8; 4096];
    // SAFETY: reads up to text.len() - 1 bytes and closes fd.
    let n = unsafe {
        let n = libc::read(fd, text.as_mut_ptr().cast(), text.len() - 1);
        libc::close(fd);
        n
    };
    if n <= 0 {
        return;
    }
    text[n as usize] = 0;
    const kHex: &[u8; 16] = b"0123456789abcdef";
    let mut uuid = [0u8; 40];
    uuid[..5].copy_from_slice(b"uuid ");
    // SAFETY: g_cache.uuid was set by map_cache_file.
    let cache_uuid = unsafe { (*g_cache.get()).uuid };
    for i in 0..16 {
        uuid[5 + 2 * i] = kHex[(cache_uuid[i] >> 4) as usize];
        uuid[6 + 2 * i] = kHex[(cache_uuid[i] & 15) as usize];
    }
    uuid[37] = b'\n';
    uuid[38] = 0;
    if (n as usize) < 38 || text[..38] != uuid[..38] {
        logf!("ikernel: %s is another cache's: the window server stays on the CPU", p.as_ptr().cast::<c_char>());
        return;
    }
    #[derive(Clone, Copy)]
    struct Word {
        addr: u64,
        word: u32,
    }
    let mut words = [Word { addr: 0, word: 0 }; 64];
    let mut count = 0usize;
    // SAFETY: text is NUL-terminated at n >= 38; strtoull stays within text.
    let mut line = unsafe { text.as_ptr().add(38).cast::<c_char>() };
    while unsafe { *line } != 0 && count < 64 {
        let mut end: *mut c_char = null_mut();
        // SAFETY: line points into NUL-terminated text.
        let addr = unsafe { libc::strtoull(line, &mut end, 16) } as u64;
        if end == line.cast_mut() || unsafe { *end } != b' ' as c_char {
            break;
        }
        // SAFETY: *end == ' ', so end.add(1) is within text.
        let word = unsafe { end.add(1) };
        let w = unsafe { libc::strtoull(word, &mut end, 16) } as u64;
        let ch = unsafe { *end };
        if end == word || (ch != b'\n' as c_char && ch != 0) || w > 0xFFFF_FFFF {
            break;
        }
        if !vm::range_in_guest(addr, 4) || (addr & 3) != 0 {
            logf!(
                "ikernel: %s names %#llx, which is not the cache's code: nothing restored",
                p.as_ptr().cast::<c_char>(),
                addr as c_ulonglong
            );
            return;
        }
        words[count] = Word { addr, word: w as u32 };
        count += 1;
        // SAFETY: advances past '\n' if present, staying within text.
        line = if ch != 0 { unsafe { end.add(1) } } else { end };
    }
    for w in &words[..count] {
        // SAFETY: w.addr is an aligned guest address verified above.
        let cur = unsafe { *(w.addr as *const u32) };
        if cur != w.word && !vm::write_code(w.addr, (&raw const w.word).cast(), 4) {
            fatal!("cache code at %#llx: %s", w.addr as c_ulonglong, errstr());
        }
    }
    logf!("ikernel: %d words of the cache restored for the GPU (%s)", count as c_int, p.as_ptr().cast::<c_char>());
}

const kSvcInsn: u32 = 0xD4001001; // svc #0x80
const kMrsTpidrMask: u32 = 0xFFFFFFE0;
const kMrsTpidrEl0: u32 = 0xD53BD040; // mrs xN, tpidr_el0
const kMovFromXzr: u32 = 0xAA1F03E0; // mov xN, xzr

fn encode_b(from: u64, to: u64, out: &mut u32) -> bool {
    let delta = to.wrapping_sub(from) as i64;
    if (delta & 3) != 0 {
        return false;
    }
    let rel = delta >> 2;
    if !(-(1i64 << 25)..(1i64 << 25)).contains(&rel) {
        return false;
    }
    *out = 0x14000000u32 | ((rel as u32) & 0x03FFFFFFu32);
    true
}

fn is_safe_svc_next(next: u32) -> bool {
    next == 0xD65F03C0 // ret
        || next == 0xD65F0FFF // retab
        || next == 0xD65F0BFF // retaa
        || (next & 0xFF00001F) == 0x54000003 // b.lo
        || (next & 0xFF00001F) == 0x54000002 // b.hs
}

// Finds a free guest range of `len` bytes in the shared region within ARM64 `b` range
// (±120 MiB) of every address in [lo, hi).
fn alloc_trampoline_near(lo: u64, hi: u64, len: u64) -> u64 {
    const kMaxSpan: u64 = 0x07800000; // 120 MiB (< 128 MiB B limit)
    let mut up_start = vm::round_up(hi);
    let up_end = lo.saturating_add(kMaxSpan);
    if up_start < vm::kSharedRegionBase {
        up_start = vm::kSharedRegionBase;
    }
    let mut a = up_start;
    while a.checked_add(len).is_some_and(|e| e <= up_end && e <= vm::kNestingStart) {
        if vm::is_free(a, len) {
            return a;
        }
        a += vm::kPage;
    }
    let mut dn_end = if hi > kMaxSpan { hi - kMaxSpan } else { vm::kSharedRegionBase };
    if dn_end < vm::kSharedRegionBase {
        dn_end = vm::kSharedRegionBase;
    }
    let dn_start = vm::round_down(lo);
    if dn_start >= len.saturating_add(dn_end) {
        let mut a = dn_start - len;
        while a >= dn_end {
            if vm::is_free(a, len) {
                return a;
            }
            if a < dn_end + vm::kPage {
                break;
            }
            a -= vm::kPage;
        }
    }
    0
}

// Builds a userspace fast-svc trampoline page at `tramp` (size `tramp_len`) for `sites`.
// Layout:
//   +0x00..+0x17: shared 6-insn dispatcher (saves x15, loads pc_table[i] into fast_uc.pc, br host)
//   +0x18..+0x1F: .quad &idroid_fast_svc_entry
//   +0x20..      : N * 16-byte per-site thunks (mrs x17,tpidr_el0; str x16,[x17,#72]; movz x16,#i; b +0)
//   +pc_table_off: N * 8-byte return PCs (sites[i] + 4)
fn emit_svc_trampoline(tramp: u64, tramp_len: u64, sites: &[u64]) -> bool {
    if sites.is_empty() || sites.len() > 65535 {
        return false;
    }
    let pc_table_off = 0x20 + sites.len() as u64 * 16;
    let need = pc_table_off + sites.len() as u64 * 8;
    if need > tramp_len || pc_table_off - 4 >= (1u64 << 20) {
        return false;
    }

    // SAFETY: maps an anonymous trampoline page at a free guest address, writes ARM64 instructions, flushes icache,
    // and marks it RX.
    unsafe {
        let mem = libc::mmap(
            tramp as *mut c_void,
            tramp_len as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
            -1,
            0,
        );
        if mem == libc::MAP_FAILED {
            return false;
        }

        let w = tramp as *mut u32;
        const kOffTmp15: u32 = offset_of!(ThreadHost, tmp_x15) as u32;
        const kOffTmp16: u32 = offset_of!(ThreadHost, tmp_x16) as u32;
        const kOffFastPc: u32 =
            (offset_of!(ThreadHost, fast_uc) + offset_of!(ucontext_t, uc_mcontext) + offset_of!(mcontext_t, pc)) as u32;
        let imm_adr = (pc_table_off - 4) as u32;
        *w.add(0) = 0xF9000000 | ((kOffTmp15 / 8) << 10) | (17 << 5) | 15; // str x15, [x17, #TH_TMP15]
        *w.add(1) = 0x10000000 | ((imm_adr & 3) << 29) | (((imm_adr >> 2) & 0x7FFFF) << 5) | 15; // adr x15, pc_table
        *w.add(2) = 0xF87079F0; // ldr x16, [x15, x16, lsl #3]
        *w.add(3) = 0xF9000000 | ((kOffFastPc / 8) << 10) | (17 << 5) | 16; // str x16, [x17, #TH_FAST_PC]
        *w.add(4) = 0x58000000 | (2 << 5) | 16; // ldr x16, [pc, #8] (+0x18)
        *w.add(5) = 0xD61F0200; // br x16
        let host_entry = fast_svc_entry_addr();
        ptr::copy_nonoverlapping((&raw const host_entry).cast::<u8>(), (tramp + 0x18) as *mut u8, 8);

        for (i, &site) in sites.iter().enumerate() {
            let t_addr = tramp + 0x20 + i as u64 * 16;
            let tw = t_addr as *mut u32;
            *tw.add(0) = kMrsTpidrEl0 | 17; // mrs x17, tpidr_el0
            *tw.add(1) = 0xF9000000 | ((kOffTmp16 / 8) << 10) | (17 << 5) | 16; // str x16, [x17, #TH_TMP16]
            *tw.add(2) = 0xD2800000 | ((i as u32) << 5) | 16; // movz x16, #i
            let mut b_insn = 0u32;
            if !encode_b(t_addr + 12, tramp, &mut b_insn) {
                libc::munmap(mem, tramp_len as usize);
                return false;
            }
            *tw.add(3) = b_insn;
            let ret_pc = site + 4;
            ptr::copy_nonoverlapping(
                (&raw const ret_pc).cast::<u8>(),
                (tramp + pc_table_off + i as u64 * 8) as *mut u8,
                8,
            );
        }

        clear_cache(tramp, tramp + tramp_len);
        if libc::mprotect(mem, tramp_len as usize, libc::PROT_READ | libc::PROT_EXEC) != 0 {
            libc::munmap(mem, tramp_len as usize);
            return false;
        }
        vm::mark(tramp, tramp_len, true);
        true
    }
}

fn patch_pages_words(patches: &mut [(u64, u32)]) {
    if patches.is_empty() {
        return;
    }
    patches.sort_unstable();
    let mut page_buf = [0u8; vm::kPage as usize];
    let mut i = 0usize;
    while i < patches.len() {
        let page = vm::round_down(patches[i].0);
        // SAFETY: page is a mapped guest code page from the shared cache.
        unsafe {
            ptr::copy_nonoverlapping(page as *const u8, page_buf.as_mut_ptr(), vm::kPage as usize);
        }
        let mut j = i;
        while j < patches.len() && vm::round_down(patches[j].0) == page {
            let off = (patches[j].0 - page) as usize;
            page_buf[off..off + 4].copy_from_slice(&patches[j].1.to_ne_bytes());
            j += 1;
        }
        if !vm::write_code(page, page_buf.as_ptr().cast(), vm::kPage as usize) {
            fatal!("fast-svc patch page %#llx: %s", page as c_ulonglong, errstr());
        }
        i = j;
    }
}

// Rewrites `mrs xN, tpidr_el0` -> `mov xN, xzr` (so TPIDR_EL0 can hold ThreadHost* in
// guest mode) and redirects `svc #0x80` in libsystem_kernel.dylib and in-cache dyld to
// userspace trampolines, bypassing seccomp/SIGSYS on >99% of guest traps.
fn patch_shared_cache_fast_svc() {
    // SAFETY: g_cache.base is set by map_cache_file.
    let base = unsafe { (*g_cache.get()).base };
    if base == 0 {
        return;
    }
    // SAFETY: base + 0x1c0 is inside the mapped dyld_cache_header.
    let images: [u32; 2] = unsafe { ptr::read_unaligned((base + 0x1c0) as *const [u32; 2]) }; // imagesOffset, imagesCount
    if images[1] > 20000 {
        return;
    }

    let mut word_patches: Vec<(u64, u32)> = Vec::new();
    let mut total_svc: usize = 0;
    let mut total_tpidr: usize = 0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ImageInfo {
        address: u64,
        mod_time: u64,
        inode: u64,
        path_offset: u32,
        pad: u32,
    }

    for idx in 0..images[1] {
        // SAFETY: reads image table entry and Mach-O headers from the mapped shared cache.
        let (info, name) = unsafe {
            let info = ptr::read_unaligned(
                (base + u64::from(images[0]) + u64::from(idx) * size_of::<ImageInfo>() as u64) as *const ImageInfo,
            );
            let name = CStr::from_ptr((base + u64::from(info.path_offset)) as *const c_char).to_bytes();
            (info, name)
        };
        let do_svc = name == b"/usr/lib/system/libsystem_kernel.dylib" || name == b"/usr/lib/dyld";
        let do_tpidr = do_svc
            || name == b"/usr/lib/system/libsystem_malloc.dylib"
            || name == b"/usr/lib/system/libdispatch.dylib"
            || name == b"/usr/lib/system/libsystem_pthread.dylib";
        if !do_svc && !do_tpidr {
            continue;
        }

        // SAFETY: info.address points to a mapped Mach-O header in the shared cache.
        let mh: [u32; 8] = unsafe { ptr::read_unaligned(info.address as *const [u32; 8]) };
        if mh[0] != 0xFEEDFACF || mh[5] > (1u32 << 20) {
            continue;
        }
        // SAFETY: load commands follow the 32-byte mach_header_64 and are bounded by mh[5].
        let cmds = unsafe { core::slice::from_raw_parts((info.address + 32) as *const u8, mh[5] as usize) };

        let mut svc_sites: Vec<u64> = Vec::new();
        let mut at: u32 = 0;
        let mut k: u32 = 0;
        while k < mh[4] && at + 8 <= mh[5] {
            let cmd = rd_u32(&cmds[at as usize..]);
            let len = rd_u32(&cmds[at as usize + 4..]);
            if len < 8 || len > mh[5] - at {
                break;
            }
            if cmd == 0x19 && len >= 72 {
                // LC_SEGMENT_64
                let initprot = rd_u32(&cmds[at as usize + 60..]);
                let nsects = rd_u32(&cmds[at as usize + 64..]);
                if (initprot & 4) != 0 {
                    let mut s: u32 = 0;
                    while s < nsects && 72 + (u64::from(s) + 1) * 80 <= u64::from(len) {
                        let sect = &cmds[at as usize + 72 + s as usize * 80..];
                        let saddr = rd_u64(&sect[32..]);
                        let ssize = rd_u64(&sect[40..]);
                        let sflags = rd_u32(&sect[64..]);
                        if (sflags & 0x80000400) != 0 && ssize >= 4 {
                            let w = saddr as *const u32;
                            let nw = ssize / 4;
                            for i in 0..nw {
                                // SAFETY: saddr..saddr+ssize is a mapped code section in the shared cache.
                                let insn = unsafe { *w.add(i as usize) };
                                if do_tpidr && (insn & kMrsTpidrMask) == kMrsTpidrEl0 {
                                    word_patches.push((saddr + i * 4, kMovFromXzr | (insn & 31)));
                                    total_tpidr += 1;
                                } else if do_svc
                                    && insn == kSvcInsn
                                    && i + 1 < nw
                                    && is_safe_svc_next(unsafe { *w.add(i as usize + 1) })
                                {
                                    // Keep sigreturn (184) and indirect syscall (0) on the SIGSYS path so Linux's
                                    // rt_sigreturn restores all 31 GPRs (including live x17), FPCR/FPSR, and uc_sigmask.
                                    let prev = if i > 0 { unsafe { *w.add(i as usize - 1) } } else { 0 };
                                    let skip_fast = prev == 0xD2801710
                                        || prev == 0x52801710 // movz x16/w16, #184
                                        || prev == 0xD2800010
                                        || prev == 0x52800010; // movz x16/w16, #0
                                    if !skip_fast {
                                        svc_sites.push(saddr + i * 4);
                                    }
                                }
                            }
                        }
                        s += 1;
                    }
                }
            }
            at += len;
            k += 1;
        }

        if !svc_sites.is_empty() {
            let tramp_len = vm::round_up(0x20 + svc_sites.len() as u64 * 24);
            let tramp = alloc_trampoline_near(svc_sites[0], *svc_sites.last().unwrap() + 4, tramp_len);
            if tramp != 0 && emit_svc_trampoline(tramp, tramp_len, &svc_sites) {
                // SAFETY: single-threaded cache setup updates g_ro_ranges / g_cache_overflow.
                unsafe {
                    let nro_ranges = &mut *g_nro_ranges.get();
                    if *nro_ranges < kMaxRoRanges {
                        (&mut *g_ro_ranges.get())[*nro_ranges] = vm::Range { lo: tramp, hi: tramp + tramp_len };
                        *nro_ranges += 1;
                    } else {
                        *g_cache_overflow.get() = true;
                    }
                }
                for (i, &site) in svc_sites.iter().enumerate() {
                    let mut b_insn = 0u32;
                    if encode_b(site, tramp + 0x20 + i as u64 * 16, &mut b_insn) {
                        word_patches.push((site, b_insn));
                        total_svc += 1;
                    }
                }
            }
        }
    }

    patch_pages_words(&mut word_patches);
    ilog!(kLoad, "fast-svc: patched %zu svc + %zu tpidr_el0 sites in shared cache", total_svc, total_tpidr);
}

// ---- known files (fsgetpath) ---------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct KnownFile {
    dev: u64,
    ino: u64,
    path: [u8; 512],
}

impl KnownFile {
    const ZERO: Self = Self { dev: 0, ino: 0, path: [0; 512] };
}

static g_known: Global<[KnownFile; 16]> = Global::new([KnownFile::ZERO; 16]);
static g_nknown: Global<usize> = Global::new(0);

/// (device, inode) -> guest path for the files the kernel opened itself (fsgetpath).
pub fn register_file(dev: u64, ino: u64, guest_path: &CStr) {
    // SAFETY: called during single-threaded image/cache loading before guest threads run.
    unsafe {
        let n = &mut *g_nknown.get();
        if *n < 16 {
            let entry = &mut (&mut *g_known.get())[*n];
            entry.dev = dev;
            entry.ino = ino;
            entry.path = [0; 512];
            copy_cstr(&mut entry.path, guest_path.to_bytes());
            *n += 1;
        }
    }
}

/// Null when unknown.
pub fn known_path(dev: u64, ino: u64) -> Option<&'static CStr> {
    // SAFETY: g_known is populated at exec and only read afterwards.
    unsafe {
        let n = *g_nknown.get();
        let known = &*g_known.get();
        for entry in &known[..n] {
            if (entry.dev as u32) == (dev as u32) && entry.ino == ino {
                return Some(cbuf(&entry.path));
            }
        }
    }
    None
}

// ---- shared cache mapping ------------------------------------------------------------------------------------------

static g_found_cache_dir: Global<Option<&'static CStr>> = Global::new(None);

// Resolve the directory once. Keep the guest path for resolving individual
// files so an absolute link never gets interpreted relative to the host's /.
struct CacheDir {
    host: [u8; path::kMax],
    guest: [u8; path::kMax],
}

impl CacheDir {
    fn resolve(dir: &CStr) -> Option<Self> {
        let mut d = Self { host: [0; path::kMax], guest: [0; path::kMax] };
        (path::resolve(dir, true, &mut d.host, Some(&mut d.guest), None) == 0).then_some(d)
    }

    fn resolve_file(&self, name: &CStr, host: &mut [u8; path::kMax]) -> bool {
        path::resolve(name, true, host, None, Some(cbuf(&self.guest))) == 0
    }
}

/// The guest directory of the firmware's shared cache (the OS cryptex's, or the System
/// volume's where the firmware has no cryptex).
pub fn shared_cache_dir() -> &'static CStr {
    // iOS keeps the cache in the OS cryptex; watchOS keeps it on System; macOS uses System/Library/dyld.
    const kDirs: [&CStr; 4] = [
        c"/System/Cryptexes/OS/System/Library/Caches/com.apple.dyld",
        c"/System/Cryptexes/OS/System/Library/dyld",
        c"/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld",
        c"/System/Library/Caches/com.apple.dyld",
    ];
    // SAFETY: cached once at start-up/first exec, matching C++ static local.
    unsafe {
        if let Some(found) = *g_found_cache_dir.get() {
            return found;
        }
        for d in kDirs {
            let Some(dir) = CacheDir::resolve(d) else { continue };
            let mut host = [0u8; path::kMax];
            if dir.resolve_file(kCacheFile, &mut host) && libc::access(host.as_ptr().cast(), libc::R_OK) == 0 {
                *g_found_cache_dir.get() = Some(d);
                return d;
            }
        }
        *g_found_cache_dir.get() = Some(kDirs[0]);
        kDirs[0]
    }
}

/// Maps every subcache found in the guest directory with the cache (resolved under the
/// root). Fatal on failure.
pub fn map_shared_cache(guest_dir: &CStr) {
    // SAFETY: single-threaded exec/startup cache reset.
    unsafe {
        *g_nknown.get() = 0;
        *g_cache.get() = SharedCache::new();
        *g_nwr_files.get() = 0;
        *g_nwr_maps.get() = 0;
        *g_nro_ranges.get() = 0;
        *g_cache_ready.get() = false;
        *g_cache_overflow.get() = false;
        copy_cstr(&mut *g_cache_dir.get(), guest_dir.to_bytes());
    }
    let Some(dir) = CacheDir::resolve(guest_dir) else {
        fatal!("cache dir %s", guest_dir.as_ptr());
    };
    let host = cbuf(&dir.host);
    // SAFETY: host is NUL-terminated by path::resolve.
    let d = unsafe { libc::opendir(host.as_ptr()) };
    if d.is_null() {
        fatal!("cache dir %s: %s", host.as_ptr(), errstr());
    }
    let mut main_path = [0u8; path::kMax];
    if !dir.resolve_file(kCacheFile, &mut main_path) {
        fatal!("cannot resolve %s/%s", guest_dir.as_ptr(), kCacheFile.as_ptr());
    }
    map_cache_file(cbuf(&main_path), true);
    // SAFETY: single-threaded read after map_cache_file.
    if unsafe { (*g_cache.get()).base } == 0 {
        fatal!("no shared cache at %s", main_path.as_ptr().cast::<c_char>());
    }
    loop {
        // SAFETY: d is an open DIR* owned by this function.
        let e = unsafe { libc::readdir(d) };
        if e.is_null() {
            break;
        }
        // SAFETY: d_name is NUL-terminated inside dirent.
        let d_name = unsafe { CStr::from_ptr((*e).d_name.as_ptr()) };
        if !is_cache_file(d_name.to_bytes()) || d_name == kCacheFile {
            continue;
        }
        let mut p = [0u8; path::kMax];
        if !dir.resolve_file(d_name, &mut p) {
            fatal!("cannot resolve %s/%s", guest_dir.as_ptr(), d_name.as_ptr());
        }
        map_cache_file(cbuf(&p), false);
    }
    // SAFETY: closes DIR* owned by this function.
    unsafe { libc::closedir(d) };
    if gpu::present() {
        // An iPad's QuartzCore is the phone's, at the phone's addresses (restore_metal_compositor
        // looks before it writes). macOS has no CPU-only QuartzCore patches to undo.
        if identity::ios() {
            restore_metal_compositor();
        } else if !identity::mac() {
            restore_replaced_words(host);
        }
    }
    patch_shared_cache_fast_svc();
    make_dynamic_region(guest_dir);
    // SAFETY: single-threaded cache finalization sorts and merges RO ranges.
    let (cache, nro, nwr_maps, nwr_files) = unsafe {
        let cache = *g_cache.get();
        if cache.dynamic_offset != 0 && cache.dynamic_size != 0 {
            let daddr = cache.base + cache.dynamic_offset;
            let dlen = vm::round_up(cache.dynamic_size);
            let nro_ranges = &mut *g_nro_ranges.get();
            if (daddr & (vm::kPage - 1)) == 0 && *nro_ranges < kMaxRoRanges {
                (&mut *g_ro_ranges.get())[*nro_ranges] = vm::Range { lo: daddr, hi: daddr + dlen };
                *nro_ranges += 1;
            } else {
                *g_cache_overflow.get() = true;
            }
        }
        if !*g_cache_overflow.get() && *g_nro_ranges.get() > 0 {
            let ro_ranges = &mut *g_ro_ranges.get();
            let nro = *g_nro_ranges.get();
            ro_ranges[..nro].sort_unstable_by_key(|r| r.lo);
            let mut merged = 0usize;
            for i in 0..nro {
                if merged > 0 && ro_ranges[i].lo <= ro_ranges[merged - 1].hi {
                    if ro_ranges[i].hi > ro_ranges[merged - 1].hi {
                        ro_ranges[merged - 1].hi = ro_ranges[i].hi;
                    }
                } else {
                    ro_ranges[merged] = ro_ranges[i];
                    merged += 1;
                }
            }
            *g_nro_ranges.get() = merged;
            let nwr_maps = *g_nwr_maps.get();
            let wr_maps = &*g_wr_maps.get();
            let mut overlap = false;
            'outer: for m in &wr_maps[..nwr_maps] {
                let mlo = m.addr;
                let mhi = mlo + vm::round_up(m.size);
                for r in &ro_ranges[..merged] {
                    if mlo < r.hi && r.lo < mhi {
                        overlap = true;
                        break 'outer;
                    }
                }
            }
            if !overlap {
                vm::set_ro_cache_ranges(&ro_ranges[..merged]);
                *g_cache_ready.get() = true;
            }
        }
        (cache, *g_nro_ranges.get(), *g_nwr_maps.get(), *g_nwr_files.get())
    };
    ilog!(
        kLoad,
        "shared cache base %#llx size %#llx dyld %#llx entry %#llx (ro %d ranges, wr %d maps/%d files)",
        cache.base as c_ulonglong,
        cache.size as c_ulonglong,
        cache.dyld_mh as c_ulonglong,
        cache.dyld_entry as c_ulonglong,
        nro as c_int,
        nwr_maps as c_int,
        nwr_files as c_int
    );
}

/// Resets guest VM and prepares the shared cache for a fresh exec: when this process
/// inherited pristine read-only/RX shared cache mappings, keeps them intact and only
/// remaps the writable subcache data segments; otherwise performs a full vm::reset +
/// map_shared_cache.
pub fn reset_and_map_shared_cache(guest_dir: &CStr) {
    // SAFETY: single-threaded exec path reads cache reuse metadata.
    let can_reuse = unsafe { *g_cache_ready.get() && !vm::ro_cache_dirty() && guest_dir == cbuf(&*g_cache_dir.get()) };
    if can_reuse {
        // SAFETY: single-threaded exec path keeps RO ranges and remaps writable subcache segments.
        let (nro, nwr_maps, nwr_files, cache) =
            unsafe { (*g_nro_ranges.get(), *g_nwr_maps.get(), *g_nwr_files.get(), *g_cache.get()) };
        let ro_ranges = unsafe { &(&*g_ro_ranges.get())[..nro] };
        vm::reset_keeping(ro_ranges);
        unsafe { *g_nknown.get() = 0 };
        register_file(cache.dev, cache.ino, cache_guest_path());
        let wr_files = unsafe { &*g_wr_files.get() };
        let wr_maps = unsafe { &*g_wr_maps.get() };
        for (f, wr_file) in wr_files[..nwr_files].iter().enumerate() {
            // SAFETY: wr_file is a NUL-terminated host path saved by map_cache_file.
            let fd = unsafe { libc::open(wr_file.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC) };
            if fd < 0 {
                fatal!("open %s: %s", wr_file.as_ptr().cast::<c_char>(), errstr());
            }
            for wm in &wr_maps[..nwr_maps] {
                if wm.file_idx != f {
                    continue;
                }
                // SAFETY: wm.addr..wm.addr+wm.size was verified in map_cache_file.
                let r = unsafe {
                    libc::mmap(
                        wm.addr as *mut c_void,
                        wm.size as usize,
                        to_host_prot(wm.init_prot),
                        libc::MAP_PRIVATE | libc::MAP_FIXED,
                        fd,
                        wm.file_off as libc::off_t,
                    )
                };
                if r == libc::MAP_FAILED {
                    fatal!("remap %s @%#llx: %s", wr_file.as_ptr().cast::<c_char>(), wm.addr as c_ulonglong, errstr());
                }
                vm::mark(wm.addr, wm.size, true);
            }
            // SAFETY: closes fd owned by this loop iteration.
            unsafe { libc::close(fd) };
        }
        ilog!(
            kLoad,
            "shared cache reused (%d ro ranges kept, %d wr maps from %d files)",
            nro as c_int,
            nwr_maps as c_int,
            nwr_files as c_int
        );
        return;
    }
    vm::reset();
    vm::clear_ro_cache_dirty();
    map_shared_cache(guest_dir);
}

// ---- instruction rewriting & Mach-O loading ------------------------------------------------------------------------

/// Rewrites `mrs xN, tpidrro_el0` to `mov xN, x18` in a writable code range.
pub fn rewrite_tpidrro(addr: u64, len: u64) {
    // mrs xN, tpidrro_el0 -> mov xN, x18 (guest thread pointer lives in x18);
    // mrs xN, tpidr_el0   -> mov xN, xzr (guest CPU 0; TPIDR_EL0 holds ThreadHost*).
    let w = addr as *mut u32;
    let n = (len / 4) as usize;
    let mut hits = 0u64;
    // SAFETY: caller supplies a writable code range [addr, addr + len) aligned for 32-bit ARM64 instructions.
    unsafe {
        for i in 0..n {
            let insn = *w.add(i);
            if (insn & 0xFFFFFFE0) == 0xD53BD060 {
                *w.add(i) = 0xAA1203E0 | (insn & 31);
                hits += 1;
            } else if (insn & kMrsTpidrMask) == kMrsTpidrEl0 {
                *w.add(i) = kMovFromXzr | (insn & 31);
                hits += 1;
            }
        }
    }
    if hits != 0 {
        clear_cache(addr, addr + len);
        ilog!(kLoad, "rewrote %llu tpidr reads at %#llx", hits as c_ulonglong, addr as c_ulonglong);
    }
}

// Read the same thin or universal Mach-O slice for preflight and exec, without mapping it.
fn macho_header(fd: c_int, guest_path: &CStr, filetype: u32, file_size: u64) -> Option<(u64, u64, macho::Header)> {
    let mut base: u64 = 0;
    let mut limit = file_size;
    let mut fat = [0u8; 8];
    // SAFETY: reads up to 8 bytes from open fd.
    if unsafe { libc::pread(fd, fat.as_mut_ptr().cast(), 8, 0) } == 8 {
        let magic = be32(&fat);
        if magic == 0xCAFEBABE || magic == 0xCAFEBABF {
            let wide = magic == 0xCAFEBABF;
            let n = be32(&fat[4..]);
            let entsize: usize = if wide { 32 } else { 20 };
            let mut arch = [0u8; 32];
            let mut found = false;
            // Universal Mac binaries can carry both arm64 and arm64e. Keep the first
            // usable arm64 slice as a fallback while looking for the native arm64e one.
            for i in 0..n {
                // SAFETY: reads fat_arch/fat_arch_64 entry into arch (entsize <= 32).
                let rn = unsafe {
                    libc::pread(fd, arch.as_mut_ptr().cast(), entsize, 8 + (i as i64 * entsize as i64) as libc::off_t)
                };
                if rn != entsize as isize {
                    break;
                }
                if be32(&arch[0..]) != 0x0100000C {
                    continue;
                }
                let off = if wide { be64(&arch[8..]) } else { u64::from(be32(&arch[8..])) };
                let size = if wide { be64(&arch[16..]) } else { u64::from(be32(&arch[12..])) };
                let arm64e = (be32(&arch[4..]) & 0x00ffffff) == 2;
                if (!found || arm64e) && off <= file_size && size <= file_size - off {
                    base = off;
                    limit = size;
                    found = true;
                    if arm64e || !identity::mac() {
                        break;
                    }
                }
            }
            if !found {
                return None;
            }
            ilog!(
                kLoad,
                "fat %s: slice at %#llx+%#llx",
                guest_path.as_ptr(),
                base as c_ulonglong,
                limit as c_ulonglong
            );
        }
    }
    let mut hdr = [0u8; macho::kHeaderSize as usize];
    if limit < u64::from(macho::kHeaderSize)
        || unsafe { libc::pread(fd, hdr.as_mut_ptr().cast(), hdr.len(), base as libc::off_t) } != hdr.len() as isize
    {
        return None;
    }
    let header = macho::parse_header(&hdr);
    if header.magic != macho::kMagic64 || header.cputype != macho::kCpuTypeArm64 || header.filetype != filetype {
        return None;
    }
    macho::commands_in_file(header.sizeofcmds, limit).then_some((base, limit, header))
}

fn map_macho(guest_path: &CStr, filetype: u32, out: &mut Image) -> c_int {
    let mut host = [0u8; path::kMax];
    let e = path::resolve(guest_path, true, &mut host, None, None);
    if e != 0 {
        return e;
    }
    // SAFETY: host is NUL-terminated by path::resolve.
    let fd = unsafe { libc::open(host.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return darwin::err(errno());
    }
    // SAFETY: plain fstat on open fd.
    let st = unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        libc::fstat(fd, &mut st);
        st
    };
    let Some((base, limit, header)) = macho_header(fd, guest_path, filetype, st.st_size.max(0) as u64) else {
        unsafe { libc::close(fd) };
        return 8; // ENOEXEC
    };
    // The header states the command table's size; it has to be in the slice, and the
    // commands inside it (XNU checks both before it reads any command).
    let ncmds = header.ncmds;
    let sizeofcmds = header.sizeofcmds;
    let mut cmds = vec![0u8; sizeofcmds as usize];
    // SAFETY: reads sizeofcmds bytes into cmds.
    let rn = unsafe {
        libc::pread(
            fd,
            cmds.as_mut_ptr().cast(),
            sizeofcmds as usize,
            (base + u64::from(macho::kHeaderSize)) as libc::off_t,
        )
    };
    if rn != sizeofcmds as isize {
        unsafe { libc::close(fd) };
        return 8;
    }
    let mut mh: u64 = 0;
    let mut entry: u64 = 0;
    let mut platform: u32 = 2;
    // SAFETY: plain sysconf query.
    let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    // dyld is linked at 0: slide it to a free range above the executable, as XNU does.
    let mut slide: u64 = 0;
    let mut dyld_tramp: u64 = 0;
    if filetype == 7 {
        let mut total: u64 = 0;
        let mut off: u32 = 0;
        for _ in 0..ncmds {
            let mut cmd = 0u32;
            let size = macho::command_at(&cmds, sizeofcmds, off, &mut cmd);
            if size == 0 {
                unsafe { libc::close(fd) };
                return 8;
            }
            if cmd == 0x19 {
                // LC_SEGMENT_64
                if size < 72 {
                    // sizeof(segment_command_64)
                    unsafe { libc::close(fd) };
                    return 8;
                }
                let c = &cmds[off as usize..];
                let end = rd_u64(&c[24..]).wrapping_add(rd_u64(&c[32..]));
                if end > total {
                    total = end;
                }
            }
            off += size;
        }
        let aligned_total = vm::round_up(total);
        slide = vm::allocate(aligned_total + vm::kPage, 0x104000000, vm::kPage);
        if slide == 0 {
            unsafe { libc::close(fd) };
            return 12;
        }
        dyld_tramp = slide + aligned_total;
    }
    let mut off: u32 = 0;
    for _ in 0..ncmds {
        let mut cmd = 0u32;
        let size = macho::command_at(&cmds, sizeofcmds, off, &mut cmd);
        if size == 0 {
            unsafe { libc::close(fd) };
            return 8;
        }
        let c = &cmds[off as usize..];
        if cmd == 0x32 && size >= 12 {
            // LC_BUILD_VERSION
            platform = rd_u32(&c[8..]);
        }
        if cmd == 0x5 && size >= 16 + 34 * 8 && rd_u32(&c[8..]) == 6 {
            // LC_UNIXTHREAD: flavor, count, ARM_THREAD_STATE64
            entry = rd_u64(&c[16 + 32 * 8..]).wrapping_add(slide); // pc after x0..x28, fp, lr, sp
        }
        if cmd == 0x19 {
            // LC_SEGMENT_64
            if size < 72 {
                // sizeof(segment_command_64)
                unsafe { libc::close(fd) };
                return 8;
            }
            let mut name = [0u8; 17];
            name[..16].copy_from_slice(&c[8..24]);
            let vmaddr = rd_u64(&c[24..]).wrapping_add(slide);
            let vmsize = rd_u64(&c[32..]);
            let fileoff = rd_u64(&c[40..]);
            let filesize = rd_u64(&c[48..]);
            let initprot = rd_u32(&c[60..]);
            if vmsize != 0 && vmaddr >= vm::kGuestLo {
                if !vm::range_in_guest(vmaddr, vmsize) {
                    unsafe { libc::close(fd) };
                    return 8;
                }
                let mut mapped: u64 = 0;
                if filesize != 0 {
                    if base != 0 && (fileoff > limit || filesize > limit - fileoff) {
                        unsafe { libc::close(fd) };
                        return 8;
                    }
                    mapped = (filesize.wrapping_add(host_page - 1)) & !(host_page - 1);
                    let prot = to_host_prot(initprot) | if initprot != 0 { libc::PROT_READ } else { 0 };
                    // SAFETY: vmaddr..vmaddr+vmsize is verified inside the reserved guest range.
                    let r = unsafe {
                        libc::mmap(
                            vmaddr as *mut c_void,
                            mapped as usize,
                            prot | libc::PROT_WRITE,
                            libc::MAP_PRIVATE | libc::MAP_FIXED,
                            fd,
                            (base + fileoff) as libc::off_t,
                        )
                    };
                    if r == libc::MAP_FAILED {
                        let err = darwin::err(errno());
                        unsafe { libc::close(fd) };
                        return err;
                    }
                    if mapped > filesize {
                        // SAFETY: tail of the final host page mapped writable above.
                        unsafe {
                            ptr::write_bytes((vmaddr + filesize) as *mut u8, 0, (mapped - filesize) as usize);
                        }
                    }
                    if (initprot & 4) != 0 {
                        rewrite_tpidrro(vmaddr, filesize);
                        if filetype == 7 && dyld_tramp != 0 {
                            // Rewrite standalone /usr/lib/dyld's svc #0x80 sites to the adjacent trampoline page.
                            let w = vmaddr as *mut u32;
                            let nw = filesize / 4;
                            let mut sites: Vec<u64> = Vec::new();
                            for k in 0..nw.saturating_sub(1) {
                                // SAFETY: vmaddr..vmaddr+filesize is mapped writable above.
                                if unsafe { *w.add(k as usize) == kSvcInsn && is_safe_svc_next(*w.add(k as usize + 1)) }
                                {
                                    sites.push(vmaddr + k * 4);
                                }
                            }
                            const kMaxOnePage: usize = ((vm::kPage - 0x20) / 24) as usize;
                            if !sites.is_empty()
                                && sites.len() <= kMaxOnePage
                                && emit_svc_trampoline(dyld_tramp, vm::kPage, &sites)
                            {
                                for (k, &site) in sites.iter().enumerate() {
                                    let mut b_insn = 0u32;
                                    if encode_b(site, dyld_tramp + 0x20 + k as u64 * 16, &mut b_insn) {
                                        // SAFETY: site is an aligned instruction in the writable text mapping.
                                        unsafe { *(site as *mut u32) = b_insn };
                                    }
                                }
                                clear_cache(vmaddr, vmaddr + filesize);
                                ilog!(
                                    kLoad,
                                    "fast-svc: patched %zu svc sites in dyld @%#llx",
                                    sites.len(),
                                    dyld_tramp as c_ulonglong
                                );
                                dyld_tramp = 0; // consumed
                            }
                        }
                    }
                    // SAFETY: restores the segment's target protection.
                    unsafe { libc::mprotect(r, mapped as usize, prot) };
                    if fileoff == 0 {
                        mh = vmaddr;
                    }
                }
                if vmsize > mapped {
                    // SAFETY: maps zero-fill tail of the segment within the verified guest range.
                    let r = unsafe {
                        libc::mmap(
                            (vmaddr + mapped) as *mut c_void,
                            (vmsize - mapped) as usize,
                            to_host_prot(initprot),
                            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                            -1,
                            0,
                        )
                    };
                    if r == libc::MAP_FAILED {
                        let err = darwin::err(errno());
                        unsafe { libc::close(fd) };
                        return err;
                    }
                }
                vm::mark(vmaddr, vmsize, true);
                ilog!(
                    kLoad,
                    "exe %s %#llx+%#llx prot %u",
                    name.as_ptr().cast::<c_char>(),
                    vmaddr as c_ulonglong,
                    vmsize as c_ulonglong,
                    initprot
                );
            }
        }
        off += size;
    }
    // SAFETY: closes fd owned by this function.
    unsafe { libc::close(fd) };
    if mh == 0 {
        return 8;
    }
    out.mh = mh;
    out.entry = entry;
    out.platform = platform;
    if filetype == 2 && platform != 0 {
        g_platform.store(platform, Ordering::Relaxed);
    }
    let dev = trap::volume_dev(cbuf(&host)) as u32;
    register_file(u64::from(dev), st.st_ino as u64, guest_path);
    out.dev = u64::from(dev);
    out.ino = st.st_ino as u64;
    0
}

/// Maps a thin or fat arm64/arm64e MH_EXECUTE. Returns 0 or a Darwin errno.
pub fn map_executable(guest_path: &CStr, out: &mut Image) -> c_int {
    map_macho(guest_path, 2, out)
}

/// Maps /usr/lib/dyld (MH_DYLINKER) at a slide. Returns 0 or a Darwin errno.
pub fn map_dylinker(guest_path: &CStr, out: &mut Image) -> c_int {
    map_macho(guest_path, 7, out)
}

// ---- initial stack (KernelArgs) ------------------------------------------------------------------------------------

/// Allocates the main thread's stack and writes KernelArgs:
///   [mh] [argc] argv... 0 envp... 0 apple... 0
/// Returns the initial sp. argv and envp are null-terminated arrays of C strings.
#[allow(clippy::too_many_arguments)]
pub fn build_stack(
    exe: &Image,
    guest_path: &CStr,
    argc: c_int,
    argv: *const *const c_char,
    envp: *const *const c_char,
    stack_lo: &mut u64,
    stack_hi: &mut u64,
    main_thread_port: u32,
) -> u64 {
    // iOS: a 1 MiB main stack just below the shared region's neighbourhood; we take 8 MiB.
    const kSize: u64 = 8 << 20;
    const kTop: u64 = 0x170000000;
    let lo = kTop - kSize;
    if !vm::is_free(lo - vm::kPage, kSize + vm::kPage) {
        fatal!("stack range taken");
    }
    vm::mark(lo - vm::kPage, kSize + vm::kPage, true); // guard page stays PROT_NONE
                                                       // SAFETY: maps the reserved guest stack range.
    let mapped = unsafe {
        libc::mmap(
            lo as *mut c_void,
            kSize as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        fatal!("stack: %s", errstr());
    }
    *stack_lo = lo;
    *stack_hi = kTop;

    // SAFETY: fills random entropy, formats apple[] strings, and writes KernelArgs into the mapped stack.
    unsafe {
        let mut rnd = [0u64; 6];
        libc::syscall(libc::SYS_getrandom, rnd.as_mut_ptr(), core::mem::size_of_val(&rnd), 0u32);
        let mut exec_apple = [0u8; path::kMax + 32];
        libc::snprintf(
            exec_apple.as_mut_ptr().cast(),
            exec_apple.len(),
            c"executable_path=%s".as_ptr(),
            guest_path.as_ptr(),
        );
        let cache = *g_cache.get();
        let mut apple = [[0u8; 160]; 12];
        let mut napple = 0usize;
        libc::snprintf(apple[napple].as_mut_ptr().cast(), 160, c"ptr_munge=0x%llx".as_ptr(), rnd[0] as c_ulonglong);
        napple += 1;
        libc::snprintf(
            apple[napple].as_mut_ptr().cast(),
            160,
            c"main_stack=0x%llx,0x%llx,0x%llx,0x%llx".as_ptr(),
            kTop as c_ulonglong,
            kSize as c_ulonglong,
            lo as c_ulonglong,
            0u64 as c_ulonglong,
        );
        napple += 1;
        libc::snprintf(
            apple[napple].as_mut_ptr().cast(),
            160,
            c"executable_file=0x%llx,0x%llx".as_ptr(),
            exe.dev as c_ulonglong,
            exe.ino as c_ulonglong,
        );
        napple += 1;
        libc::snprintf(
            apple[napple].as_mut_ptr().cast(),
            160,
            c"dyld_file=0x%llx,0x%llx".as_ptr(),
            cache.dev as c_ulonglong,
            cache.ino as c_ulonglong,
        );
        napple += 1;
        libc::snprintf(
            apple[napple].as_mut_ptr().cast(),
            160,
            c"executable_cdhash=%040llx".as_ptr(),
            0u64 as c_ulonglong,
        );
        napple += 1;
        libc::snprintf(
            apple[napple].as_mut_ptr().cast(),
            160,
            c"executable_boothash=%040llx".as_ptr(),
            0u64 as c_ulonglong,
        );
        napple += 1;
        libc::snprintf(apple[napple].as_mut_ptr().cast(), 160, c"arm64e_abi=os".as_ptr());
        napple += 1;
        libc::snprintf(apple[napple].as_mut_ptr().cast(), 160, c"th_port=0x%x".as_ptr(), main_thread_port);
        napple += 1;
        libc::snprintf(
            apple[napple].as_mut_ptr().cast(),
            160,
            c"stack_guard=0x%llx".as_ptr(),
            (rnd[1] & !0xFFu64) as c_ulonglong,
        );
        napple += 1;
        libc::snprintf(
            apple[napple].as_mut_ptr().cast(),
            160,
            c"malloc_entropy=0x%llx,0x%llx".as_ptr(),
            rnd[2] as c_ulonglong,
            rnd[3] as c_ulonglong,
        );
        napple += 1;

        let mut nenv = 0usize;
        if !envp.is_null() {
            while !(*envp.add(nenv)).is_null() {
                nenv += 1;
            }
        }

        // Strings at the top, then the pointer block below them.
        let mut sp = kTop;
        let mut push_str = |s: *const c_char| -> u64 {
            let n = libc::strlen(s) + 1;
            sp -= n as u64;
            ptr::copy_nonoverlapping(s.cast::<u8>(), sp as *mut u8, n);
            sp
        };
        let argc_usize = argc.max(0) as usize;
        let mut ptrs: Vec<u64> = Vec::with_capacity(argc_usize + nenv + napple + 8);
        ptrs.push(exe.mh);
        ptrs.push(argc as u64);
        for i in 0..argc_usize {
            ptrs.push(push_str(*argv.add(i)));
        }
        ptrs.push(0);
        for i in 0..nenv {
            ptrs.push(push_str(*envp.add(i)));
        }
        ptrs.push(0);
        ptrs.push(push_str(exec_apple.as_ptr().cast()));
        for entry in &apple[..napple] {
            ptrs.push(push_str(entry.as_ptr().cast()));
        }
        ptrs.push(0);
        sp &= !15u64;
        sp -= (ptrs.len() * 8) as u64;
        sp &= !15u64;
        ptr::copy_nonoverlapping(ptrs.as_ptr().cast::<u8>(), sp as *mut u8, ptrs.len() * 8);
        sp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_file_filter() {
        assert!(is_cache_file(b"dyld_shared_cache_arm64e"));
        assert!(is_cache_file(b"dyld_shared_cache_arm64e.01"));
        assert!(is_cache_file(b"dyld_shared_cache_arm64e.01.dylddata"));
        assert!(!is_cache_file(b"dyld_shared_cache_arm64e.atlas"));
        assert!(!is_cache_file(b"dyld_shared_cache_arm64e.symbols"));
        assert!(!is_cache_file(b"dyld_shared_cache_arm64e.map"));
        assert!(!is_cache_file(b"dyld_shared_cache_arm64e.json"));
        assert!(!is_cache_file(b"other_file"));
    }

    #[test]
    fn branch_and_svc_helpers() {
        let mut insn = 0u32;
        assert!(encode_b(0x180000000, 0x180000010, &mut insn));
        assert_eq!(insn, 0x14000004);
        assert!(encode_b(0x180000010, 0x180000000, &mut insn));
        assert_eq!(insn, 0x17FFFFFC);
        assert!(!encode_b(0x180000000, 0x180000002, &mut insn));
        assert!(!encode_b(0x180000000, 0x188000000, &mut insn));
        assert!(is_safe_svc_next(0xD65F03C0));
        assert!(is_safe_svc_next(0xD65F0FFF));
        assert!(is_safe_svc_next(0xD65F0BFF));
        assert!(is_safe_svc_next(0x54000043));
        assert!(is_safe_svc_next(0x54000042));
        assert!(!is_safe_svc_next(0xD503201F));
    }

    #[test]
    fn rewrite_tpidr_instructions() {
        let mut code = [
            0xD53BD060u32 | 8, // mrs x8, tpidrro_el0 -> mov x8, x18
            0xD53BD040u32 | 9, // mrs x9, tpidr_el0   -> mov x9, xzr
            0xD503201Fu32,     // nop
        ];
        rewrite_tpidrro(code.as_mut_ptr() as u64, core::mem::size_of_val(&code) as u64);
        assert_eq!(code[0], 0xAA1203E0 | 8);
        assert_eq!(code[1], 0xAA1F03E0 | 9);
        assert_eq!(code[2], 0xD503201F);
    }

    #[test]
    fn known_files_roundtrip() {
        unsafe { *g_nknown.get() = 0 };
        register_file(0x1_0000_0001, 42, c"/usr/lib/dyld");
        assert_eq!(known_path(0x0000_0001, 42), Some(c"/usr/lib/dyld"));
        assert_eq!(known_path(0x0000_0001, 43), None);
    }
}
