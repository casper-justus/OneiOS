// SPDX-License-Identifier: MIT

//! `oneios-tool build ikernel [TARGET...]`: everything the native runtime's bring-up runs on the phone
//! (docs/native-runtime.md, docs/building.md "ikernel"), into one folder (default `out/ikernel`) that
//! `oneios-tool phone ikernel stage` pushes:
//!
//! | target | what | output |
//! |---|---|---|
//! | `ref` | iDroid's C++ ikernel at the pinned commit (`IDROID_COMMIT`), NDK CMake + Ninja | `bin/ikernel-ref` |
//! | `rust` | the Rust port, `runtime/ikernel` (its own workspace), cargo for aarch64-linux-android | `bin/ikernel` |
//! | `fwprep` | the Rust port `tools/oneios-tool/crates/oneios-fwprep` (or iDroid's Go fwprep with `--fwprep-ref`), for Android and this computer | `bin/fwprep`, `host/fwprep` |
//! | `guest` | iDroid's iOS-side helpers (`guest/audio`, `guest/camera`, `guest/clipboard`, `guest/dns`, `guest/installer`) and `tests/guest` + `tests/abi` with OneiOS's iOS toolchain, ad-hoc signed | `guest/` (laid out as in the iOS root) |
//! | `gpu` | reims-vgpu + metal2vulkan (+ libadrenotools and Mesa's Turnip) at gpu/sources.lock with iDroid's gpu/patches; gpu-host, its library, the Metal bundle | `gpu/`, `guest/System/Library/Extensions/reims-graphics.bundle` |
//! | `gpuhost` | the Rust port of gpu-host, `runtime/ikernel-gpuhost` | `bin/ikernel-gpuhost` |
//!
//! The default is `rust gpuhost`. Explicit `all` selects every target; `--skip T` leaves one out.
//! The pinned source is read with `git archive` from the first object store that has `IDROID_COMMIT`
//! (`IDROID_REF`, `out/ref/idroid`, else a one-commit shallow fetch into `out/ikernel-cache/idroid.git`; no
//! working copy's branch or edits count) into `out/ikernel-cache/src/<commit>`; the build caches are in `out/ikernel-cache`. Every step uses all
//! CPUs (`JOBS` / `--jobs` limit them) and prints the common progress records.

use clap::{Args as ClapArgs, ValueEnum};
use oneios_common::job;
use oneios_package::pack;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

const TARGET: &str = "aarch64-linux-android";
/// The NDK API levels iDroid builds with: ikernel (scripts/build.sh) and fwprep (scripts/build-fwprep.sh).
const IKERNEL_API: &str = "33";
const FWPREP_API: &str = "29";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, ValueEnum)]
pub enum Target {
    All,
    Ref,
    Rust,
    Fwprep,
    Guest,
    Gpu,
    Gpuhost,
    /// Opt-in rootless Procursus + Sileo bootstrap bundle (`out/ikernel-cache/jailbreak/jb.tar.gz`)
    Jailbreak,
}

/// Every target in build order (all of them independent).
const EVERY: [Target; 6] = [Target::Ref, Target::Rust, Target::Fwprep, Target::Guest, Target::Gpu, Target::Gpuhost];
const RUST_PORTS: [Target; 2] = [Target::Rust, Target::Gpuhost];

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum GpuPart {
    Sources,
    Lib,
    Host,
    Record,
    Driver,
    Bundle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum GuestPart {
    Audio,
    Camera,
    Clipboard,
    Dns,
    Gpsd,
    UltraIsland,
    OneiosApp,
    Installer,
    Tests,
    Netbench,
}

const V54_PARTS: [GuestPart; 4] = [GuestPart::Audio, GuestPart::Camera, GuestPart::Dns, GuestPart::Gpsd];

/// The benchmark is built alongside the native stack but never copied to the runtime.
pub(crate) fn runtime_guest_parts() -> Vec<GuestPart> {
    V54_PARTS.into_iter().chain([GuestPart::Netbench]).collect()
}

#[derive(ClapArgs, Debug, Default)]
pub struct Args {
    /// What to build (default: rust gpuhost)
    #[arg(value_enum)]
    targets: Vec<Target>,
    /// Leave a target out (repeatable)
    #[arg(long, value_enum)]
    skip: Vec<Target>,
    /// Subset of `gpu` steps to run (comma-separated: sources,lib,host,record,driver,bundle; default: all)
    #[arg(long, value_enum, value_delimiter = ',')]
    gpu_parts: Vec<GpuPart>,
    /// Subset of `guest` steps to run (comma-separated: audio,camera,clipboard,dns,gpsd,ultra-island,oneios-app,installer,tests,netbench; default: all)
    #[arg(long, value_enum, value_delimiter = ',')]
    guest_parts: Vec<GuestPart>,
    /// Build iDroid's pinned Go `tools/fwprep` instead of the default Rust `oneios-fwprep` crate
    #[arg(long)]
    fwprep_ref: bool,
    /// The output folder (default: out/ikernel)
    #[arg(long, value_name = "DIR")]
    out: Option<PathBuf>,
    /// An iDroid source tree to build instead of the pinned commit (e.g. a checkout with local changes)
    #[arg(long, value_name = "DIR")]
    src: Option<PathBuf>,
    /// A Rust port (ikernel, gpuhost) that does not compile is reported, not a failure of the run
    #[arg(long)]
    rust_optional: bool,
}

/// The targets to build, each once, in order.
pub fn plan(targets: &[Target], skip: &[Target]) -> Result<Vec<Target>> {
    if skip.contains(&Target::All) {
        return Err("--skip all leaves nothing to build".into());
    }
    let wanted = if targets.is_empty() {
        &RUST_PORTS[..]
    } else if targets.contains(&Target::All) {
        &EVERY[..]
    } else {
        targets
    };
    let mut out: Vec<Target> = EVERY.into_iter().filter(|t| wanted.contains(t) && !skip.contains(t)).collect();
    if wanted.contains(&Target::Jailbreak) && !skip.contains(&Target::Jailbreak) {
        out.push(Target::Jailbreak);
    }
    if out.is_empty() {
        return Err("nothing to build (every target named is skipped)".into());
    }
    Ok(out)
}

fn name(t: Target) -> &'static str {
    match t {
        Target::All => "all",
        Target::Ref => "ref",
        Target::Rust => "rust",
        Target::Fwprep => "fwprep",
        Target::Guest => "guest",
        Target::Gpu => "gpu",
        Target::Gpuhost => "gpuhost",
        Target::Jailbreak => "jailbreak",
    }
}

/// How a target ended.
#[derive(Debug)]
pub enum Outcome {
    Built(Vec<PathBuf>),
    Failed(String),
}

/// What every step shares: the checkout, the output and cache folders, the job count.
pub(crate) struct Ctx {
    pub root: PathBuf,
    pub out: PathBuf,
    pub cache: PathBuf,
    pub jobs: usize,
    pub src_override: Option<PathBuf>,
    pub gpu_parts: Vec<GpuPart>,
    pub guest_parts: Vec<GuestPart>,
    pub fwprep_ref: bool,
    source: Mutex<Option<PathBuf>>,
}

pub(crate) type Result<T> = std::result::Result<T, String>;

fn jobs() -> Result<usize> {
    if job::jobs_given() {
        return Ok(job::jobs());
    }
    match std::env::var("JOBS") {
        Ok(value) => value
            .parse::<usize>()
            .ok()
            .filter(|jobs| *jobs > 0)
            .ok_or_else(|| "JOBS must be a positive integer".to_string()),
        Err(_) => Ok(std::thread::available_parallelism().map_or(1, usize::from)),
    }
}

/// Main iDroid pin (tiann/iDroid, GPL-3.0-or-later). Metal patches have their own pin in metal2vulkan-base/series.
pub(crate) const IDROID_COMMIT: &str = "3bf37771725bf09e4e95c1e4a2e5e5575ac6e889";
pub(crate) const IDROID_URL: &str = "https://github.com/tiann/iDroid";

