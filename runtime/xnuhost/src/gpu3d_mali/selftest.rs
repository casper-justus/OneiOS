// SPDX-License-Identifier: MIT
//! The Mali renderer's start-time self-test (what `gpuctl mali` and xnuhost's switch run): probe the device,
//! make a context and its shmem, ask GET_PARAM, make a BO, and run one WRITE_VALUE job in it, fenced. Each
//! step names itself in the log; the first failure stops it (the renderer is then not offered).
#![allow(clippy::undocumented_unsafe_blocks)]

use super::uapi::ccmd;
use super::Probe;
use crate::gpu3d::{
    Entry, LogFn, BLOB_FLAG_GUEST_HANDLE, BLOB_FLAG_MAPPABLE, BLOB_HOST3D, BLOB_HOST3D_GUEST, CAPSET_DRM,
};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use xh_core::bytes::le;

type RetireSlot = (Mutex<Option<(u32, u32, u64)>>, Condvar);

const BO_SIZE: u64 = 8192;
const BO_OFF: u64 = 0x10000;
const PHYS: u64 = 0x8000_0000;
const MAGIC: u64 = 0xfeed_face_cafe_beef;
const PANFROST_JD_REQ_FS: u32 = 0x01;
const RAM_SIZE: usize = 16 << 20;
const POOL_OFF: u64 = 8 << 20;
const POOL_SIZE: u64 = 8 << 20;

fn fail(log: LogFn, what: &str, why: impl std::fmt::Display) -> String {
    log(0, &format!("gpu: self-test: FAIL at {what}: {why}"));
    format!("gpu: self-test: FAIL at the {what}: {why}")
}

fn pass(log: LogFn, what: String) {
    log(1, &format!("gpu: self-test: PASS {what}"));
}

/// A request word buffer for one ccmd (header + body), zero-padded to the request's length.
fn req(cmd: u32, seq: u32, rsp_off: u32, len: usize) -> Vec<u8> {
    let mut r = vec![0u8; len.max(16)];
    le::put_u32(&mut r, 0, cmd);
    le::put_u32(&mut r, 4, len as u32);
    le::put_u32(&mut r, 8, seq);
    le::put_u32(&mut r, 12, rsp_off);
    r
}

struct FakeRam {
    base: usize,
    _memfd: std::os::fd::OwnedFd,
}

impl FakeRam {
    fn at(&self, off: u64) -> *mut u8 {
        (self.base + off as usize) as *mut u8
    }
    fn read32(&self, off: u64) -> u32 {
        unsafe { std::ptr::read_volatile(self.at(off) as *const u32) }
    }
    fn read64(&self, off: u64) -> u64 {
        unsafe { std::ptr::read_volatile(self.at(off) as *const u64) }
    }
    /// The guest's response-length preset: respond() reads the length word the guest wrote at rsp_off.
    fn prime_rsp(&self, off: u64, len: u32) {
        unsafe { std::ptr::write_volatile(self.at(off) as *mut u32, len) };
    }
}

