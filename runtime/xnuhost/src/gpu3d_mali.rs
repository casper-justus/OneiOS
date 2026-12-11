// SPDX-License-Identifier: MIT
//! The Mali native context (virglrenderer's DRM capset 6, context type 5 = Panfrost) on the Galaxy A17's
//! Mali-G57 MC2 over kbase (/dev/mali0): the Panfrost ccmds (guest Mesa's vdrm) translated to kbase UMM imports
//! of guest pages (udmabufs of the RAM memfd) and JM job submits, with fences retired by a reader thread
//! polling the kbase fd for job-done events. Reconstructed from the device-proven protocol (docs/a175f.md).
pub mod selftest;
pub mod uapi;

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use xh_core::bytes::le;

use crate::gpu3d::{Chunk, Entry, Errno, Gpu3d, LogFn, Pages, Retire, CAPSET_DRM};
use uapi::*;

/// The kbase device node.
pub const NODE: &str = "/dev/mali0";
/// The largest BO one import carries here (the 64 MiB kernel cap; udmabufs never exceeds it).
const MAX_BO: u64 = 64 << 20;
/// The response header size in the shmem (style of the other renderers' RSP consts).
const RSP: usize = 8;
/// Panfrost GET_PARAM keys this renderer answers.
const PARAM_GPU_PROD_ID: u32 = 0;
const PARAM_SYSTEM_TIMESTAMP: u32 = 41;
const PARAM_SELECTED_COHERENCY: u32 = 44;
/// DRM_PANFROST_GPU_COHERENCY_NONE.
const COHERENCY_NONE: u32 = 31;

fn now_us() -> u64 {
    xh_core::time::monotonic_ns() / 1000
}

/// An error of the guest's command or of the kernel: one line, the first 64, then every 1000th.
macro_rules! err {
    ($s:expr, $($arg:tt)*) => {{
        let k = $s.errors.fetch_add(1, Ordering::Relaxed);
        if k < 64 || k % 1000 == 0 {
            ($s.log)(0, &format!($($arg)*));
        }
    }};
}

/// Raises the kernel's udmabuf run limit (1024 by default, reset at reboot) so a fragmented guest
/// BO imports as one chunk: a 1440x1568 render target arrives as ~2000 runs, and at 1024 the import
/// split into chunks the one-range MEM_IMPORT then refused. Best effort (sysfs, as root); the cached
/// limits are dropped so the next udmabuf_limits() re-reads the parameters.
pub fn raise_udmabuf_list_limit() {
    let path = "/sys/module/udmabuf/parameters/list_limit";
    if let Ok(cur) = std::fs::read_to_string(path) {
        if let Ok(n) = cur.trim().parse::<u64>() {
            if n < (1 << 20) {
                let _ = std::fs::write(path, "1048576");
            }
        }
    }
    crate::gpu3d::udmabuf_set_limits(0, 0);
}

/// Whether /dev/mali0 answers a kbase VERSION_CHECK.
pub fn available() -> bool {
    probe().is_ok()
}

/// Opens the kbase node and checks the driver version (11.x here).
pub fn open_node() -> Result<OwnedFd, String> {
    let fd = unsafe { OwnedFd::from_raw_fd(libc::open(NODE.as_ptr().cast(), libc::O_RDWR | libc::O_CLOEXEC)) };
    if fd.as_raw_fd() < 0 {
        return Err(format!("{NODE}: {}", std::io::Error::last_os_error()));
    }
    Ok(fd)
}

fn kbase_init(fd: RawFd) -> Result<(), String> {
    let mut v = KbaseVersionCheck { version: 0x002e_000b };
    call(fd, KBASE_IOCTL_VERSION_CHECK, &mut v).map_err(|e| format!("VERSION_CHECK: {e}"))?;
    let mut f = KbaseSetFlags { flags: 0 };
    call(fd, KBASE_IOCTL_SET_FLAGS, &mut f).map_err(|e| format!("SET_FLAGS: {e}"))?;
    Ok(())
}

/// What the device probe found (the one log line's fields, and the GET_PARAM answers' sources).
#[derive(Clone, Debug)]
pub struct Probe {
    pub gpu_id: u32,
    pub product: u32,
    pub revision: u32,
    pub coherency: u32,
    /// The gpuprops blob as the kernel returned it (GET_PARAM answers read fields from it by key).
    pub props: Vec<u8>,
}