/// The git object stores that may hold [`IDROID_COMMIT`], in order: `IDROID_REF` (a clone named by the
/// environment), the shared read-only reference clone `out/ref/idroid`, the build cache's own fetch.
fn object_stores(root: &Path, cache: &Path) -> Vec<PathBuf> {
    let mut stores = Vec::new();
    if let Some(dir) = std::env::var_os("IDROID_REF").filter(|v| !v.is_empty()) {
        stores.push(PathBuf::from(dir));
    }
    stores.push(root.join("out/ref/idroid"));
    stores.push(cache.join("idroid.git"));
    stores
}

fn has_commit(store: &Path, commit: &str) -> bool {
    store.exists()
        && Command::new("git")
            .arg("-C")
            .arg(store)
            .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

/// The object store with the pinned commit: one that has it, or `out/ikernel-cache/idroid.git` after a shallow
/// fetch of that one commit from [`IDROID_URL`].
pub(crate) fn fetch_source(root: &Path, cache: &Path) -> Result<PathBuf> {
    fetch_revision(root, cache, IDROID_COMMIT)
}

pub(crate) fn fetch_revision(root: &Path, cache: &Path, commit: &str) -> Result<PathBuf> {
    if let Some(store) = object_stores(root, cache).into_iter().find(|store| has_commit(store, commit)) {
        return Ok(store);
    }
    let store = cache.join("idroid.git");
    job::step(&format!("fetch iDroid {} from {IDROID_URL}", &commit[..12]));
    if !store.join("HEAD").is_file() {
        fs::create_dir_all(&store).map_err(|e| format!("{}: {e}", store.display()))?;
        logged(
            Command::new("git").arg("-C").arg(&store).args(["init", "-q", "--bare"]),
            &cache.join("logs/idroid-fetch.log"),
            "git init (iDroid)",
            |_| {},
        )?;
    }
    logged(
        Command::new("git").arg("-C").arg(&store).args(["fetch", "-q", "--depth", "1", IDROID_URL, commit]),
        &cache.join("logs/idroid-fetch.log"),
        "git fetch (iDroid)",
        |_| {},
    )?;
    if !has_commit(&store, commit) {
        return Err(format!("{} has no {commit} after the fetch", store.display()));
    }
    Ok(store)
}

/// Whether the Rust ikernel and ikernel-gpuhost crates (and GPL license) exist in the checkout.
pub(crate) fn check_rust_ports(root: &Path) -> Result<()> {
    for rel in ["runtime/ikernel/Cargo.toml", "runtime/ikernel/LICENSE", "runtime/ikernel-gpuhost/Cargo.toml"] {
        let path = root.join(rel);
        if !path.is_file() {
            return Err(format!("missing {} (required for --with-ikernel)", path.display()));
        }
    }
    Ok(())
}

impl Ctx {
    fn new(
        root: &Path,
        out: PathBuf,
        jobs: usize,
        src_override: Option<PathBuf>,
        gpu_parts: Vec<GpuPart>,
        guest_parts: Vec<GuestPart>,
        fwprep_ref: bool,
    ) -> Self {
        Self {
            root: root.to_path_buf(),
            out,
            cache: root.join("out/ikernel-cache"),
            jobs,
            src_override,
            gpu_parts,
            guest_parts,
            fwprep_ref,
            source: Mutex::new(None),
        }
    }

    /// iDroid's source: `--src`, or the pinned commit unpacked once into the cache (`git archive` from an object
    /// store, so no working copy's branch or local edits count).
    pub(crate) fn source(&self) -> Result<PathBuf> {
        let mut held = self.source.lock().unwrap();
        if let Some(dir) = held.as_ref() {
            return Ok(dir.clone());
        }
        let dir = match &self.src_override {
            Some(dir) => {
                if !dir.join("CMakeLists.txt").is_file() || !dir.join("kernel").is_dir() {
                    return Err(format!(
                        "--src {}: not an iDroid source tree (no CMakeLists.txt, kernel/)",
                        dir.display()
                    ));
                }
                std::path::absolute(dir).map_err(|e| e.to_string())?
            }
            None => {
                let commit = IDROID_COMMIT;
                let dir = self.cache.join("src").join(&commit[..12]);
                if !dir.join(".oneios-complete").is_file() {
                    let store = fetch_source(&self.root, &self.cache)?;
                    job::step(&format!("unpack iDroid {}", &commit[..12]));
                    let tmp = dir.with_extension("tmp");
                    let _ = fs::remove_dir_all(&tmp);
                    fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
                    let mut archive = Command::new("git")
                        .arg("-C")
                        .arg(&store)
                        .args(["archive", "--format=tar", commit])
                        .stdout(Stdio::piped())
                        .spawn()
                        .map_err(|e| format!("git archive: {e}"))?;
                    let untar = Command::new("tar")
                        .arg("-x")
                        .arg("-C")
                        .arg(&tmp)
                        .stdin(archive.stdout.take().expect("piped"))
                        .status()
                        .map_err(|e| format!("tar: {e}"))?;
                    let archived = archive.wait().map_err(|e| e.to_string())?;
                    if !archived.success() || !untar.success() {
                        return Err(format!("unpacking iDroid {commit} failed (git archive {archived}, tar {untar})"));
                    }
                    fs::write(tmp.join(".oneios-complete"), format!("{commit}\n")).map_err(|e| e.to_string())?;
                    let _ = fs::remove_dir_all(&dir);
                    fs::rename(&tmp, &dir).map_err(|e| e.to_string())?;
                }
                dir
            }
        };
        *held = Some(dir.clone());
        Ok(dir)
    }
}

/// Runs a command with its output in `log`, both streams; `progress` reads each line of either. On failure the
/// log's last 40 lines are printed and the error names the log.
pub(crate) fn logged(
    command: &mut Command,
    log: &Path,
    what: &str,
    progress: impl Fn(&str) + Send + Sync,
) -> Result<()> {
    if let Some(dir) = log.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let file = Arc::new(Mutex::new(File::create(log).map_err(|e| format!("{}: {e}", log.display()))?));
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{what}: could not start {}: {e}", command.get_program().to_string_lossy()))?;
    let (stdout, stderr) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    std::thread::scope(|scope| {
        let pump = |stream: Box<dyn Read + Send>| {
            let file = file.clone();
            let progress = &progress;
            scope.spawn(move || {
                for line in BufReader::new(stream).lines().map_while(io::Result::ok) {
                    let _ = writeln!(file.lock().unwrap(), "{line}");
                    progress(&line);
                }
            });
        };
        pump(Box::new(stdout));
        pump(Box::new(stderr));
    });
    let status = child.wait().map_err(|e| format!("{what}: {e}"))?;
    if !status.success() {
        let text = fs::read_to_string(log).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        for line in &lines[lines.len().saturating_sub(40)..] {
            eprintln!("  {line}");
        }
        return Err(format!("{what} failed ({status}); the whole output: {}", log.display()));
    }
    Ok(())
}

/// A progress reader for Ninja's `[N/M]` lines.
pub(crate) fn ninja_progress(step: &str) -> impl Fn(&str) + Send + Sync {
    let progress = job::Progress::new(step, "edges", 0);
    move |line: &str| {
        if let Some((done, total)) = ninja_counts(line) {
            progress.set_total(total);
            progress.set(done);
        }
    }
}

pub(crate) fn ninja_counts(line: &str) -> Option<(u64, u64)> {
    let inner = line.strip_prefix('[')?.split(']').next()?;
    let (done, total) = inner.split_once('/')?;
    Some((done.trim().parse().ok()?, total.trim().parse().ok()?))
}

/// A progress reader for cargo's `Compiling` lines (no total: cargo does not say one).
pub(crate) fn cargo_progress(step: &str) -> impl Fn(&str) + Send + Sync {
    let progress = job::Progress::new(step, "crates", 0);
    move |line: &str| {
        if line.trim_start().starts_with("Compiling ") {
            progress.add(1);
        }
    }
}

/// Reject non-ELF, wrong target and shared-library outputs even if a stale artifact or a misconfigured linker
/// placed one at the build's output path.
pub(crate) fn android_executable(header: &[u8; 64]) -> bool {
    header.get(..7) == Some(b"\x7fELF\x02\x01\x01")
        && matches!(u16::from_le_bytes([header[16], header[17]]), 2 | 3)
        && u16::from_le_bytes([header[18], header[19]]) == 183
        && header[24..32] != [0; 8]
}

/// Reject non-ELF or wrong-target shared libraries before staging into the runtime package.
pub(crate) fn android_shared_library(header: &[u8; 64]) -> bool {
    header.get(..7) == Some(b"\x7fELF\x02\x01\x01")
        && u16::from_le_bytes([header[16], header[17]]) == 3
        && u16::from_le_bytes([header[18], header[19]]) == 183
}

/// Copy a built ARM64 executable into place whole (a temporary name, then a rename), 0755.
pub(crate) fn stage(source: &Path, destination: &Path) -> Result<()> {
    let fail = |e: io::Error| format!("{}: {e}", source.display());
    let mut binary = File::open(source).map_err(fail)?;
    let mut header = [0; 64];
    binary.read_exact(&mut header).map_err(fail)?;
    if !android_executable(&header) {
        return Err(format!("{} is not an ARM64 ELF executable", source.display()));
    }
    copy_into_place(source, destination, 0o755)
}

/// Copy a built ARM64 shared library into place whole, validating its ELF header first.
pub(crate) fn stage_shared_lib(source: &Path, destination: &Path, mode: u32) -> Result<()> {
    let fail = |e: io::Error| format!("{}: {e}", source.display());
    let mut lib = File::open(source).map_err(fail)?;
    let mut header = [0; 64];
    lib.read_exact(&mut header).map_err(fail)?;
    if !android_shared_library(&header) {
        return Err(format!("{} is not an ARM64 ELF shared library", source.display()));
    }
    copy_into_place(source, destination, mode)
}

pub(crate) fn copy_into_place(source: &Path, destination: &Path, mode: u32) -> Result<()> {
    let fail = |e: io::Error| format!("{} -> {}: {e}", source.display(), destination.display());
    if let Some(dir) = destination.parent() {
        fs::create_dir_all(dir).map_err(fail)?;
    }
    let name = destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let temp_path = destination.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&temp_path);
    let mut output = OpenOptions::new().write(true).create_new(true).mode(mode).open(&temp_path).map_err(fail)?;
    let temp = job::temp(temp_path);
    let mut input = File::open(source).map_err(fail)?;
    io::copy(&mut input, &mut output).map_err(fail)?;
    output.set_permissions(fs::Permissions::from_mode(mode)).map_err(fail)?;
    fs::rename(temp.path(), destination).map_err(fail)?;
    temp.keep();
    Ok(())
}

