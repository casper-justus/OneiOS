// SPDX-License-Identifier: MIT

//! Optional pure-Rust Procursus rootless bootstrap (`/var/jb`) and Sileo staging/CLI logic for
//! `oneios-tool build ikernel jailbreak` and `oneios-tool phone ikernel jailbreak`.
//!
//! Ported from upstream `tiann/iDroid#1381` (`scripts/build-sileo.sh` and `GuestFiles.java`,
//! author `tqmane`) to OneiOS's single-language Rust tooling:
//!
//! - **Zero third-party binaries in git**: downloads the Procursus `iphoneos-arm64` rootless
//!   bootstrap and Sileo `.deb` on demand into `out/ikernel-cache/jailbreak/`, or unpacks a
//!   user-supplied archive.
//! - **No Python**: pure-Rust POSIX ustar / PAX / GNU-LongName tar extractor, pure-Rust SHA-256
//!   verifier, and pure-Rust dpkg/APT metadata helpers.
//! - **Strict tar safety**: rejects `..` traversal, symlink directory traversal escapes, unsafe
//!   symlink targets, out-of-root hardlinks (with regular-file copy fallback when hardlinks fail),
//!   and strips setuid/setgid mode bits on extraction.
//! - **Upgrade-safe preservation**: preserves existing user `Library/dpkg` state and APT/Sileo
//!   source lists across upgrades.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// Relative cache directory under the OneiOS repository root.
pub const CACHE_REL_DIR: &str = "out/ikernel-cache/jailbreak";
/// Default upstream Procursus rootless bootstrap archive (ABI 1900, `iphoneos-arm64`).
pub const DEFAULT_BOOTSTRAP_URL: &str = "https://apt.procurs.us/bootstraps/1900/bootstrap-iphoneos-arm64.tar.zst";
/// Default upstream Sileo rootless Debian package.
pub const DEFAULT_SILEO_URL: &str =
    "https://github.com/Sileo/Sileo/releases/download/2.5.1/org.coolstar.sileo_2.5.1_iphoneos-arm64.deb";
/// Default iOS version advertised by virtual dpkg packages for `ikernel` firmware.
pub const DEFAULT_IOS_VERSION: &str = "27.2.1";
/// Required rootless architecture for iOS arm64.
pub const REQUIRED_ARCH: &str = "iphoneos-arm64";
/// Current manifest schema version.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Root-owned `0755` directories inside `/var/jb` (matches PR #1381 `GuestFiles.java`).
pub const ROOT_OWNED_DIRS: [&str; 12] = [
    "var/lib/apt",
    "var/lib/apt/lists",
    "var/lib/apt/lists/partial",
    "var/cache/apt",
    "var/cache/apt/archives",
    "var/cache/apt/archives/partial",
    "var/log/apt",
    "etc/apt/sources.list.d",
    "Library/dpkg",
    "Library/dpkg/info",
    "Library/dpkg/updates",
    "Library/dpkg/triggers",
];

/// Mobile-writable cache/temp directories inside `/var/jb` (`0777` / sticky `tmp`).
pub const MOBILE_WRITABLE_DIRS: [&str; 3] = ["var/lib/apt/sileolists", "var/lib/apt/sileolists/partial", "tmp"];

const DEFAULT_PROCURSUS_SOURCES: &str = "\
Types: deb
URIs: https://apt.procurs.us/
Suites: 1900
Components: main
";

const DEFAULT_SILEO_SOURCES: &str = "\
Types: deb
URIs: https://repo.chariz.com/
Suites: ./
Components:

Types: deb
URIs: https://havoc.app/
Suites: ./
Components:
";

const LAUNCHCTL_SHIM: &str = "\
#!/var/jb/bin/sh
export PATH=\"/var/jb/usr/bin:/var/jb/bin:/var/jb/usr/sbin:/var/jb/sbin:$PATH\"
case \"${1:-}\" in
  reboot|kickstart|stop)
    if [ \"${1:-}\" = \"reboot\" ] || printf '%s' \"$*\" | grep -qi \"SpringBoard\"; then
      if command -v killall >/dev/null 2>&1; then
        killall -9 SpringBoard 2>/dev/null || true
      elif command -v pkill >/dev/null 2>&1; then
        pkill -9 SpringBoard 2>/dev/null || true
      else
        for pid in $(ps -ax -o pid=,comm= 2>/dev/null | awk '$2 == \"SpringBoard\" || $2 ~ /\\/SpringBoard$/ { print $1 }'); do
          kill -9 \"$pid\" 2>/dev/null || true
        done
      fi
    fi
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
";

const UICACHE_SHIM: &str = "\
#!/var/jb/bin/sh
if [ -p /private/var/mobile/Media/iDroidInbox/.wake ]; then
  printf '1' > /private/var/mobile/Media/iDroidInbox/.wake 2>/dev/null || true
fi
exit 0
";

/// Options for `oneios-tool build ikernel jailbreak`.
#[derive(Clone, Debug)]
pub struct BuildOptions {
    pub bootstrap_url: String,
    pub bootstrap_sha256: Option<String>,
    pub bootstrap_local: Option<PathBuf>,
    pub sileo_url: String,
    pub sileo_sha256: Option<String>,
    pub sileo_local: Option<PathBuf>,
    pub ios_version: String,
    pub out_dir: Option<PathBuf>,
    pub force_download: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            bootstrap_url: DEFAULT_BOOTSTRAP_URL.to_owned(),
            bootstrap_sha256: None,
            bootstrap_local: None,
            sileo_url: DEFAULT_SILEO_URL.to_owned(),
            sileo_sha256: None,
            sileo_local: None,
            ios_version: DEFAULT_IOS_VERSION.to_owned(),
            out_dir: None,
            force_download: false,
        }
    }
}

/// Actions supported by `oneios-tool phone ikernel jailbreak`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PhoneAction {
    /// Inspect opt-in marker files, Safe Mode status, and `/var/jb` presence on the phone.
    Status,
    /// Enable opt-in rootless `/var/jb` support (`ikernel-jailbreak=1` / `/var/jb/.oneios_jb_enabled`).
    Enable,
    /// Disable rootless `/var/jb` support and tweak injection (rollback to stock boot).
    Disable,
    /// Enable opt-in ElleKit tweak injection (requires jailbreak enabled).
    EnableTweaks,
    /// Disable opt-in ElleKit tweak injection while keeping `/var/jb` CLI tools available.
    DisableTweaks,
    /// Clear SpringBoard Safe Mode markers (`/var/jb/.oneios_safe_mode` and `safe-mode.txt`).
    SafeModeReset,
    /// Unpack a staged or user-supplied tar archive into a local destination root safely.
    Unpack { archive: PathBuf, dest: PathBuf, preserve_user_state: bool },
}

/// Verified metadata for a built rootless bootstrap + Sileo bundle (`jb.tar.gz`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootstrapManifest {
    pub schema_version: u32,
    pub arch: String,
    pub ios_version: String,
    pub bootstrap_url: String,
    pub bootstrap_sha256: String,
    pub sileo_url: String,
    pub sileo_sha256: String,
    pub archive_name: String,
    pub archive_sha256: String,
    pub archive_size: u64,
}