/// Opens /dev/mali0, checks the version, and reads the gpuprops blob (two calls: size, then data).
pub fn probe() -> Result<Probe, String> {
    let fd = open_node()?;
    kbase_init(fd.as_raw_fd())?;
    let mut req = KbaseGetGpuprops { props: 0, size: 0 };
    // The first call returns the blob size it needs (749 on the A17); allocate, then fill.
    let need = match call_ret(fd.as_raw_fd(), KBASE_IOCTL_GET_GPUPROPS, &mut req) {
        Ok(n) => n as usize,
        Err(e) => return Err(format!("GET_GPUPROPS size: {e}")),
    };
    let mut buf = vec![0u8; need.max(16)];
    req.props = buf.as_mut_ptr() as u64;
    req.size = buf.len() as u64;
    call(fd.as_raw_fd(), KBASE_IOCTL_GET_GPUPROPS, &mut req).map_err(|e| format!("GET_GPUPROPS: {e}"))?;
    let rd = |off: usize| -> u32 {
        if off + 4 <= buf.len() {
            u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
        } else {
            0
        }
    };
    let product = rd(0x04);
    let revision = rd(0x20) & 0xff;
    let coherency = (rd(0x1fc) >> 8) & 0xff;
    Ok(Probe {
        gpu_id: (product << 16) | revision,
        product,
        revision,
        coherency: if coherency != 0 { coherency } else { COHERENCY_NONE },
        props: buf,
    })
}

fn call_ret<T>(fd: RawFd, request: u32, arg: &mut T) -> Result<i32, Errno> {
    match unsafe { xh_core::ioctl::ioctl(fd, request, arg as *mut T as *mut _) } {
        Ok(rc) => Ok(rc),
        Err(e) => Err(Errno(e.raw_os_error().unwrap_or(libc::EIO))),
    }
}

/// One imported chunk of a BO in a context.
struct ObjPart {
    cookie: u64,
    same_va: bool,
    map_ptr: usize,
    size: u64,
    chunk: Option<Chunk>,
}

/// One imported BO in a context: one or more udmabuf chunks imported back to back at adjacent
/// GPU VAs, so the guest sees one range (see import_pages).
struct Obj {
    /// The VA the guest writes into descriptors (the first chunk's VA).
    gpu_va: u64,
    size: u64,
    /// The BO in the host's RAM mapping (MEM_SYNC's user address).
    host_ptr: usize,
    parts: Vec<ObjPart>,
}

enum Kind {
    /// A context's response shmem in the pool: its offset there and its size.
    Shmem { off: u64, size: u64 },
    /// Guest pages: udmabufs of the RAM memfd.
    Pages(Pages),
}

/// A resource every context may import (virglrenderer's virgl_resource).
struct Res {
    kind: Kind,
    /// The first guest address (for the host_ptr of an import).
    first_addr: u64,
    /// From the CREATE_BO flags: shader code lives in exec BOs (GPUPROPS-side: never set GPU_EX now:
    /// kbase ENOMEMs exec imports of udmabufs on this kernel; GPU_WR executes fine, proven by the
    /// self-test's WRITE_VALUE job).
    #[allow(dead_code)]
    exec: bool,
}

/// A BO range to sync around a submit: one entry of a BO as the kernel sees it.
#[derive(Clone, Copy, Debug)]
struct SyncRange {
    addr: u64,
    gpu_addr: u64,
    len: u64,
}

/// What the reader thread shares with the submit path of one context.
struct CtxShared {
    fd: OwnedFd,
    /// Fences submitted and not yet retired, in submission order: (ring, fence, ranges to sync after).
    pending: Mutex<VecDeque<(u32, u64, Vec<SyncRange>)>>,
}

struct Context {
    fd: OwnedFd,
    name: String,
    shmem: Option<(u32, u64, u64)>,
    objects: HashMap<u32, Obj>,
    shared: Arc<CtxShared>,
}

#[derive(Default)]
struct Totals {
    cs_n: u64,
    cs_sum: u64,
    blob_n: u64,
    blob_sum: u64,
    blob_max: u64,
}

struct State {
    ctx: HashMap<u32, Context>,
    res: HashMap<u32, Res>,
    pool: crate::gpu3d::Pool,
    t: Totals,
    since: u64,
    context_lines: u32,
}

/// The renderer.
pub struct Mali {
    ram_fd: RawFd,
    ram_phys: u64,
    ram_size: u64,
    ram_host: usize,
    pool_host: usize,
    pool_size: u64,
    pool_pa: u64,
    probe: Probe,
    log: LogFn,
    errors: AtomicU32,
    st: Mutex<State>,
    retire: OnceLock<Retire>,
}

fn neg(r: Result<(), Errno>) -> i32 {
    match r {
        Ok(()) => 0,
        Err(e) => -e.0,
    }
}

/// A response being built (a shadow buffer, copied to the shmem when the command is done).
struct Rsp(Vec<u8>);

impl Rsp {
    fn new(len: usize) -> Self {
        Rsp(vec![0u8; len])
    }
    fn set_ret(&mut self, r: i32) {
        if self.0.len() >= 8 {
            le::put_u32(&mut self.0, ccmd::RSP_RET, r as u32);
        }
    }
}

impl Mali {
    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn pool_ptr(&self, off: u64, align: usize) -> Option<*mut u8> {
        if off >= self.pool_size {
            return None;
        }
        let p = self.pool_host + off as usize;
        if align > 1 && p % align != 0 {
            return None;
        }
        Some(p as *mut u8)
    }

    fn pool_read32(&self, addr: u64) -> u32 {
        match self.pool_ptr(addr, 4) {
            Some(p) => unsafe { std::ptr::read_volatile(p as *const u32) },
            None => 0,
        }
    }