/// The NDK (OneiOS's pinned one, `build_runtime::android_ndk`) and its LLVM prebuilt `bin/` directory.
pub(crate) fn ndk_bin() -> Result<(PathBuf, PathBuf)> {
    crate::build_runtime::android_ndk().map_err(|e| e.to_string())
}

/// The NDK (OneiOS's pinned one, `build_runtime::android_ndk`) and its clang for an API level.
pub(crate) fn ndk_clang(api: &str, cxx: bool) -> Result<(PathBuf, PathBuf)> {
    let (ndk, tools) = ndk_bin()?;
    let clang = tools.join(format!("aarch64-linux-android{api}-clang{}", if cxx { "++" } else { "" }));
    if !clang.is_file() {
        return Err(format!("no {} in the NDK", clang.display()));
    }
    Ok((ndk, clang))
}

/// Locate `codesign_allocate` for OneiOS's iOS signing (`oneios_ios::sign`).
pub(crate) fn ios_allocator(root: &Path) -> Result<PathBuf> {
    oneios_ios::sign::allocator(root).or_else(|error| {
        if let Some(ld) = std::env::var_os("IOS_LD").filter(|value| !value.is_empty()) {
            let candidate = PathBuf::from(ld).with_file_name("codesign_allocate");
            if oneios_ios::is_executable(&candidate) {
                return Ok(candidate);
            }
        }
        if cfg!(target_os = "macos") {
            let output = Command::new("xcrun")
                .args(["--sdk", "iphoneos", "--find", "codesign_allocate"])
                .output()
                .map_err(|e| e.to_string())?;
            if output.status.success() {
                return Ok(PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()));
            }
        }
        Err(error.to_string())
    })
}

/// Run `work` over `items` with at most `jobs` threads in parallel, returning the first error if any fails.
pub(crate) fn run_parallel<T: Sync, F: Fn(&T) -> Result<()> + Sync>(items: &[T], jobs: usize, work: F) -> Result<()> {
    let workers = jobs.max(1).min(items.len().max(1));
    if workers == 1 || items.len() <= 1 {
        for item in items {
            work(item)?;
        }
        return Ok(());
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let first_error: Mutex<Option<String>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if first_error.lock().unwrap().is_some() {
                    break;
                }
                let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(item) = items.get(idx) else { break };
                if let Err(err) = work(item) {
                    let mut slot = first_error.lock().unwrap();
                    if slot.is_none() {
                        *slot = Some(err);
                    }
                    break;
                }
            });
        }
    });
    match first_error.into_inner().unwrap() {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------- ref: the C++ reference

/// Wipe a cached CMake build directory if its recorded source path differs from `src`, preventing
/// CMakeCache source-directory mismatch errors when switching between the pinned tree and `--src`.
fn reset_cmake_if_source_changed(build: &Path, src: &Path) -> Result<bool> {
    let marker = build.join(".oneios-src");
    let want = src.to_string_lossy();
    let changed = build.join("CMakeCache.txt").is_file()
        && fs::read_to_string(&marker).ok().as_deref().map(str::trim) != Some(want.as_ref());
    if changed {
        fs::remove_dir_all(build).map_err(|e| format!("{}: {e}", build.display()))?;
    }
    Ok(changed)
}

fn build_ref(ctx: &Ctx) -> Result<Vec<PathBuf>> {
    let src = ctx.source()?;
    let (ndk, _) = ndk_clang(IKERNEL_API, true)?;
    let toolchain = ndk.join("build/cmake/android.toolchain.cmake");
    if !toolchain.is_file() {
        return Err(format!("missing NDK CMake toolchain at {}", toolchain.display()));
    }
    let build = ctx.cache.join("ref-build");
    reset_cmake_if_source_changed(&build, &src)?;
    job::step("configure ikernel-ref (CMake)");
    logged(
        Command::new("cmake")
            .arg("-S")
            .arg(&src)
            .arg("-B")
            .arg(&build)
            .args(["-G", "Ninja", "-DCMAKE_BUILD_TYPE=RelWithDebInfo"])
            .arg(format!("-DCMAKE_TOOLCHAIN_FILE={}", toolchain.display()))
            .args(["-DANDROID_ABI=arm64-v8a", &format!("-DANDROID_PLATFORM=android-{IKERNEL_API}")]),
        &ctx.cache.join("logs/ref-configure.log"),
        "cmake (ikernel-ref)",
        |_| {},
    )?;
    fs::write(build.join(".oneios-src"), format!("{}\n", src.display()))
        .map_err(|e| format!("{}: {e}", build.join(".oneios-src").display()))?;
    job::step("compile ikernel-ref (Ninja)");
    logged(
        Command::new("cmake").arg("--build").arg(&build).arg("-j").arg(ctx.jobs.to_string()),
        &ctx.cache.join("logs/ref-build.log"),
        "ninja (ikernel-ref)",
        ninja_progress("compile ikernel-ref"),
    )?;
    let built = build.join("ikernel");
    if !built.is_file() {
        return Err(format!("ninja finished but did not produce {}", built.display()));
    }
    let dest = ctx.out.join("bin/ikernel-ref");
    stage(&built, &dest)?;
    Ok(vec![dest])
}

// ---------------------------------------------------------------- rust: the Rust port

/// The cargo environment of an Android ARM64 build with OneiOS's NDK: linker, C compiler and archiver.
pub(crate) fn android_cargo_env(command: &mut Command) -> Result<()> {
    let (_, tools) = crate::build_runtime::android_ndk().map_err(|e| e.to_string())?;
    let clang = tools.join("aarch64-linux-android30-clang");
    command
        .env("CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER", &clang)
        .env("CC_aarch64_linux_android", &clang)
        .env("CXX_aarch64_linux_android", tools.join("aarch64-linux-android30-clang++"))
        .env("AR_aarch64_linux_android", tools.join("llvm-ar"));
    Ok(())
}

/// Build a Rust port in its own Cargo workspace and return the Android executable.
fn build_port(ctx: &Ctx, bin: &str) -> Result<PathBuf> {
    let dir = format!("runtime/{bin}");
    let manifest = ctx.root.join(&dir).join("Cargo.toml");
    if !manifest.is_file() {
        return Err(format!("missing {}", manifest.display()));
    }
    let target_dir = ctx.cache.join("cargo").join(bin);
    let mut command = Command::new("cargo");
    command
        .current_dir(ctx.root.join(&dir))
        .args(["build", "--release", "--keep-going", "--target", TARGET, "--bin", bin])
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_dir)
        .arg("--jobs")
        .arg(ctx.jobs.to_string());
    if manifest.with_file_name("Cargo.lock").is_file() {
        command.arg("--locked");
    }
    if bin == "ikernel" {
        // Match the crate's Android config even when the invoking shell has generic RUSTFLAGS.
        command.env("CARGO_ENCODED_RUSTFLAGS", "-C\x1ftarget-feature=+crt-static");
    }
    android_cargo_env(&mut command)?;
    job::step(&format!("compile {bin} (Rust, {dir})"));
    let log = ctx.cache.join(format!("logs/{bin}-cargo.log"));
    logged(&mut command, &log, &format!("cargo ({dir})"), cargo_progress(&format!("compile {bin}")))?;
    let built = target_dir.join(TARGET).join("release").join(bin);
    if !built.is_file() {
        return Err(format!("cargo built {dir} but no binary {bin} (a [[bin]] named {bin}, or src/main.rs)"));
    }
    Ok(built)
}