impl BootstrapManifest {
    /// Validates every field of the manifest (HTTPS-only URLs, 64-hex SHA-256 digests,
    /// `iphoneos-arm64` arch, safe archive filename, and non-zero archive size).
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(format!(
                "unsupported manifest schema_version {} (expected {MANIFEST_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.arch != REQUIRED_ARCH {
            return Err(format!("invalid arch {:?} (expected {:?})", self.arch, REQUIRED_ARCH));
        }
        if self.ios_version.is_empty()
            || !self.ios_version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            || self.ios_version.starts_with('.')
            || self.ios_version.ends_with('.')
        {
            return Err(format!("invalid ios_version {:?}", self.ios_version));
        }
        validate_https_url("bootstrap_url", &self.bootstrap_url)?;
        validate_https_url("sileo_url", &self.sileo_url)?;
        validate_sha256_hex("bootstrap_sha256", &self.bootstrap_sha256)?;
        validate_sha256_hex("sileo_sha256", &self.sileo_sha256)?;
        validate_sha256_hex("archive_sha256", &self.archive_sha256)?;
        validate_single_filename("archive_name", &self.archive_name)?;
        if self.archive_size == 0 {
            return Err("archive_size must be greater than zero".to_owned());
        }
        Ok(())
    }

    /// Serializes the manifest in deterministic `key=value` text format.
    pub fn to_kv_text(&self) -> String {
        format!(
            "schema_version={}\narch={}\nios_version={}\nbootstrap_url={}\nbootstrap_sha256={}\n\
             sileo_url={}\nsileo_sha256={}\narchive_name={}\narchive_sha256={}\narchive_size={}\n",
            self.schema_version,
            self.arch,
            self.ios_version,
            self.bootstrap_url,
            self.bootstrap_sha256,
            self.sileo_url,
            self.sileo_sha256,
            self.archive_name,
            self.archive_sha256,
            self.archive_size,
        )
    }

    /// Parses and validates a `key=value` manifest file.
    pub fn from_kv_text(text: &str) -> Result<Self, String> {
        let mut map: BTreeMap<&str, &str> = BTreeMap::new();
        for (lineno, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err(format!("manifest line {}: missing '='", lineno + 1));
            };
            map.insert(k.trim(), v.trim());
        }
        let get = |k: &str| -> Result<String, String> {
            map.get(k).map(|v| (*v).to_owned()).ok_or_else(|| format!("manifest missing required key '{k}'"))
        };
        let manifest = Self {
            schema_version: get("schema_version")?
                .parse::<u32>()
                .map_err(|_| "manifest schema_version is not an integer".to_owned())?,
            arch: get("arch")?,
            ios_version: get("ios_version")?,
            bootstrap_url: get("bootstrap_url")?,
            bootstrap_sha256: get("bootstrap_sha256")?,
            sileo_url: get("sileo_url")?,
            sileo_sha256: get("sileo_sha256")?,
            archive_name: get("archive_name")?,
            archive_sha256: get("archive_sha256")?,
            archive_size: get("archive_size")?
                .parse::<u64>()
                .map_err(|_| "manifest archive_size is not an integer".to_owned())?,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Formats the manifest as clean JSON (zero external serializer dependencies).
    pub fn to_json(&self) -> String {
        format!(
            "{{\n  \"schema_version\": {},\n  \"arch\": \"{}\",\n  \"ios_version\": \"{}\",\n  \
             \"bootstrap_url\": \"{}\",\n  \"bootstrap_sha256\": \"{}\",\n  \
             \"sileo_url\": \"{}\",\n  \"sileo_sha256\": \"{}\",\n  \
             \"archive_name\": \"{}\",\n  \"archive_sha256\": \"{}\",\n  \
             \"archive_size\": {}\n}}\n",
            self.schema_version,
            escape_json(&self.arch),
            escape_json(&self.ios_version),
            escape_json(&self.bootstrap_url),
            escape_json(&self.bootstrap_sha256),
            escape_json(&self.sileo_url),
            escape_json(&self.sileo_sha256),
            escape_json(&self.archive_name),
            escape_json(&self.archive_sha256),
            self.archive_size,
        )
    }
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn validate_https_url(field: &str, url: &str) -> Result<(), String> {
    if !url.starts_with("https://") || url.len() <= "https://".len() {
        return Err(format!("{field} must be an https:// URL: {url:?}"));
    }
    if url.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return Err(format!("{field} contains invalid whitespace/control bytes"));
    }
    Ok(())
}

pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_sha256_hex(field: &str, s: &str) -> Result<(), String> {
    if !is_valid_sha256_hex(s) {
        return Err(format!("{field} must be 64 lowercase hex characters: {s:?}"));
    }
    Ok(())
}

fn validate_single_filename(field: &str, name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.as_bytes().contains(&0)
    {
        return Err(format!("{field} must be a single safe filename: {name:?}"));
    }
    Ok(())
}

/// Summary returned by [`extract_tar_reader`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtractReport {
    pub files: usize,
    pub dirs: usize,
    pub symlinks: usize,
    pub hardlinks: usize,
    pub copied_hardlinks: usize,
    pub preserved: usize,
    pub skipped: usize,
}

/// Errors returned by safe tar extraction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TarError {
    PathTraversal(String),
    SymlinkEscape { entry: String, target: String },
    HardlinkEscape { entry: String, target: String },
    InvalidHeader(String),
    Io(String),
}

impl std::fmt::Display for TarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TarError::PathTraversal(p) => write!(f, "tar path traversal rejected: {p}"),
            TarError::SymlinkEscape { entry, target } => {
                write!(f, "tar symlink escape rejected: {entry} -> {target}")
            }
            TarError::HardlinkEscape { entry, target } => {
                write!(f, "tar hardlink escape rejected: {entry} -> {target}")
            }
            TarError::InvalidHeader(msg) => write!(f, "invalid tar header: {msg}"),
            TarError::Io(msg) => write!(f, "tar I/O error: {msg}"),
        }
    }
}

impl From<io::Error> for TarError {
    fn from(e: io::Error) -> Self {
        TarError::Io(e.to_string())
    }
}

/// Sanitizes a tar entry path, rejecting absolute escapes, `..` traversal, backslashes, and NULs.
///
/// Leading `./` segments and single leading `/` (common in dpkg/Procursus rootless archives that
/// pack `./var/jb/...` or `./etc/...`) are stripped AFTER verifying no `..` component exists.
pub fn sanitize_tar_entry_path(raw: &str) -> Result<Option<String>, TarError> {
    if raw.as_bytes().contains(&0) || raw.contains('\\') {
        return Err(TarError::PathTraversal(raw.to_owned()));
    }
    // Reject any `..` segment anywhere in the raw string before stripping prefixes.
    if raw.split('/').any(|seg| seg == "..") {
        return Err(TarError::PathTraversal(raw.to_owned()));
    }
    let mut s = raw;
    loop {
        if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest;
        } else {
            break;
        }
    }
    let s = s.trim_end_matches('/');
    if s.is_empty() || s == "." {
        return Ok(None);
    }
    let mut clean: Vec<&str> = Vec::new();
    for seg in s.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return Err(TarError::PathTraversal(raw.to_owned())),
            other => clean.push(other),
        }
    }
    if clean.is_empty() {
        Ok(None)
    } else {
        Ok(Some(clean.join("/")))
    }
}

/// Validates a tar symlink target so it cannot escape `dest_root` via relative `..` hops or
/// arbitrary absolute paths outside `/var/jb` / `/private/var/jb`.
pub fn validate_symlink_target(entry_rel: &str, target: &str) -> Result<(), TarError> {
    if target.is_empty() || target.as_bytes().contains(&0) || target.contains('\\') {
        return Err(TarError::SymlinkEscape { entry: entry_rel.to_owned(), target: target.to_owned() });
    }
    if target.starts_with('/') {
        if target.split('/').any(|seg| seg == "..") {
            return Err(TarError::SymlinkEscape { entry: entry_rel.to_owned(), target: target.to_owned() });
        }
        let ok_prefix = target == "/var/jb"
            || target.starts_with("/var/jb/")
            || target == "/private/var/jb"
            || target.starts_with("/private/var/jb/");
        if !ok_prefix {
            return Err(TarError::SymlinkEscape { entry: entry_rel.to_owned(), target: target.to_owned() });
        }
        return Ok(());
    }
    // Relative symlink: simulate resolution from entry's parent directory depth.
    let parent_depth = entry_rel.rsplit_once('/').map_or(0usize, |(p, _)| p.split('/').count());
    let mut depth = parent_depth as isize;
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return Err(TarError::SymlinkEscape { entry: entry_rel.to_owned(), target: target.to_owned() });
                }
            }
            _ => depth += 1,
        }
    }
    Ok(())
}

