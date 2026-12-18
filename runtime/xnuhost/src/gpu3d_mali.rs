// SPDX-License-Identifier: MIT
//! The Mali native context (virglrenderer's DRM capset 6, context type 5 = Panfrost) on the Galaxy A17's
//! Mali-G57 MC2 over kbase (/dev/mali0): the Panfrost ccmds (guest Mesa's vdrm) translated to kbase UMM imports
//! of guest pages (udmabufs of the RAM memfd) and JM job submits, with fences retired by a reader thread
//! polling the kbase fd for job-done events. Reconstructed from the device-proven protocol (docs/a175f.md).
// The ioctl wrappers predate the undocumented-unsafe-blocks lint; the subtle sites carry SAFETY comments.
#![allow(clippy::undocumented_unsafe_blocks)]

pub mod selftest;
pub mod uapi;

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use xh_core::bytes::le;

use crate::gpu3d::{Chunk, Entry, Errno, Gpu3d, LogFn, Pages, Retire, CAPSET_DRM};
use uapi::*;

/// The kbase device node.
pub const NODE: &str = "/dev/mali0";
/// The largest BO one import carries here (the 64 MiB kernel cap; udmabufs never exceeds it).
const MAX_BO: u64 = 64 << 20;
/// Panfrost GET_PARAM keys this renderer answers.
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

/// The kernel's udmabuf parameter directory.
const UDMABUF_PARAMETER_ROOT: &str = "/sys/module/udmabuf/parameters";
/// The run limit the Mali renderer needs (1024 by default).
const UDMABUF_LIST_LIMIT: u64 = 1 << 20;
/// The size limit the Mali renderer needs (64 MiB by default).
const UDMABUF_SIZE_LIMIT_MB: u64 = 256;

/// How certain the guard is that a limit still holds the target it wrote.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LimitState {
    /// The write's read-back reached the exact target.
    ConfirmedTarget,
    /// The write or one of its read-backs was ambiguous. A different value is
    /// not overwritten, but the ownership record stays for a later check.
    Uncertain,
}

/// One global udmabuf parameter this session changed, with the exact value it had beforehand.
struct ChangedLimit {
    name: &'static str,
    original: u64,
    target: u64,
    state: LimitState,
}

/// The two host operations on a udmabuf parameter. Production uses the real
/// sysfs files; the fake implementation makes ambiguous writes and read-back
/// failures deterministic in the unit tests.
trait LimitIo: Send + Sync {
    fn read(&self, path: &Path) -> io::Result<String>;
    fn write(&self, path: &Path, value: &str) -> io::Result<()>;
}

struct SysfsLimitIo;

impl LimitIo for SysfsLimitIo {
    fn read(&self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn write(&self, path: &Path, value: &str) -> io::Result<()> {
        std::fs::write(path, value)
    }
}

/// The manifest's first line. The shell return recognizes exactly this version.
const UDMABUF_MANIFEST_MAGIC: &str = "oneios-udmabuf-v1";
/// The manifest's name in the session directory.
pub const UDMABUF_OWNERSHIP_FILE: &str = "udmabuf-limits";

/// Scoped ownership of the global udmabuf sysfs limits.
///
/// Raising the limits (1024 runs / 64 MiB by default) lets a fragmented guest BO import as one
/// chunk. Before changing a global value, the guard atomically records the exact original in the
/// session's ownership manifest. The shell return uses that write-ahead record after a SIGKILL;
/// a shell-time snapshot cannot know an owner's value that changed just before the renderer
/// started. If another owner changes a confirmed target, the guard leaves that value alone and
/// logs that ownership was lost. An uncertain write keeps its ownership record: the value is not
/// overwritten, but a later finalization or the guard's drop checks it again. Restoring is
/// idempotent; a failed restore stays pending so a later finalization or the guard's drop retries
/// it.
pub struct UdmabufLimits {
    root: PathBuf,
    log: LogFn,
    io: Box<dyn LimitIo>,
    changed: Vec<ChangedLimit>,
    /// The write-ahead ownership record, when one was installed.
    manifest: Option<PathBuf>,
    /// False when the guard could not establish a safe ownership handoff. The caller must not use
    /// a renderer whose limits could not be raised safely.
    usable: bool,
}

impl UdmabufLimits {
    /// Raises the kernel's udmabuf limits and returns their scoped owner.
    ///
    /// The ownership manifest is taken from `ONEIOS_SESSION`, the session directory the switch
    /// gives xnuhost. A session without that directory cannot establish the SIGKILL fallback and
    /// therefore does not change a limit that needs raising.
    pub fn raise(log: LogFn) -> UdmabufLimits {
        let manifest = std::env::var_os("ONEIOS_SESSION")
            .filter(|s| !s.is_empty())
            .map(|s| PathBuf::from(s).join(UDMABUF_OWNERSHIP_FILE));
        UdmabufLimits::raise_with_manifest(log, manifest.as_deref())
    }

    /// Raises the kernel's udmabuf limits with an explicit ownership-manifest path.
    pub fn raise_with_manifest(log: LogFn, manifest: Option<&Path>) -> UdmabufLimits {
        UdmabufLimits::raise_in(Path::new(UDMABUF_PARAMETER_ROOT), log, manifest)
    }

    fn raise_in(root: &Path, log: LogFn, manifest: Option<&Path>) -> UdmabufLimits {
        UdmabufLimits::raise_in_with_io(root, log, manifest, Box::new(SysfsLimitIo))
    }