fn stage_port(ctx: &Ctx, built: &Path, bin: &str) -> Result<PathBuf> {
    let dest = ctx.out.join("bin").join(bin);
    stage(built, &dest)?;
    Ok(dest)
}

pub(crate) const ADRENOTOOLS_HOOK_LIBS: [&str; 4] =
    ["libmain_hook.so", "libhook_impl.so", "libfile_redirect_hook.so", "libgsl_alloc_hook.so"];

fn copy_bundle_dir(src: &Path, dst: &Path) -> Result<()> {
    if dst.exists() {
        fs::remove_dir_all(dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    fs::create_dir_all(dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((from, to)) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(&from)
            .map_err(|e| format!("{}: {e}", from.display()))?
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| format!("{}: {e}", from.display()))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let src_path = entry.path();
            let dst_path = to.join(entry.file_name());
            let meta = fs::symlink_metadata(&src_path).map_err(|e| format!("{}: {e}", src_path.display()))?;
            if meta.is_dir() {
                fs::create_dir_all(&dst_path).map_err(|e| format!("{}: {e}", dst_path.display()))?;
                stack.push((src_path, dst_path));
            } else if meta.is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let exec = name == "reims-graphics" || (meta.permissions().mode() & 0o111 != 0);
                copy_into_place(&src_path, &dst_path, if exec { 0o755 } else { 0o644 })?;
            } else {
                return Err(format!("{}: bundle entry is not a regular file or directory", src_path.display()));
            }
        }
    }
    Ok(())
}

// Kept in sync with ikernel-gpuhost/src/wire.rs by the staging test.
const RGFX_VERSION: u32 = 3;
const BUNDLE: &str = "lib/guest/reims-graphics.bundle";
const GPU_FILES: &[(&str, &str)] = &[
    ("gpu/lib/libreims_vgpu.so", "lib/libreims_vgpu.so"),
    ("gpu/bin/reims-vgpu-compile", "bin/reims-vgpu-compile"),
    ("gpu/driver/libidroid_vulkan.so", "bin/libidroid_vulkan.so"),
    ("gpu/driver/libvulkan_freedreno.so", "lib/libvulkan_freedreno.so"),
    ("gpu/driver/LICENSES.txt", "lib/LICENSES.ikernel-gpu.txt"),
];

fn gpu_files() -> impl Iterator<Item = (PathBuf, PathBuf)> {
    GPU_FILES.iter().map(|(src, dst)| (PathBuf::from(src), PathBuf::from(dst))).chain(
        ADRENOTOOLS_HOOK_LIBS.into_iter().map(|hook| (Path::new("gpu/driver").join(hook), Path::new("bin").join(hook))),
    )
}

fn validate_bundle(bundle: &Path) -> Result<()> {
    let binary = bundle.join("reims-graphics");
    let mut magic = [0; 4];
    File::open(&binary).and_then(|mut f| f.read_exact(&mut magic)).map_err(|e| format!("{}: {e}", binary.display()))?;
    if magic != [0xcf, 0xfa, 0xed, 0xfe] {
        return Err(format!("{} is not a 64-bit Mach-O", binary.display()));
    }
    if !bundle.join("Info.plist").metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Err(format!("{}: missing or empty Info.plist", bundle.display()));
    }
    let expected = format!("wire-version-{RGFX_VERSION}");
    if !bundle.join(&expected).is_file() {
        return Err(format!("{}: missing {expected} required by ikernel-gpuhost", bundle.display()));
    }
    for entry in fs::read_dir(bundle).map_err(|e| e.to_string())? {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        if name.to_string_lossy().starts_with("wire-version-") && name != expected.as_str() {
            return Err(format!("{}: conflicting wire-version markers", bundle.display()));
        }
    }
    Ok(())
}

pub(crate) fn validate_gpu_stack(stage: &Path) -> Result<()> {
    for (_, dest) in gpu_files() {
        let path = stage.join(dest);
        if !path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
            return Err(format!("--with-ikernel requires {}", path.display()));
        }
        if path.extension().is_some_and(|ext| ext == "txt") {
            continue;
        }
        let mut header = [0; 64];
        File::open(&path)
            .and_then(|mut f| f.read_exact(&mut header))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let valid = if path.extension().is_some_and(|ext| ext == "so") {
            android_shared_library(&header)
        } else {
            android_executable(&header)
        };
        if !valid {
            return Err(format!("{}: invalid ARM64 ELF", path.display()));
        }
    }
    validate_bundle(&stage.join(BUNDLE))
}

/// Choose one layout for the whole stack. A stale runtime file cannot fill a hole in a fresh GPU build.
fn stage_gpu_stack_from_dir(root: &Path, dir: &Path, out: &Path) -> Result<()> {
    let raw = dir.join("gpu").is_dir();
    let bundle = if raw {
        let guest = dir.join("guest/System/Library/Extensions/reims-graphics.bundle");
        if guest.is_dir() {
            guest
        } else {
            dir.join("gpu/reims-graphics.bundle")
        }
    } else {
        dir.join(BUNDLE)
    };
    let dest_bundle = out.join(BUNDLE);
    if dest_bundle.exists() && bundle.canonicalize().ok() == dest_bundle.canonicalize().ok() {
        return Err("IKERNEL_DIR and runtime output must be different directories".into());
    }
    for (src, dest) in gpu_files() {
        let mut source = dir.join(if raw { &src } else { &dest });
        if !raw && dest == Path::new("bin/libidroid_vulkan.so") && !source.is_file() {
            source = dir.join("lib/libidroid_vulkan.so");
        }
        if !source.is_file() {
            return Err(format!("--with-ikernel requires {} (run `oneios-tool build ikernel rust gpuhost gpu --gpu-parts lib,driver,bundle`)", source.display()));
        }
        let target = out.join(dest);
        match target.extension().and_then(|s| s.to_str()) {
            Some("so") => stage_shared_lib(&source, &target, 0o755)?,
            Some("txt") => copy_into_place(&source, &target, 0o644)?,
            _ => stage(&source, &target)?,
        }
        println!("build ikernel: {}", target.display());
    }
    validate_bundle(&bundle)?;
    copy_bundle_dir(&bundle, &dest_bundle)?;
    let record = bundle.with_file_name("reims-graphics.build.json");
    let dest_record = dest_bundle.with_file_name("reims-graphics.build.json");
    if record.is_file() {
        copy_into_place(&record, &dest_record, 0o644)?;
    } else {
        oneios_ios::metal::bundle_record(
            root,
            &dest_bundle,
            &dest_record,
            "ios-ikernel",
            &[format!("iDroid={IDROID_COMMIT}")],
        )
        .map_err(|e| format!("reims-graphics.build.json: {e:#}"))?;
        fs::set_permissions(&dest_record, fs::Permissions::from_mode(0o644))
            .map_err(|e| format!("{}: {e}", dest_record.display()))?;
    }
    validate_gpu_stack(out)
}