/// Returns `true` if `rel` is a user-managed APT/Sileo or dpkg state file that must be preserved
/// when it already exists on disk (upgrade-safe extraction matching PR #1381 `GuestFiles.java`).
pub fn should_preserve_existing(rel: &str, preserve_user_dpkg: bool) -> bool {
    let is_apt_or_sileo = rel == "etc/apt/sources.list"
        || rel.starts_with("etc/apt/sources.list.d/")
        || rel.starts_with("etc/apt/sileo.list.d/")
        || rel.starts_with("etc/apt/trusted.gpg.d/")
        || rel.starts_with("var/lib/apt/sileolists/")
        || rel.starts_with("var/lib/apt/lists/");
    let is_dpkg_state = rel == "Library/dpkg/status"
        || rel == "Library/dpkg/status-old"
        || rel == "Library/dpkg/available"
        || rel.starts_with("Library/dpkg/info/")
        || rel.starts_with("Library/dpkg/updates/")
        || rel.starts_with("Library/dpkg/triggers/")
        || rel == "var/lib/dpkg/status";
    is_apt_or_sileo || (preserve_user_dpkg && is_dpkg_state)
}

/// Verifies no existing directory component along `rel` inside `dest_root` is a symlink.
fn ensure_no_symlink_ancestors(dest_root: &Path, rel: &str, include_leaf: bool) -> Result<(), TarError> {
    let mut cur = dest_root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    let check_len = if include_leaf { parts.len() } else { parts.len().saturating_sub(1) };
    for seg in &parts[..check_len] {
        cur.push(seg);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(TarError::SymlinkEscape {
                    entry: rel.to_owned(),
                    target: format!("ancestor symlink at {}", cur.display()),
                });
            }
        }
    }
    Ok(())
}

/// Extracts a POSIX ustar / PAX (`x`/`g`) / GNU LongName (`L`/`K`) tar stream into `dest_root`.
///
/// Safety guarantees:
/// - Rejects `..` path traversal, backslashes, NUL bytes, and symlink-ancestor writes.
/// - Rejects symlinks escaping `dest_root` or pointing outside `/var/jb`.
/// - Rejects hardlinks escaping `dest_root`, with a regular-file copy fallback if `fs::hard_link`
///   fails (e.g. Android SELinux).
/// - Strips setuid/setgid (`0o6000`) bits from restored modes.
/// - Preserves existing user APT/Sileo lists and (when `preserve_user_dpkg` is true or
///   `Library/dpkg/status` already exists) dpkg state.
pub fn extract_tar_reader<R: Read>(
    reader: &mut R,
    dest_root: &Path,
    preserve_user_dpkg: bool,
) -> Result<ExtractReport, TarError> {
    fs::create_dir_all(dest_root)?;
    let root_canon = fs::canonicalize(dest_root)?;
    let auto_preserve = preserve_user_dpkg || dest_root.join("Library/dpkg/status").is_file();

    let mut report = ExtractReport::default();
    let mut hdr = [0u8; 512];
    let mut next_path: Option<String> = None;
    let mut next_link: Option<String> = None;
    let mut copy_buf = vec![0u8; 65536];

    while read_exact_or_eof(reader, &mut hdr)? {
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let mut name = tar_string(&hdr[0..100]);
        let prefix = tar_string(&hdr[345..500]);
        if !prefix.is_empty() {
            name = format!("{prefix}/{name}");
        }
        let mode = tar_octal(&hdr[100..108]) as u32;
        let size = tar_octal(&hdr[124..136]);
        let kind = hdr[156];
        let mut link = tar_string(&hdr[157..257]);

        if kind == b'L' || kind == b'K' {
            let text = read_tar_text(reader, size, true)?;
            if kind == b'L' {
                next_path = Some(text);
            } else {
                next_link = Some(text);
            }
            continue;
        }
        if kind == b'x' || kind == b'g' {
            // PAX record lengths include their trailing '\n'; keep newlines intact for parse_pax.
            let pax = read_tar_text(reader, size, false)?;
            if kind == b'x' {
                let (p, l) = parse_pax(&pax);
                if p.is_some() {
                    next_path = p;
                }
                if l.is_some() {
                    next_link = l;
                }
            }
            continue;
        }

        if let Some(p) = next_path.take() {
            name = p;
        }
        if let Some(l) = next_link.take() {
            link = l;
        }

        let Some(rel) = sanitize_tar_entry_path(&name)? else {
            skip_tar_payload(reader, size)?;
            continue;
        };

        ensure_no_symlink_ancestors(dest_root, &rel, false)?;
        let dst = dest_root.join(&rel);

        if should_preserve_existing(&rel, auto_preserve) && dst.exists() && !dst.is_dir() {
            skip_tar_payload(reader, size)?;
            report.preserved += 1;
            continue;
        }

        match kind {
            b'5' => {
                ensure_no_symlink_ancestors(dest_root, &rel, true)?;
                fs::create_dir_all(&dst)?;
                set_safe_mode(&dst, mode, true);
                skip_tar_payload(reader, size)?;
                report.dirs += 1;
            }
            b'2' => {
                validate_symlink_target(&rel, &link)?;
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                remove_existing_leaf(&dst)?;
                #[cfg(unix)]
                symlink(&link, &dst)?;
                #[cfg(not(unix))]
                {
                    let _ = &link;
                }
                skip_tar_payload(reader, size)?;
                report.symlinks += 1;
            }
            b'1' => {
                let Some(target_rel) = sanitize_tar_entry_path(&link)? else {
                    return Err(TarError::HardlinkEscape { entry: rel, target: link });
                };
                ensure_no_symlink_ancestors(dest_root, &target_rel, true)?;
                let target = dest_root.join(&target_rel);
                let target_canon = fs::canonicalize(&target)
                    .map_err(|_| TarError::HardlinkEscape { entry: rel.clone(), target: link.clone() })?;
                if !target_canon.starts_with(&root_canon) || target_canon == root_canon {
                    return Err(TarError::HardlinkEscape { entry: rel, target: link });
                }
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                remove_existing_leaf(&dst)?;
                match fs::hard_link(&target_canon, &dst) {
                    Ok(()) => report.hardlinks += 1,
                    Err(_) if target_canon.is_file() => {
                        copy_file_atomic(&target_canon, &dst, mode)?;
                        report.copied_hardlinks += 1;
                    }
                    Err(e) => return Err(TarError::Io(format!("hardlink {rel} -> {link}: {e}"))),
                }
                skip_tar_payload(reader, size)?;
            }
            b'0' | 0 => {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                remove_existing_leaf(&dst)?;
                let tmp = tmp_sibling(&dst);
                {
                    let mut out = File::create(&tmp)?;
                    let mut rem = size;
                    while rem > 0 {
                        let want = (copy_buf.len() as u64).min(rem) as usize;
                        let n = reader.read(&mut copy_buf[..want])?;
                        if n == 0 {
                            let _ = fs::remove_file(&tmp);
                            return Err(TarError::InvalidHeader(format!("truncated entry {rel}")));
                        }
                        out.write_all(&copy_buf[..n])?;
                        rem -= n as u64;
                    }
                }
                set_safe_mode(&tmp, mode, false);
                fs::rename(&tmp, &dst)?;
                let pad = (512 - (size % 512)) % 512;
                skip_exact(reader, pad)?;
                report.files += 1;
            }
            _ => {
                skip_tar_payload(reader, size)?;
                report.skipped += 1;
            }
        }
    }

    Ok(report)
}