/// The full self-test. Err is the one line the switch prints after "failed".
pub fn run(log: LogFn) -> Result<(), String> {
    // 1. Probe: version, gpuprops, and the capset the guest will be offered.
    let probe: Probe = super::probe().map_err(|e| fail(log, "probe", e))?;
    log(
        1,
        &format!(
            "gpu: mali on {}: gpu_id 0x{:x} (product 0x{:x} revision 0x{:x}), capset 6 context 5 version 1.1.0, coherency mode {}; pool {} MiB; BOs in udmabufs of up to {} MiB",
            super::NODE,
            probe.gpu_id,
            probe.product,
            probe.revision,
            probe.coherency,
            POOL_SIZE >> 20,
            super::MAX_BO >> 20,
        ),
    );
    pass(log, "capset 6 context 5 version 1.1".to_owned());

    // The fake guest RAM (one memfd; the pool is its second half, as mem.rs lays out a session).
    let fd = unsafe { libc::memfd_create(c"xnuhost-selftest".as_ptr(), libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(fail(log, "memfd", std::io::Error::last_os_error()));
    }
    if unsafe { libc::ftruncate(fd, RAM_SIZE as _) } < 0 {
        return Err(fail(log, "ftruncate", std::io::Error::last_os_error()));
    }
    if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } < 0 {
        return Err(fail(log, "sealing the memfd", std::io::Error::last_os_error()));
    }
    let base = unsafe {
        libc::mmap(std::ptr::null_mut(), RAM_SIZE, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
    };
    if base == libc::MAP_FAILED {
        return Err(fail(log, "mmap", std::io::Error::last_os_error()));
    }
    let ram = FakeRam { base: base as usize, _memfd: unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) } };
    let g = super::open(
        ram._memfd.as_raw_fd(),
        PHYS,
        RAM_SIZE as u64,
        ram.base,
        ram.base + POOL_OFF as usize,
        PHYS + POOL_OFF,
        POOL_SIZE,
        log,
    )
    .map_err(|e| fail(log, "opening the renderer", e))?;

    // The retire sink: (ctx, ring, fence) of the first retirement, with its condvar.
    let retired: Arc<RetireSlot> = Arc::new((Mutex::new(None), Condvar::new()));
    {
        let retired = retired.clone();
        g.set_retire(Arc::new(move |ctx: u32, ring: u32, fence: u64| {
            let (lock, cv) = &*retired;
            let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some((ctx, ring, fence));
                cv.notify_all();
            }
        }));
    }

    // 2. A context and its response shmem in the pool.
    g.ctx_create(7, CAPSET_DRM, b"selftest").map_err(|e| fail(log, "ctx_create", e))?;
    log(1, "gpu: context 7 selftest: mali (kbase /dev/mali0)");
    g.create_blob(7, 100, BLOB_HOST3D, BLOB_FLAG_MAPPABLE, 1, 0x4000, &[])
        .map_err(|e| fail(log, "the shmem blob", e))?;
    pass(log, "context 7 + shmem (rsp_mem_offset 8)".to_owned());
    // The shmem is the pool's first allocation (past its guard), responses at +8 in it.
    let shmem = POOL_OFF + crate::gpu3d::POOL_GUARD + 8; // responses live at shmem+8

    // 3. GET_PARAM GPU_PROD_ID.
    {
        ram.prime_rsp(shmem + 0x100, 16);
        let mut r = req(ccmd::GET_PARAM, 2, 0x100, 24);
        le::put_u32(&mut r, ccmd::GET_PARAM_PARAM, 0); // DRM_PANFROST_PARAM_GPU_PROD_ID
        g.submit(7, &r).map_err(|e| fail(log, "GET_PARAM submit", e))?;
        let ret = ram.read32(shmem + 0x100 + ccmd::GET_PARAM_RSP_RET as u64);
        let value = ram.read64(shmem + 0x100 + ccmd::GET_PARAM_RSP_VALUE as u64);
        if ret != 0 || value != probe.product as u64 {
            return Err(fail(log, "GET_PARAM GPU_PROD_ID", format!("ret {ret}, value 0x{value:x}")));
        }
        pass(log, format!("GET_PARAM GPU_PROD_ID = 0x{value:x}"));
    }

    // 4. A BO over the fake RAM, its blob, and its GPU offset.
    g.create_blob(
        7,
        101,
        BLOB_HOST3D_GUEST,
        BLOB_FLAG_MAPPABLE | BLOB_FLAG_GUEST_HANDLE,
        55,
        BO_SIZE,
        &[Entry::new(PHYS + BO_OFF, BO_SIZE as u32)],
    )
    .map_err(|e| fail(log, "the BO blob", e))?;
    let gpu_va = {
        ram.prime_rsp(shmem + 0x100, 16);
        let mut r = req(ccmd::GET_BO_OFFSET, 3, 0x100, 24);
        le::put_u32(&mut r, ccmd::GET_BO_OFFSET_RES_ID, 101);
        g.submit(7, &r).map_err(|e| fail(log, "GET_BO_OFFSET submit", e))?;
        let ret = ram.read32(shmem + 0x100 + ccmd::GET_BO_OFFSET_RSP_RET as u64);
        let off = ram.read64(shmem + 0x100 + ccmd::GET_BO_OFFSET_RSP_OFFSET as u64);
        if ret != 0 || off == 0 {
            return Err(fail(log, "GET_BO_OFFSET", format!("ret {ret}, offset 0x{off:x}")));
        }
        off
    };
    pass(log, format!("CREATE_BO + blob, GET_BO_OFFSET 0x{gpu_va:x}"));

    // 5. A WRITE_VALUE job in the BO (target at BO+0x800), submitted with an FS requirement, fenced.
    // A standalone WRITE_VALUE atom occasionally ends DONE without writing on this kernel (the
    // device probes' atom-drop quirk; the JC is correct in RAM afterwards), and resubmitting the
    // identical JC drops again (a boot whose 5 identical retries all failed), so each retry uses a
    // fresh JC slot past the target word (BO+0x900, steps of 0x100) with the target cleared first.
    // 16 tries before the self-test calls the renderer broken.
    {
        let mut written = false;
        let mut last_word = 0u64;
        let mut tries = 0u64;
        for attempt in 0..16u64 {
            tries = attempt + 1;
            let fence = 41 + attempt;
            let jc_off = 0x900 + attempt * 0x100;
            let desc = ram.at(BO_OFF + jc_off);
            // SAFETY: inside the RAM mapping; the descriptor layout the device probes proved.
            unsafe {
                std::ptr::write_bytes(desc, 0, 128);
                std::ptr::write(ram.at(BO_OFF + 0x800) as *mut u64, 0);
                let w = desc as *mut u32;
                *w.add(4) = (2 << 1) | (1 << 16);
                std::ptr::copy_nonoverlapping(&(gpu_va + 0x800), desc.add(32) as *mut u64, 1);
                *w.add(10) = 7;
                std::ptr::write(desc.add(48) as *mut u64, MAGIC);
            }
            {
                let (lock, _) = &*retired;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            let mut r = req(ccmd::SUBMIT, 4 + attempt as u32, 0, 40);
            le::put_u64(&mut r, ccmd::SUBMIT_JC, gpu_va + jc_off);
            le::put_u32(&mut r, ccmd::SUBMIT_REQUIREMENTS, PANFROST_JD_REQ_FS);
            le::put_u32(&mut r, ccmd::SUBMIT_RES_COUNT, 1);
            le::put_u32(&mut r, ccmd::SUBMIT_PAYLOAD, 101);
            g.submit(7, &r).map_err(|e| fail(log, "SUBMIT submit", e))?;
            g.submit_fence(7, 0, fence).map_err(|e| fail(log, "submit_fence", e))?;
            let deadline = Instant::now() + Duration::from_secs(2);
            let got = {
                let (lock, cv) = &*retired;
                let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
                while slot.is_none() {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (s, _) = cv.wait_timeout(slot, deadline - now).unwrap_or_else(|e| e.into_inner());
                    slot = s;
                }
                *slot
            };
            if got != Some((7, 0, fence)) {
                return Err(fail(log, "the WRITE_VALUE fence", format!("retired {got:?}")));
            }
            last_word = ram.read64(BO_OFF + 0x800);
            if last_word == MAGIC {
                written = true;
                break;
            }
        }
        if !written {
            return Err(fail(
                log,
                "the WRITE_VALUE result",
                format!("0x{last_word:x} after {tries} tries, want 0x{MAGIC:x}"),
            ));
        }
        pass(
            log,
            if tries > 1 {
                format!("SUBMIT WRITE_VALUE (FS) fenced and written (attempt {tries})")
            } else {
                "SUBMIT WRITE_VALUE (FS) fenced and written".to_owned()
            },
        );
    }

    probe_imports(log);

    g.ctx_destroy(7);
    drop(g);
    Ok(())
}