fn stage_native_guest(root: &Path, dir: &Path, out: &Path) -> Result<()> {
    let mut source = dir.join(if dir.join("gpu").is_dir() { "guest" } else { pack::IKERNEL_GUEST });
    // A prebuilt stack predating the V54 kit can still supply the ports and GPU files.
    // Rebuild the entire missing kit in our cache, never mix a partial kit with local files.
    if pack::ikernel_guest_files()
        .all(|(name, _)| source.join(name).symlink_metadata().is_err_and(|e| e.kind() == io::ErrorKind::NotFound))
    {
        let ctx =
            Ctx::new(root, root.join("out/ikernel-cache/runtime"), jobs()?, None, vec![], V54_PARTS.to_vec(), false);
        crate::build_ikernel_guest::build(&ctx).map_err(|e| {
            format!("{} has no V54 guest helpers and building them failed: {e} (provide `oneios-tool build ikernel guest --guest-parts audio,camera,dns,gpsd` outputs)", dir.display())
        })?;
        source = ctx.out.join("guest");
    }
    pack::check_ikernel_guest(&source).map_err(|e| match e {
        pack::Stop::Failed(s) | pack::Stop::Refused(s) => s,
    })?;
    let dest = out.join(pack::IKERNEL_GUEST);
    for (name, mode) in pack::ikernel_guest_files() {
        copy_into_place(&source.join(name), &dest.join(name), mode)?;
        println!("build ikernel: {}", dest.join(name).display());
    }
    Ok(())
}

pub(crate) fn stage_runtime_from_dir(root: &Path, ikernel_dir: &Path, out: &Path) -> Result<()> {
    for bin in ["ikernel", "ikernel-gpuhost"] {
        let src = ikernel_dir.join("bin").join(bin);
        if !src.is_file() {
            return Err(format!(
                "IKERNEL_DIR={} is missing bin/{bin} (build it with `oneios-tool build ikernel`)",
                ikernel_dir.display()
            ));
        }
        let dest = out.join("bin").join(bin);
        stage(&src, &dest)?;
        println!("build ikernel: {}", dest.display());
    }
    stage_gpu_stack_from_dir(root, ikernel_dir, out)?;
    stage_native_guest(root, ikernel_dir, out)
}

pub(crate) fn stage_runtime(root: &Path, out: &Path) -> Result<()> {
    if let Some(dir) = std::env::var_os("IKERNEL_DIR").filter(|v| !v.is_empty()) {
        return stage_runtime_from_dir(root, Path::new(&dir), out);
    }
    let ctx = Ctx::new(
        root,
        root.join("out/ikernel"),
        jobs()?,
        None,
        vec![GpuPart::Lib, GpuPart::Driver, GpuPart::Bundle],
        runtime_guest_parts(),
        false,
    );
    for bin in ["ikernel", "ikernel-gpuhost"] {
        build_and_stage_port(&ctx, bin)?;
    }
    crate::build_ikernel_gpu::build(&ctx)?;
    crate::build_ikernel_guest::build(&ctx)?;
    stage_runtime_from_dir(root, &ctx.out, out)
}

fn build_and_stage_port(ctx: &Ctx, bin: &str) -> Result<Outcome> {
    let built = build_port(ctx, bin)?;
    Ok(Outcome::Built(vec![stage_port(ctx, &built, bin)?]))
}

// ---------------------------------------------------------------- fwprep (Rust default, Go --fwprep-ref)

fn write_if_changed(path: &Path, content: &str) -> Result<()> {
    if fs::read_to_string(path).ok().as_deref() == Some(content) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    fs::write(path, content).map_err(|e| format!("{}: {e}", path.display()))
}

/// Prepare the Cargo manifest to build the standalone GPL-3.0-or-later `fwprep` executable from
/// `tools/oneios-tool/crates/oneios-fwprep`. If `oneios-fwprep` declares its own `fwprep` binary,
/// builds directly from the workspace; otherwise generates a tiny cached GPL-3.0-or-later wrapper
/// crate seeded from `tools/oneios-tool/Cargo.lock` (so offline builds resolve the exact locked versions
/// without linking GPL code into the MIT `oneios-tool` binary).
fn prepare_fwprep_rust_manifest(root: &Path, cache: &Path) -> Result<(PathBuf, PathBuf, bool)> {
    let crate_dir = root.join("tools/oneios-tool/crates/oneios-fwprep");
    let crate_toml = crate_dir.join("Cargo.toml");
    if !crate_toml.is_file() {
        return Err(format!(
            "missing {} (pass --fwprep-ref to build iDroid's pinned Go fwprep instead)",
            crate_toml.display()
        ));
    }
    let toml_text = fs::read_to_string(&crate_toml).map_err(|e| format!("{}: {e}", crate_toml.display()))?;
    let has_bin = crate_dir.join("src/main.rs").is_file()
        || (toml_text.contains("[[bin]]") && toml_text.contains("name = \"fwprep\""));
    if has_bin {
        let ws = root.join("tools/oneios-tool");
        return Ok((ws.join("Cargo.toml"), ws, true));
    }

    let abs_crate = std::path::absolute(&crate_dir).map_err(|e| format!("{}: {e}", crate_dir.display()))?;
    let wrapper_dir = cache.join("fwprep/rust-bin");
    let manifest = wrapper_dir.join("Cargo.toml");
    let main_rs = wrapper_dir.join("src/main.rs");

    let manifest_text = format!(
        "[package]\n\
         name = \"oneios-fwprep-bin\"\n\
         version = \"0.1.0\"\n\
         edition = \"2021\"\n\
         license = \"GPL-3.0-or-later\"\n\
         \n\
         [[bin]]\n\
         name = \"fwprep\"\n\
         path = \"src/main.rs\"\n\
         \n\
         [dependencies]\n\
         oneios-fwprep = {{ path = {:?} }}\n\
         \n\
         [profile.release]\n\
         opt-level = 3\n\
         lto = \"thin\"\n\
         strip = \"symbols\"\n",
        abs_crate.to_string_lossy()
    );
    let main_text = "// SPDX-License-Identifier: GPL-3.0-or-later\n\
                     fn main() {\n\
                         std::process::exit(oneios_fwprep::main_args());\n\
                     }\n";
    write_if_changed(&manifest, &manifest_text)?;
    write_if_changed(&main_rs, main_text)?;

    let ws_lock = root.join("tools/oneios-tool/Cargo.lock");
    if ws_lock.is_file() {
        let lock_bytes = fs::read(&ws_lock).map_err(|e| format!("{}: {e}", ws_lock.display()))?;
        let lock_hash = oneios_common::hex(&Sha256::digest(&lock_bytes));
        let stamp_path = wrapper_dir.join(".workspace-lock.sha256");
        let target_lock = wrapper_dir.join("Cargo.lock");
        if !target_lock.is_file() || fs::read_to_string(&stamp_path).ok().as_deref() != Some(lock_hash.as_str()) {
            fs::write(&target_lock, &lock_bytes).map_err(|e| format!("{}: {e}", target_lock.display()))?;
            fs::write(&stamp_path, &lock_hash).map_err(|e| format!("{}: {e}", stamp_path.display()))?;
        }
    }

    Ok((manifest, wrapper_dir, false))
}