fn tmp_sibling(dst: &Path) -> PathBuf {
    let mut os = dst.as_os_str().to_os_string();
    os.push(".new");
    PathBuf::from(os)
}

fn remove_existing_leaf(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn copy_file_atomic(src: &Path, dst: &Path, mode: u32) -> io::Result<()> {
    let tmp = tmp_sibling(dst);
    fs::copy(src, &tmp)?;
    set_safe_mode(&tmp, mode, false);
    fs::rename(&tmp, dst)
}

fn set_safe_mode(path: &Path, mode: u32, is_dir: bool) {
    if mode == 0 {
        return;
    }
    #[cfg(unix)]
    {
        // Strip setuid (04000) and setgid (02000) bits unconditionally; allow sticky bit on dirs only.
        let masked = if is_dir { mode & 0o1777 } else { mode & 0o0777 };
        if masked != 0 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(masked));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode, is_dir);
    }
}

fn read_exact_or_eof<R: Read>(r: &mut R, dst: &mut [u8]) -> io::Result<bool> {
    let mut off = 0usize;
    while off < dst.len() {
        let n = r.read(&mut dst[off..])?;
        if n == 0 {
            return Ok(off > 0);
        }
        off += n;
    }
    Ok(true)
}

fn tar_string(slice: &[u8]) -> String {
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).into_owned()
}

fn tar_octal(slice: &[u8]) -> u64 {
    if slice.is_empty() {
        return 0;
    }
    if (slice[0] & 0x80) != 0 {
        let mut v = u64::from(slice[0] & 0x7f);
        for &b in &slice[1..] {
            v = (v << 8) | u64::from(b);
        }
        return v;
    }
    let mut v = 0u64;
    let mut i = 0usize;
    while i < slice.len() && (slice[i] == b' ' || slice[i] == 0) {
        i += 1;
    }
    while i < slice.len() && (b'0'..=b'7').contains(&slice[i]) {
        v = (v << 3) + u64::from(slice[i] - b'0');
        i += 1;
    }
    v
}

fn read_tar_text<R: Read>(r: &mut R, size: u64, trim_newline: bool) -> Result<String, TarError> {
    let cap = size.min(65536) as usize;
    let mut data = vec![0u8; cap];
    if cap > 0 {
        r.read_exact(&mut data)?;
    }
    if size > cap as u64 {
        skip_exact(r, size - cap as u64)?;
    }
    let pad = (512 - (size % 512)) % 512;
    skip_exact(r, pad)?;
    while matches!(data.last(), Some(0)) || (trim_newline && matches!(data.last(), Some(b'\n'))) {
        data.pop();
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn parse_pax(pax: &str) -> (Option<String>, Option<String>) {
    let mut path = None;
    let mut link = None;
    let bytes = pax.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(sp_rel) = bytes[i..].iter().position(|&b| b == b' ') else {
            break;
        };
        let sp = i + sp_rel;
        let Ok(len_str) = std::str::from_utf8(&bytes[i..sp]) else {
            break;
        };
        let Ok(len) = len_str.parse::<usize>() else {
            break;
        };
        if len == 0 || i + len > bytes.len() {
            break;
        }
        let rec_bytes = &bytes[sp + 1..i + len];
        let rec = std::str::from_utf8(rec_bytes).unwrap_or("").trim_end_matches('\n');
        if let Some((k, v)) = rec.split_once('=') {
            if k == "path" {
                path = Some(v.to_owned());
            } else if k == "linkpath" {
                link = Some(v.to_owned());
            }
        }
        i += len;
    }
    (path, link)
}

fn skip_tar_payload<R: Read>(r: &mut R, size: u64) -> io::Result<()> {
    if size == 0 {
        return Ok(());
    }
    let total = size + ((512 - (size % 512)) % 512);
    skip_exact(r, total)
}

fn skip_exact<R: Read>(r: &mut R, mut n: u64) -> io::Result<()> {
    let mut buf = [0u8; 4096];
    while n > 0 {
        let want = (buf.len() as u64).min(n) as usize;
        let got = r.read(&mut buf[..want])?;
        if got == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF while skipping tar payload"));
        }
        n -= got as u64;
    }
    Ok(())
}

/// Ensures Sileo/APT/dpkg runtime directories, default APT sources (only when absent), virtual
/// dpkg packages, held iOS 27 `launchctl` shim, and `uicache` wake shim are in place under `jb_dir`.
pub fn ensure_sileo_runtime_layout(jb_dir: &Path, ios_version: &str) -> Result<(), String> {
    for rel in ROOT_OWNED_DIRS {
        let dir = jb_dir.join(rel);
        fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        set_safe_mode(&dir, 0o755, true);
    }
    for rel in MOBILE_WRITABLE_DIRS {
        let dir = jb_dir.join(rel);
        fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        set_safe_mode(&dir, if rel == "tmp" { 0o1777 } else { 0o777 }, true);
    }

    let marker = jb_dir.join(".installed_dopamine");
    if !marker.exists() {
        OpenOptions::new()
            .create(true)
            .write(true)
            .open(&marker)
            .map_err(|e| format!("create {}: {e}", marker.display()))?;
        set_safe_mode(&marker, 0o644, false);
    }

    let sources_d = jb_dir.join("etc/apt/sources.list.d");
    let procursus = sources_d.join("procursus.sources");
    if !procursus.exists() {
        fs::write(&procursus, DEFAULT_PROCURSUS_SOURCES).map_err(|e| format!("write {}: {e}", procursus.display()))?;
        set_safe_mode(&procursus, 0o644, false);
    }
    let sileo = sources_d.join("sileo.sources");
    if !sileo.exists() {
        fs::write(&sileo, DEFAULT_SILEO_SOURCES).map_err(|e| format!("write {}: {e}", sileo.display()))?;
        set_safe_mode(&sileo, 0o644, false);
    }

    let usr_bin = jb_dir.join("usr/bin");
    fs::create_dir_all(&usr_bin).map_err(|e| format!("mkdir {}: {e}", usr_bin.display()))?;
    write_script_if_changed(&usr_bin.join("launchctl"), LAUNCHCTL_SHIM.as_bytes())?;
    let uicache = usr_bin.join("uicache");
    if !uicache.exists() {
        write_script_if_changed(&uicache, UICACHE_SHIM.as_bytes())?;
    }

    let status_file = jb_dir.join("Library/dpkg/status");
    if status_file.is_file() {
        ensure_virtual_dpkg_packages(&status_file, ios_version)?;
    }
    Ok(())
}

fn write_script_if_changed(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Ok(existing) = fs::read(path) {
        if existing == content {
            set_safe_mode(path, 0o755, false);
            return Ok(());
        }
    }
    fs::write(path, content).map_err(|e| format!("write {}: {e}", path.display()))?;
    set_safe_mode(path, 0o755, false);
    Ok(())
}