/// Import-placement probe (lasting diagnostic; `gpuctl mali` on the phone, no session):
/// which single-udmabuf sizes the kernel accepts in this domain, and where successive
/// 16 MiB cookie mmaps land. Multi-chunk BO imports depend on that placement being
/// adjacent; when large udmabufs refuse ENOMEM the chunks halve to 16 MiB and the
/// placement gaps refuse every submit naming the BO (measured on the SM-A175F).
/// Results are logged, never fail the self-test.
fn probe_imports(log: LogFn) {
    use std::os::fd::AsRawFd;

    // SAFETY: plain syscalls; the fd is owned below and closed on drop.
    let fd = unsafe { libc::memfd_create(c"gpuctl-probe".as_ptr(), libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        log(1, &format!("gpu: self-test: probe: memfd_create: {}", std::io::Error::last_os_error()));
        return;
    }
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let total: u64 = 256 << 20;
    // SAFETY: ftruncate on our own memfd.
    if unsafe { libc::ftruncate(fd.as_raw_fd(), total as libc::off_t) } != 0 {
        log(1, &format!("gpu: self-test: probe: ftruncate: {}", std::io::Error::last_os_error()));
        return;
    }
    // Fault every page in first (the renderer's RAM memfd is prefaulted+locked; a
    // sparse memfd's untouched pages make MEM_IMPORT pinning fail differently).
    // SAFETY: a private RW map of our own memfd, unmapped before returning.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            total as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if map == libc::MAP_FAILED {
        log(1, &format!("gpu: self-test: probe: mmap: {}", std::io::Error::last_os_error()));
        return;
    }
    let map = map as *mut u8;
    for off in (0..total).step_by(4096) {
        // SAFETY: inside the map just made, one volatile byte per page.
        unsafe { std::ptr::write_volatile(map.add(off as usize), 1) };
    }
    // SAFETY: the mapping made above, of the same size.
    unsafe { libc::munmap(map as *mut libc::c_void, total as usize) };
    // udmabuf_create_list refuses an unsealed memfd (EINVAL): seal shrink+grow like the RAM memfd.
    // SAFETY: F_ADD_SEALS on our own just-created memfd, this fd only.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW) } != 0 {
        log(1, &format!("gpu: self-test: probe: F_ADD_SEALS: {}", std::io::Error::last_os_error()));
        return;
    }
    for mib in [4u64, 16, 32, 64, 128, 256] {
        let bytes = mib << 20;
        match crate::gpu3d::udmabufs_at(fd.as_raw_fd(), 0, total, &[Entry::new(0, bytes as u32)], bytes, 1 << 20) {
            Ok(chunks) => log(1, &format!("gpu: self-test: probe: udmabuf {mib} MiB ok ({} chunks)", chunks.len())),
            Err(e) => log(1, &format!("gpu: self-test: probe: udmabuf {mib} MiB: errno {}", e.0)),
        }
    }
    // Fragmented like a guest BO's entries (disjoint runs: contiguous ones would join
    // into a single run inside udmabufs_at). Sweep the run count: with list_limit
    // raised to 1M the kernel still refused 8192 runs of 16 KiB with ENOMEM
    // (measured), so the effective create_list bound is lower and names the chunk
    // shape a fragmented BO must take. Page-sized runs mirror a guest BO whose
    // iovecs are single pages.
    for (runs, run_bytes, stride) in [
        (256u64, 16384u64, 32768u64),
        (512, 16384, 32768),
        (1024, 16384, 32768),
        (2048, 16384, 32768),
        (4096, 16384, 32768),
        (8192, 16384, 32768),
        (4096, 4096, 8192),
        (16384, 4096, 8192),
        (32768, 4096, 8192),
    ] {
        let frag: Vec<Entry> = (0..runs).map(|i| Entry::new(i * stride, run_bytes as u32)).collect();
        let bytes = runs * run_bytes;
        match crate::gpu3d::udmabufs_at(fd.as_raw_fd(), 0, total, &frag, bytes, runs as u32) {
            Ok(chunks) => log(
                1,
                &format!(
                    "gpu: self-test: probe: udmabuf fragmented {runs} runs x {} KiB ok ({} chunks)",
                    run_bytes >> 10,
                    chunks.len()
                ),
            ),
            Err(e) => log(
                1,
                &format!(
                    "gpu: self-test: probe: udmabuf fragmented {runs} runs x {} KiB: errno {}",
                    run_bytes >> 10,
                    e.0
                ),
            ),
        }
    }
    let Ok(node) = super::open_node() else {
        log(1, "gpu: self-test: probe: open_node failed");
        return;
    };
    if super::kbase_init(node.as_raw_fd()).is_err() {
        log(1, "gpu: self-test: probe: kbase_init failed");
        return;
    }
    let flags = super::uapi::BASE_MEM_PROT_CPU_RD
        | super::uapi::BASE_MEM_PROT_CPU_WR
        | super::uapi::BASE_MEM_PROT_GPU_RD
        | super::uapi::BASE_MEM_PROT_GPU_WR
        | super::uapi::BASE_MEM_IMPORT_SHARED
        | super::uapi::BASE_MEM_COHERENT_SYSTEM;
    // (cookie, map ptr, size, chunk kept alive until cleanup below)
    let mut imported: Vec<(u64, usize, u64, crate::gpu3d::Chunk)> = Vec::new();
    for (off, mib) in [(0u64, 16u64), (16 << 20, 16), (192 << 20, 64)] {
        let bytes = mib << 20;
        let Ok(mut chunks) =
            crate::gpu3d::udmabufs_at(fd.as_raw_fd(), 0, total, &[Entry::new(off, bytes as u32)], bytes, 1 << 20)
        else {
            log(1, &format!("gpu: self-test: probe: udmabuf {mib} MiB at {off} refused"));
            continue;
        };
        let chunk = chunks.pop().expect("one chunk");
        let dmabuf = chunk.fd.as_raw_fd();
        let mut mi = super::uapi::KbaseMemImport::new_in(
            flags,
            (&dmabuf as *const _) as u64,
            super::uapi::BASE_MEM_IMPORT_TYPE_UMM,
        );
        if let Err(e) = super::uapi::call(node.as_raw_fd(), super::uapi::KBASE_IOCTL_MEM_IMPORT, &mut mi) {
            log(1, &format!("gpu: self-test: probe: MEM_IMPORT {mib} MiB at {off} failed: errno {}", e.0));
            continue;
        }
        let cookie = mi.out_gpu_va();
        // SAFETY: a shared map of the import at its cookie offset, unmapped below.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                node.as_raw_fd(),
                cookie as libc::off_t,
            )
        };
        let va = if p == libc::MAP_FAILED { cookie } else { p as u64 };
        log(
            1,
            &format!(
                "gpu: self-test: probe: import {mib} MiB at {off}: cookie {cookie:#x} va {va:#x} flags_out {:#x} va_pages {}",
                mi.out_flags(),
                mi.out_va_pages()
            ),
        );
        imported.push((cookie, if p == libc::MAP_FAILED { 0 } else { p as usize }, bytes, chunk));
    }
    for (cookie, ptr, bytes, _chunk) in imported {
        if ptr != 0 {
            // SAFETY: the mapping made above, of the same size.
            unsafe { libc::munmap(ptr as *mut u8 as *mut libc::c_void, bytes as usize) };
        }
        let mut fr = super::uapi::KbaseMemFree { gpu_addr: cookie };
        let _ = super::uapi::call(node.as_raw_fd(), super::uapi::KBASE_IOCTL_MEM_FREE, &mut fr);
    }
}