    fn pool_write(&self, addr: u64, bytes: &[u8]) {
        if let Some(p) = self.pool_ptr(addr, 1) {
            // SAFETY: inside the pool mapping; callers bound the range (rsp()).
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()) };
        }
    }

    fn pool_word(&self, off: u64) -> Option<&std::sync::atomic::AtomicU32> {
        let p = self.pool_ptr(off, 4).filter(|p| (*p as usize) & 3 == 0)?;
        // SAFETY: an aligned word inside the pool's mapping, shared with the guest: only ever accessed atomically here.
        Some(unsafe { &*(p as *const std::sync::atomic::AtomicU32) })
    }

    /// vdrm_ccmd_rsp: a response of `len` bytes at the request's rsp_off, if that fits the context's shmem.
    fn rsp(&self, c: &Context, req: &[u8], len: usize) -> Result<Rsp, Errno> {
        let Some((_, _, size)) = c.shmem else { return Err(Errno(libc::ENOMEM)) };
        let room = size - SHMEM_SIZE;
        let off = le::u32(req, ccmd::REQ_RSP_OFF) as u64;
        if off > room || len as u64 > room - off {
            err!(self, "gpu: mali: a response at {off} of {len} bytes is outside the shmem ({room} bytes)");
            return Err(Errno(libc::ENOMEM));
        }
        Ok(Rsp::new(len))
    }

    /// The response into the guest's shmem: at most the length the guest put there (read once), then the seqno.
    fn respond(&self, c: &Context, req: &[u8], rsp: Option<Rsp>) {
        let Some((_, base, _)) = c.shmem else { return };
        if let Some(mut r) = rsp {
            let at = base + SHMEM_SIZE + le::u32(req, ccmd::REQ_RSP_OFF) as u64;
            let theirs = self.pool_read32(at) as usize;
            let n = r.0.len().min(theirs);
            if n >= 4 {
                le::put_u32(&mut r.0, 0, n as u32);
                self.pool_write(at, &r.0[..n]);
            }
        }
        if let Some(w) = self.pool_word(base + SHMEM_SEQNO) {
            w.swap(le::u32(req, ccmd::REQ_SEQNO), Ordering::SeqCst);
        }
    }

    // ---- guest pages ----------------------------------------------------------------------------------------------
    fn pages(&self, entries: &[Entry]) -> Result<Pages, Errno> {
        // One MEM_IMPORT is one GPU range, so a BO must arrive as one udmabuf. gpu3d::udmabufs halves
        // its chunk size process-wide on one kernel ENOMEM and never grows it back, which then refuses
        // every BO over the floor for the rest of the session (backboardd's 9031680-byte render target
        // "needs 3 udmabufs" and CA aborted on the refusal). Try the full chunk here, halving locally
        // per import on ENOMEM instead of poisoning the process limit.
        let (_, max_runs) = crate::gpu3d::udmabuf_limits();
        let mut max_bytes = MAX_BO;
        loop {
            match crate::gpu3d::udmabufs_at(self.ram_fd, self.ram_phys, self.ram_size, entries, max_bytes, max_runs) {
                Ok(chunks) => return Ok(Pages::Udma(chunks)),
                Err(Errno(libc::ENOMEM)) if max_bytes > (4 << 20) => {
                    max_bytes = ((max_bytes / 2) & !0xfff).max(4 << 20);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Imports a BO's pages (owned) into `c`: one MEM_IMPORT per udmabuf chunk, back to back at
    /// adjacent GPU VAs so the BO is one range again. A BO arrives in several chunks because the
    /// kernel refuses large udmabuf lists here (ENOMEM over ~4 MiB in xnuhost's domain; gpu3d::udmabufs'
    /// floor), and a guest BO (a 1440x1568 render target) spans several. Adjacency is verified per
    /// chunk: a cookie that does not continue the previous chunk frees everything and refuses, as
    /// a multi-chunk BO was refused before.
    fn import_pages(&self, c: &Context, pages: Pages, exec: bool, first_addr: u64) -> Result<Obj, Errno> {
        let Pages::Udma(chunks) = pages else { return Err(Errno(libc::EINVAL)) };
        let fd = c.fd.as_raw_fd();
        let mut parts: Vec<ObjPart> = Vec::new();
        let mut total = 0u64;
        let mut base_va = 0u64;
        let mut prev_end = 0u64;
        for chunk in chunks {
            let size = chunk.size;
            total += size;
            let mut flags = BASE_MEM_PROT_CPU_RD
                | BASE_MEM_PROT_CPU_WR
                | BASE_MEM_PROT_GPU_RD
                | BASE_MEM_IMPORT_SHARED
                | BASE_MEM_COHERENT_SYSTEM;
            // GPU_EX imports ENOMEM on this kernel (measured: every exec import of a udmabuf fails,
            // WR-only succeeds and jobs run from it: the self-test's WRITE_VALUE). Never set it.
            let _ = exec;
            flags |= BASE_MEM_PROT_GPU_WR;
            let dmabuf = chunk.fd.as_raw_fd();
            let mut mi = KbaseMemImport::new_in(flags, (&dmabuf as *const _) as u64, BASE_MEM_IMPORT_TYPE_UMM);
            if let Err(e) = call(fd, KBASE_IOCTL_MEM_IMPORT, &mut mi) {
                err!(self, "gpu: mali: MEM_IMPORT of a {size} byte BO: {e}");
                self.free_parts(fd, parts);
                return Err(e);
            }
            let cookie = mi.out_gpu_va();
            // This DDK reports NEED_MMAP (bit 14) for a UMM import, and the mmap at its cookie is the GPU
            // VA (PanVK-kbase's proven reading on this device; the C probes agreed).
            let same_va = mi.out_flags() & (BASE_MEM_SAME_VA | BASE_MEM_NEED_MMAP) != 0;
            (self.log)(
                2,
                &format!(
                    "gpu: mali: MEM_IMPORT flags_out 0x{:x} cookie 0x{cookie:x} pages {} same_va {same_va}",
                    mi.out_flags(),
                    mi.out_va_pages()
                ),
            );
            let mut map_ptr: usize = 0;
            let mut gpu_va = cookie;
            if same_va {
                // SAFETY: a shared map of the import at its cookie offset, unmapped in free_parts.
                let p = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        size as usize,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        fd,
                        cookie as libc::off_t,
                    )
                };
                if p != libc::MAP_FAILED {
                    map_ptr = p as usize;
                    gpu_va = map_ptr as u64;
                }
            }
            if !parts.is_empty() && gpu_va != prev_end {
                err!(
                    self,
                    "gpu: mali: BO chunk at GPU VA {gpu_va:#x} is not adjacent to the previous chunk (ends {prev_end:#x}); refused"
                );
                parts.push(ObjPart { cookie, same_va, map_ptr, size, chunk: Some(chunk) });
                self.free_parts(fd, parts);
                return Err(Errno(libc::ENOMEM));
            }
            if parts.is_empty() {
                base_va = gpu_va;
            }
            prev_end = gpu_va + size;
            parts.push(ObjPart { cookie, same_va, map_ptr, size, chunk: Some(chunk) });
        }
        if parts.is_empty() {
            return Err(Errno(libc::ENOMEM));
        }
        Ok(Obj {
            gpu_va: base_va,
            size: total,
            host_ptr: self.ram_host + (first_addr.saturating_sub(self.ram_phys) as usize),
            parts,
        })
    }

    fn free_parts(&self, fd: RawFd, parts: Vec<ObjPart>) {
        for p in parts {
            if p.map_ptr != 0 {
                // SAFETY: the import's mapping, of the part's size, made in import_pages.
                unsafe { libc::munmap(p.map_ptr as *mut u8 as *mut libc::c_void, p.size as usize) };
            }
            if !p.same_va {
                let mut fr = KbaseMemFree { gpu_addr: p.cookie };
                let _ = call(fd, KBASE_IOCTL_MEM_FREE, &mut fr);
            }
            drop(p.chunk);
        }
    }

    fn free_obj(&self, fd: RawFd, o: Obj) {
        self.free_parts(fd, o.parts);
    }

    /// A fresh set of udmabuf descriptors for `pages` (dup'd fds): one context's import does not take
    /// another's chunks (the Res keeps the canonical set for attach).
    fn dup_pages(pages: &Pages) -> Result<Pages, Errno> {
        match pages {
            Pages::Udma(chunks) => Ok(Pages::Udma(
                chunks
                    .iter()
                    .map(|ch| {
                        // SAFETY: a dup of our chunk descriptor.
                        let d = unsafe { libc::dup(ch.fd.as_raw_fd()) };
                        if d < 0 {
                            return Err(Errno(libc::ENOMEM));
                        }
                        // SAFETY: a new descriptor of ours.
                        Ok(Chunk { fd: unsafe { OwnedFd::from_raw_fd(d) }, size: ch.size })
                    })
                    .collect::<Result<Vec<_>, Errno>>()?,
            )),
            Pages::Heap(_) => Err(Errno(libc::ENOTSUP)),
        }
    }

    /// The BO `res` in context `ctx_id`, imported there from the Res's pages when not yet present.
    /// Returns its (gpu_va, size, host_ptr) sync tuple.
    fn object_for(&self, st: &mut State, ctx_id: u32, res: u32) -> Result<(u64, u64, usize), Errno> {
        {
            let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            if let Some(o) = c.objects.get(&res) {
                return Ok((o.gpu_va, o.size, o.host_ptr));
            }
        }
        let (pages, first_addr, exec) = {
            let r = st.res.get(&res).ok_or(Errno(libc::EINVAL))?;
            let Kind::Pages(pages) = &r.kind else { return Err(Errno(libc::EINVAL)) };
            (Self::dup_pages(pages)?, r.first_addr, r.exec)
        };
        let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
        let o = self.import_pages(c, pages, exec, first_addr)?;
        let t = (o.gpu_va, o.size, o.host_ptr);
        let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
        c.objects.insert(res, o);
        Ok(t)
    }

    /// The sync ranges a submit touches, before it runs.
    fn sync_ranges(&self, st: &State, ctx_id: u32, res_ids: &[u32]) -> Vec<SyncRange> {
        let mut out = Vec::new();
        if let Some(c) = st.ctx.get(&ctx_id) {
            for &res in res_ids {
                if let Some(o) = c.objects.get(&res) {
                    out.push(SyncRange { addr: o.host_ptr as u64, gpu_addr: o.gpu_va, len: o.size });
                }
            }
        }
        out
    }

    fn sync_ranges_now(&self, fd: RawFd, ranges: &[SyncRange]) {
        for r in ranges {
            let mut sy = KbaseMemSync { addr: r.addr, gpu_addr: r.gpu_addr, len: r.len, ty: 1, pad: 0 };
            if let Err(e) = call(fd, KBASE_IOCTL_MEM_SYNC, &mut sy) {
                err!(self, "gpu: mali: MEM_SYNC of {} bytes at 0x{:x}: {e}", r.len, r.gpu_addr);
            }
        }
    }

    fn report(&self, st: &mut State, now: u64) {
        if now - st.since < 10_000_000 {
            return;
        }
        st.since = now;
        (self.log)(
            1,
            &format!(
                "gpu: 10 s: host blobs {} ({} MiB), made +{} unref'd +{}, refused {}",
                st.res.len(),
                st.res
                    .values()
                    .map(|r| match &r.kind {
                        Kind::Pages(p) => p.size(),
                        Kind::Shmem { size, .. } => *size,
                    })
                    .sum::<u64>()
                    >> 20,
                st.t.blob_n,
                st.t.blob_sum,
                self.errors.load(Ordering::Relaxed),
            ),
        );
        st.t.blob_n = 0;
        st.t.blob_sum = 0;
    }

    fn create_blob_now(
        &self,
        st: &mut State,
        ctx_id: u32,
        res: u32,
        blob_mem: u32,
        flags: u32,
        blob_id: u64,
        size: u64,
        entries: &[Entry],
    ) -> Result<(), Errno> {
        let refuse = |why: &str| -> Errno {
            err!(self, "gpu: mali: blob {res} of context {ctx_id} refused: {why} (mem {blob_mem}, blob_id {blob_id}, {size} bytes)");
            Errno(libc::EINVAL)
        };
        if st.res.contains_key(&res) {
            return Err(refuse("resource in use"));
        }
        if size > MAX_BO {
            return Err(refuse("over the 64 MiB one-import limit"));
        }
        match blob_mem {
            x if x == crate::gpu3d::BLOB_HOST3D => {
                let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                if c.shmem.is_some() {
                    return Err(refuse("context already has a shmem"));
                }
                let off = st.pool.alloc(size).ok_or(Errno(libc::ENOMEM))?;
                c.shmem = Some((res, off, size));
                st.res
                    .insert(res, Res { kind: Kind::Shmem { off, size }, first_addr: self.pool_pa + off, exec: false });
                Ok(())
            }
            x if x == crate::gpu3d::BLOB_HOST3D_GUEST => {
                if entries.is_empty() {
                    return Err(refuse("HOST3D_GUEST with no guest pages"));
                }
                let first_addr = entries[0].addr;
                let pages = self.pages(entries)?;
                if pages.size() != size {
                    return Err(refuse("guest pages do not cover the blob"));
                }
                st.res.insert(res, Res { kind: Kind::Pages(pages), first_addr, exec: false });
                Ok(())
            }
            _ => Err(refuse("blob memory this renderer does not serve")),
        }
    }

    fn dispatch(&self, st: &mut State, ctx_id: u32, cmd: u32, req: &[u8], len: usize) -> Result<Option<Rsp>, Errno> {
        let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
        match cmd {
            x if x == ccmd::GET_PARAM => {
                let mut rsp = self.rsp(c, req, 16)?;
                let param = le::u32(req, ccmd::GET_PARAM_PARAM);
                let (ret, value): (i32, u64) = match param {
                    PARAM_GPU_PROD_ID => (0, self.probe.product as u64),
                    PARAM_SYSTEM_TIMESTAMP => (0, xh_core::time::monotonic_ns()),
                    PARAM_SELECTED_COHERENCY => (0, COHERENCY_NONE as u64),
                    _ => (-libc::EINVAL, 0),
                };
                le::put_u32(&mut rsp.0, ccmd::GET_PARAM_RSP_RET, ret as u32);
                le::put_u64(&mut rsp.0, ccmd::GET_PARAM_RSP_VALUE, value);
                Ok(Some(rsp))
            }
            x if x == ccmd::CREATE_BO => {
                // The BO was made as a virtio resource (create_blob with its guest pages); the ccmd
                // asks for it in this context. Import it now so GET_BO_OFFSET and submits see it.
                let blob_id = le::u64(req, ccmd::CREATE_BO_BLOB_ID);
                let res = blob_id as u32;
                drop(c);
                self.object_for(st, ctx_id, res).map_err(|e| {
                    err!(self, "gpu: mali: context {ctx_id}: CREATE_BO blob {res}: {e}");
                    e
                })?;
                Ok(None)
            }
            x if x == ccmd::GET_BO_OFFSET => {
                let res = le::u32(req, ccmd::GET_BO_OFFSET_RES_ID);
                let mut rsp = self.rsp(c, req, 16)?;
                match self.object_for(st, ctx_id, res) {
                    Ok((va, _, _)) => {
                        le::put_u32(&mut rsp.0, ccmd::GET_BO_OFFSET_RSP_RET, 0);
                        le::put_u64(&mut rsp.0, ccmd::GET_BO_OFFSET_RSP_OFFSET, va);
                    }
                    Err(e) => le::put_u32(&mut rsp.0, ccmd::GET_BO_OFFSET_RSP_RET, -e.0 as u32),
                }
                Ok(Some(rsp))
            }
            x if x == ccmd::MMAP_BO => {
                let res = le::u32(req, ccmd::MMAP_BO_RES_ID);
                let mut rsp = self.rsp(c, req, 16)?;
                match self.object_for(st, ctx_id, res) {
                    Ok((va, _, _)) => {
                        le::put_u32(&mut rsp.0, ccmd::MMAP_BO_RSP_RET, 0);
                        le::put_u64(&mut rsp.0, ccmd::MMAP_BO_RSP_OFFSET, va);
                    }
                    Err(e) => le::put_u32(&mut rsp.0, ccmd::MMAP_BO_RSP_RET, -e.0 as u32),
                }
                Ok(Some(rsp))
            }
            x if x == ccmd::WAIT_BO => Ok(None),
            x if x == ccmd::MADVISE => Ok(None),
            x if x == ccmd::SUBMIT => self.submit_ccmd(st, ctx_id, req, len),
            _ => Err(Errno(libc::EINVAL)),
        }
    }

    fn submit_ccmd(&self, st: &mut State, ctx_id: u32, req: &[u8], _len: usize) -> Result<Option<Rsp>, Errno> {
        let jc = le::u64(req, ccmd::SUBMIT_JC);
        let requirements = le::u32(req, ccmd::SUBMIT_REQUIREMENTS);
        let n = le::u32(req, ccmd::SUBMIT_RES_COUNT) as usize;
        let mut res_ids = Vec::with_capacity(n);
        for i in 0..n {
            res_ids.push(le::u32(req, ccmd::SUBMIT_PAYLOAD + i * 4));
        }
        // Import every BO the job names (and the JC's own), then sync their ranges.
        let mut ranges = Vec::new();
        for &res in &res_ids {
            let (va, size, host) = self.object_for(st, ctx_id, res)?;
            let cookie = st.ctx.get(&ctx_id).and_then(|c| c.objects.get(&res)).map(|o| o.parts[0].cookie).unwrap_or(va);
            ranges.push(SyncRange { addr: host as u64, gpu_addr: cookie, len: size });
        }
        // The JC's BO may not be in the payload: translate the guest JC VA to its cookie VA.
        let jc_va = {
            let mut found = 0u64;
            if let Some(c) = st.ctx.get(&ctx_id) {
                'outer: for o in c.objects.values() {
                    if jc >= o.gpu_va && jc < o.gpu_va + o.size {
                        let off = jc - o.gpu_va;
                        let mut base = 0u64;
                        for part in &o.parts {
                            if off < base + part.size {
                                found = part.cookie + (off - base);
                                break 'outer;
                            }
                            base += part.size;
                        }
                    }
                }
            }
            found
        };
        if jc_va == 0 {
            err!(self, "gpu: mali: context {ctx_id}: SUBMIT jc 0x{jc:x} in no imported BO");
            return Err(Errno(libc::EINVAL));
        }
        let _ = requirements;
        let fd = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?.fd.as_raw_fd();
        self.sync_ranges_now(fd, &ranges);
        // The JC array on the stack: one GPU VA (the translated chain head).
        let jcs = [jc_va];
        let mut js = KbaseJobSubmit { jc: jcs.as_ptr() as u64, nr: 1, flags: 0x40 };
        call(fd, KBASE_IOCTL_JOB_SUBMIT, &mut js).map_err(|e| {
            err!(self, "gpu: mali: context {ctx_id}: JOB_SUBMIT jc 0x{jc_va:x}: {e}");
            e
        })?;
        // Record the ranges to sync again when the job retires (reader thread).
        if let Some(c) = st.ctx.get(&ctx_id) {
            let mut pend = c.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            pend.push_back((0, 0, ranges));
        }
        Ok(None)
    }
}