/// Idempotently adds virtual system packages (`firmware`, `cy+os.ios`, `cy+cpu.arm64`,
/// `org.swift.libswift`, `libkrw0-plugin`) and holds/epoch-pins `launchctl` in `Library/dpkg/status`.
pub fn ensure_virtual_dpkg_packages(status_file: &Path, ios_version: &str) -> Result<(), String> {
    let original = fs::read_to_string(status_file).map_err(|e| format!("read {}: {e}", status_file.display()))?;

    let mut updated = String::with_capacity(original.len() + 1024);
    let mut in_launchctl = false;
    for line in original.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "Package: launchctl" {
            in_launchctl = true;
            updated.push_str(line);
        } else if trimmed.starts_with("Package: ") || trimmed.is_empty() {
            in_launchctl = false;
            updated.push_str(line);
        } else if in_launchctl && trimmed == "Status: install ok installed" {
            updated.push_str("Status: hold ok installed\n");
        } else if in_launchctl && trimmed.starts_with("Version: ") {
            updated.push_str("Version: 99:1.2.0-oneios\n");
        } else {
            updated.push_str(line);
        }
    }

    let virtual_pkgs: [(&str, &str, &str); 5] = [
        ("firmware", ios_version, "Virtual iOS firmware version package"),
        ("cy+os.ios", ios_version, "Virtual iOS operating system package"),
        ("cy+cpu.arm64", "0", "Virtual arm64 CPU architecture package"),
        ("org.swift.libswift", "5.0", "Virtual Swift runtime package"),
        ("libkrw0-plugin", "1.0", "Virtual libkrw plugin placeholder"),
    ];

    for (pkg, ver, desc) in virtual_pkgs {
        let needle = format!("Package: {pkg}\n");
        if !updated.contains(&needle) {
            if !updated.is_empty() && !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(&format!(
                "\nPackage: {pkg}\nStatus: install ok installed\nPriority: required\nSection: System\n\
                 Maintainer: OneiOS\nArchitecture: {REQUIRED_ARCH}\nVersion: {ver}\nDescription: {desc}\n"
            ));
        }
    }

    if updated != original {
        fs::write(status_file, updated).map_err(|e| format!("write {}: {e}", status_file.display()))?;
    }
    Ok(())
}

/// Downloads and assembles the Procursus rootless bootstrap + Sileo into `out/ikernel-cache/jailbreak/jb.tar.gz`
/// (with `manifest.txt` and `manifest.json`), using pure-Rust safe tar extraction and SHA-256 verification.
pub fn build_jailbreak_bundle(repo_root: &Path, opts: &BuildOptions) -> Result<BootstrapManifest, String> {
    validate_https_url("bootstrap_url", &opts.bootstrap_url)?;
    validate_https_url("sileo_url", &opts.sileo_url)?;

    let cache_dir = opts.out_dir.clone().unwrap_or_else(|| repo_root.join(CACHE_REL_DIR));
    fs::create_dir_all(&cache_dir).map_err(|e| format!("mkdir {}: {e}", cache_dir.display()))?;

    let bootstrap_path = match &opts.bootstrap_local {
        Some(p) => p.clone(),
        None => {
            let dst = cache_dir.join("bootstrap-iphoneos-arm64.tar.zst");
            if opts.force_download || !dst.is_file() {
                download_file(&opts.bootstrap_url, &dst)?;
            }
            dst
        }
    };
    let sileo_path = match &opts.sileo_local {
        Some(p) => p.clone(),
        None => {
            let dst = cache_dir.join("org.coolstar.sileo_iphoneos-arm64.deb");
            if opts.force_download || !dst.is_file() {
                download_file(&opts.sileo_url, &dst)?;
            }
            dst
        }
    };

    let bootstrap_sha256 = sha256_file_hex(&bootstrap_path)?;
    if let Some(want) = &opts.bootstrap_sha256 {
        if !bootstrap_sha256.eq_ignore_ascii_case(want) {
            return Err(format!("bootstrap sha256 mismatch: got {bootstrap_sha256}, expected {want}"));
        }
    }
    let sileo_sha256 = sha256_file_hex(&sileo_path)?;
    if let Some(want) = &opts.sileo_sha256 {
        if !sileo_sha256.eq_ignore_ascii_case(want) {
            return Err(format!("sileo sha256 mismatch: got {sileo_sha256}, expected {want}"));
        }
    }

    let stage_dir = cache_dir.join("stage");
    if stage_dir.exists() {
        fs::remove_dir_all(&stage_dir).map_err(|e| format!("clean {}: {e}", stage_dir.display()))?;
    }
    fs::create_dir_all(&stage_dir).map_err(|e| format!("mkdir {}: {e}", stage_dir.display()))?;

    // 1. Decompress Procursus bootstrap via `zstd -dc` piped into our pure-Rust safe tar extractor.
    extract_compressed_tar(&bootstrap_path, "zstd", &["-dc"], &stage_dir, false)?;

    // 2. Unpack Sileo `.deb` via `ar x`, then pipe `data.tar.*` and `control.tar.*` into safe tar extractor.
    let deb_tmp = stage_dir.join(".sileo-deb");
    let ctrl_dir = deb_tmp.join("control");
    fs::create_dir_all(&ctrl_dir).map_err(|e| format!("mkdir {}: {e}", ctrl_dir.display()))?;
    let abs_sileo = fs::canonicalize(&sileo_path).map_err(|e| format!("canonicalize {}: {e}", sileo_path.display()))?;
    let ar_status = Command::new("ar")
        .arg("x")
        .arg(&abs_sileo)
        .current_dir(&deb_tmp)
        .status()
        .map_err(|e| format!("failed to run 'ar': {e}"))?;
    if !ar_status.success() {
        return Err(format!("ar x {} failed with {ar_status}", abs_sileo.display()));
    }
    let data_tar = find_deb_member(&deb_tmp, "data.tar.")?;
    let ctrl_tar = find_deb_member(&deb_tmp, "control.tar.")?;
    extract_auto_tar(&data_tar, &stage_dir, false)?;
    extract_auto_tar(&ctrl_tar, &ctrl_dir, false)?;

    // Normalize prefix: accept either stage/var/jb or stage/private/var/jb.
    let priv_jb = stage_dir.join("private/var/jb");
    let jb = stage_dir.join("var/jb");
    if priv_jb.is_dir() && !jb.is_dir() {
        fs::create_dir_all(stage_dir.join("var")).map_err(|e| format!("mkdir stage/var: {e}"))?;
        fs::rename(&priv_jb, &jb).map_err(|e| format!("move private/var/jb -> var/jb: {e}"))?;
    }
    if !jb.join("Applications/Sileo.app").is_dir() {
        return Err("Sileo.app missing under var/jb/Applications after unpack".to_owned());
    }

    // 3. Record org.coolstar.sileo in dpkg status if absent, then ensure runtime layout + virtual pkgs.
    let ctrl_file = ctrl_dir.join("control");
    let status_file = jb.join("Library/dpkg/status");
    if ctrl_file.is_file() && status_file.is_file() {
        register_sileo_control(&status_file, &ctrl_file)?;
    }
    ensure_sileo_runtime_layout(&jb, &opts.ios_version)?;
    let _ = fs::remove_dir_all(&deb_tmp);

    // 4. Pack var/jb into jb.tar.gz using POSIX ustar tar + deterministic gzip (-n).
    let archive_name = "jb.tar.gz".to_owned();
    let archive_final = cache_dir.join(&archive_name);
    let archive_part = cache_dir.join("jb.tar.gz.part");
    pack_tar_gz(&jb, &archive_part)?;
    fs::rename(&archive_part, &archive_final).map_err(|e| format!("rename {}: {e}", archive_final.display()))?;
    let _ = fs::remove_dir_all(&stage_dir);

    let archive_sha256 = sha256_file_hex(&archive_final)?;
    let archive_size =
        fs::metadata(&archive_final).map_err(|e| format!("stat {}: {e}", archive_final.display()))?.len();

    let manifest = BootstrapManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        arch: REQUIRED_ARCH.to_owned(),
        ios_version: opts.ios_version.clone(),
        bootstrap_url: opts.bootstrap_url.clone(),
        bootstrap_sha256,
        sileo_url: opts.sileo_url.clone(),
        sileo_sha256,
        archive_name,
        archive_sha256,
        archive_size,
    };
    manifest.validate()?;
    fs::write(cache_dir.join("manifest.txt"), manifest.to_kv_text()).map_err(|e| format!("write manifest.txt: {e}"))?;
    fs::write(cache_dir.join("manifest.json"), manifest.to_json()).map_err(|e| format!("write manifest.json: {e}"))?;
    Ok(manifest)
}