fn build_fwprep_rust(ctx: &Ctx) -> Result<Vec<PathBuf>> {
    let (manifest, workdir, is_ws_bin) = prepare_fwprep_rust_manifest(&ctx.root, &ctx.cache)?;
    let target_dir = ctx.cache.join("cargo/fwprep");

    let build_one_target = |android: bool| -> Result<PathBuf> {
        let mut command = Command::new("cargo");
        command
            .current_dir(&workdir)
            .args(["build", "--release", "--bin", "fwprep"])
            .arg("--manifest-path")
            .arg(&manifest)
            .arg("--target-dir")
            .arg(&target_dir)
            .arg("--jobs")
            .arg(ctx.jobs.to_string());
        if is_ws_bin {
            command.args(["-p", "oneios-fwprep"]);
            if manifest.with_file_name("Cargo.lock").is_file() {
                command.arg("--locked");
            }
        }
        let (step, log_name, built) = if android {
            command.args(["--target", TARGET]);
            android_cargo_env(&mut command)?;
            (
                "compile fwprep for Android (Rust, oneios-fwprep)",
                "logs/fwprep-rust-android.log",
                target_dir.join(TARGET).join("release/fwprep"),
            )
        } else {
            (
                "compile fwprep for this computer (Rust, oneios-fwprep)",
                "logs/fwprep-rust-host.log",
                target_dir.join("release/fwprep"),
            )
        };
        job::step(step);
        logged(&mut command, &ctx.cache.join(log_name), step, cargo_progress(step))?;
        if !built.is_file() {
            return Err(format!("cargo finished but did not produce {}", built.display()));
        }
        Ok(built)
    };

    let android_built = build_one_target(true)?;
    let android_dest = ctx.out.join("bin/fwprep");
    stage(&android_built, &android_dest)?;

    let host_built = build_one_target(false)?;
    let host_dest = ctx.out.join("host/fwprep");
    copy_into_place(&host_built, &host_dest, 0o755)?;
    Ok(vec![android_dest, host_dest])
}

fn build_fwprep_go(ctx: &Ctx) -> Result<Vec<PathBuf>> {
    if Command::new("go").arg("version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_err() {
        return Err(
            "go not found on PATH (needed for --fwprep-ref; omit --fwprep-ref to build the default Rust oneios-fwprep)"
                .into(),
        );
    }
    let src = ctx.source()?.join("tools/fwprep");
    if !src.join("go.mod").is_file() {
        return Err(format!("missing {}", src.join("go.mod").display()));
    }
    let (_, clang) = ndk_clang(FWPREP_API, false)?;
    let go_env = |command: &mut Command| {
        command
            .current_dir(&src)
            .env("CGO_ENABLED", "1")
            .env("GOFLAGS", "-trimpath")
            .env("GOCACHE", ctx.cache.join("go/build"))
            .env("GOMODCACHE", ctx.cache.join("go/mod"))
            .env("GOMAXPROCS", ctx.jobs.to_string());
    };
    let android = ctx.cache.join("fwprep/android/fwprep");
    let host_cache = ctx.cache.join("fwprep/host/fwprep");
    let host = ctx.out.join("host/fwprep");
    job::step("compile fwprep for Android (Go, --fwprep-ref)");
    let mut command = Command::new("go");
    go_env(&mut command);
    command
        .env("GOOS", "android")
        .env("GOARCH", "arm64")
        .env("CC", &clang)
        .args(["build", "-p", &ctx.jobs.to_string(), "-ldflags=-s -w", "-o"])
        .arg(&android)
        .arg(".");
    logged(&mut command, &ctx.cache.join("logs/fwprep-android.log"), "go build (fwprep, Android)", |_| {})?;
    stage(&android, &ctx.out.join("bin/fwprep"))?;
    job::step("compile fwprep for this computer (Go, --fwprep-ref)");
    let mut command = Command::new("go");
    go_env(&mut command);
    command
        .env_remove("GOOS")
        .env_remove("GOARCH")
        .args(["build", "-p", &ctx.jobs.to_string(), "-o"])
        .arg(&host_cache)
        .arg(".");
    logged(&mut command, &ctx.cache.join("logs/fwprep-host.log"), "go build (fwprep, host)", |_| {})?;
    copy_into_place(&host_cache, &host, 0o755)?;
    Ok(vec![ctx.out.join("bin/fwprep"), host])
}

fn build_fwprep(ctx: &Ctx) -> Result<Vec<PathBuf>> {
    if ctx.fwprep_ref {
        build_fwprep_go(ctx)
    } else {
        build_fwprep_rust(ctx)
    }
}

fn build_jailbreak(ctx: &Ctx) -> Result<Vec<PathBuf>> {
    job::step("assemble opt-in rootless jailbreak bootstrap (Procursus + Sileo)");
    let opts = crate::jailbreak::BuildOptions::default();
    let manifest = crate::jailbreak::build_jailbreak_bundle(&ctx.root, &opts)?;
    let dir = ctx.root.join(crate::jailbreak::CACHE_REL_DIR);
    Ok(vec![dir.join(&manifest.archive_name), dir.join("manifest.json"), dir.join("manifest.txt")])
}

// ---------------------------------------------------------------- the command

fn build_one(ctx: &Ctx, target: Target) -> Outcome {
    let result = match target {
        Target::Ref => build_ref(ctx).map(Outcome::Built),
        Target::Rust => build_and_stage_port(ctx, "ikernel"),
        Target::Fwprep => build_fwprep(ctx).map(Outcome::Built),
        Target::Guest => crate::build_ikernel_guest::build(ctx).map(Outcome::Built),
        Target::Gpu => crate::build_ikernel_gpu::build(ctx).map(Outcome::Built),
        Target::Gpuhost => build_and_stage_port(ctx, "ikernel-gpuhost"),
        Target::Jailbreak => build_jailbreak(ctx).map(Outcome::Built),
        Target::All => unreachable!("all is expanded by plan"),
    };
    result.unwrap_or_else(Outcome::Failed)
}

/// Whether the run fails: a target that failed, unless it is a Rust port and `--rust-optional` was given.
pub fn failed(outcomes: &[(Target, Outcome)], rust_optional: bool) -> bool {
    outcomes.iter().any(|(t, o)| {
        matches!(o, Outcome::Failed(_)) && !(rust_optional && matches!(t, Target::Rust | Target::Gpuhost))
    })
}

pub fn main(args: Args, root: &Path) -> i32 {
    let targets = match plan(&args.targets, &args.skip) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("build ikernel: {e}");
            return 2;
        }
    };
    let jobs = match jobs() {
        Ok(j) => j,
        Err(e) => {
            eprintln!("build ikernel: {e}");
            return 2;
        }
    };
    let out = match std::path::absolute(args.out.unwrap_or_else(|| root.join("out/ikernel"))) {
        Ok(out) => out,
        Err(error) => {
            eprintln!("build ikernel: output path: {error}");
            return 2;
        }
    };
    let ctx = Ctx::new(root, out, jobs, args.src, args.gpu_parts, args.guest_parts, args.fwprep_ref);
    let mut outcomes = Vec::new();
    for target in targets {
        let _prefix = job::step_prefix(name(target));
        let outcome = build_one(&ctx, target);
        match &outcome {
            Outcome::Built(paths) => {
                for p in paths {
                    println!("build ikernel: {}: {}", name(target), p.display());
                }
            }
            Outcome::Failed(why) => eprintln!("build ikernel: {}: FAILED: {why}", name(target)),
        }
        outcomes.push((target, outcome));
    }
    let summary: Vec<String> = outcomes
        .iter()
        .map(|(t, o)| {
            format!(
                "{} {}",
                name(*t),
                match o {
                    Outcome::Built(_) => "built",
                    Outcome::Failed(_) => "FAILED",
                }
            )
        })
        .collect();
    println!("build ikernel: {} (in {})", summary.join(", "), ctx.out.display());
    if failed(&outcomes, args.rust_optional) {
        1
    } else {
        if outcomes.iter().any(|(_, o)| matches!(o, Outcome::Failed(_))) {
            eprintln!("build ikernel: a Rust port did not compile (--rust-optional: not a failure of this run)");
        }
        0
    }
}