/// The reader thread of one context: poll the kbase fd for job-done events, drain them, sync the
/// finished jobs' ranges, and retire their fences in submission order.
fn reader_loop(ctx_id: u32, shared: Arc<CtxShared>, retire: Retire, log: LogFn) {
    let fd = shared.fd.as_raw_fd();
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let mut buf = [0u8; 64];
    loop {
        let r = unsafe { libc::poll(&mut pfd, 1, 100) };
        if r < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if r == 0 {
            continue;
        }
        // One readable batch: one event per completed job, in order. Drain them, retiring the
        // oldest pending fence per event (syncing its ranges first, as the submitter recorded).
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            let done = {
                let mut pend = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                pend.pop_front()
            };
            let Some((ring, fence, ranges)) = done else { break };
            for rg in &ranges {
                let mut sy = KbaseMemSync { addr: rg.addr, gpu_addr: rg.gpu_addr, len: rg.len, ty: 1, pad: 0 };
                if let Err(e) = call(fd, KBASE_IOCTL_MEM_SYNC, &mut sy) {
                    log(
                        0,
                        &format!(
                            "gpu: mali: context {ctx_id}: post-submit MEM_SYNC of {} bytes at 0x{:x}: {e}",
                            rg.len, rg.gpu_addr
                        ),
                    );
                }
            }
            if fence != 0 {
                retire(ctx_id, ring, fence);
            }
        }
    }
}