/// Plans the guest-root marker and config operations for `oneios-tool phone ikernel jailbreak`.
pub fn phone_action_commands(ikernel_root: &str, action: &PhoneAction) -> Result<Vec<String>, String> {
    if ikernel_root.is_empty() || ikernel_root.contains('\n') || ikernel_root.contains('\'') {
        return Err(format!("unsafe ikernel_root path: {ikernel_root:?}"));
    }
    let jb = format!("{ikernel_root}/private/var/jb");
    let idroid = format!("{ikernel_root}/private/var/idroid");
    let cmds = match action {
        PhoneAction::Status => vec![format!(
            "printf 'jb_dir=%s\\njb_enabled=%s\\ntweaks_enabled=%s\\nsafe_mode=%s\\n' \
             \"$([ -d '{jb}' ] && echo 1 || echo 0)\" \
             \"$([ -f '{jb}/.oneios_jb_enabled' ] && echo 1 || echo 0)\" \
             \"$([ -f '{jb}/.oneios_tweaks_enabled' ] && echo 1 || echo 0)\" \
             \"$([ -f '{jb}/.oneios_safe_mode' ] || [ -f '{idroid}/safe-mode.txt' ] && echo 1 || echo 0)\""
        )],
        PhoneAction::Enable => vec![format!("mkdir -p '{jb}' && printf '1\\n' > '{jb}/.oneios_jb_enabled'")],
        PhoneAction::Disable => vec![format!(
            "rm -f '{jb}/.oneios_jb_enabled' '{jb}/.oneios_tweaks_enabled' '{idroid}/tweaks-enabled'"
        )],
        PhoneAction::EnableTweaks => vec![format!(
            "mkdir -p '{jb}' && printf '1\\n' > '{jb}/.oneios_jb_enabled' && printf '1\\n' > '{jb}/.oneios_tweaks_enabled'"
        )],
        PhoneAction::DisableTweaks => {
            vec![format!("rm -f '{jb}/.oneios_tweaks_enabled' '{idroid}/tweaks-enabled'")]
        }
        PhoneAction::SafeModeReset => vec![format!(
            "rm -f '{jb}/.oneios_safe_mode' '{idroid}/safe-mode.txt' \
             '{ikernel_root}/private/var/mobile/.eksafemode' '{jb}/var/mobile/.eksafemode' \
             '{jb}/usr/lib/ellekit/.safemode'"
        )],
        PhoneAction::Unpack { .. } => {
            return Err("Unpack runs locally via unpack_local_archive, not as a remote shell command".to_owned());
        }
    };
    Ok(cmds)
}

/// Unpacks a user-supplied `.tar`, `.tar.gz`/`.tgz`, or `.tar.zst` archive safely into `dest`,
/// preserving existing user `Library/dpkg` and APT sources when `preserve_user_state` is `true`.
pub fn unpack_local_archive(
    archive: &Path,
    dest: &Path,
    preserve_user_state: bool,
    ios_version: &str,
) -> Result<ExtractReport, String> {
    let report = extract_auto_tar(archive, dest, preserve_user_state)?;
    ensure_sileo_runtime_layout(dest, ios_version)?;
    Ok(report)
}

fn download_file(url: &str, dst: &Path) -> Result<(), String> {
    let part = tmp_sibling(dst);
    let status = Command::new("curl")
        .args(["-fSL", "--retry", "3", url, "-o"])
        .arg(&part)
        .status()
        .map_err(|e| format!("failed to invoke curl: {e}"))?;
    if !status.success() {
        let _ = fs::remove_file(&part);
        return Err(format!("curl download failed for {url}: {status}"));
    }
    fs::rename(&part, dst).map_err(|e| format!("rename {}: {e}", dst.display()))
}

fn find_deb_member(dir: &Path, prefix: &str) -> Result<PathBuf, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if name.starts_with(prefix) {
                return Ok(entry.path());
            }
        }
    }
    Err(format!("missing {prefix}* member in {}", dir.display()))
}

fn extract_auto_tar(archive: &Path, dest: &Path, preserve_user_dpkg: bool) -> Result<ExtractReport, String> {
    let name = archive.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if name.ends_with(".zst") {
        extract_compressed_tar(archive, "zstd", &["-dc"], dest, preserve_user_dpkg)
    } else if name.ends_with(".gz") || name.ends_with(".tgz") {
        extract_compressed_tar(archive, "gzip", &["-dc"], dest, preserve_user_dpkg)
    } else if name.ends_with(".xz") {
        extract_compressed_tar(archive, "xz", &["-dc"], dest, preserve_user_dpkg)
    } else if name.ends_with(".lzma") {
        extract_compressed_tar(archive, "lzma", &["-dc"], dest, preserve_user_dpkg)
    } else {
        let f = File::open(archive).map_err(|e| format!("open {}: {e}", archive.display()))?;
        let mut br = BufReader::new(f);
        extract_tar_reader(&mut br, dest, preserve_user_dpkg).map_err(|e| e.to_string())
    }
}

fn extract_compressed_tar(
    archive: &Path,
    decompressor: &str,
    args: &[&str],
    dest: &Path,
    preserve_user_dpkg: bool,
) -> Result<ExtractReport, String> {
    let mut child = Command::new(decompressor)
        .args(args)
        .arg(archive)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn {decompressor}: {e}"))?;
    let mut stdout = child.stdout.take().ok_or_else(|| format!("{decompressor} missing stdout"))?;
    let res = extract_tar_reader(&mut stdout, dest, preserve_user_dpkg);
    let status = child.wait().map_err(|e| format!("wait {decompressor}: {e}"))?;
    let report = res.map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("{decompressor} failed on {} with {status}", archive.display()));
    }
    Ok(report)
}

fn register_sileo_control(status_file: &Path, control_file: &Path) -> Result<(), String> {
    let status = fs::read_to_string(status_file).map_err(|e| format!("read {}: {e}", status_file.display()))?;
    if status.lines().any(|l| l == "Package: org.coolstar.sileo") {
        return Ok(());
    }
    let ctrl = fs::read_to_string(control_file).map_err(|e| format!("read {}: {e}", control_file.display()))?;
    let mut stanza = String::new();
    for line in ctrl.lines() {
        stanza.push_str(line);
        stanza.push('\n');
        if line.starts_with("Package:") {
            stanza.push_str("Status: install ok installed\n");
        }
    }
    let mut merged = status;
    if !merged.is_empty() && !merged.ends_with('\n') {
        merged.push('\n');
    }
    merged.push('\n');
    merged.push_str(&stanza);
    fs::write(status_file, merged).map_err(|e| format!("write {}: {e}", status_file.display()))
}

fn pack_tar_gz(src_dir: &Path, out_gz: &Path) -> Result<(), String> {
    let mut tar = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .args(["-cf", "-", "-C"])
        .arg(src_dir)
        .arg(".")
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn tar: {e}"))?;
    let tar_out = tar.stdout.take().ok_or_else(|| "tar missing stdout".to_owned())?;
    let out_file = File::create(out_gz).map_err(|e| format!("create {}: {e}", out_gz.display()))?;
    let gz_status = Command::new("gzip")
        .arg("-n")
        .stdin(Stdio::from(tar_out))
        .stdout(Stdio::from(out_file))
        .status()
        .map_err(|e| format!("failed to spawn gzip: {e}"))?;
    let tar_status = tar.wait().map_err(|e| format!("wait tar: {e}"))?;
    if !tar_status.success() {
        return Err(format!("tar failed with {tar_status}"));
    }
    if !gz_status.success() {
        return Err(format!("gzip failed with {gz_status}"));
    }
    Ok(())
}