#[cfg(test)]
pub(crate) fn write_test_guest(guest: &Path) {
    for (name, id, kind, marker) in [
        ("Library/Audio/Plug-Ins/HAL/iDroidAudio.driver/iDroidAudio", "dev.idroid.audio", 8, "audio"),
        ("System/Library/MediaCapture/ISP.mediacapture", "ISP.mediacapture", 6, "camera"),
        ("usr/libexec/idroid-dns", "idroid-dns", 2, oneios_phone::ikernel::DNS_UDP_MARKER),
        ("usr/libexec/ikernel-gpsd", "com.apple.gpsd", 2, "com.apple.gpsd.ikernel"),
    ] {
        let path = guest.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, oneios_testkit::fixture::signed_macho(id, kind, true, marker.as_bytes()).0).unwrap();
    }
    fs::write(
        guest.join("Library/Audio/Plug-Ins/HAL/iDroidAudio.driver/Info.plist"),
        "<plist><dict><key>CFBundleIdentifier</key><string>dev.idroid.audio</string>\
        <key>CFBundleExecutable</key><string>iDroidAudio</string></dict></plist>",
    )
    .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans() {
        assert_eq!(plan(&[], &[]).unwrap(), RUST_PORTS);
        assert_eq!(plan(&[Target::All], &[]).unwrap(), EVERY);
        assert_eq!(plan(&[Target::All], &[Target::Gpu]).unwrap().len(), 5);
        assert_eq!(plan(&[Target::Fwprep, Target::Ref, Target::Ref], &[]).unwrap(), [Target::Ref, Target::Fwprep]);
        assert!(plan(&[Target::Ref], &[Target::Ref]).is_err());
        assert!(plan(&[], &[Target::All]).is_err());
    }

    #[test]
    fn args_parse() {
        use clap::Parser;
        #[derive(Parser)]
        struct T {
            #[command(flatten)]
            a: Args,
        }
        let t = T::try_parse_from([
            "x",
            "ref",
            "rust",
            "--skip",
            "gpu",
            "--guest-parts",
            "audio,dns,oneios-app",
            "--fwprep-ref",
            "--out",
            "o",
            "--rust-optional",
        ])
        .unwrap();
        assert_eq!(t.a.targets, [Target::Ref, Target::Rust]);
        assert_eq!(t.a.skip, [Target::Gpu]);
        assert_eq!(t.a.guest_parts, [GuestPart::Audio, GuestPart::Dns, GuestPart::OneiosApp]);
        assert!(t.a.fwprep_ref);
        assert_eq!(t.a.out.as_deref(), Some(Path::new("o")));
        assert!(t.a.rust_optional);
        assert!(T::try_parse_from(["x", "kernel"]).is_err());
    }

    #[test]
    fn failure_policy() {
        let rust_failed = vec![(Target::Ref, Outcome::Built(vec![])), (Target::Rust, Outcome::Failed("x".into()))];
        assert!(failed(&rust_failed, false));
        assert!(!failed(&rust_failed, true));
        let ref_failed = vec![(Target::Ref, Outcome::Failed("x".into()))];
        assert!(failed(&ref_failed, true));
    }

    #[test]
    fn idroid_pin_is_a_full_commit_and_missing_stores_do_not_count() {
        assert_eq!(IDROID_COMMIT.len(), 40);
        assert!(IDROID_COMMIT.bytes().all(|b| b.is_ascii_hexdigit()));
        let none = std::env::temp_dir().join(format!("oneios-no-idroid-{}", std::process::id()));
        assert!(!has_commit(&none, IDROID_COMMIT));
        let stores = object_stores(Path::new("/repo"), Path::new("/repo/out/ikernel-cache"));
        assert!(stores
            .ends_with(&[PathBuf::from("/repo/out/ref/idroid"), PathBuf::from("/repo/out/ikernel-cache/idroid.git")]));
    }

    #[test]
    fn ninja_lines() {
        assert_eq!(ninja_counts("[34/37] Building CXX object x.o"), Some((34, 37)));
        assert_eq!(ninja_counts("FAILED: x"), None);
        assert_eq!(ninja_counts("[x/37]"), None);
    }

    #[test]
    fn artifact_check_accepts_only_arm64_elf_executables() {
        let mut header = [0; 64];
        header[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        header[16..18].copy_from_slice(&3u16.to_le_bytes());
        header[18..20].copy_from_slice(&183u16.to_le_bytes());
        assert!(!android_executable(&header), "ET_DYN without an entry is a shared library");
        header[24] = 1;
        assert!(android_executable(&header));
        header[18] = 62;
        assert!(!android_executable(&header));

        let mut so = [0; 64];
        so[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        so[16..18].copy_from_slice(&3u16.to_le_bytes());
        so[18..20].copy_from_slice(&183u16.to_le_bytes());
        assert!(android_shared_library(&so));
        so[16..18].copy_from_slice(&2u16.to_le_bytes());
        assert!(!android_shared_library(&so), "ET_EXEC is not a shared library");
    }

    #[test]
    fn staging_preserves_existing_binary_on_validation_failure() {
        let dir = std::env::temp_dir().join(format!("oneios-ikernel-stage-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dir = job::temp(dir);
        let source = dir.path().join("source");
        let output = dir.path().join("ikernel");
        fs::write(&output, b"previous").unwrap();
        fs::write(&source, [0; 64]).unwrap();
        assert!(stage(&source, &output).is_err());
        assert_eq!(fs::read(&output).unwrap(), b"previous");
        let mut header = [0; 64];
        header[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        header[16..18].copy_from_slice(&2u16.to_le_bytes());
        header[18..20].copy_from_slice(&183u16.to_le_bytes());
        header[24] = 1;
        fs::write(&source, header).unwrap();
        stage(&source, &output).unwrap();
        assert_eq!(fs::read(&output).unwrap(), header);
        assert_eq!(output.metadata().unwrap().permissions().mode() & 0o777, 0o755);
    }

    #[test]
    fn logged_keeps_both_streams_and_fails_with_the_log() {
        let dir = std::env::temp_dir().join(format!("oneios-ikernel-logged-{}", std::process::id()));
        let log = dir.join("x.log");
        let seen = Mutex::new(0);
        logged(Command::new("sh").args(["-c", "echo out; echo err >&2"]), &log, "t", |_| *seen.lock().unwrap() += 1)
            .unwrap();
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.contains("out") && text.contains("err"));
        assert_eq!(*seen.lock().unwrap(), 2);
        let e = logged(Command::new("sh").args(["-c", "exit 3"]), &log, "t", |_| {}).unwrap_err();
        assert!(e.contains("x.log"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stage_runtime_from_dir_requires_gpu_even_with_both_rust_ports() {
        let dir = std::env::temp_dir().join(format!("oneios-ikernel-stage-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("ikernel-out");
        let dst = dir.join("runtime-stage");
        fs::create_dir_all(src.join("bin")).unwrap();
        assert!(stage_runtime_from_dir(&dir, &src, &dst).is_err());

        let mut header = [0u8; 64];
        header[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        header[16..18].copy_from_slice(&2u16.to_le_bytes());
        header[18..20].copy_from_slice(&183u16.to_le_bytes());
        header[24] = 1;
        fs::write(src.join("bin/ikernel"), header).unwrap();
        assert!(stage_runtime_from_dir(&dir, &src, &dst).is_err(), "missing ikernel-gpuhost must fail");
        fs::write(src.join("bin/ikernel-gpuhost"), header).unwrap();

        assert!(stage_runtime_from_dir(&dir, &src, &dst).unwrap_err().contains("libreims_vgpu.so"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_runtime_from_dir_stages_complete_gpu_stack_with_modes() {
        let wire = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../runtime/ikernel-gpuhost/src/wire.rs"),
        )
        .unwrap();
        assert!(wire.contains(&format!("pub const RGFX_VERSION: u32 = {RGFX_VERSION};")));
        let dir = std::env::temp_dir().join(format!("oneios-ikernel-stage-gpu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("ikernel-out");
        let dst = dir.join("runtime-stage");
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::create_dir_all(src.join("gpu/lib")).unwrap();
        fs::create_dir_all(src.join("gpu/bin")).unwrap();
        fs::create_dir_all(src.join("gpu/driver")).unwrap();
        let bundle = src.join("guest/System/Library/Extensions/reims-graphics.bundle");
        fs::create_dir_all(&bundle).unwrap();

        let mut exe = [0u8; 64];
        exe[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        exe[16..18].copy_from_slice(&2u16.to_le_bytes());
        exe[18..20].copy_from_slice(&183u16.to_le_bytes());
        exe[24] = 1;

        let mut so = [0u8; 64];
        so[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        so[16..18].copy_from_slice(&3u16.to_le_bytes());
        so[18..20].copy_from_slice(&183u16.to_le_bytes());

        fs::write(src.join("bin/ikernel"), exe).unwrap();
        fs::write(src.join("bin/ikernel-gpuhost"), exe).unwrap();
        fs::write(src.join("gpu/bin/reims-vgpu-compile"), exe).unwrap();
        fs::write(src.join("gpu/lib/libreims_vgpu.so"), so).unwrap();
        fs::write(src.join("gpu/driver/libidroid_vulkan.so"), so).unwrap();
        fs::write(src.join("gpu/driver/libvulkan_freedreno.so"), so).unwrap();
        for hook in ADRENOTOOLS_HOOK_LIBS {
            fs::write(src.join("gpu/driver").join(hook), so).unwrap();
        }
        fs::write(src.join("gpu/driver/LICENSES.txt"), "Mesa Turnip MIT\n").unwrap();
        fs::write(
            bundle.join("reims-graphics"),
            oneios_testkit::fixture::signed_macho("org.reims.graphics", 8, true, b"bundle").0,
        )
        .unwrap();
        fs::write(bundle.join("Info.plist"), "<plist/>").unwrap();
        fs::write(bundle.join("wire-version-3"), b"").unwrap();

        write_test_guest(&src.join("guest"));
        fs::write(src.join("guest/usr/libexec/test-only"), b"extraneous").unwrap();
        stage_runtime_from_dir(&dir, &src, &dst).unwrap();
        for (rel, want_mode) in [
            ("bin/ikernel", 0o755),
            ("bin/ikernel-gpuhost", 0o755),
            ("bin/reims-vgpu-compile", 0o755),
            ("bin/libidroid_vulkan.so", 0o755),
            ("bin/libmain_hook.so", 0o755),
            ("lib/libreims_vgpu.so", 0o755),
            ("lib/libvulkan_freedreno.so", 0o755),
            ("lib/guest/reims-graphics.bundle/reims-graphics", 0o755),
            ("lib/guest/reims-graphics.bundle/Info.plist", 0o644),
            ("lib/guest/reims-graphics.bundle/wire-version-3", 0o644),
            ("lib/guest/ikernel/24B156/usr/libexec/idroid-dns", 0o755),
            ("lib/guest/ikernel/24B156/Library/Audio/Plug-Ins/HAL/iDroidAudio.driver/Info.plist", 0o644),
            ("lib/LICENSES.ikernel-gpu.txt", 0o644),
        ] {
            let p = dst.join(rel);
            assert!(p.is_file(), "expected staged file {rel}");
            assert_eq!(p.metadata().unwrap().permissions().mode() & 0o777, want_mode, "{rel}");
        }

        let kit = dst.join(pack::IKERNEL_GUEST);
        assert_eq!(pack::files_of(&kit).unwrap().len(), 5);
        assert!(!kit.join("usr/libexec/test-only").exists());
        // The staged layout is also a valid IKERNEL_DIR on a machine without an iOS SDK.
        let repacked = dir.join("repacked");
        stage_runtime_from_dir(&dir, &dst, &repacked).unwrap();
        pack::check_ikernel_guest(&repacked.join(pack::IKERNEL_GUEST)).unwrap();
        let dns = src.join("guest/usr/libexec/idroid-dns");
        fs::remove_file(&dns).unwrap();
        assert!(stage_runtime_from_dir(&dir, &src, &dst).unwrap_err().contains("idroid-dns"));
        std::os::unix::fs::symlink(kit.join("usr/libexec/idroid-dns"), &dns).unwrap();
        assert!(stage_runtime_from_dir(&dir, &src, &dst).unwrap_err().contains("idroid-dns"));

        // Existing stage files must never mask a partial rebuild.
        for (source, _) in gpu_files() {
            let path = src.join(source);
            let saved = path.with_extension("saved");
            fs::rename(&path, &saved).unwrap();
            assert!(stage_runtime_from_dir(&dir, &src, &dst).unwrap_err().contains(path.to_str().unwrap()));
            fs::rename(saved, path).unwrap();
        }
        fs::rename(bundle.join("wire-version-3"), bundle.join("wire-version-7")).unwrap();
        assert!(stage_runtime_from_dir(&dir, &src, &dst).unwrap_err().contains("wire-version"));
        fs::rename(bundle.join("wire-version-7"), bundle.join("wire-version-3")).unwrap();
        // Corrupt shared library must be rejected.
        fs::write(src.join("gpu/lib/libreims_vgpu.so"), [0u8; 64]).unwrap();
        assert!(stage_runtime_from_dir(&dir, &src, &dst).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_rust_ports_requires_both_crates_and_license() {
        let dir = std::env::temp_dir().join(format!("oneios-ikernel-ports-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(check_rust_ports(&dir).is_err());
        fs::create_dir_all(dir.join("runtime/ikernel")).unwrap();
        fs::create_dir_all(dir.join("runtime/ikernel-gpuhost")).unwrap();
        fs::write(dir.join("runtime/ikernel/Cargo.toml"), "[package]\n").unwrap();
        fs::write(dir.join("runtime/ikernel/LICENSE"), "GPL-3.0\n").unwrap();
        assert!(check_rust_ports(&dir).is_err());
        fs::write(dir.join("runtime/ikernel-gpuhost/Cargo.toml"), "[package]\n").unwrap();
        check_rust_ports(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_cmake_wipes_only_when_source_dir_changes() {
        let dir = std::env::temp_dir().join(format!("oneios-ikernel-cmake-reset-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let build = dir.join("ref-build");
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join("CMakeCache.txt"), "# cache\n").unwrap();
        fs::write(build.join(".oneios-src"), "/src/a\n").unwrap();

        assert!(!reset_cmake_if_source_changed(&build, Path::new("/src/a")).unwrap());
        assert!(build.join("CMakeCache.txt").is_file());

        assert!(reset_cmake_if_source_changed(&build, Path::new("/src/b")).unwrap());
        assert!(!build.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_fwprep_rust_manifest_generates_wrapper_and_detects_direct_bin() {
        let dir = std::env::temp_dir().join(format!("oneios-ikernel-fwprep-manifest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cache = dir.join("cache");
        assert!(prepare_fwprep_rust_manifest(&dir, &cache).is_err());

        let crate_dir = dir.join("tools/oneios-tool/crates/oneios-fwprep");
        fs::create_dir_all(&crate_dir).unwrap();
        fs::write(crate_dir.join("Cargo.toml"), "[package]\nname = \"oneios-fwprep\"\n[lib]\n").unwrap();
        fs::write(dir.join("tools/oneios-tool/Cargo.lock"), "# lock v1\n").unwrap();

        let (manifest, workdir, is_ws) = prepare_fwprep_rust_manifest(&dir, &cache).unwrap();
        assert!(!is_ws);
        assert_eq!(manifest, cache.join("fwprep/rust-bin/Cargo.toml"));
        assert_eq!(workdir, cache.join("fwprep/rust-bin"));
        assert!(fs::read_to_string(&manifest).unwrap().contains("GPL-3.0-or-later"));
        assert!(fs::read_to_string(workdir.join("src/main.rs")).unwrap().contains("oneios_fwprep::main_args()"));
        assert_eq!(fs::read_to_string(workdir.join("Cargo.lock")).unwrap(), "# lock v1\n");

        // Workspace Cargo.lock updates refresh the seeded lock.
        fs::write(dir.join("tools/oneios-tool/Cargo.lock"), "# lock v2\n").unwrap();
        prepare_fwprep_rust_manifest(&dir, &cache).unwrap();
        assert_eq!(fs::read_to_string(workdir.join("Cargo.lock")).unwrap(), "# lock v2\n");

        // If oneios-fwprep declares its own `fwprep` binary, use the workspace directly.
        fs::write(crate_dir.join("Cargo.toml"), "[package]\nname = \"oneios-fwprep\"\n[[bin]]\nname = \"fwprep\"\n")
            .unwrap();
        let (ws_manifest, ws_dir, is_ws2) = prepare_fwprep_rust_manifest(&dir, &cache).unwrap();
        assert!(is_ws2);
        assert_eq!(ws_manifest, dir.join("tools/oneios-tool/Cargo.toml"));
        assert_eq!(ws_dir, dir.join("tools/oneios-tool"));
        let _ = fs::remove_dir_all(&dir);
    }
}
