// SPDX-License-Identifier: GPL-3.0-or-later

//! Errors as Go's fwprep prints them, and the file helpers its files share (util.go, and the helpers of
//! install.go, image.go, registry.go and data.go: writeFileAtomic, copyFile, touch, lastLines).

use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::OnceLock;

/// How a command ends when it does not end well.
#[derive(Debug)]
pub enum Error {
    /// Go's `usage()`: the usage on stderr, exit status 2.
    Usage,
    /// Go's flag package with `ExitOnError`: its message is printed already, the program exits with this status.
    Exit(i32),
    /// A file operation, as Go's `*fs.PathError` prints it: `OP PATH: ERRNO TEXT`.
    Io { op: &'static str, path: String, err: io::Error },
    /// Any other error, its text as Go's `error` has it.
    Msg(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn msg(s: impl Into<String>) -> Error {
        Error::Msg(s.into())
    }

    /// Go's `os.IsNotExist(err)`.
    pub fn is_not_exist(&self) -> bool {
        matches!(self, Error::Io { err, .. } if err.kind() == io::ErrorKind::NotFound)
    }

    /// Go's `os.IsPermission(err)`.
    pub fn is_permission(&self) -> bool {
        matches!(self, Error::Io { err, .. } if err.kind() == io::ErrorKind::PermissionDenied)
    }

    /// `fmt.Errorf("PREFIX: %w", err)`.
    pub fn wrap(self, prefix: impl fmt::Display) -> Error {
        Error::Msg(format!("{prefix}: {self}"))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Usage => f.write_str("usage"),
            Error::Exit(code) => write!(f, "exit status {code}"),
            Error::Io { op, path, err } => write!(f, "{op} {path}: {}", errno_text(err)),
            Error::Msg(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {}

/// `fmt.Errorf` into an `Error::Msg`.
macro_rules! errorf {
    ($($arg:tt)*) => { $crate::util::Error::Msg(format!($($arg)*)) };
}
pub(crate) use errorf;

/// The text Go gives an errno (`syscall.Errno.Error()`): the C library's, its first letter lower case, as Go's
/// table has them ("no such file or directory"). Other errors: their own text.
pub fn errno_text(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => {
            // SAFETY: strerror returns a pointer to a NUL-terminated static (or thread-local) string.
            let text = unsafe { std::ffi::CStr::from_ptr(libc::strerror(code)) }.to_string_lossy().into_owned();
            let mut c = text.chars();
            match c.next() {
                Some(first) => first.to_lowercase().chain(c).collect(),
                None => text,
            }
        }
        None => e.to_string(),
    }
}

/// An `io::Error` with the operation and the path, as Go's `*fs.PathError`.
pub fn path_err(op: &'static str, path: impl AsRef<Path>) -> impl FnOnce(io::Error) -> Error {
    let path = path.as_ref().display().to_string();
    move |err| Error::Io { op, path, err }
}

pub fn p(path: &Path) -> String {
    path.display().to_string()
}

/// `os.ReadFile`.
pub fn read_file(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    std::fs::read(path.as_ref()).map_err(path_err("open", path))
}

/// `os.WriteFile(path, data, mode)`: created with mode (less the umask) when new, truncated otherwise.
pub fn write_file(path: impl AsRef<Path>, data: &[u8], mode: u32) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = path.as_ref();
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)
        .map_err(path_err("open", path))?;
    f.write_all(data).map_err(path_err("write", path))
}

/// `os.MkdirAll(path, mode)`.
pub fn mkdir_all(path: impl AsRef<Path>, mode: u32) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let path = path.as_ref();
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    std::fs::DirBuilder::new().recursive(true).mode(mode).create(path).map_err(path_err("mkdir", path))
}

/// `os.Chmod(path, mode)`, mode in Unix bits (sticky 0o1000 included).
pub fn chmod(path: impl AsRef<Path>, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = path.as_ref();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(path_err("chmod", path))
}

/// `os.Remove(path)`: a file or an empty directory.
pub fn remove(path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir(path).map_err(path_err("remove", path)),
        _ => std::fs::remove_file(path).map_err(path_err("remove", path)),
    }
}

/// `os.RemoveAll(path)`: nothing there is no error.
pub fn remove_all(path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(path_err("unlinkat", path)(e)),
        Ok(m) if m.is_dir() => {
            // A directory without write permission is emptied all the same, as Go's RemoveAll does where it
            // may: give it the owner's write bit first.
            if m.permissions().readonly() {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(m.permissions().mode() | 0o700));
            }
            for entry in std::fs::read_dir(path).map_err(path_err("open", path))? {
                let entry = entry.map_err(path_err("readdirent", path))?;
                let child = entry.path();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if is_dir {
                    remove_all(&child)?;
                } else if let Err(e) = std::fs::remove_file(&child) {
                    if e.kind() != io::ErrorKind::NotFound {
                        return Err(path_err("unlinkat", &child)(e));
                    }
                }
            }
            match std::fs::remove_dir(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(path_err("unlinkat", path)(e)),
                _ => Ok(()),
            }
        }
        Ok(_) => match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(path_err("unlinkat", path)(e)),
            _ => Ok(()),
        },
    }
}

/// `os.Rename(from, to)`.
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    std::fs::rename(from, to)
        .map_err(|err| Error::Msg(format!("rename {} {}: {}", from.display(), to.display(), errno_text(&err))))
}