impl Gpu3d for Mali {
    fn capset_count(&self) -> u32 {
        1
    }

    fn capset_info(&self, index: u32) -> Option<(u32, u32, u32)> {
        (index == 0).then_some((CAPSET_DRM, 0, 24))
    }

    fn capset(&self, id: u32, _version: u32, out: &mut [u8]) -> usize {
        if id != CAPSET_DRM || out.len() < 24 {
            return 0;
        }
        // virgl_renderer_capset_drm: version 1.1.0, context type 5 (Panfrost), coherency NONE.
        let mut b = [0u8; 24];
        le::put_u32(&mut b, 0, 1);
        le::put_u32(&mut b, 4, 1);
        le::put_u32(&mut b, 8, 0);
        le::put_u32(&mut b, 12, 5);
        le::put_u32(&mut b, 20, self.probe.coherency);
        out[..24].copy_from_slice(&b);
        24
    }

    fn ctx_create(&self, id: u32, capset: u32, name: &[u8]) -> Result<(), Errno> {
        if capset != CAPSET_DRM {
            return Err(Errno(libc::EINVAL));
        }
        let mut st = self.st();
        if st.ctx.contains_key(&id) {
            return Err(Errno(libc::EEXIST));
        }
        let fd = open_node().map_err(|why| {
            err!(self, "gpu: mali: context {id}: {why}");
            Errno(libc::ENODEV)
        })?;
        if let Err(why) = kbase_init(fd.as_raw_fd()) {
            err!(self, "gpu: mali: context {id}: kbase_init: {why}");
            return Err(Errno(libc::ENODEV));
        }
        let name = String::from_utf8_lossy(name).into_owned();
        st.context_lines += 1;
        let k = st.context_lines;
        if k <= 400 || k.is_multiple_of(100) {
            (self.log)(1, &format!("gpu: context {id} xnu:{name}: mali (kbase {NODE})"));
        }
        let dup_fd = unsafe { OwnedFd::from_raw_fd(libc::dup(fd.as_raw_fd())) };
        let shared = Arc::new(CtxShared { fd: dup_fd, pending: Mutex::new(VecDeque::new()) });
        if let Some(retire) = self.retire.get().cloned() {
            let sh = shared.clone();
            let lg = self.log;
            std::thread::spawn(move || reader_loop(id, sh, retire, lg));
        }
        st.ctx.insert(id, Context { fd, name, shmem: None, objects: HashMap::new(), shared });
        Ok(())
    }