    fn raise_in_with_io(root: &Path, log: LogFn, manifest: Option<&Path>, io: Box<dyn LimitIo>) -> UdmabufLimits {
        let mut limits =
            UdmabufLimits { root: root.to_path_buf(), log, io, changed: Vec::new(), manifest: None, usable: true };
        limits.reset_cached_limits();
        let mut plans = Vec::new();
        for (name, target) in [("list_limit", UDMABUF_LIST_LIMIT), ("size_limit_mb", UDMABUF_SIZE_LIMIT_MB)] {
            let path = limits.path(name);
            let text = match limits.io.read(&path) {
                Ok(text) => text,
                Err(e) => {
                    (limits.log)(
                        0,
                        &format!("gpu: mali: cannot read udmabuf {name} at {}: {e}; not changing it", path.display()),
                    );
                    limits.usable = false;
                    continue;
                }
            };
            let original = match text.trim().parse::<u64>() {
                Ok(value) => value,
                Err(e) => {
                    (limits.log)(
                        0,
                        &format!(
                            "gpu: mali: cannot parse udmabuf {name} at {} as a number: {e}; not changing it",
                            path.display()
                        ),
                    );
                    limits.usable = false;
                    continue;
                }
            };
            if original >= target {
                (limits.log)(
                    1,
                    &format!("gpu: mali: udmabuf {name} is {original}, already at least {target}; not changing it"),
                );
                continue;
            }
            plans.push(ChangedLimit { name, original, target, state: LimitState::Uncertain });
        }
        if plans.is_empty() {
            return limits;
        }
        if !limits.usable {
            return limits;
        }
        let Some(manifest) = manifest else {
            (limits.log)(0, "gpu: mali: no udmabuf ownership-manifest path; the global limits are not changed");
            limits.usable = false;
            return limits;
        };
        if let Err(why) = write_udmabuf_manifest(manifest, &plans) {
            (limits.log)(
                0,
                &format!(
                    "gpu: mali: cannot install the udmabuf ownership manifest at {}: {why}; the global limits are not changed",
                    manifest.display()
                ),
            );
            limits.usable = false;
            return limits;
        }
        limits.manifest = Some(manifest.to_path_buf());
        for plan in plans {
            let path = limits.path(plan.name);
            let write = limits.io.write(&path, &plan.target.to_string());
            let current = limits.io.read(&path).ok().and_then(|text| text.trim().parse::<u64>().ok());
            match current {
                Some(value) if value == plan.target => {
                    // The read-back is the authority. A write that reported an error but
                    // nevertheless reached the target still belongs to this guard.
                    let mut plan = plan;
                    plan.state = LimitState::ConfirmedTarget;
                    if let Err(e) = write {
                        (limits.log)(
                            0,
                            &format!(
                                "gpu: mali: the write of udmabuf {} reported {e}, but it reads {}; the restore stays pending",
                                plan.name, plan.target
                            ),
                        );
                    } else {
                        (limits.log)(
                            1,
                            &format!(
                                "gpu: mali: udmabuf {} raised from {} to {} for this renderer session",
                                plan.name, plan.original, plan.target
                            ),
                        );
                    }
                    limits.changed.push(plan);
                }
                Some(value) if value == plan.original => {
                    limits.usable = false;
                    (limits.log)(
                        0,
                        &format!(
                            "gpu: mali: udmabuf {} was not raised (it still reads {value}); the Mali renderer is not usable",
                            plan.name
                        ),
                    );
                }
                Some(value) => {
                    // The write did not establish the required target. Keep the record until the
                    // guard checks the value again; never use the renderer with an uncertain limit.
                    limits.usable = false;
                    (limits.log)(
                        0,
                        &format!(
                            "gpu: mali: udmabuf {} reads {value}, not the {} this renderer requires; the restore stays pending to check it",
                            plan.name, plan.target
                        ),
                    );
                    limits.changed.push(plan);
                }
                None => {
                    limits.usable = false;
                    if let Err(e) = write {
                        (limits.log)(
                            0,
                            &format!(
                                "gpu: mali: cannot raise udmabuf {} at {} from {} to {}: {e}; the restore stays pending to check it",
                                plan.name,
                                path.display(),
                                plan.original,
                                plan.target
                            ),
                        );
                    } else {
                        (limits.log)(
                            0,
                            &format!(
                                "gpu: mali: cannot read udmabuf {} back after raising it; the restore stays pending",
                                plan.name
                            ),
                        );
                    }
                    limits.changed.push(plan);
                }
            }
        }
        if limits.changed.is_empty() {
            let _ = limits.remove_manifest();
        }
        limits.reset_cached_limits();
        limits
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn reset_cached_limits(&self) {
        // A fake root used by a unit test must not disturb the process-wide cache of the real
        // kernel's parameters.
        if self.root == Path::new(UDMABUF_PARAMETER_ROOT) {
            crate::gpu3d::udmabuf_set_limits(0, 0);
        }
    }

    /// Whether the guard established a safe ownership handoff.
    pub fn usable(&self) -> bool {
        self.usable
    }

    /// Restores the values this guard changed, retrying once after a failed attempt.
    pub fn restore_with_retry(&mut self) -> bool {
        self.restore() || self.restore()
    }

    /// Whether the ownership record or a value still needs a restore.
    pub fn restore_pending(&self) -> bool {
        !self.changed.is_empty() || self.manifest.is_some()
    }

    /// Restores the values this guard changed.
    ///
    /// A confirmed target that no longer reads as the target belongs to another
    /// owner and is left alone. A value that no longer parses as a number is
    /// also ownership lost and is left alone. An uncertain write keeps its
    /// ownership record: a different value is not overwritten, but the value
    /// remains pending for a later check. A read, write or read-back failure is
    /// logged and leaves the value pending, so a later call or the guard's drop
    /// retries it. Calling this after a successful restore does nothing.
    pub fn restore(&mut self) -> bool {
        let changed = std::mem::take(&mut self.changed);
        let mut retry = Vec::with_capacity(changed.len());
        for mut limit in changed {
            let path = self.path(limit.name);
            let text = match self.io.read(&path) {
                Ok(text) => text,
                Err(e) => {
                    (self.log)(
                        0,
                        &format!(
                            "gpu: mali: cannot read udmabuf {} at {} to restore it from {}: {e}; will retry",
                            limit.name,
                            path.display(),
                            limit.target
                        ),
                    );
                    limit.state = LimitState::Uncertain;
                    retry.push(limit);
                    continue;
                }
            };
            let current = match text.trim().parse::<u64>() {
                Ok(value) => value,
                Err(e) => {
                    // A module parameter that no longer reads as a number cannot
                    // be proven to be ours. Leave it alone, exactly as the shell
                    // fallback does, rather than retaining ownership forever.
                    (self.log)(
                        0,
                        &format!(
                            "gpu: mali: udmabuf {} at {} is not a number ({e}); ownership was lost, leaving it alone",
                            limit.name,
                            path.display()
                        ),
                    );
                    continue;
                }
            };
            if current == limit.original {
                (self.log)(1, &format!("gpu: mali: udmabuf {} is already at {}", limit.name, limit.original));
                continue;
            }
            if current != limit.target {
                if limit.state == LimitState::ConfirmedTarget {
                    (self.log)(
                        0,
                        &format!(
                            "gpu: mali: udmabuf {} is {current}, not the {} this session set; ownership was lost, leaving it alone",
                            limit.name, limit.target
                        ),
                    );
                    continue;
                }
                (self.log)(
                    0,
                    &format!(
                        "gpu: mali: udmabuf {} is {current}, not the {} this session set; the uncertain value was left alone and the restore will retry",
                        limit.name, limit.target
                    ),
                );
                retry.push(limit);
                continue;
            }
            match self.io.write(&path, &limit.original.to_string()) {
                Ok(()) => match self.io.read(&path).ok().and_then(|text| text.trim().parse::<u64>().ok()) {
                    Some(value) if value == limit.original => {
                        (self.log)(
                            1,
                            &format!(
                                "gpu: mali: udmabuf {} restored from {} to {}",
                                limit.name, limit.target, limit.original
                            ),
                        );
                    }
                    Some(value) if value == limit.target => {
                        (self.log)(
                            0,
                            &format!(
                                "gpu: mali: udmabuf {} still reads {} after the restore; will retry",
                                limit.name, value
                            ),
                        );
                        retry.push(limit);
                    }
                    Some(value) => {
                        (self.log)(
                            0,
                            &format!(
                                "gpu: mali: udmabuf {} reads {value} after the restore, not {}; will retry",
                                limit.name, limit.original
                            ),
                        );
                        limit.state = LimitState::Uncertain;
                        retry.push(limit);
                    }
                    None => {
                        (self.log)(
                            0,
                            &format!(
                                "gpu: mali: cannot read udmabuf {} back after the restore; will retry",
                                limit.name
                            ),
                        );
                        limit.state = LimitState::Uncertain;
                        retry.push(limit);
                    }
                },
                Err(e) => {
                    (self.log)(
                        0,
                        &format!(
                            "gpu: mali: cannot restore udmabuf {} at {} from {} to {}: {e}; will retry",
                            limit.name,
                            path.display(),
                            limit.target,
                            limit.original
                        ),
                    );
                    limit.state = LimitState::Uncertain;
                    retry.push(limit);
                }
            }
        }
        self.changed = retry;
        self.reset_cached_limits();
        let values_done = self.changed.is_empty();
        let manifest_done = if values_done { self.remove_manifest() } else { true };
        values_done && manifest_done
    }

    /// Removes the ownership record. `false` keeps it for a later retry.
    fn remove_manifest(&mut self) -> bool {
        let Some(path) = self.manifest.clone() else { return true };
        match std::fs::remove_file(&path) {
            Ok(()) => {
                self.manifest = None;
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.manifest = None;
                true
            }
            Err(e) => {
                (self.log)(
                    0,
                    &format!("gpu: mali: cannot remove the udmabuf ownership manifest at {}: {e}", path.display()),
                );
                false
            }
        }
    }
}

/// Sets a file's mode exactly, after the umask-filtered create.
fn set_exact_mode(file: &File, mode: u32) -> io::Result<()> {
    file.set_permissions(Permissions::from_mode(mode))
}

/// Writes the ownership manifest atomically, before any global parameter is changed.
fn write_udmabuf_manifest(path: &Path, plans: &[ChangedLimit]) -> Result<(), String> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or("the path has no parent")?;
    if !parent.is_dir() {
        return Err(format!("{} is not a directory", parent.display()));
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => return Err("the file already exists".to_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    let mut text = format!("{UDMABUF_MANIFEST_MAGIC}\n");
    for plan in plans {
        text.push_str(&format!("{} {} {}\n", plan.name, plan.original, plan.target));
    }
    let serial = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("udmabuf-limits");
    let temporary = parent.join(format!(".{name}.tmp.{}.{serial}", std::process::id()));
    // Every error path below removes this temporary. A SIGKILL between create
    // and hard link can orphan it; the next switch removes the whole session
    // directory, and its dot-name is never mistaken for the ownership manifest.
    // Create the temporary with no permissions at all, then set the installed
    // record's mode exactly. OpenOptions' requested mode is filtered by the
    // process umask, so requesting 0600 alone cannot prove the final mode.
    let mut file =
        OpenOptions::new().write(true).create_new(true).mode(0o000).open(&temporary).map_err(|e| e.to_string())?;
    // The shell fallback accepts only the root-owned mode-0600 manifest.
    if let Err(e) = set_exact_mode(&file, 0o600) {
        let _ = std::fs::remove_file(&temporary);
        return Err(e.to_string());
    }
    if let Err(e) = file.write_all(text.as_bytes()).and_then(|_| file.sync_all()) {
        let _ = std::fs::remove_file(&temporary);
        return Err(e.to_string());
    }
    drop(file);
    // A hard link installs the complete file without replacing an ownership record another
    // process may have created. The temporary name is removed afterwards.
    if let Err(e) = std::fs::hard_link(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(e.to_string());
    }
    let _ = std::fs::remove_file(&temporary);
    Ok(())
}

impl Drop for UdmabufLimits {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Restores the limits in `slot` and releases their owner only when nothing is pending.
///
/// A failed restore stays in the renderer, so a later finalization or the renderer's drop can
/// retry it. A successful restore (or a value whose ownership was lost) releases the owner;
/// dropping the empty guard then does nothing.
fn restore_udmabuf_limits(slot: &mut Option<UdmabufLimits>) -> bool {
    let Some(limits) = slot.as_mut() else { return true };
    if !limits.restore() {
        return false;
    }
    drop(slot.take());
    true
}

/// Whether /dev/mali0 answers a kbase VERSION_CHECK.
pub fn available() -> bool {
    probe().is_ok()
}

/// Opens the kbase node and checks the driver version (11.x here).
pub fn open_node() -> Result<OwnedFd, String> {
    // Check before from_raw_fd: its debug assertion panics on -1, and probe() must
    // answer Err on hosts with no Mali (CI qemu machine-check has no /dev/mali0).
    let raw = unsafe { libc::open(c"/dev/mali0".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if raw < 0 {
        return Err(format!("{NODE}: {}", std::io::Error::last_os_error()));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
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

/// One submitted job awaiting its fence: tracked by the atom tag the kernel echoes in the
/// completion event's second word (the byte at jc_buf+0x28 of the submit), so the reader
/// retires it only when that job has actually executed, not on the submit-accept event
/// (tag 0) the kernel queues at JOB_SUBMIT: on a cold GPU execution follows the accept
/// event by tens of ms, and retiring on it races the guest's buffer reads (measured).
struct Atom {
    tag: u8,
    ring: u32,
    fence: u64,
    stamped: bool,
    completed: bool,
    ranges: Vec<SyncRange>,
    submitted_us: u64,
    /// The job chain's GPU VA at submit (0 for the no-atom placeholder fence).
    jc: u64,
}

/// Submission counters for the periodic report (submit -> retire latency).
#[derive(Default)]
struct SubStats {
    n: AtomicU64,
    retired: AtomicU64,
    sum_us: AtomicU64,
    max_us: AtomicU64,
    synced_bytes: AtomicU64,
}

/// What the reader thread shares with the submit path of one context.
struct CtxShared {
    fd: OwnedFd,
    /// Jobs submitted and not yet retired, in submission order.
    pending: Mutex<VecDeque<Atom>>,
    /// The reader's coordination state, under `wake` (lock order: reader, then pending).
    reader: Mutex<ReaderState>,
    wake: Condvar,
    retire: Option<Retire>,
    log: LogFn,
    stats: Arc<SubStats>,
    /// The render server's context (its name contains "backboardd"): its submits
    /// feed frame_path's `frame:` stages, as KGSL's render context does.
    render: bool,
}

#[derive(Default)]
struct ReaderState {
    /// Next atom tag to allocate (1-based, wraps skipping 0 and tags still in flight).
    next_tag: u8,
    closed: bool,
}

impl CtxShared {
    /// The next free atom tag for a submit.
    fn alloc_tag(&self) -> u8 {
        let mut st = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        let pend = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            st.next_tag = st.next_tag.wrapping_add(1);
            let t = st.next_tag;
            if t != 0 && !pend.iter().any(|a| a.tag == t) {
                return t;
            }
        }
    }

    /// After a JOB_SUBMIT (its atom is pending): wake the reader so it polls for events. The
    /// poll is entered after the submit: on this DDK a poll/read already waiting when the job
    /// is submitted can miss its events (measured with standalone probes; a poll entered
    /// after the submit always sees them), so the reader waits here on a condvar instead of
    /// sitting in poll across submits.
    fn signal_submit(&self) {
        // Take the lock before notifying: the reader checks its predicate under the same
        // lock, so a submit landing between its check and its wait cannot be lost (that
        // race stalled completions for tens of seconds, measured).
        let _st = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        self.wake.notify_all();
    }

    /// After a fence stamp: wake the reader to retire a completed atom.
    fn signal_stamp(&self) {
        let _st = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        self.wake.notify_all();
    }

    fn close(&self) {
        let mut st = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
        drop(st);
        self.wake.notify_all();
    }
}

struct Context {
    fd: OwnedFd,
    shmem: Option<(u32, u64, u64)>,
    objects: HashMap<u32, Obj>,
    shared: Arc<CtxShared>,
}

#[derive(Default)]
struct Totals {
    blob_n: u64,
    blob_sum: u64,
}

struct State {
    ctx: HashMap<u32, Context>,
    res: HashMap<u32, Res>,
    /// (context, guest blob_id) -> virtio resource id, from CREATE_BLOB: the CREATE_BO ccmd
    /// names the guest's blob_id, while everything else (GET_BO_OFFSET, SUBMIT payloads)
    /// names the virtio resource id.
    blob_res: HashMap<(u32, u64), u32>,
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
    /// Panfrost GET_PARAM answers by param index (0..44), built from the gpuprops blob at
    /// open; None answers EINVAL. Params 41 (system timestamp) and 44 (selected coherency)
    /// are computed at query time instead.
    params: [Option<u64>; 45],
    log: LogFn,
    errors: AtomicU32,
    stats: Arc<SubStats>,
    /// Serializes chunk placement: concurrent imports would interleave their descending
    /// mmaps and break adjacency (measured). Held across import_pages only.
    import_lock: Mutex<()>,
    st: Mutex<State>,
    retire: OnceLock<Retire>,
    /// The global udmabuf limits this renderer raised, restored after the virtio-gpu workers have
    /// stopped (or, as a last attempt, when the renderer drops).
    udmabuf_limits: Mutex<Option<UdmabufLimits>>,
}

/// A response being built (a shadow buffer, copied to the shmem when the command is done).
struct Rsp(Vec<u8>);

impl Rsp {
    fn new(len: usize) -> Self {
        Rsp(vec![0u8; len])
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
        if align > 1 && !p.is_multiple_of(align) {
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
        // One chunk for the whole BO where the kernel allows it (size_limit_mb raised to
        // 256 at session start; MEM_IMPORT takes 128 MiB in one import, measured): a single
        // import needs no adjacency story. The run limit is this BO's own entry count, not the
        // cached kernel default: at the cached 1024 a fragmented BO split into chunks whose
        // cookie mmaps do not land adjacent (measured on backboardd's workspace BO: chunk at
        // 0x72a0c00000 under a previous chunk at 0x72abc00000), and every submit naming it was
        // refused ENOMEM for the rest of the session. The kernel's raised list_limit (1M runs,
        // owned for this renderer session by UdmabufLimits) is the real bound. Halving below only on ENOMEM.
        let max_runs = entries.len().min(1 << 20) as u32;
        let mut max_bytes = 256u64 << 20;
        loop {
            match crate::gpu3d::udmabufs_at(self.ram_fd, self.ram_phys, self.ram_size, entries, max_bytes, max_runs) {
                Ok(chunks) => return Ok(Pages::Udma(chunks)),
                Err(Errno(libc::ENOMEM)) if max_bytes > (4 << 20) => {
                    // Named because the shape matters: at 16 MiB chunks the cookie
                    // mmaps land hundreds of MiB apart and adjacency refuses every
                    // submit naming the BO (measured, boot16 on the SM-A175F).
                    err!(
                        self,
                        "gpu: mali: udmabufs_at ENOMEM at {} MiB chunks for {} entries; halving",
                        max_bytes >> 20,
                        entries.len()
                    );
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
        let _import_guard = self.import_lock.lock().unwrap_or_else(|e| e.into_inner());
        let Pages::Udma(chunks) = pages else { return Err(Errno(libc::EINVAL)) };
        let fd = c.fd.as_raw_fd();
        let mut parts: Vec<ObjPart> = Vec::new();
        let mut total = 0u64;
        // Multi-chunk BOs (the guest's 128 MiB workspace) must land at adjacent VAs in BO
        // order, but this kernel's cookie mmap only accepts a NULL address (a hint or
        // MAP_FIXED is EINVAL, measured) and places successive mappings descending, each
        // new one directly below the previous (measured). Import in reverse chunk order so
        // the descending placement becomes ascending BO layout, chunk 0 lowest.
        let mut prev_va: Option<u64> = None;
        for chunk in chunks.into_iter().rev() {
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
            // Descending adjacency in import (reverse BO) order: this chunk sits directly
            // below the previously imported one. Checked in mmap space; without a mapping
            // (cookie VA) adjacency is not meaningful and the BO-order check below refuses.
            if same_va && map_ptr != 0 {
                if let Some(pv) = prev_va {
                    if gpu_va + size != pv {
                        err!(
                            self,
                            "gpu: mali: BO chunk of {size} bytes at GPU VA {gpu_va:#x} is not adjacent below the previous chunk ({pv:#x}); refused"
                        );
                        parts.push(ObjPart { cookie, same_va, map_ptr, size, chunk: Some(chunk) });
                        self.free_parts(fd, parts);
                        return Err(Errno(libc::ENOMEM));
                    }
                }
                prev_va = Some(gpu_va);
            }
            parts.push(ObjPart { cookie, same_va, map_ptr, size, chunk: Some(chunk) });
        }
        if parts.is_empty() {
            return Err(Errno(libc::ENOMEM));
        }
        // Imported in reverse: restore BO order, then verify the layout is the contiguous
        // range the guest's pointers assume (base + offset per chunk).
        parts.reverse();
        let va_of = |p: &ObjPart| -> u64 {
            if p.map_ptr != 0 {
                p.map_ptr as u64
            } else {
                p.cookie
            }
        };
        let base_va = va_of(&parts[0]);
        {
            let mut off = 0u64;
            let mut bad = false;
            for p in &parts {
                if va_of(p) != base_va + off {
                    bad = true;
                    break;
                }
                off += p.size;
            }
            if bad {
                err!(
                    self,
                    "gpu: mali: BO of {total} bytes in {} chunks does not form one adjacent range from {base_va:#x}; refused",
                    parts.len()
                );
                self.free_parts(fd, parts);
                return Err(Errno(libc::ENOMEM));
            }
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
            // ENOENT (not EINVAL): the blob may simply not be created yet — its
            // RESOURCE_CREATE_BLOB is still on virtio-gpu's slow lane while this SUBMIT_3D
            // came in on the fast lane. virtio_gpu maps ENOENT to INVALID_RESOURCE_ID,
            // whose fast-lane retry waits for the slow lane and runs the command again.
            let r = st.res.get(&res).ok_or(Errno(libc::ENOENT))?;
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
        let subs = self.stats.n.swap(0, Ordering::Relaxed);
        let retired = self.stats.retired.swap(0, Ordering::Relaxed);
        let sub_sum = self.stats.sum_us.swap(0, Ordering::Relaxed);
        let sub_max = self.stats.max_us.swap(0, Ordering::Relaxed);
        let synced = self.stats.synced_bytes.swap(0, Ordering::Relaxed);
        let pending: usize =
            st.ctx.values().map(|c| c.shared.pending.lock().unwrap_or_else(|e| e.into_inner()).len()).sum();
        (self.log)(
            1,
            &format!(
                "gpu: 10 s: host blobs {} ({} MiB), made +{} unref'd +{}, refused {}; submissions +{} (submit->retire mean {} us max {} us), retired +{}, pending {}, synced +{} MiB",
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
                subs,
                sub_sum.checked_div(retired).unwrap_or(0),
                sub_max,
                retired,
                pending,
                synced >> 20,
            ),
        );
        st.t.blob_n = 0;
        st.t.blob_sum = 0;
    }

    #[allow(clippy::too_many_arguments)] // mirrors the Gpu3d::create_blob signature
    fn create_blob_now(
        &self,
        st: &mut State,
        ctx_id: u32,
        res: u32,
        blob_mem: u32,
        _flags: u32,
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
        // No total-size cap here: pages() splits the blob into <=MAX_BO udmabuf chunks and
        // import_pages imports them back to back at adjacent VAs (the guest's 128 MiB
        // workspace BO rides on this). Per-import limits fail in import_pages instead.
        match blob_mem {
            x if x == crate::gpu3d::BLOB_HOST3D => {
                let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                if c.shmem.is_some() {
                    return Err(refuse("context already has a shmem"));
                }
                let off = st.pool.alloc(size).ok_or(Errno(libc::ENOMEM))?;
                // The shmem header the guest reads first: seqno (0) and rsp_mem_offset (8,
                // responses start there). Zero would make the guest refuse the device
                // ("the host set no response area in the shmem").
                self.pool_write(off, &0u32.to_le_bytes());
                self.pool_write(off + 4, &(SHMEM_SIZE as u32).to_le_bytes());
                c.shmem = Some((res, off, size));
                st.res
                    .insert(res, Res { kind: Kind::Shmem { off, size }, first_addr: self.pool_pa + off, exec: false });
                Ok(())
            }
            x if x == crate::gpu3d::BLOB_HOST3D_GUEST || x == crate::gpu3d::BLOB_GUEST => {
                // Guest-pages blob (a display surface on ctx 0, or a host-3d guest BO): stored
                // as pages here, imported into a context when it attaches (object_for).
                if entries.is_empty() {
                    return Err(refuse("guest-pages blob with no guest pages"));
                }
                let first_addr = entries[0].addr;
                let pages = self.pages(entries)?;
                if pages.size() != size {
                    return Err(refuse("guest pages do not cover the blob"));
                }
                st.res.insert(res, Res { kind: Kind::Pages(pages), first_addr, exec: false });
                st.blob_res.insert((ctx_id, blob_id), res);
                Ok(())
            }
            _ => Err(refuse("blob memory this renderer does not serve")),
        }
    }

    fn dispatch(&self, ctx_id: u32, cmd: u32, req: &[u8], len: usize) -> Result<Option<Rsp>, Errno> {
        match cmd {
            x if x == ccmd::GET_PARAM => {
                let st = self.st();
                let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                let mut rsp = self.rsp(c, req, 16)?;
                let param = le::u32(req, ccmd::GET_PARAM_PARAM);
                let (ret, value): (i32, u64) = match param {
                    PARAM_SYSTEM_TIMESTAMP => (0, xh_core::time::monotonic_ns()),
                    PARAM_SELECTED_COHERENCY => (0, COHERENCY_NONE as u64),
                    _ => match self.params.get(param as usize) {
                        Some(Some(v)) => (0, *v),
                        _ => (-libc::EINVAL, 0),
                    },
                };
                le::put_u32(&mut rsp.0, ccmd::GET_PARAM_RSP_RET, ret as u32);
                le::put_u64(&mut rsp.0, ccmd::GET_PARAM_RSP_VALUE, value);
                Ok(Some(rsp))
            }
            x if x == ccmd::CREATE_BO => {
                // The BO was made as a virtio resource (create_blob with its guest pages); the ccmd
                // asks for it in this context. Import it now so GET_BO_OFFSET and submits see it.
                let blob_id = le::u32(req, ccmd::CREATE_BO_BLOB_ID) as u64;
                let st = self.st();
                let res = match st.blob_res.get(&(ctx_id, blob_id)) {
                    Some(r) => *r,
                    None => {
                        // The blob's RESOURCE_CREATE_BLOB is still in flight on the slow lane
                        // (SUBMIT_3D overtakes it): import is deferred to GET_BO_OFFSET /
                        // submit time, which object_for does on demand. Not an error.
                        (self.log)(
                            2,
                            &format!(
                                "gpu: mali: context {ctx_id}: CREATE_BO blob_id {blob_id} not yet created, deferred"
                            ),
                        );
                        return Ok(None);
                    }
                };
                drop(st);
                let mut st = self.st();
                self.object_for(&mut st, ctx_id, res).inspect_err(|e| {
                    err!(self, "gpu: mali: context {ctx_id}: CREATE_BO blob {res}: {e}");
                })?;
                Ok(None)
            }
            x if x == ccmd::GET_BO_OFFSET => {
                let mut st = self.st();
                let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                let res = le::u32(req, ccmd::GET_BO_OFFSET_RES_ID);
                let mut rsp = self.rsp(c, req, 16)?;
                match self.object_for(&mut st, ctx_id, res) {
                    Ok((va, _, _)) => {
                        le::put_u32(&mut rsp.0, ccmd::GET_BO_OFFSET_RSP_RET, 0);
                        le::put_u64(&mut rsp.0, ccmd::GET_BO_OFFSET_RSP_OFFSET, va);
                    }
                    // Not created yet (slow lane): fail the SUBMIT_3D retryably (ENOENT ->
                    // INVALID_RESOURCE_ID) instead of answering an in-shmem error the guest
                    // treats as fatal. Other failures keep the in-shmem ret.
                    Err(e) if e.0 == libc::ENOENT => return Err(e),
                    Err(e) => le::put_u32(&mut rsp.0, ccmd::GET_BO_OFFSET_RSP_RET, -e.0 as u32),
                }
                Ok(Some(rsp))
            }
            x if x == ccmd::MMAP_BO => {
                let mut st = self.st();
                let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                let res = le::u32(req, ccmd::MMAP_BO_RES_ID);
                let mut rsp = self.rsp(c, req, 16)?;
                match self.object_for(&mut st, ctx_id, res) {
                    Ok((va, _, _)) => {
                        le::put_u32(&mut rsp.0, ccmd::MMAP_BO_RSP_RET, 0);
                        le::put_u64(&mut rsp.0, ccmd::MMAP_BO_RSP_OFFSET, va);
                    }
                    Err(e) if e.0 == libc::ENOENT => return Err(e),
                    Err(e) => le::put_u32(&mut rsp.0, ccmd::MMAP_BO_RSP_RET, -e.0 as u32),
                }
                Ok(Some(rsp))
            }
            x if x == ccmd::WAIT_BO => Ok(None),
            x if x == ccmd::MADVISE => Ok(None),
            x if x == ccmd::SUBMIT => self.submit_ccmd(ctx_id, req, len),
            _ => Err(Errno(libc::EINVAL)),
        }
    }

    fn submit_ccmd(&self, ctx_id: u32, req: &[u8], _len: usize) -> Result<Option<Rsp>, Errno> {
        let jc = le::u64(req, ccmd::SUBMIT_JC);
        let requirements = le::u32(req, ccmd::SUBMIT_REQUIREMENTS);
        let n = le::u32(req, ccmd::SUBMIT_RES_COUNT) as usize;
        let mut res_ids = Vec::with_capacity(n);
        for i in 0..n {
            res_ids.push(le::u32(req, ccmd::SUBMIT_PAYLOAD + i * 4));
        }
        // Phase 1: lock st, do object_for imports, collect sync ranges, fd, shared, jc_va.
        // st is released before any ioctl so the Mali-wide lock isn't held across MEM_SYNC /
        // JOB_SUBMIT syscalls.
        let (fd, shared) = {
            let st = self.st();
            let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            (c.fd.as_raw_fd(), c.shared.clone())
        }; // st and c dropped here

        let (ranges, jc_va) = {
            let mut st = self.st();
            let mut ranges = Vec::with_capacity(res_ids.len());
            for &res in &res_ids {
                let (va, size, host) = self.object_for(&mut st, ctx_id, res).inspect_err(|e| {
                    err!(self, "gpu: mali: context {ctx_id}: SUBMIT payload res {res}: {e}");
                })?;
                ranges.push(SyncRange { addr: va, gpu_addr: host as u64, len: size });
            }
            // The JC's BO may not be in the payload: add its range too, and verify the JC lands in
            // an imported BO. The VA passes through unchanged: GET_BO_OFFSET returned the mmap VA,
            // and on this DDK that is the GPU VA the kernel registered (SAME_VA), so descriptor-
            // internal pointers and the JC array element are already kernel VAs.
            let jc_va = {
                let mut found = 0u64;
                if let Some(c) = st.ctx.get(&ctx_id) {
                    for o in c.objects.values() {
                        if jc >= o.gpu_va && jc < o.gpu_va + o.size {
                            found = jc;
                            if !ranges.iter().any(|r| r.addr == o.gpu_va && r.len == o.size) {
                                ranges.push(SyncRange { addr: o.gpu_va, gpu_addr: o.host_ptr as u64, len: o.size });
                            }
                            break;
                        }
                    }
                }
                found
            };
            if jc_va == 0 {
                return Err(Errno(libc::EINVAL));
            }
            (ranges, jc_va)
        }; // st released here

        // Phase 2: sync + submit ioctls without holding st.
        self.sync_ranges_now(fd, &ranges);
        // The JC array on the stack: a zeroed 64-byte buffer with the chain head in [0] and the
        // atom sideband at +0x28: this job's tag byte, a count byte (1), and the translated-
        // requirements word at +0x2c (1 when the FS bit is set, else requirements+1). The
        // kernel echoes the tag in the completion event's second word; the reader matches on
        // it (see Atom). Tag 0 is never allocated: it marks the submit-accept event.
        let tag = shared.alloc_tag();
        let reqword: u64 = if requirements & 1 != 0 { 1 } else { requirements as u64 + 1 };
        let mut jcs = [0u64; 8];
        jcs[0] = jc_va;
        jcs[5] = (tag as u64) | (1 << 8) | (reqword << 32);
        let mut js = KbaseJobSubmit { jc: jcs.as_ptr() as u64, nr: 1, flags: 0x40 };
        call(fd, KBASE_IOCTL_JOB_SUBMIT, &mut js).inspect_err(|e| {
            err!(self, "gpu: mali: context {ctx_id}: JOB_SUBMIT jc 0x{jc_va:x}: {e}");
        })?;

        // Phase 3: lock st to record the atom and signal the reader.
        let submitted = now_us();
        {
            let st = self.st();
            shared.stats.n.fetch_add(1, Ordering::Relaxed);
            shared.stats.synced_bytes.fetch_add(ranges.iter().map(|r| r.len).sum::<u64>(), Ordering::Relaxed);
            st.ctx.get(&ctx_id).unwrap().shared.pending.lock().unwrap().push_back(Atom {
                tag,
                ring: 0,
                fence: 0,
                stamped: false,
                completed: false,
                ranges,
                submitted_us: submitted,
                jc: jc_va,
            });
        }
        shared.signal_submit();
        if shared.render {
            crate::frame_path::render_submit(submitted);
        }
        Ok(None)
    }
}

/// The reader thread of one context: while jobs are in flight, poll the kbase fd for events
/// (the poll for a job is entered only after its submit: a waiter already registered at
/// submit time can miss its events on this DDK, measured; see CtxShared::signal_submit),
/// match completion events to atoms by tag and retire stamped atoms, syncing each finished
/// job's ranges first. Submit-accept events (tag 0) and unmatched events are ignored: the
/// job may not have executed yet when its accept event arrives.
fn reader_loop(ctx_id: u32, shared: Arc<CtxShared>) {
    let fd = shared.fd.as_raw_fd();
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let mut buf = [0u8; 24];
    loop {
        // Retire the oldest completed+stamped atom, if any.
        let done = {
            let mut pend = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            pend.iter().position(|a| a.completed && a.stamped).map(|i| pend.remove(i).expect("position checked"))
        };
        if let Some(atom) = done {
            let sync_start = now_us();
            for rg in &atom.ranges {
                let mut sy = KbaseMemSync { addr: rg.addr, gpu_addr: rg.gpu_addr, len: rg.len, ty: 2, pad: 0 };
                if let Err(e) = call(fd, KBASE_IOCTL_MEM_SYNC, &mut sy) {
                    (shared.log)(
                        0,
                        &format!(
                            "gpu: mali: context {ctx_id}: post-submit MEM_SYNC of {} bytes at 0x{:x}: {e}",
                            rg.len, rg.gpu_addr
                        ),
                    );
                }
            }
            if atom.submitted_us != 0 {
                let lat = now_us().saturating_sub(atom.submitted_us);
                if lat > 1_000_000 {
                    // A job that took seconds to retire: the guest's fence completed long
                    // ago through an early path, so surfaces are read before this job's
                    // writes land (black frames). Name it: sync time split out below.
                    (shared.log)(
                        0,
                        &format!(
                            "gpu: mali: context {ctx_id}: slow retire {} ms (submit->sync {} ms, jc {:#x}, {} ranges, {} MiB, fence {})",
                            lat / 1000,
                            sync_start.saturating_sub(atom.submitted_us) / 1000,
                            atom.jc,
                            atom.ranges.len(),
                            atom.ranges.iter().map(|r| r.len).sum::<u64>() >> 20,
                            atom.fence
                        ),
                    );
                }
                shared.stats.retired.fetch_add(1, Ordering::Relaxed);
                shared.stats.sum_us.fetch_add(lat, Ordering::Relaxed);
                shared.stats.max_us.fetch_max(lat, Ordering::Relaxed);
                if shared.render {
                    crate::frame_path::render_retired(now_us(), lat);
                }
            }
            if let Some(retire) = &shared.retire {
                retire(ctx_id, atom.ring, atom.fence);
            }
            continue;
        }
        // Drop a completed atom no fence stamped (an unfenced tiler job: its batch's fence
        // went to the frag atom behind it), but only once a newer atom exists behind it —
        // a fence for it is stamped synchronously with its own submit, so by then none is
        // coming. Ranges are synced like a retire's; no fence is signalled.
        let dropped = {
            let mut pend = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            match pend.iter().position(|a| a.completed && !a.stamped) {
                Some(i) if i + 1 < pend.len() => Some(pend.remove(i).expect("position checked")),
                _ => None,
            }
        };
        if let Some(atom) = dropped {
            for rg in &atom.ranges {
                let mut sy = KbaseMemSync { addr: rg.addr, gpu_addr: rg.gpu_addr, len: rg.len, ty: 2, pad: 0 };
                if let Err(e) = call(fd, KBASE_IOCTL_MEM_SYNC, &mut sy) {
                    (shared.log)(
                        0,
                        &format!(
                            "gpu: mali: context {ctx_id}: post-submit MEM_SYNC of {} bytes at 0x{:x}: {e}",
                            rg.len, rg.gpu_addr
                        ),
                    );
                }
            }
            continue;
        }
        if shared.reader.lock().unwrap_or_else(|e| e.into_inner()).closed {
            return;
        }
        let has_incomplete = shared.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|a| !a.completed);
        if has_incomplete {
            // One event per readiness, exactly 24 bytes (a wider read could swallow the next
            // job's event). The fd stays blocking; poll readability means the read is at once.
            // Short slices: a settled poller can miss the wakeup on this DDK (measured), so
            // the timeout bounds how long a completion waits to be noticed.
            let r = unsafe { libc::poll(&mut pfd, 1, 2) };
            if r > 0 {
                let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n == 24 {
                    let tag = buf[4];
                    if tag != 0 {
                        let mut pend = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(a) = pend.iter_mut().find(|a| a.tag == tag) {
                            a.completed = true;
                        }
                    }
                }
            } else if r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        } else {
            // Nothing in flight and nothing to retire (checked just above, unlocked): wait
            // for the next submit/stamp, rechecking under the lock first so a submit that
            // landed in between (its signal already sent) is not slept through.
            let st = shared.reader.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                return;
            }
            let incomplete = shared.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|a| !a.completed);
            if !incomplete {
                let _guard = shared.wake.wait(st).unwrap_or_else(|e| e.into_inner());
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
        // virgl_renderer_capset_drm: wire_format, version 1.1.0, context type 5 (Panfrost) as
        // the fifth word (+16: the guest kernel reads it there), param = coherency mode.
        let mut b = [0u8; 24];
        le::put_u32(&mut b, 0, 0);
        le::put_u32(&mut b, 4, 1);
        le::put_u32(&mut b, 8, 1);
        le::put_u32(&mut b, 12, 0);
        le::put_u32(&mut b, 16, 5);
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
        let shared = Arc::new(CtxShared {
            fd: dup_fd,
            pending: Mutex::new(VecDeque::new()),
            reader: Mutex::new(ReaderState::default()),
            wake: Condvar::new(),
            retire: self.retire.get().cloned(),
            log: self.log,
            stats: self.stats.clone(),
            render: name.contains("backboardd"),
        });
        let sh = shared.clone();
        std::thread::spawn(move || reader_loop(id, sh));
        st.ctx.insert(id, Context { fd, shmem: None, objects: HashMap::new(), shared });
        Ok(())
    }

    fn ctx_destroy(&self, id: u32) {
        let gone = self.st().ctx.remove(&id);
        if let Some(c) = gone {
            c.shared.close();
        }
    }

    fn submit(&self, id: u32, commands: &[u8]) -> Result<(), Errno> {
        // Context existence check without holding st across the command loop.
        {
            let st = self.st();
            if !st.ctx.contains_key(&id) {
                return Err(Errno(libc::EINVAL));
            }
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
            match self.dispatch(id, cmd, &req, len) {
                Ok(rsp) => {
                    // Lock st briefly to get the context for respond.
                    let st = self.st();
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
        let mut st = self.st();
        self.report(&mut st, now);
        Ok(())
    }

    fn submit_fence(&self, id: u32, ring: u32, fence: u64) -> Result<(), Errno> {
        let shared = {
            let st = self.st();
            let c = st.ctx.get(&id).ok_or(Errno(libc::EINVAL))?;
            c.shared.clone()
        };
        // Stamp the newest unstamped atom: virtio calls this immediately after the fenced
        // command, so the newest unstamped atom is that command's frag job. (The oldest was
        // the batch's unfenced tiler: the fence retired when the tiler completed — before
        // the frag ran — and one unstamped atom leaked per batch for the whole session.)
        // The reader thread retires it once its completion event arrives, syncing its ranges
        // first. With no atom in flight the fence retires at once (tag-0 placeholder,
        // already completed).
        {
            let mut pend = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(a) = pend.iter_mut().rev().find(|a| !a.stamped) {
                a.ring = ring;
                a.fence = fence;
                a.stamped = true;
            } else {
                pend.push_back(Atom {
                    tag: 0,
                    ring,
                    fence,
                    stamped: true,
                    completed: true,
                    ranges: Vec::new(),
                    submitted_us: 0,
                    jc: 0,
                });
            }
        }
        shared.signal_stamp();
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
        st.blob_res.retain(|_, v| *v != res);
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

    fn shutdown(&self) {
        // The Mali renderer has no power hold to drop here. The global limits are restored only
        // by `finalize`, after the virtio-gpu workers can no longer import a udmabuf.
    }

    fn finalize(&self) -> bool {
        let mut slot = self.udmabuf_limits.lock().unwrap_or_else(|e| e.into_inner());
        restore_udmabuf_limits(&mut slot)
    }
}

impl Drop for Mali {
    fn drop(&mut self) {
        let slot = self.udmabuf_limits.get_mut().unwrap_or_else(|e| e.into_inner());
        if !restore_udmabuf_limits(slot) {
            // The exact write-ahead manifest remains for the shell return's SIGKILL fallback.
            (self.log)(
                0,
                "gpu: mali: the global udmabuf limits are still pending; the return's ownership manifest keeps them",
            );
        }
    }
}

/// Why a Mali renderer could not be opened.
///
/// `udmabuf_restore_pending` means the global udmabuf limits could not be restored yet. The
/// caller must abort the session instead of continuing with another renderer or restarting the
/// guest: the write-ahead manifest is the shell return's fallback.
#[derive(Debug)]
pub struct MaliOpenError {
    pub why: String,
    pub udmabuf_restore_pending: bool,
}

/// The Mali renderer over /dev/mali0, over the same RAM and pool as [`crate::gpu3d::kgsl_open`]; the pool is
/// guest physical `pool_pa` (`pool_size` bytes, mapped at `pool_host`). This entry point does not own
/// the global udmabuf limits (the self-test uses it under a separately owned guard). Err(why) when the
/// node is not a supported Mali or cannot be probed.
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
    open_inner(ram_fd, ram_phys, ram_size, ram_host, pool_host, pool_pa, pool_size, log, None).map_err(|e| e.why)
}

/// The Mali renderer with ownership of the global udmabuf limits it needs.
///
/// The renderer restores `udmabuf_limits` after the virtio-gpu workers have stopped, or as a
/// last attempt when it drops. If opening the device fails, the limits are restored before this
/// returns the error; the write-ahead manifest remains if that restore needs the shell fallback.
#[allow(clippy::too_many_arguments)]
pub fn open_with_udmabuf_limits(
    ram_fd: RawFd,
    ram_phys: u64,
    ram_size: u64,
    ram_host: usize,
    pool_host: usize,
    pool_pa: u64,
    pool_size: u64,
    log: LogFn,
    udmabuf_limits: UdmabufLimits,
) -> Result<Box<dyn Gpu3d>, MaliOpenError> {
    open_inner(ram_fd, ram_phys, ram_size, ram_host, pool_host, pool_pa, pool_size, log, Some(udmabuf_limits))
}

#[allow(clippy::too_many_arguments)]
fn open_inner(
    ram_fd: RawFd,
    ram_phys: u64,
    ram_size: u64,
    ram_host: usize,
    pool_host: usize,
    pool_pa: u64,
    pool_size: u64,
    log: LogFn,
    mut udmabuf_limits: Option<UdmabufLimits>,
) -> Result<Box<dyn Gpu3d>, MaliOpenError> {
    let probe = match probe() {
        Ok(probe) => probe,
        Err(why) => {
            let udmabuf_restore_pending = !restore_udmabuf_limits(&mut udmabuf_limits);
            return Err(MaliOpenError { why, udmabuf_restore_pending });
        }
    };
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
    // The Panfrost GET_PARAM table (drm_panfrost_param indices), from the gpuprops blob:
    // feature words at their blob offsets (mined on the A17's blob and verified against the
    // original renderer's answers), thread limits as the Bifrost constants they are.
    // Params not listed stay None (EINVAL), as the original renderer answers them.
    let prop_u32 = |off: usize| -> u64 {
        match probe.props.get(off..off + 4) {
            Some(b) => u32::from_le_bytes(b.try_into().unwrap()) as u64,
            None => 0,
        }
    };
    let prop_u64 = |off: usize| -> u64 {
        match probe.props.get(off..off + 8) {
            Some(b) => u64::from_le_bytes(b.try_into().unwrap()),
            None => 0,
        }
    };
    let mut params: [Option<u64>; 45] = [None; 45];
    params[0] = Some(probe.product as u64); // GPU_PROD_ID
    params[1] = Some(probe.revision as u64); // GPU_REVISION
    params[2] = Some(prop_u64(0xb5)); // SHADER_PRESENT
    params[8] = Some(prop_u32(0xe5)); // L2_FEATURES
    params[10] = Some(prop_u32(0x1a5)); // TILER_FEATURES
    params[11] = Some(1); // MEM_FEATURES
    params[12] = Some(prop_u32(0x109)); // MMU_FEATURES
    params[13] = Some(prop_u32(0x1f5)); // THREAD_FEATURES
    params[14] = Some(0x400); // MAX_THREADS
    params[15] = Some(0x200); // THREAD_MAX_WORKGROUP_SZ
    params[18] = Some(prop_u32(0x2e)); // TEXTURE_FEATURES0
    params[19] = Some(prop_u32(0x36)); // TEXTURE_FEATURES1
    params[20] = Some(prop_u32(0x3e)); // TEXTURE_FEATURES2
    params[21] = Some(prop_u32(0x46)); // TEXTURE_FEATURES3
    params[39] = Some(0x400); // THREAD_TLS_ALLOC
    params[40] = Some(0); // AFBC_FEATURES
    params[43] = Some(3); // ALLOWED_JM_CTX_PRIORITIES
    Ok(Box::new(Mali {
        ram_fd,
        ram_phys,
        ram_size,
        ram_host,
        pool_host,
        pool_size,
        pool_pa,
        probe,
        params,
        log,
        errors: AtomicU32::new(0),
        stats: Arc::new(SubStats::default()),
        import_lock: Mutex::new(()),
        st: Mutex::new(State {
            ctx: HashMap::new(),
            res: HashMap::new(),
            blob_res: HashMap::new(),
            pool: crate::gpu3d::Pool::new(pool_size),
            t: Totals::default(),
            since: now_us(),
            context_lines: 0,
        }),
        retire: OnceLock::new(),
        udmabuf_limits: Mutex::new(udmabuf_limits),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, FileTimes};
    use std::time::{Duration, SystemTime};

    const MTIME_SENTINEL: u64 = 1_600_000_000;

    fn test_log(_level: u8, _line: &str) {}

    /// One scripted operation on a fake parameter.
    enum FakeOp {
        /// The value to return, or None for a read error.
        Read(Option<String>),
        /// A write result and the value left behind. `after` overrides the
        /// requested value; a failed write with `after` models the ambiguous
        /// case where the kernel changed the value but the write reported an
        /// error.
        Write { fail: bool, after: Option<String> },
    }

    /// A deterministic stand-in for the two sysfs operations. The manifest is
    /// still a real file, so its atomic installation and mode are exercised.
    struct FakeIo {
        values: Mutex<std::collections::HashMap<String, String>>,
        ops: Mutex<std::collections::HashMap<String, std::collections::VecDeque<FakeOp>>>,
    }

    impl FakeIo {
        fn new(values: &[(&str, u64)]) -> FakeIo {
            let values = values.iter().map(|(name, value)| ((*name).to_owned(), value.to_string())).collect();
            FakeIo { values: Mutex::new(values), ops: Mutex::new(std::collections::HashMap::new()) }
        }

        fn script(&self, name: &str, ops: Vec<FakeOp>) {
            self.ops.lock().unwrap().insert(name.to_owned(), ops.into());
        }

        fn value(&self, name: &str) -> String {
            self.values.lock().unwrap().get(name).cloned().unwrap_or_default()
        }

        fn set(&self, name: &str, value: u64) {
            self.values.lock().unwrap().insert(name.to_owned(), value.to_string());
        }

        fn key(path: &Path) -> String {
            path.file_name().and_then(|name| name.to_str()).unwrap_or_default().to_owned()
        }
    }

    impl LimitIo for FakeIo {
        fn read(&self, path: &Path) -> std::io::Result<String> {
            let key = FakeIo::key(path);
            let op = self.ops.lock().unwrap().get_mut(&key).and_then(|ops| ops.pop_front());
            match op {
                Some(FakeOp::Read(value)) => value.ok_or_else(|| std::io::Error::other("the scripted read failed")),
                Some(FakeOp::Write { .. }) => panic!("a scripted write was used for a read of {key}"),
                None => Ok(self.value(&key)),
            }
        }

        fn write(&self, path: &Path, value: &str) -> std::io::Result<()> {
            let key = FakeIo::key(path);
            let op = self.ops.lock().unwrap().get_mut(&key).and_then(|ops| ops.pop_front());
            match op {
                Some(FakeOp::Write { fail, after }) => {
                    if let Some(after) = after {
                        self.values.lock().unwrap().insert(key, after);
                    } else if !fail {
                        self.values.lock().unwrap().insert(key, value.to_owned());
                    }
                    if fail {
                        Err(std::io::Error::other("the scripted write failed"))
                    } else {
                        Ok(())
                    }
                }
                Some(FakeOp::Read(_)) => panic!("a scripted read was used for a write of {key}"),
                None => {
                    self.values.lock().unwrap().insert(key, value.to_owned());
                    Ok(())
                }
            }
        }
    }

    impl LimitIo for Arc<FakeIo> {
        fn read(&self, path: &Path) -> std::io::Result<String> {
            (**self).read(path)
        }

        fn write(&self, path: &Path, value: &str) -> std::io::Result<()> {
            (**self).write(path, value)
        }
    }

    /// A temporary stand-in for /sys/module/udmabuf/parameters, removed when the test ends.
    struct FakeParameters {
        root: PathBuf,
    }

    impl FakeParameters {
        fn new() -> FakeParameters {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nonce = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!("xnuhost-udmabuf-{}-{serial}-{nonce}", std::process::id()));
            fs::create_dir(&root).expect("create the fake udmabuf parameter directory");
            FakeParameters { root }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.join(name)
        }

        fn manifest(&self) -> PathBuf {
            self.root.join("ownership-manifest")
        }

        fn set(&self, name: &str, value: u64) {
            fs::write(self.path(name), value.to_string()).expect("write the fake udmabuf parameter");
        }

        fn get(&self, name: &str) -> u64 {
            fs::read_to_string(self.path(name))
                .expect("read the fake udmabuf parameter")
                .trim()
                .parse()
                .expect("parse the fake udmabuf parameter")
        }

        fn set_mtime(&self, name: &str) {
            let file = fs::OpenOptions::new().write(true).open(self.path(name)).expect("open the fake parameter");
            file.set_times(FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(MTIME_SENTINEL)))
                .expect("set the fake parameter's mtime");
        }

        fn mtime(&self, name: &str) -> SystemTime {
            fs::metadata(self.path(name)).expect("stat the fake parameter").modified().expect("mtime")
        }
    }

    impl Drop for FakeParameters {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn udmabuf_limits_restore_originals_on_drop() {
        let parameters = FakeParameters::new();
        parameters.set("list_limit", 1024);
        parameters.set("size_limit_mb", 64);

        let limits = UdmabufLimits::raise_in(&parameters.root, test_log, Some(&parameters.manifest()));
        assert_eq!(parameters.get("list_limit"), UDMABUF_LIST_LIMIT);
        assert_eq!(parameters.get("size_limit_mb"), UDMABUF_SIZE_LIMIT_MB);

        drop(limits);
        assert_eq!(parameters.get("list_limit"), 1024);
        assert_eq!(parameters.get("size_limit_mb"), 64);
    }

    #[test]
    fn udmabuf_limits_do_not_rewrite_unchanged_or_higher_values() {
        let parameters = FakeParameters::new();
        parameters.set("list_limit", UDMABUF_LIST_LIMIT);
        parameters.set("size_limit_mb", UDMABUF_SIZE_LIMIT_MB + 1);
        parameters.set_mtime("list_limit");
        parameters.set_mtime("size_limit_mb");
        let list_mtime = parameters.mtime("list_limit");
        let size_mtime = parameters.mtime("size_limit_mb");

        let limits = UdmabufLimits::raise_in(&parameters.root, test_log, Some(&parameters.manifest()));
        assert!(limits.changed.is_empty());
        assert_eq!(parameters.mtime("list_limit"), list_mtime);
        assert_eq!(parameters.mtime("size_limit_mb"), size_mtime);

        drop(limits);
        assert_eq!(parameters.mtime("list_limit"), list_mtime);
        assert_eq!(parameters.mtime("size_limit_mb"), size_mtime);
    }

    #[test]
    fn udmabuf_limits_leave_a_value_changed_by_someone_else_alone() {
        let parameters = FakeParameters::new();
        parameters.set("list_limit", 1024);
        parameters.set("size_limit_mb", 64);

        let mut limits = UdmabufLimits::raise_in(&parameters.root, test_log, Some(&parameters.manifest()));
        parameters.set("list_limit", 4096);
        limits.restore();

        assert_eq!(parameters.get("list_limit"), 4096);
        assert_eq!(parameters.get("size_limit_mb"), 64);
        drop(limits);
        assert_eq!(parameters.get("list_limit"), 4096);
    }

    #[test]
    fn owned_udmabuf_limits_keep_a_failed_restore_pending_for_a_retry() {
        let parameters = FakeParameters::new();
        parameters.set("list_limit", 1024);
        parameters.set("size_limit_mb", 64);

        let mut slot = Some(UdmabufLimits::raise_in(&parameters.root, test_log, Some(&parameters.manifest())));
        let list_path = parameters.path("list_limit");
        // A directory at the parameter's path is readable as a path but not as a number: the
        // restore fails without changing the value the guard owns.
        fs::remove_file(&list_path).expect("remove the fake list limit");
        fs::create_dir(&list_path).expect("replace the fake list limit with a directory");

        restore_udmabuf_limits(&mut slot);
        assert!(slot.as_ref().expect("the failed restore kept its owner").restore_pending());
        assert_eq!(parameters.get("size_limit_mb"), 64);

        fs::remove_dir(&list_path).expect("remove the fake list limit directory");
        fs::write(&list_path, UDMABUF_LIST_LIMIT.to_string()).expect("restore the fake list limit's target");
        restore_udmabuf_limits(&mut slot);
        assert!(slot.is_none());
        assert_eq!(parameters.get("list_limit"), 1024);
        assert_eq!(parameters.get("size_limit_mb"), 64);
    }

    #[test]
    fn udmabuf_limits_restore_is_idempotent() {
        let parameters = FakeParameters::new();
        parameters.set("list_limit", 1024);
        parameters.set("size_limit_mb", 64);

        let mut limits = UdmabufLimits::raise_in(&parameters.root, test_log, Some(&parameters.manifest()));
        limits.restore();
        assert_eq!(parameters.get("list_limit"), 1024);
        assert_eq!(parameters.get("size_limit_mb"), 64);
        assert!(limits.changed.is_empty());

        parameters.set_mtime("list_limit");
        parameters.set_mtime("size_limit_mb");
        let list_mtime = parameters.mtime("list_limit");
        let size_mtime = parameters.mtime("size_limit_mb");
        limits.restore();
        assert_eq!(parameters.mtime("list_limit"), list_mtime);
        assert_eq!(parameters.mtime("size_limit_mb"), size_mtime);

        drop(limits);
        assert_eq!(parameters.mtime("list_limit"), list_mtime);
        assert_eq!(parameters.mtime("size_limit_mb"), size_mtime);
    }

    #[test]
    fn udmabuf_manifest_records_the_exact_nondefault_originals() {
        let parameters = FakeParameters::new();
        parameters.set("list_limit", 4096);
        parameters.set("size_limit_mb", 32);

        let limits = UdmabufLimits::raise_in(&parameters.root, test_log, Some(&parameters.manifest()));
        assert!(limits.usable());
        assert_eq!(
            fs::read_to_string(parameters.manifest()).expect("read the ownership manifest"),
            "oneios-udmabuf-v1\nlist_limit 4096 1048576\nsize_limit_mb 32 256\n"
        );
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &fs::metadata(parameters.manifest()).expect("stat the ownership manifest").permissions(),
        );
        assert_eq!(mode & 0o777, 0o600, "the ownership manifest must be mode 0600");

        drop(limits);
        assert_eq!(parameters.get("list_limit"), 4096);
        assert_eq!(parameters.get("size_limit_mb"), 32);
        assert!(!parameters.manifest().exists());
    }

    #[test]
    fn udmabuf_manifest_failure_leaves_every_global_value_unchanged() {
        let parameters = FakeParameters::new();
        parameters.set("list_limit", 1024);
        parameters.set("size_limit_mb", 64);
        let missing_parent = parameters.root.join("missing").join("ownership-manifest");

        let limits = UdmabufLimits::raise_in(&parameters.root, test_log, Some(&missing_parent));
        assert!(!limits.usable());
        assert_eq!(parameters.get("list_limit"), 1024);
        assert_eq!(parameters.get("size_limit_mb"), 64);
        assert!(!missing_parent.exists());
    }

    #[test]
    fn a_failed_manifest_removal_stays_retryable() {
        let parameters = FakeParameters::new();
        parameters.set("list_limit", 1024);
        parameters.set("size_limit_mb", 64);
        let mut slot = Some(UdmabufLimits::raise_in(&parameters.root, test_log, Some(&parameters.manifest())));
        assert!(parameters.manifest().exists());

        // Removing a file needs write permission on its directory. The values
        // restore, but the ownership record cannot be removed yet, so the
        // finalization must remain unsuccessful and keep its owner for a retry.
        fs::set_permissions(&parameters.root, std::os::unix::fs::PermissionsExt::from_mode(0o500))
            .expect("make the manifest directory read-only");
        assert!(!restore_udmabuf_limits(&mut slot), "a manifest that remains is not a successful finalization");
        assert!(slot.is_some(), "the finalizer must keep its owner while the manifest remains");
        assert!(parameters.manifest().exists(), "the ownership manifest must remain for a retry");

        fs::set_permissions(&parameters.root, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("make the manifest directory writable again");
        assert!(restore_udmabuf_limits(&mut slot), "the next attempt must remove the ownership manifest");
        assert!(slot.is_none(), "a completed finalization must release its owner");
        assert!(!parameters.manifest().exists());
        assert_eq!(parameters.get("list_limit"), 1024);
        assert_eq!(parameters.get("size_limit_mb"), 64);
    }

    #[test]
    fn an_ambiguous_raise_that_reached_the_target_stays_owned() {
        let parameters = FakeParameters::new();
        let io = Arc::new(FakeIo::new(&[("list_limit", 1024), ("size_limit_mb", 64)]));
        io.script(
            "list_limit",
            vec![
                FakeOp::Read(Some("1024".to_owned())),
                FakeOp::Write { fail: true, after: Some(UDMABUF_LIST_LIMIT.to_string()) },
                FakeOp::Read(Some(UDMABUF_LIST_LIMIT.to_string())),
            ],
        );
        io.script(
            "size_limit_mb",
            vec![
                FakeOp::Read(Some("64".to_owned())),
                FakeOp::Write { fail: true, after: Some(UDMABUF_SIZE_LIMIT_MB.to_string()) },
                FakeOp::Read(Some(UDMABUF_SIZE_LIMIT_MB.to_string())),
            ],
        );

        let mut limits = UdmabufLimits::raise_in_with_io(
            &parameters.root,
            test_log,
            Some(&parameters.manifest()),
            Box::new(io.clone()),
        );
        assert!(limits.usable());
        assert_eq!(limits.changed.len(), 2, "a target reached by an ambiguous write is still owned");
        assert!(parameters.manifest().exists(), "the ownership manifest must remain for the restore");

        assert!(limits.restore());
        assert_eq!(io.value("list_limit"), "1024");
        assert_eq!(io.value("size_limit_mb"), "64");
        assert!(!parameters.manifest().exists());
    }

    #[test]
    fn a_limit_that_did_not_reach_its_target_is_not_usable() {
        let parameters = FakeParameters::new();
        let io = Arc::new(FakeIo::new(&[("list_limit", 1024), ("size_limit_mb", 64)]));
        io.script(
            "list_limit",
            vec![
                FakeOp::Read(Some("1024".to_owned())),
                FakeOp::Write { fail: false, after: Some("1024".to_owned()) },
                FakeOp::Read(Some("1024".to_owned())),
            ],
        );
        io.script(
            "size_limit_mb",
            vec![
                FakeOp::Read(Some("64".to_owned())),
                FakeOp::Write { fail: false, after: Some("64".to_owned()) },
                FakeOp::Read(Some("64".to_owned())),
            ],
        );

        let limits = UdmabufLimits::raise_in_with_io(
            &parameters.root,
            test_log,
            Some(&parameters.manifest()),
            Box::new(io.clone()),
        );
        assert!(!limits.usable(), "a limit that was not raised cannot select the Mali renderer");
        assert!(limits.changed.is_empty());
        assert!(!parameters.manifest().exists());
        assert_eq!(io.value("list_limit"), "1024");
        assert_eq!(io.value("size_limit_mb"), "64");
    }

    #[test]
    fn an_unexpected_raise_stays_pending_but_is_not_usable() {
        let parameters = FakeParameters::new();
        let io = Arc::new(FakeIo::new(&[("list_limit", 1024), ("size_limit_mb", 64)]));
        io.script(
            "list_limit",
            vec![
                FakeOp::Read(Some("1024".to_owned())),
                FakeOp::Write { fail: false, after: Some("4096".to_owned()) },
                FakeOp::Read(Some("4096".to_owned())),
            ],
        );
        io.script(
            "size_limit_mb",
            vec![
                FakeOp::Read(Some("64".to_owned())),
                FakeOp::Write { fail: false, after: Some("64".to_owned()) },
                FakeOp::Read(Some("64".to_owned())),
            ],
        );

        let mut limits = UdmabufLimits::raise_in_with_io(
            &parameters.root,
            test_log,
            Some(&parameters.manifest()),
            Box::new(io.clone()),
        );
        assert!(!limits.usable(), "an unexpected value cannot select the Mali renderer");
        assert_eq!(limits.changed.len(), 1, "the uncertain value remains owned for a later check");
        assert!(parameters.manifest().exists());

        assert!(!limits.restore(), "an uncertain value remains pending for a later check");
        assert_eq!(io.value("list_limit"), "4096", "an uncertain value is not overwritten");
        assert!(parameters.manifest().exists(), "the uncertain ownership record must remain");

        io.set("list_limit", UDMABUF_LIST_LIMIT);
        assert!(limits.restore(), "the exact target resolves the uncertain ownership");
        assert_eq!(io.value("list_limit"), "1024");
        assert_eq!(io.value("size_limit_mb"), "64");
        assert!(!parameters.manifest().exists());
    }

    #[test]
    fn a_non_numeric_restore_value_is_ownership_lost() {
        let parameters = FakeParameters::new();
        let io = Arc::new(FakeIo::new(&[("list_limit", 1024), ("size_limit_mb", 64)]));
        io.script(
            "list_limit",
            vec![
                FakeOp::Read(Some("1024".to_owned())),
                FakeOp::Write { fail: false, after: Some(UDMABUF_LIST_LIMIT.to_string()) },
                FakeOp::Read(Some(UDMABUF_LIST_LIMIT.to_string())),
                // A later owner replaced the number with text. Ownership cannot
                // be proven, so this matches the shell fallback: leave it alone.
                FakeOp::Read(Some("later-owner".to_owned())),
            ],
        );

        let mut limits = UdmabufLimits::raise_in_with_io(
            &parameters.root,
            test_log,
            Some(&parameters.manifest()),
            Box::new(io.clone()),
        );
        assert!(limits.usable());
        assert!(limits.restore(), "the non-numeric value is ownership lost, not a pending retry");
        assert!(!limits.restore_pending());
        assert!(!parameters.manifest().exists());
        assert_eq!(io.value("size_limit_mb"), "64");
    }

    #[test]
    fn an_unreadable_raise_stays_owned_and_is_not_usable() {
        let parameters = FakeParameters::new();
        let io = Arc::new(FakeIo::new(&[("list_limit", 1024), ("size_limit_mb", 64)]));
        io.script(
            "list_limit",
            vec![
                FakeOp::Read(Some("1024".to_owned())),
                FakeOp::Write { fail: false, after: Some(UDMABUF_LIST_LIMIT.to_string()) },
                FakeOp::Read(None),
            ],
        );
        io.script(
            "size_limit_mb",
            vec![
                FakeOp::Read(Some("64".to_owned())),
                FakeOp::Write { fail: false, after: Some("64".to_owned()) },
                FakeOp::Read(Some("64".to_owned())),
            ],
        );

        let limits = UdmabufLimits::raise_in_with_io(
            &parameters.root,
            test_log,
            Some(&parameters.manifest()),
            Box::new(io.clone()),
        );
        assert!(!limits.usable(), "an unreadable value cannot select the Mali renderer");
        assert_eq!(limits.changed.len(), 1, "an unreadable value remains owned for a later check");
        assert!(parameters.manifest().exists());

        drop(limits);
        assert_eq!(io.value("list_limit"), "1024");
        assert_eq!(io.value("size_limit_mb"), "64");
        assert!(!parameters.manifest().exists());
    }

    #[test]
    fn the_installed_manifest_has_exactly_mode_0600() {
        let parameters = FakeParameters::new();
        let plans = [ChangedLimit {
            name: "list_limit",
            original: 1024,
            target: UDMABUF_LIST_LIMIT,
            state: LimitState::Uncertain,
        }];
        write_udmabuf_manifest(&parameters.manifest(), &plans).expect("write the ownership manifest");

        let mode = std::os::unix::fs::PermissionsExt::mode(
            &fs::metadata(parameters.manifest()).expect("stat the ownership manifest").permissions(),
        );
        assert_eq!(mode & 0o777, 0o600, "the installed manifest must have exactly mode 0600");
        assert_eq!(
            fs::read_to_string(parameters.manifest()).expect("read the ownership manifest"),
            "oneios-udmabuf-v1\nlist_limit 1024 1048576\n"
        );
    }

    #[test]
    fn a_failed_restore_read_back_and_a_failed_restore_write_stay_pending() {
        let parameters = FakeParameters::new();
        let io = Arc::new(FakeIo::new(&[("list_limit", 1024), ("size_limit_mb", 64)]));
        io.script(
            "list_limit",
            vec![
                FakeOp::Read(Some("1024".to_owned())),
                FakeOp::Write { fail: false, after: None },
                FakeOp::Read(Some(UDMABUF_LIST_LIMIT.to_string())),
                // The restore writes the original, but its read-back fails.
                FakeOp::Read(Some(UDMABUF_LIST_LIMIT.to_string())),
                FakeOp::Write { fail: false, after: None },
                FakeOp::Read(None),
            ],
        );
        io.script(
            "size_limit_mb",
            vec![
                FakeOp::Read(Some("64".to_owned())),
                FakeOp::Write { fail: false, after: None },
                FakeOp::Read(Some(UDMABUF_SIZE_LIMIT_MB.to_string())),
                FakeOp::Read(Some(UDMABUF_SIZE_LIMIT_MB.to_string())),
                FakeOp::Write { fail: true, after: None },
            ],
        );

        let mut limits = UdmabufLimits::raise_in_with_io(
            &parameters.root,
            test_log,
            Some(&parameters.manifest()),
            Box::new(io.clone()),
        );
        assert!(!limits.restore(), "both failed restores must remain pending");
        assert_eq!(limits.changed.len(), 2);
        assert!(parameters.manifest().exists());

        // The next attempt observes the list limit's original and retries the
        // size limit's failed write. Both are then complete.
        assert!(limits.restore());
        assert!(limits.changed.is_empty());
        assert_eq!(io.value("list_limit"), "1024");
        assert_eq!(io.value("size_limit_mb"), "64");
        assert!(!parameters.manifest().exists());
    }
}
