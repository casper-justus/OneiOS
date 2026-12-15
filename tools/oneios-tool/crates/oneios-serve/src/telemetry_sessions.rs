//! Bounded, local-only discovery and extraction for explicitly selected performance submissions.

use crate::proto::{Done, Fail};
use crate::{session_open, Rq};
use oneios_log::telemetry::{session_metadata, RuntimeEngine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

const MAX_SESSIONS: usize = 32;
const MAX_LOG_BYTES: u64 = 32 << 20;
const PREVIEW_BYTES: u64 = 64 << 10;
const LATEST: &str = "session";

fn archive_epoch(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("xnuhost-")?.strip_suffix(".log")?;
    let epoch = digits.parse::<u64>().ok()?;
    (epoch.to_string() == digits).then_some(epoch)
}

/// Open only regular logs under the two named stage directories, without following symlinks
/// or blocking on a FIFO. Hold each directory descriptor across the relative open.
fn open(stage: &str, id: &str) -> io::Result<File> {
    let (directory, name) = if id == LATEST {
        ("session", "xnuhost.log")
    } else if let Some(name) = id.strip_prefix("logs/").filter(|s| archive_epoch(s).is_some()) {
        ("logs", name)
    } else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid telemetry session ID"));
    };
    let dirs = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(Path::new(stage).join(directory))?;
    let name = CString::new(name)?;
    // SAFETY: dirfd is live and name is a valid NUL-terminated single path component.
    let fd = unsafe {
        libc::openat(
            dirs.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned an owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular session log"));
    }
    Ok(file)
}

/// Stable across archival rename/copy; not a hardware ID and never included in upload metrics.
fn fingerprint(len: u64, head: &[u8], tail: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b"oneios-log-preview-v1");
    h.update(len.to_le_bytes());
    h.update(head);
    h.update(tail);
    format!("{:x}", h.finalize())
}

struct Preview {
    fingerprint: String,
    version: Option<String>,
    engine: Option<RuntimeEngine>,
}

fn preview(file: &mut File) -> io::Result<Preview> {
    let len = file.metadata()?.len();
    let mut head = Vec::new();
    (&mut *file).take(PREVIEW_BYTES).read_to_end(&mut head)?;
    let mut tail = Vec::new();
    if len > PREVIEW_BYTES {
        file.seek(SeekFrom::Start(len - PREVIEW_BYTES))?;
        (&mut *file).take(PREVIEW_BYTES).read_to_end(&mut tail)?;
    }
    if head.len() as u64 != len.min(PREVIEW_BYTES) || (len > PREVIEW_BYTES && tail.len() as u64 != PREVIEW_BYTES) {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the retained log changed while listing"));
    }
    let fingerprint = fingerprint(len, &head, &tail);
    let bytes = if len <= PREVIEW_BYTES {
        &head
    } else if len <= 2 * PREVIEW_BYTES {
        // The two windows cover the full log. Reassemble it to retain startup records
        // and ignore the overlapping bytes. The fingerprint still uses the original windows.
        head.extend_from_slice(&tail[(2 * PREVIEW_BYTES - len) as usize..]);
        &head
    } else {
        // A newer boot may have started in the omitted middle of the log.
        tail.splitn(2, |&b| b == b'\n').nth(1).unwrap_or_default()
    };
    let (version, engine) = session_metadata(&String::from_utf8_lossy(bytes));
    Ok(Preview { fingerprint, version, engine })
}

fn candidates(stage: &str, closed_latest: bool) -> Vec<String> {
    let mut newest = BTreeSet::new();
    let archive_limit = MAX_SESSIONS - usize::from(closed_latest);
    if let Ok(entries) = std::fs::read_dir(Path::new(stage).join("logs")) {
        for e in entries.flatten() {
            if !e.file_type().is_ok_and(|ty| ty.is_file()) {
                continue;
            }
            if let Some(epoch) = e.file_name().to_str().and_then(archive_epoch) {
                newest.insert(epoch);
                if newest.len() > archive_limit {
                    newest.pop_first();
                }
            }
        }
    }
    let mut ids = Vec::new();
    if closed_latest {
        ids.push(LATEST.into());
    }
    ids.extend(newest.into_iter().rev().map(|epoch| format!("logs/xnuhost-{epoch}.log")));
    ids
}

fn closed_latest(rq: &Rq) -> bool {
    !session_open(&rq.cx.stage, &rq.cx.sys_root)
}

pub(super) fn list(rq: &Rq) -> Result<Done, Fail> {
    rq.req.done()?;
    let sessions: Vec<_> = candidates(&rq.cx.stage, closed_latest(rq))
        .into_iter()
        .filter_map(|id| {
            let mut file = open(&rq.cx.stage, &id).ok()?;
            let preview = preview(&mut file).ok()?;
            (id != LATEST || closed_latest(rq)).then(|| {
                json!({
                    "id": id,
                    "runtime_version": preview.version,
                    "runtime_engine": preview.engine.map(RuntimeEngine::as_str),
                    "fingerprint": preview.fingerprint,
                })
            })
        })
        .collect();
    Ok(Done::new(format!("{} retained session(s)", sessions.len())).f("sessions", sessions))
}

/// Resolve the selection again at attestation time. Re-read the exact bytes privately and bind only
/// the typed numeric metrics JSON to the challenge.
pub(super) fn read(rq: &Rq, id: &str, expected: Option<&str>) -> Result<(Value, String), Fail> {
    let changed = || Fail::refused("session-changed", "that log changed; refresh the session list and select it again");
    if id == LATEST && !closed_latest(rq) {
        return Err(Fail::refused("session-open", "performance sharing requires a completed session"));
    }
    let mut file = open(&rq.cx.stage, id)
        .map_err(|_| Fail::refused("not-found", "the selected retained session is not available"))?;
    let meta = file.metadata().map_err(|_| changed())?;
    let len = meta.len();
    if len > MAX_LOG_BYTES {
        return Err(Fail::refused("too-big", "the session log exceeds the 32 MiB performance extraction limit"));
    }
    let mut raw = Vec::new();
    (&mut file).take(MAX_LOG_BYTES + 1).read_to_end(&mut raw).map_err(|_| changed())?;
    let preview_len = raw.len().min(PREVIEW_BYTES as usize);
    let tail = if len > PREVIEW_BYTES { &raw[raw.len() - preview_len..] } else { &[] };
    let fingerprint = fingerprint(len, &raw[..preview_len], tail);
    let latest_meta = open(&rq.cx.stage, id).and_then(|f| f.metadata()).map_err(|_| changed())?;
    if raw.len() as u64 != len
        || (latest_meta.dev(), latest_meta.ino(), latest_meta.len(), latest_meta.mtime(), latest_meta.mtime_nsec())
            != (meta.dev(), meta.ino(), len, meta.mtime(), meta.mtime_nsec())
        || expected.is_some_and(|value| value != fingerprint)
        || (id == LATEST && !closed_latest(rq))
    {
        return Err(changed());
    }
    let metrics = oneios_log::telemetry::performance_only(&String::from_utf8_lossy(&raw)).ok_or_else(|| {
        Fail::refused("no-metrics", "no safe performance samples with a recorded runtime version for this session")
    })?;
    Ok((metrics, fingerprint))
}