    fn ctx_destroy(&self, id: u32) {
        let gone = self.st().ctx.remove(&id);
        drop(gone);
    }

    fn submit(&self, id: u32, commands: &[u8]) -> Result<(), Errno> {
        let mut st = self.st();
        if !st.ctx.contains_key(&id) {
            return Err(Errno(libc::EINVAL));
        }
        let size = commands.len();
        let mut at = 0;
        while size - at >= 16 {
            let h = &commands[at..];
            let (cmd, len, rsp_off) = (le::u32(h, 0), le::u32(h, 4) as usize, le::u32(h, 12));
            if len > size - at || len < 16 || len % 4 != 0 || rsp_off % 4 != 0 {
                err!(
                    self,
                    "gpu: mali: context {id}: a command of {len} bytes (rsp_off {rsp_off}) in {} left",
                    size - at
                );
                return Err(Errno(libc::EINVAL));
            }
            let cmd = match cmd {
                ccmd::SUBMIT
                | ccmd::WAIT_BO
                | ccmd::CREATE_BO
                | ccmd::MMAP_BO
                | ccmd::GET_PARAM
                | ccmd::GET_BO_OFFSET
                | ccmd::MADVISE => cmd,
                _ => {
                    err!(self, "gpu: mali: context {id}: unknown command {cmd}");
                    return Err(Errno(libc::EINVAL));
                }
            };
            let mut req = vec![0u8; len.max(16)];
            req[..len].copy_from_slice(&h[..len]);
            match self.dispatch(&mut st, id, cmd, &req, len) {
                Ok(rsp) => {
                    let c = st.ctx.get(&id).expect("the context");
                    self.respond(c, &req, rsp);
                }
                Err(e) => {
                    (self.log)(2, &format!("gpu: mali: context {id}: command {cmd} failed: {e}"));
                    return Err(e);
                }
            }
            at += len;
        }
        if at != size {
            err!(self, "gpu: mali: context {id}: {} bytes after the last command", size - at);
            return Err(Errno(libc::EINVAL));
        }
        let now = now_us();
        self.report(&mut st, now);
        Ok(())
    }