/// Validates that a destination path contains no `..` components (helper for CLI callers).
pub fn has_parent_dir_component(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

// ---- Pure-Rust FIPS 180-4 SHA-256 (zero external crate dependencies) ----

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
    0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
    0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
    0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
    0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
    0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

struct Sha256State {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256State {
    fn new() -> Self {
        Self {
            h: [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(h: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let vals = [a, b, c, d, e, f, g, hh];
        for (dst, v) in h.iter_mut().zip(vals) {
            *dst = dst.wrapping_add(v);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.h, &block);
                self.buf_len = 0;
            }
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            let block: &[u8; 64] = chunk.try_into().unwrap();
            Self::compress(&mut self.h, block);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.h, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.h, &block);
        let mut out = [0u8; 32];
        for (dst, word) in out.chunks_exact_mut(4).zip(self.h) {
            dst.copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// Computes the lowercase hex SHA-256 digest of an in-memory byte slice.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut st = Sha256State::new();
    st.update(data);
    bytes_to_hex(&st.finish())
}

/// Computes the lowercase hex SHA-256 digest of a file on disk.
pub fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut st = Sha256State::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        st.update(&buf[..n]);
    }
    Ok(bytes_to_hex(&st.finish()))
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let p = std::env::temp_dir().join(format!("oneios-tool-jb-{tag}-{}-{nanos}-{n}", std::process::id()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn push_tar_entry(out: &mut Vec<u8>, name: &str, kind: u8, mode: u32, link: &str, payload: &[u8]) {
        if name.len() > 100 {
            let mut long_payload = name.as_bytes().to_vec();
            long_payload.push(0);
            push_tar_entry(out, "././@LongLink", b'L', 0o644, "", &long_payload);
        }
        let mut hdr = [0u8; 512];
        let name_bytes = name.as_bytes();
        let nlen = name_bytes.len().min(100);
        hdr[0..nlen].copy_from_slice(&name_bytes[..nlen]);
        let mode_s = format!("{:07o}\0", mode);
        hdr[100..108].copy_from_slice(mode_s.as_bytes());
        let size_s = format!("{:011o}\0", payload.len());
        hdr[124..136].copy_from_slice(size_s.as_bytes());
        hdr[156] = kind;
        let link_bytes = link.as_bytes();
        let llen = link_bytes.len().min(100);
        hdr[157..157 + llen].copy_from_slice(&link_bytes[..llen]);
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        hdr[148..156].fill(b' ');
        let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let sum_s = format!("{:06o}\0 ", sum);
        hdr[148..156].copy_from_slice(sum_s.as_bytes());
        out.extend_from_slice(&hdr);
        out.extend_from_slice(payload);
        let pad = (512 - (payload.len() % 512)) % 512;
        out.resize(out.len() + pad, 0);
    }

    fn finish_tar(mut out: Vec<u8>) -> Vec<u8> {
        out.resize(out.len() + 1024, 0);
        out
    }

    #[test]
    fn sha256_matches_fips_vectors() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn tar_rejects_path_traversal_and_symlink_or_hardlink_escapes() {
        let dir = TempDir::new("traversal");

        // 1. Direct `..` path traversal rejected.
        let mut evil1 = Vec::new();
        push_tar_entry(&mut evil1, "../escape.txt", b'0', 0o644, "", b"pwn");
        let err = extract_tar_reader(&mut Cursor::new(finish_tar(evil1)), &dir.0, false).unwrap_err();
        assert!(matches!(err, TarError::PathTraversal(_)));

        // 2. Nested `..` traversal rejected.
        let mut evil2 = Vec::new();
        push_tar_entry(&mut evil2, "usr/bin/../../../etc/passwd", b'0', 0o644, "", b"pwn");
        let err = extract_tar_reader(&mut Cursor::new(finish_tar(evil2)), &dir.0, false).unwrap_err();
        assert!(matches!(err, TarError::PathTraversal(_)));

        // 3. Symlink targeting outside root rejected (relative escape and arbitrary absolute target).
        let mut evil3 = Vec::new();
        push_tar_entry(&mut evil3, "usr/bin/link", b'2', 0o777, "../../../etc/passwd", b"");
        let err = extract_tar_reader(&mut Cursor::new(finish_tar(evil3)), &dir.0, false).unwrap_err();
        assert!(matches!(err, TarError::SymlinkEscape { .. }));

        let mut evil4 = Vec::new();
        push_tar_entry(&mut evil4, "usr/bin/abslink", b'2', 0o777, "/etc/passwd", b"");
        let err = extract_tar_reader(&mut Cursor::new(finish_tar(evil4)), &dir.0, false).unwrap_err();
        assert!(matches!(err, TarError::SymlinkEscape { .. }));

        // 4. Writing through an existing symlink directory inside dest_root rejected.
        let dir_sym = TempDir::new("symwalk");
        let mut evil5 = Vec::new();
        push_tar_entry(&mut evil5, "usr/real", b'5', 0o755, "", b"");
        push_tar_entry(&mut evil5, "usr/alias", b'2', 0o777, "real", b"");
        push_tar_entry(&mut evil5, "usr/alias/sneaky.txt", b'0', 0o644, "", b"data");
        let err = extract_tar_reader(&mut Cursor::new(finish_tar(evil5)), &dir_sym.0, false).unwrap_err();
        assert!(matches!(err, TarError::SymlinkEscape { .. }));

        // 5. Out-of-root hardlink rejected.
        let mut evil6 = Vec::new();
        push_tar_entry(&mut evil6, "usr/bin/hl", b'1', 0o755, "../../etc/hosts", b"");
        let err = extract_tar_reader(&mut Cursor::new(finish_tar(evil6)), &dir.0, false).unwrap_err();
        assert!(matches!(err, TarError::PathTraversal(_)));
    }

    #[test]
    fn tar_preserves_user_dpkg_and_apt_sources_and_strips_setuid() {
        let dir = TempDir::new("preserve");
        fs::create_dir_all(dir.0.join("Library/dpkg/info")).unwrap();
        fs::create_dir_all(dir.0.join("etc/apt/sources.list.d")).unwrap();
        fs::write(dir.0.join("Library/dpkg/status"), "Package: user-tweak\nStatus: install ok installed\n").unwrap();
        fs::write(dir.0.join("Library/dpkg/info/user-tweak.list"), "/var/jb/usr/lib/user.dylib\n").unwrap();
        fs::write(dir.0.join("etc/apt/sources.list.d/custom.sources"), "URIs: https://custom.example/\n").unwrap();

        let mut tar = Vec::new();
        // Attempt to overwrite user dpkg status and custom APT sources; both must be preserved!
        push_tar_entry(&mut tar, "./Library/dpkg/status", b'0', 0o644, "", b"Package: base-only\n");
        push_tar_entry(&mut tar, "./etc/apt/sources.list.d/custom.sources", b'0', 0o644, "", b"OVERWRITTEN\n");
        // Regular executable with setuid bit (04755) -> setuid MUST be stripped to 0755.
        push_tar_entry(&mut tar, "./usr/bin/tool", b'0', 0o4755, "", b"#!/var/jb/bin/sh\n");
        // Safe relative symlink + safe in-root hardlink.
        push_tar_entry(&mut tar, "./usr/bin/tool-sym", b'2', 0o777, "tool", b"");
        push_tar_entry(&mut tar, "./usr/bin/tool-hard", b'1', 0o755, "./usr/bin/tool", b"");
        // Long path (>100 chars) via GNU LongLink.
        let long_path = format!("usr/share/{}/readme.txt", "a".repeat(110));
        push_tar_entry(&mut tar, &long_path, b'0', 0o644, "", b"hello-long");

        let report = extract_tar_reader(&mut Cursor::new(finish_tar(tar)), &dir.0, true).unwrap();
        assert_eq!(report.preserved, 2);
        assert_eq!(report.files, 2);
        assert_eq!(report.symlinks, 1);
        assert_eq!(report.hardlinks + report.copied_hardlinks, 1);

        assert!(fs::read_to_string(dir.0.join("Library/dpkg/status")).unwrap().contains("user-tweak"));
        assert_eq!(
            fs::read_to_string(dir.0.join("etc/apt/sources.list.d/custom.sources")).unwrap(),
            "URIs: https://custom.example/\n"
        );
        assert_eq!(fs::read_to_string(dir.0.join(&long_path)).unwrap(), "hello-long");

        #[cfg(unix)]
        {
            let mode = fs::metadata(dir.0.join("usr/bin/tool")).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o0755, "setuid bit must be stripped on extraction");
        }
    }

    #[test]
    fn runtime_layout_creates_dirs_holds_launchctl_and_adds_virtual_packages() {
        let dir = TempDir::new("layout");
        fs::create_dir_all(dir.0.join("Library/dpkg")).unwrap();
        fs::write(
            dir.0.join("Library/dpkg/status"),
            "Package: launchctl\nStatus: install ok installed\nVersion: 1.2.0\n\n\
             Package: dash\nStatus: install ok installed\nVersion: 0.5.12\n",
        )
        .unwrap();

        ensure_sileo_runtime_layout(&dir.0, "27.2.1").unwrap();
        // Run twice to verify idempotency.
        ensure_sileo_runtime_layout(&dir.0, "27.2.1").unwrap();

        assert!(dir.0.join(".installed_dopamine").is_file());
        assert!(dir.0.join("usr/bin/launchctl").is_file());
        assert!(dir.0.join("usr/bin/uicache").is_file());
        assert!(dir.0.join("etc/apt/sources.list.d/procursus.sources").is_file());
        assert!(dir.0.join("etc/apt/sources.list.d/sileo.sources").is_file());

        let status = fs::read_to_string(dir.0.join("Library/dpkg/status")).unwrap();
        assert!(status.contains("Package: launchctl\nStatus: hold ok installed\nVersion: 99:1.2.0-oneios\n"));
        for pkg in ["firmware", "cy+os.ios", "cy+cpu.arm64", "org.swift.libswift", "libkrw0-plugin"] {
            assert_eq!(status.matches(&format!("Package: {pkg}\n")).count(), 1, "virtual pkg {pkg} once");
        }

        #[cfg(unix)]
        {
            let dpkg_mode = fs::metadata(dir.0.join("Library/dpkg")).unwrap().permissions().mode() & 0o777;
            assert_eq!(dpkg_mode, 0o755);
            let sileo_mode = fs::metadata(dir.0.join("var/lib/apt/sileolists")).unwrap().permissions().mode() & 0o777;
            assert_eq!(sileo_mode, 0o777);
        }
    }

    #[test]
    fn manifest_validation_enforces_https_sha256_arch_and_roundtrip() {
        let valid = BootstrapManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            arch: REQUIRED_ARCH.to_owned(),
            ios_version: "27.2.1".to_owned(),
            bootstrap_url: DEFAULT_BOOTSTRAP_URL.to_owned(),
            bootstrap_sha256: "a".repeat(64),
            sileo_url: DEFAULT_SILEO_URL.to_owned(),
            sileo_sha256: "b".repeat(64),
            archive_name: "jb.tar.gz".to_owned(),
            archive_sha256: "c".repeat(64),
            archive_size: 12_345_678,
        };
        valid.validate().unwrap();
        let parsed = BootstrapManifest::from_kv_text(&valid.to_kv_text()).unwrap();
        assert_eq!(parsed, valid);
        assert!(valid.to_json().contains("\"archive_name\": \"jb.tar.gz\""));

        // Reject http:// URL.
        let mut bad_url = valid.clone();
        bad_url.bootstrap_url = "http://apt.procurs.us/bootstrap.tar.zst".to_owned();
        assert!(bad_url.validate().is_err());

        // Reject bad sha256 (wrong length / uppercase).
        let mut bad_sha = valid.clone();
        bad_sha.archive_sha256 = "DEAD".repeat(16);
        assert!(bad_sha.validate().is_err());

        // Reject wrong architecture.
        let mut bad_arch = valid.clone();
        bad_arch.arch = "iphoneos-arm".to_owned();
        assert!(bad_arch.validate().is_err());

        // Reject archive filename traversal.
        let mut bad_name = valid.clone();
        bad_name.archive_name = "../jb.tar.gz".to_owned();
        assert!(bad_name.validate().is_err());

        // Reject zero archive size.
        let mut bad_size = valid.clone();
        bad_size.archive_size = 0;
        assert!(bad_size.validate().is_err());
    }

    #[test]
    fn phone_action_commands_generate_safe_opt_in_and_reset_steps() {
        let root = "/data/local/tmp/oneios/ikernel/root";
        let enable = phone_action_commands(root, &PhoneAction::Enable).unwrap();
        assert!(enable[0].contains(".oneios_jb_enabled"));
        assert!(!enable[0].contains(".oneios_tweaks_enabled"));

        let disable = phone_action_commands(root, &PhoneAction::Disable).unwrap();
        assert!(disable[0].contains("rm -f"));
        assert!(disable[0].contains(".oneios_jb_enabled"));
        assert!(disable[0].contains(".oneios_tweaks_enabled"));

        let reset = phone_action_commands(root, &PhoneAction::SafeModeReset).unwrap();
        assert!(reset[0].contains(".oneios_safe_mode"));
        assert!(reset[0].contains("safe-mode.txt"));

        // Unsafe shell characters in root are rejected.
        assert!(phone_action_commands("/tmp/bad'root", &PhoneAction::Status).is_err());
    }

    #[test]
    fn tar_parses_pax_headers_and_unpacks_local_archive() {
        let work = TempDir::new("pax");
        let archive_path = work.0.join("jb.tar");
        let dest = work.0.join("jb");

        let long_rel = format!("usr/share/{}/pax-file.txt", "p".repeat(120));
        let rec = format!("path={long_rel}\n");
        let total_len = rec.len() + 1 + (rec.len() + 1).to_string().len();
        let pax_record = format!("{total_len} {rec}");
        // Adjust length prefix if adding digits shifted total_len by 1.
        let pax_record = if pax_record.len() == total_len { pax_record } else { format!("{} {rec}", pax_record.len()) };

        let mut tar = Vec::new();
        push_tar_entry(&mut tar, "PaxHeader/file", b'x', 0o644, "", pax_record.as_bytes());
        push_tar_entry(&mut tar, "placeholder", b'0', 0o644, "", b"pax-content");
        push_tar_entry(
            &mut tar,
            "Library/dpkg/status",
            b'0',
            0o644,
            "",
            b"Package: launchctl\nStatus: install ok installed\nVersion: 1.2.0\n",
        );
        fs::write(&archive_path, finish_tar(tar)).unwrap();

        let report = unpack_local_archive(&archive_path, &dest, true, "27.2.1").unwrap();
        assert_eq!(report.files, 2);
        assert_eq!(fs::read_to_string(dest.join(&long_rel)).unwrap(), "pax-content");
        assert!(dest.join("usr/bin/launchctl").is_file());
        assert!(fs::read_to_string(dest.join("Library/dpkg/status")).unwrap().contains("Package: firmware\n"));
    }
}