/// `os.Symlink(target, link)`.
pub fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) -> Result<()> {
    let (target, link) = (target.as_ref(), link.as_ref());
    std::os::unix::fs::symlink(target, link)
        .map_err(|err| Error::Msg(format!("symlink {} {}: {}", target.display(), link.display(), errno_text(&err))))
}

/// `os.Lstat(path)` exists.
pub fn lexists(path: impl AsRef<Path>) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// `os.Stat(path)` without an error: whether it is there (through links).
pub fn exists(path: impl AsRef<Path>) -> bool {
    std::fs::metadata(path).is_ok()
}

/// `os.Stat` with Go's error.
pub fn stat(path: impl AsRef<Path>) -> Result<std::fs::Metadata> {
    std::fs::metadata(path.as_ref()).map_err(path_err("stat", path))
}

/// writeFileAtomic (registry.go): a temporary file beside path, mode 0644, renamed over it.
pub fn write_file_atomic(path: impl AsRef<Path>, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let path = path.as_ref();
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let base = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // os.CreateTemp: PATTERN with its * replaced by a random number, created exclusively, mode 0600.
    let mut tries = 0;
    let (tmp_path, mut tmp) = loop {
        let candidate = dir.join(format!("{base}.tmp-{}", random_u32()));
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&candidate) {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 10000 => tries += 1,
            Err(e) => return Err(path_err("open", dir.join(format!("{base}.tmp-*")))(e)),
        }
    };
    struct Cleanup<'a>(&'a Path);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0);
        }
    }
    let _cleanup = Cleanup(&tmp_path);
    tmp.set_permissions(std::fs::Permissions::from_mode(0o644)).map_err(path_err("chmod", &tmp_path))?;
    let write = tmp.write_all(data).map_err(path_err("write", &tmp_path));
    drop(tmp);
    write?;
    rename(&tmp_path, path)
}

/// A random number for a temporary name (Go's CreateTemp uses its own; the name is never shown).
fn random_u32() -> u32 {
    static SEED: OnceLock<std::sync::atomic::AtomicU64> = OnceLock::new();
    let seed = SEED.get_or_init(|| {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        std::sync::atomic::AtomicU64::new(t as u64 ^ (std::process::id() as u64) << 32)
    });
    let mut x = seed.fetch_add(0x9E37_79B9_7F4A_7C15, std::sync::atomic::Ordering::Relaxed);
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x as u32
}

/// copyFile (image.go): the contents and the permission bits.
pub fn copy_file(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let (from, to) = (from.as_ref(), to.as_ref());
    let mut input = std::fs::File::open(from).map_err(path_err("open", from))?;
    let perm = input.metadata().map_err(path_err("stat", from))?.permissions().mode() & 0o777;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(perm | 0o600)
        .open(to)
        .map_err(path_err("open", to))?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = input.read(&mut buf).map_err(path_err("read", from))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(path_err("write", to))?;
    }
    drop(out);
    chmod(to, perm)
}

/// touch (data.go): an empty file where there is none, given the time now.
pub fn touch(path: impl AsRef<Path>) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = path.as_ref();
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o644)
        .open(path)
        .map_err(path_err("open", path))?;
    let now = std::time::SystemTime::now();
    f.set_times(std::fs::FileTimes::new().set_accessed(now).set_modified(now)).map_err(path_err("chtimes", path))
}

/// lastLines (install.go): the last n lines of b, trimmed.
pub fn last_lines(b: &[u8], n: usize) -> String {
    let text = String::from_utf8_lossy(b);
    let lines: Vec<&str> = text.trim().split('\n').collect();
    let from = lines.len().saturating_sub(n);
    lines[from..].join("\n")
}

/// `runtime.NumCPU()`.
pub fn num_cpu() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

/// cstr (registry.go): the bytes before the first NUL, as text.
pub fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Go's `%q` of a string (strconv.Quote, for printable ASCII and the usual escapes).
pub fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `util.go`: the progress tick interval (`time.After(time.Second)`).
pub const TICK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Go's `%x` of bytes.
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Set the process umask for the lifetime of this guard and restore the previous mask on drop.
pub(crate) struct UmaskGuard(libc::mode_t);

impl UmaskGuard {
    pub(crate) fn set(mask: libc::mode_t) -> Self {
        // SAFETY: umask always succeeds and returns the previous mask.
        Self(unsafe { libc::umask(mask) })
    }
}

impl Drop for UmaskGuard {
    fn drop(&mut self) {
        // SAFETY: restoring the previously saved process umask.
        unsafe {
            libc::umask(self.0);
        }
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard};

    /// Serialize tests that change or depend on the process-wide umask.
    pub fn lock_umask() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `t.TempDir()`: a new directory, removed when the value is dropped.
    pub struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn new() -> TempDir {
            use std::sync::atomic::{AtomicU64, Ordering};
            static N: AtomicU64 = AtomicU64::new(0);
            let base = std::env::temp_dir().join(format!(
                "oneios-fwprep-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            TempDir(base)
        }

        pub fn path(&self) -> &std::path::Path {
            &self.0
        }

        pub fn join(&self, p: &str) -> PathBuf {
            self.0.join(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = super::remove_all(&self.0);
        }
    }
}