    fn submit_fence(&self, id: u32, ring: u32, fence: u64) -> Result<(), Errno> {
        let (fd, shared) = {
            let st = self.st();
            let c = st.ctx.get(&id).ok_or(Errno(libc::EINVAL))?;
            (c.fd.as_raw_fd(), c.shared.clone())
        };
        if ring == 0 {
            // The guest's CPU timeline: the just-submitted job is this fence's; sync its ranges
            // and retire at once (the reader thread retires the rest from job-done events).
            let done = {
                let mut pend = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                pend.pop_front()
            };
            if let Some((_, _, ranges)) = done {
                self.sync_ranges_now(fd, &ranges);
            }
            if let Some(retire) = self.retire.get() {
                retire(id, ring, fence);
            }
            return Ok(());
        }
        // A ring fence: stamp the pending head (the job submitted just before it).
        let mut pend = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(front) = pend.front_mut() {
            front.0 = ring;
            front.1 = fence;
        } else {
            pend.push_back((ring, fence, Vec::new()));
        }
        Ok(())
    }

    fn create_blob(
        &self,
        id: u32,
        res: u32,
        blob_mem: u32,
        flags: u32,
        blob_id: u64,
        size: u64,
        entries: &[Entry],
    ) -> Result<(), Errno> {
        let mut st = self.st();
        self.create_blob_now(&mut st, id, res, blob_mem, flags, blob_id, size, entries)
    }

    fn map_blob(&self, res: u32) -> Result<(u64, u32), Errno> {
        match self.st().res.get(&res).map(|r| &r.kind) {
            Some(Kind::Shmem { off, .. }) => Ok((*off, crate::gpu3d::MAP_CACHE_CACHED)),
            _ => Err(Errno(libc::EINVAL)),
        }
    }

    fn attach(&self, id: u32, res: u32, on: bool) -> Result<(), Errno> {
        let mut guard = self.st();
        let st = &mut *guard;
        if !on {
            if let (Some(c), Some(o)) = (st.ctx.get_mut(&id), None::<Obj>) {
                let _ = (c, o);
            }
            if let Some(c) = st.ctx.get_mut(&id) {
                if let Some(o) = c.objects.remove(&res) {
                    let fd = c.fd.as_raw_fd();
                    self.free_obj(fd, o);
                }
            }
            return Ok(());
        }
        self.object_for(st, id, res).map(|_| ())
    }

    fn unref(&self, res: u32) {
        let mut guard = self.st();
        let st = &mut *guard;
        let Some(r) = st.res.remove(&res) else { return };
        for c in st.ctx.values_mut() {
            if let Some(o) = c.objects.remove(&res) {
                let fd = c.fd.as_raw_fd();
                self.free_obj(fd, o);
            }
            if c.shmem.is_some_and(|(s, _, _)| s == res) {
                c.shmem = None;
            }
        }
        if let Kind::Shmem { off, size } = r.kind {
            st.pool.release(off, size);
        }
    }

    fn set_retire(&self, retire: Retire) {
        let _ = self.retire.set(retire);
    }
}

/// The Mali renderer over /dev/mali0, over the same RAM and pool as [`crate::gpu3d::kgsl_open`]; the pool is
/// guest physical `pool_pa` (`pool_size` bytes, mapped at `pool_host`). Err(why) when the node is not a
/// supported Mali or cannot be probed.
#[allow(clippy::too_many_arguments)]
pub fn open(
    ram_fd: RawFd,
    ram_phys: u64,
    ram_size: u64,
    ram_host: usize,
    pool_host: usize,
    pool_pa: u64,
    pool_size: u64,
    log: LogFn,
) -> Result<Box<dyn Gpu3d>, String> {
    let probe = probe()?;
    (log)(
        1,
        &format!(
            "gpu: mali on {NODE}: gpu_id 0x{:x} (product 0x{:x} revision 0x{:x}), capset 6 context 5 version 1.1.0, coherency mode {}; pool {} MiB; BOs in udmabufs of up to {} MiB",
            probe.gpu_id,
            probe.product,
            probe.revision,
            probe.coherency,
            pool_size >> 20,
            MAX_BO >> 20,
        ),
    );
    Ok(Box::new(Mali {
        ram_fd,
        ram_phys,
        ram_size,
        ram_host,
        pool_host,
        pool_size,
        pool_pa,
        probe,
        log,
        errors: AtomicU32::new(0),
        st: Mutex::new(State {
            ctx: HashMap::new(),
            res: HashMap::new(),
            pool: crate::gpu3d::Pool::new(pool_size),
            t: Totals::default(),
            since: now_us(),
            context_lines: 0,
        }),
        retire: OnceLock::new(),
    }))
}
