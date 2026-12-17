// SPDX-License-Identifier: MIT

//! `oneios-tool build ikernel gpu`: builds the pinned iDroid GPU stack from iDroid's `gpu/sources.lock`
//! and `gpu/patches` (docs/port-handoff/gpu-patches.md):
//!
//! - `sources`: clones/fetches `reims-vgpu`, `metal2vulkan`, `libadrenotools`, and `mesa` into sibling
//!   working copies under `out/ikernel-cache/gpu/src` (override with `IDROID_GPU_SRC`), runs the mechanical
//!   `reims-vgpu` Linux->Android rewrite in Rust (no Python glue), and applies each numbered patch series.
//! - `lib`: cross-builds `libreims_vgpu.so` and `reims-vgpu-compile` for `aarch64-linux-android`.
//! - `host`: cross-builds iDroid's C++ `gpu-host` against `libreims_vgpu.so` (`gpu/bin/gpu-host`).
//! - `record`: cross-builds `record-device` (`gpu/bin/record-device`).
//! - `driver`: cross-builds `libadrenotools` hooks, `libidroid_vulkan.so` shim, and Mesa Turnip
//!   (`libvulkan_freedreno.so`, or uses prebuilt `TURNIP` + `TURNIP_NOTICES`) + `LICENSES.txt`.
//! - `bundle`: builds and ad-hoc signs the iOS `reims-graphics.bundle` with OneiOS's iOS toolchain
//!   (`guest/System/Library/Extensions/reims-graphics.bundle`).

use crate::build_ikernel::{
    cargo_progress, copy_into_place, ios_allocator, logged, ndk_bin, ninja_progress, run_parallel, stage, Ctx, GpuPart,
    Result,
};
use oneios_common::job;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const ANDROID_TARGET: &str = "aarch64-linux-android";
const GPU_API: &str = "33";
const ADRENOTOOLS_API: &str = "29";
const LINUX_CFG: &str = r#"target_os = "linux""#;
const LINUX_AND_ANDROID_CFG: &str = r#"any(target_os = "linux", target_os = "android")"#;
const REIMS_PREPARE_CRATES: [&str; 5] =
    ["reims-vgpu", "reims-vgpu-c", "reims-vgpu-graphics", "reims-vgpu-video", "reims-vgpu-vulkan"];
const BUNDLE_CORE_CPP: [&str; 27] = [
    "RgfxObjectModel",
    "RgfxCaps",
    "RgfxRingWriter",
    "RgfxSerializer",
    "RgfxEncoder",
    "RgfxWireLayout",
    "RgfxRegion",
    "RgfxReplyReader",
    "RgfxLibraryKey",
    "RgfxCompletionThread",
    "RgfxFunctionConstants",
    "RgfxBinaryArchiveFile",
    "RgfxAirArguments",
    "RgfxKnownPipelines",
    "RgfxSlabs",
    "RgfxIcbSlotTable",
    "RgfxLibraryStream",
    "RgfxMetallibWriter",
    "RgfxGLLowering",
    "RgfxClMode",
    "RgfxLog",
    "RgfxFilePages",
    "RgfxMemoryShadow",
    "RgfxFiles",
    "RgfxVideoDriver",
    "RgfxVideoH264",
    "RgfxVideoH265",
];
const ADRENOTOOLS_HOOKS: [&str; 4] = ["main_hook", "hook_impl", "file_redirect_hook", "gsl_alloc_hook"];
const DEFAULT_PARTS: [GpuPart; 5] = [GpuPart::Lib, GpuPart::Host, GpuPart::Record, GpuPart::Driver, GpuPart::Bundle];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SourcePin {
    pub name: String,
    pub url: String,
    pub commit: String,
}

/// Parse iDroid's `gpu/sources.lock`: lines of `<name> <url> <40-hex-commit>`, skipping `#` comments and blanks.
pub(crate) fn parse_sources_lock(text: &str) -> Result<Vec<SourcePin>> {
    let mut pins = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let (Some(name), Some(url), Some(commit), None) = (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(format!("gpu/sources.lock line {}: expected '<name> <url> <commit>'", idx + 1));
        };
        if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("gpu/sources.lock line {}: invalid commit hash '{commit}'", idx + 1));
        }
        pins.push(SourcePin { name: name.to_owned(), url: url.to_owned(), commit: commit.to_owned() });
    }
    if pins.is_empty() {
        return Err("gpu/sources.lock has no entries".into());
    }
    Ok(pins)
}

/// Mechanical Linux->Android rewrite equivalent to iDroid's `gpu/patches/reims-vgpu/android-as-linux.py`.
/// Idempotent: any existing `any(target_os = "linux", target_os = "android")` is preserved untouched.
pub(crate) fn rewrite_android_as_linux(text: &str) -> (String, usize) {
    const SENTINEL: &str = "\0";
    let held = text.replace(LINUX_AND_ANDROID_CFG, SENTINEL);
    let count = held.matches(LINUX_CFG).count();
    let rewritten = held.replace(LINUX_CFG, LINUX_AND_ANDROID_CFG).replace(SENTINEL, LINUX_AND_ANDROID_CFG);
    (rewritten, count)
}

fn collect_sorted_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        entries.push(entry.map_err(|e| format!("{}: {e}", dir.display()))?.path());
    }
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_sorted_files(&path, out)?;
        } else if path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn apply_reims_prepare(repo_dir: &Path) -> Result<usize> {
    let mut total = 0;
    for krate in REIMS_PREPARE_CRATES {
        let root = repo_dir.join("crates").join(krate);
        if !root.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        collect_sorted_files(&root, &mut files)?;
        for path in files {
            let ext = path.extension().and_then(|e| e.to_str());
            if !matches!(ext, Some("rs" | "toml")) {
                continue;
            }
            let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let (new_text, count) = rewrite_android_as_linux(&text);
            if count > 0 {
                fs::write(&path, new_text).map_err(|e| format!("{}: {e}", path.display()))?;
                total += count;
            }
        }
    }
    Ok(total)
}

fn plain_git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_COMMITTER_NAME", "iDroid")
        .env("GIT_COMMITTER_EMAIL", "idroid@localhost");
    cmd
}

fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn sorted_patch_files(patch_dir: &Path) -> Result<Vec<PathBuf>> {
    if !patch_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut patches = Vec::new();
    for entry in fs::read_dir(patch_dir).map_err(|e| format!("{}: {e}", patch_dir.display()))? {
        let path = entry.map_err(|e| format!("{}: {e}", patch_dir.display()))?.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("patch") {
            patches.push(path);
        }
    }
    patches.sort();
    Ok(patches)
}

/// Stable stamp over the upstream commit plus every file in `gpu/patches/<name>`,
/// `runtime/ikernel-gpuhost/patches/<name>`, and optional `userland/metal/ikernel-patches/<name>`.
fn source_stamp(commit: &str, patch_dir: &Path, overlay_dir: &Path, metal_patch_dir: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(commit.as_bytes());
    hasher.update(b"\n");
    for (idx, dir) in [patch_dir, overlay_dir, metal_patch_dir].into_iter().enumerate() {
        if idx == 2 && !dir.is_dir() {
            continue;
        }
        if dir.is_dir() {
            let mut entries = Vec::new();
            for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
                let path = entry.map_err(|e| format!("{}: {e}", dir.display()))?.path();
                if path.is_file() {
                    entries.push(path);
                }
            }
            entries.sort();
            for path in entries {
                if let Some(name) = path.file_name() {
                    hasher.update(name.to_string_lossy().as_bytes());
                    hasher.update(b"\0");
                }
                hasher.update(fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?);
                hasher.update(b"\0");
            }
        }
        hasher.update(b"---\n");
    }
    Ok(oneios_common::hex(&hasher.finalize()))
}

fn prepare_note(name: &str, patch_dir: &Path) -> Result<String> {
    let mut non_patches = Vec::new();
    for entry in fs::read_dir(patch_dir).map_err(|e| format!("{}: {e}", patch_dir.display()))? {
        let path = entry.map_err(|e| format!("{}: {e}", patch_dir.display()))?.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) != Some("patch") {
            non_patches.push(path);
        }
    }
    non_patches.sort();
    let mut data = Vec::new();
    for path in non_patches {
        data.extend_from_slice(&fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?);
    }
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git hash-object: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&data).map_err(|e| format!("git hash-object stdin: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("git hash-object: {e}"))?;
    if !out.status.success() {
        return Err(format!("git hash-object failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    Ok(format!("iDroid: gpu/patches/{name}/prepare.sh ({id})"))
}

// The iDroid lock and patch series must move together. Only the translator is independently pinned.
const METAL_COMMIT: &str = "a8ff253277bad736023ab2a0365fe148d4fb28c9";

fn source_base(root: &Path, idroid_src: &Path, pin: &SourcePin) -> Result<(SourcePin, PathBuf)> {
    let mut pin = pin.clone();
    let patches = if pin.name == "metal2vulkan" {
        pin.commit = METAL_COMMIT.to_owned();
        let dir = root.join("runtime/ikernel-gpuhost/patches/metal2vulkan-base");
        if !dir.join("series").is_file() {
            return Err(format!("missing Android runtime patches in {}", dir.display()));
        }
        dir
    } else {
        idroid_src.join("gpu/patches").join(&pin.name)
    };
    Ok((pin, patches))
}

struct MetalPatch<'a> {
    local: bool,
    name: &'a str,
    exclude: Vec<&'a str>,
}

fn metal_series<'a>(manifest: &'a str, dir: &Path) -> Result<(&'a str, Vec<MetalPatch<'a>>)> {
    let mut lines = manifest.lines();
    let revision = lines.next().unwrap_or_default();
    if revision.len() != 40 || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("expected a pinned iDroid commit in metal2vulkan-base/series".into());
    }
    let mut locals: BTreeSet<_> = sorted_patch_files(dir)?.into_iter().collect();
    let mut steps = Vec::new();
    for line in lines.map(str::trim).filter(|s| !s.is_empty() && !s.starts_with('#')) {
        let mut fields = line.split_whitespace();
        let source = fields.next().unwrap();
        let name = fields.next().unwrap_or_default();
        let exclude: Vec<_> = fields.collect();
        let local = source == "local";
        if !name.ends_with(".patch")
            || name.contains('/')
            || (!local && source != "idroid")
            || (local && (!exclude.is_empty() || !locals.remove(&dir.join(name))))
        {
            return Err(format!("invalid or missing Metal patch: {line}"));
        }
        steps.push(MetalPatch { local, name, exclude });
    }
    if steps.is_empty() || !locals.is_empty() {
        return Err(format!("empty Metal series or unlisted local patches: {locals:?}"));
    }
    Ok((revision, steps))
}

fn apply_metal_series(ctx: &Ctx, dir: &Path, patches: &Path, log: &Path) -> Result<()> {
    let manifest = fs::read_to_string(patches.join("series")).map_err(|e| e.to_string())?;
    let (revision, steps) = metal_series(&manifest, patches)?;
    let store = crate::build_ikernel::fetch_revision(&ctx.root, &ctx.cache, revision)?;
    for step in steps {
        let mut am = plain_git(dir);
        am.args(["am", "-q", "--keep-cr", "--committer-date-is-author-date", "--whitespace=nowarn"]);
        if step.local {
            am.arg(patches.join(step.name));
        } else {
            // Read the original mail verbatim, including non-UTF8 content. Never fall back
            // to a three-way merge that could reintroduce an excluded file.
            let blob = format!("{revision}:gpu/patches/metal2vulkan/{}", step.name);
            let mail = plain_git(&store).args(["show", &blob]).output().map_err(|e| e.to_string())?;
            if !mail.status.success() {
                return Err(format!("git show {blob}: {}", String::from_utf8_lossy(&mail.stderr)));
            }
            for path in step.exclude {
                am.arg(format!("--exclude={path}"));
            }
            fs::write(dir.join(".git/oneios-idroid.patch"), mail.stdout).map_err(|e| e.to_string())?;
            am.arg(".git/oneios-idroid.patch");
        }
        logged(&mut am, log, &format!("git am (Metal {})", step.name), |_| {})?;
    }
    Ok(())
}

fn prepare_source(ctx: &Ctx, idroid_src: &Path, gpu_src_root: &Path, pin: &SourcePin) -> Result<PathBuf> {
    let (pin, patch_dir) = source_base(&ctx.root, idroid_src, pin)?;
    let dir = gpu_src_root.join(&pin.name);
    let overlay_dir = ctx.root.join("runtime/ikernel-gpuhost/patches").join(&pin.name);
    let metal_patch_dir = ctx.root.join("userland/metal/ikernel-patches").join(&pin.name);
    let stamp_path = dir.join(".git/oneios-gpu-stamp");
    let want_stamp = source_stamp(&pin.commit, &patch_dir, &overlay_dir, &metal_patch_dir)?;
    let metal = pin.name == "metal2vulkan";
    let mut patches = if metal { Vec::new() } else { sorted_patch_files(&patch_dir)? };
    // OneiOS overlays run after the iDroid series, followed by ported Metal/render-correctness
    // patches under userland/metal/ikernel-patches/<name>. Every layer invalidates the stamp.
    patches.extend(sorted_patch_files(&overlay_dir)?);
    patches.extend(sorted_patch_files(&metal_patch_dir)?);
    let has_patches = metal || patch_dir.join("prepare.sh").is_file() || !patches.is_empty();

    // Fast path: already prepared at this exact commit + patch series with a clean tree.
    if dir.join(".git").is_dir() && fs::read_to_string(&stamp_path).ok().as_deref() == Some(want_stamp.as_str()) {
        let clean = git_stdout(&dir, &["status", "--porcelain"]).is_some_and(|s| s.is_empty());
        let expected_head = if has_patches {
            git_stdout(&dir, &["rev-parse", "-q", "--verify", "refs/idroid/applied"])
        } else {
            Some(pin.commit.clone())
        };
        if clean && expected_head.is_some() && git_stdout(&dir, &["rev-parse", "HEAD"]) == expected_head {
            return Ok(dir);
        }
    }

    let log = ctx.cache.join(format!("logs/gpu-source-{}.log", pin.name));
    job::step(&format!("prepare GPU source {} ({})", pin.name, &pin.commit[..10]));

    if !dir.join(".git").is_dir() {
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        logged(
            Command::new("git").arg("-C").arg(&dir).args(["init", "-q"]),
            &log,
            &format!("git init {}", pin.name),
            |_| {},
        )?;
        logged(
            Command::new("git").arg("-C").arg(&dir).args(["remote", "add", "origin", &pin.url]),
            &log,
            &format!("git remote {}", pin.name),
            |_| {},
        )?;
    }

    let have_commit = Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args(["cat-file", "-e", &format!("{}^{{commit}}", pin.commit)])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !have_commit {
        logged(
            Command::new("git").arg("-C").arg(&dir).args(["fetch", "-q", "--depth", "1", "origin", &pin.commit]),
            &log,
            &format!("git fetch {}", pin.name),
            |_| {},
        )?;
    }

    // Abort any stale interrupted `git am` before resetting to the pin.
    if dir.join(".git/rebase-apply").exists() {
        let _ = plain_git(&dir).args(["am", "--abort"]).status();
    }

    if has_patches {
        logged(
            Command::new("git").arg("-C").arg(&dir).args(["checkout", "-q", "-f", "-B", "idroid", &pin.commit]),
            &log,
            &format!("git checkout {}", pin.name),
            |_| {},
        )?;
        if dir.join(".gitmodules").is_file() {
            logged(
                Command::new("git").arg("-C").arg(&dir).args(["submodule", "update", "-q", "--init", "--depth", "1"]),
                &log,
                &format!("git submodule {}", pin.name),
                |_| {},
            )?;
        }
        if patch_dir.join("prepare.sh").is_file() {
            if pin.name == "reims-vgpu" {
                let _sites = apply_reims_prepare(&dir)?;
            } else {
                logged(
                    Command::new("bash").arg(patch_dir.join("prepare.sh")).current_dir(&dir),
                    &log,
                    &format!("prepare.sh ({})", pin.name),
                    |_| {},
                )?;
            }
            let note = prepare_note(&pin.name, &patch_dir)?;
            logged(Command::new("git").arg("-C").arg(&dir).args(["add", "-A"]), &log, "git add prepare", |_| {})?;
            logged(
                plain_git(&dir)
                    .env("GIT_AUTHOR_NAME", "iDroid")
                    .env("GIT_AUTHOR_EMAIL", "idroid@localhost")
                    .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
                    .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
                    .args(["commit", "-q", "--allow-empty", "-m", &note]),
                &log,
                &format!("git commit prepare ({})", pin.name),
                |_| {},
            )?;
        }
        logged(
            Command::new("git").arg("-C").arg(&dir).args(["update-ref", "refs/idroid/base", "HEAD"]),
            &log,
            "git update-ref base",
            |_| {},
        )?;
        if metal {
            apply_metal_series(ctx, &dir, &patch_dir, &log)?;
        }
        if !patches.is_empty() {
            let mut am = plain_git(&dir);
            am.args(["am", "-q", "-3", "--keep-cr", "--committer-date-is-author-date", "--whitespace=nowarn"]);
            for patch in &patches {
                am.arg(patch);
            }
            logged(&mut am, &log, &format!("git am ({}, {} patches)", pin.name, patches.len()), |_| {})?;
        }
        logged(
            Command::new("git").arg("-C").arg(&dir).args(["update-ref", "refs/idroid/applied", "HEAD"]),
            &log,
            "git update-ref applied",
            |_| {},
        )?;
    } else {
        logged(
            Command::new("git").arg("-C").arg(&dir).args(["checkout", "-q", "-f", "--detach", &pin.commit]),
            &log,
            &format!("git checkout {}", pin.name),
            |_| {},
        )?;
        if dir.join(".gitmodules").is_file() {
            logged(
                Command::new("git").arg("-C").arg(&dir).args(["submodule", "update", "-q", "--init", "--depth", "1"]),
                &log,
                &format!("git submodule {}", pin.name),
                |_| {},
            )?;
        }
    }

    fs::write(&stamp_path, &want_stamp).map_err(|e| format!("{}: {e}", stamp_path.display()))?;
    Ok(dir)
}

fn gpu_src_dir(ctx: &Ctx) -> PathBuf {
    std::env::var_os("IDROID_GPU_SRC")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.cache.join("gpu/src"))
}

fn android_gpu_cargo_env(cmd: &mut Command, tools: &Path) {
    let cc = tools.join(format!("aarch64-linux-android{GPU_API}-clang"));
    let cxx = tools.join(format!("aarch64-linux-android{GPU_API}-clang++"));
    let ar = tools.join("llvm-ar");
    cmd.env_remove("CARGO")
        .env_remove("RUSTC")
        .env_remove("RUSTUP_TOOLCHAIN")
        .env("CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER", &cc)
        .env("CC_aarch64_linux_android", &cc)
        .env("CXX_aarch64_linux_android", &cxx)
        .env("AR_aarch64_linux_android", &ar)
        .env("RVG_COMMITTED_METALLIBS", "1");
}

fn build_lib(ctx: &Ctx, rvg: &Path, m2v: &Path) -> Result<Vec<PathBuf>> {
    if !m2v.is_dir() {
        return Err(format!(
            "missing sibling metal2vulkan checkout at {} (required by reims-vgpu's Cargo path patch)",
            m2v.display()
        ));
    }
    let (_, tools) = ndk_bin()?;
    let target_dir = ctx.cache.join("gpu/cargo-reims");
    let dist = ctx.cache.join("gpu/dist");
    fs::create_dir_all(dist.join("lib")).map_err(|e| e.to_string())?;
    fs::create_dir_all(dist.join("bin")).map_err(|e| e.to_string())?;
    fs::create_dir_all(dist.join("include")).map_err(|e| e.to_string())?;

    job::step("compile libreims_vgpu.so (reims-vgpu + metal2vulkan)");
    let mut lib_cmd = Command::new("cargo");
    lib_cmd.current_dir(rvg).env("CARGO_TARGET_DIR", &target_dir).args([
        "rustc",
        "--release",
        "--target",
        ANDROID_TARGET,
        "-p",
        "reims-vgpu-c",
        "--lib",
        "--crate-type",
        "cdylib",
        "--no-default-features",
        "--features",
        "vulkan",
        "--jobs",
        &ctx.jobs.to_string(),
        "--",
        "-C",
        "link-arg=-Wl,-soname,libreims_vgpu.so",
    ]);
    android_gpu_cargo_env(&mut lib_cmd, &tools);
    logged(
        &mut lib_cmd,
        &ctx.cache.join("logs/gpu-reims-lib.log"),
        "cargo rustc (libreims_vgpu.so)",
        cargo_progress("compile libreims_vgpu.so"),
    )?;

    job::step("compile reims-vgpu-compile");
    let mut bin_cmd = Command::new("cargo");
    bin_cmd.current_dir(rvg).env("CARGO_TARGET_DIR", &target_dir).args([
        "build",
        "--release",
        "--target",
        ANDROID_TARGET,
        "-p",
        "reims-vgpu-c",
        "-p",
        "reims-vgpu-vulkan",
        "--no-default-features",
        "--features",
        "reims-vgpu-c/vulkan",
        "--bin",
        "reims-vgpu-compile",
        "--jobs",
        &ctx.jobs.to_string(),
    ]);
    android_gpu_cargo_env(&mut bin_cmd, &tools);
    logged(
        &mut bin_cmd,
        &ctx.cache.join("logs/gpu-reims-compile.log"),
        "cargo build (reims-vgpu-compile)",
        cargo_progress("compile reims-vgpu-compile"),
    )?;

    let built_so = target_dir.join(ANDROID_TARGET).join("release/libreims_vgpu_c.so");
    let built_compile = target_dir.join(ANDROID_TARGET).join("release/reims-vgpu-compile");
    let header = rvg.join("crates/reims-vgpu-c/include/reims_vgpu.h");

    copy_into_place(&built_so, &dist.join("lib/libreims_vgpu.so"), 0o755)?;
    stage(&built_compile, &dist.join("bin/reims-vgpu-compile"))?;
    copy_into_place(&header, &dist.join("include/reims_vgpu.h"), 0o644)?;

    let out_so = ctx.out.join("gpu/lib/libreims_vgpu.so");
    let out_compile = ctx.out.join("gpu/bin/reims-vgpu-compile");
    copy_into_place(&built_so, &out_so, 0o755)?;
    stage(&built_compile, &out_compile)?;
    Ok(vec![out_so, out_compile])
}

fn build_host(ctx: &Ctx, idroid_src: &Path, rvg: &Path) -> Result<Vec<PathBuf>> {
    let (_, tools) = ndk_bin()?;
    let cxx = tools.join(format!("aarch64-linux-android{GPU_API}-clang++"));
    let dist = ctx.cache.join("gpu/dist");
    let host_cache = ctx.cache.join("gpu/host");
    fs::create_dir_all(&host_cache).map_err(|e| e.to_string())?;
    let built = host_cache.join("gpu-host");

    job::step("compile C++ gpu-host");
    let mut cmd = Command::new(&cxx);
    cmd.args(["-std=c++17", "-O2", "-g", "-Wall", "-Wextra", "-Werror", "-Wno-unused-parameter"])
        .arg("-I")
        .arg(dist.join("include"))
        .arg("-I")
        .arg(rvg.join("crates/reims-vgpu-graphics/include"))
        .arg("-I")
        .arg(rvg.join("guest/kext/src"))
        .arg("-I")
        .arg(idroid_src.join("kernel"))
        .arg(idroid_src.join("gpu/host/gpu-host.cpp"))
        .arg("-o")
        .arg(&built)
        .arg("-L")
        .arg(dist.join("lib"))
        .args([
            "-lreims_vgpu",
            "-lmediandk",
            "-lnativewindow",
            "-landroid",
            "-static-libstdc++",
            "-Wl,-rpath,$ORIGIN/../lib:$ORIGIN",
        ]);
    logged(&mut cmd, &ctx.cache.join("logs/gpu-host.log"), "clang++ (gpu-host)", |_| {})?;

    let dest = ctx.out.join("gpu/bin/gpu-host");
    stage(&built, &dest)?;
    Ok(vec![dest])
}

fn build_record(ctx: &Ctx, idroid_src: &Path, rvg: &Path) -> Result<Vec<PathBuf>> {
    let (_, tools) = ndk_bin()?;
    let cc = tools.join(format!("aarch64-linux-android{GPU_API}-clang"));
    let dist = ctx.cache.join("gpu/dist");
    let host_cache = ctx.cache.join("gpu/host");
    fs::create_dir_all(&host_cache).map_err(|e| e.to_string())?;
    let built = host_cache.join("record-device");

    job::step("compile record-device");
    let mut cmd = Command::new(&cc);
    cmd.args(["-std=c11", "-O2", "-Wall", "-Wextra", "-Werror"])
        .arg("-I")
        .arg(dist.join("include"))
        .arg("-I")
        .arg(rvg.join("crates/reims-vgpu-graphics/include"))
        .arg(idroid_src.join("gpu/record/record-device.c"))
        .arg("-o")
        .arg(&built)
        .arg("-L")
        .arg(dist.join("lib"))
        .args(["-lreims_vgpu", "-Wl,-rpath,$ORIGIN/../lib"]);
    logged(&mut cmd, &ctx.cache.join("logs/gpu-record.log"), "clang (record-device)", |_| {})?;

    let dest = ctx.out.join("gpu/bin/record-device");
    stage(&built, &dest)?;
    Ok(vec![dest])
}

/// Render the Meson cross file for Android AArch64 Turnip (KGSL) matching iDroid's `scripts/build-gpu.sh`.
pub(crate) fn mesa_cross_file(tools: &Path, no_pkgconfig: &Path) -> String {
    let t = tools.display();
    let p = no_pkgconfig.display();
    format!(
        "[binaries]\n\
         ar = '{t}/llvm-ar'\n\
         c = ['{t}/aarch64-linux-android{GPU_API}-clang']\n\
         cpp = ['{t}/aarch64-linux-android{GPU_API}-clang++', '-fno-exceptions', '-fno-unwind-tables', '-fno-asynchronous-unwind-tables', '--start-no-unused-arguments', '-static-libstdc++', '--end-no-unused-arguments']\n\
         c_ld = '{t}/ld.lld'\n\
         cpp_ld = '{t}/ld.lld'\n\
         strip = '{t}/llvm-strip'\n\
         pkg-config = ['env', 'PKG_CONFIG_LIBDIR={p}', 'pkg-config']\n\
         \n\
         [host_machine]\n\
         system = 'android'\n\
         cpu_family = 'aarch64'\n\
         cpu = 'armv8'\n\
         endian = 'little'\n"
    )
}

fn strip_comment_marker(line: &str) -> String {
    // Strip trailing `*/` first, then leading comment prefix (`/*+`, `*+` not followed by `/`, `//+`, `#+`, `;+`, `--`).
    let mut s = line.trim_end();
    if let Some(before) = s.strip_suffix("*/") {
        let trimmed = before.trim_end_matches('*').trim_end();
        s = trimmed;
    }
    let trimmed = s.trim_start();
    let rest = if let Some(after) = trimmed.strip_prefix("/*") {
        after.trim_start_matches('*')
    } else if let Some(after) = trimmed.strip_prefix("//") {
        after.trim_start_matches('/')
    } else if let Some(after) = trimmed.strip_prefix("--") {
        after
    } else if let Some(after) = trimmed.strip_prefix('#') {
        after.trim_start_matches('#')
    } else if let Some(after) = trimmed.strip_prefix(';') {
        after.trim_start_matches(';')
    } else if let Some(after) = trimmed.strip_prefix('*') {
        if trimmed.starts_with("*/") {
            trimmed
        } else {
            after.trim_start_matches('*')
        }
    } else {
        trimmed
    };
    rest.strip_prefix(' ').or_else(|| rest.strip_prefix('\t')).unwrap_or(rest).trim_end().to_owned()
}

fn is_comment_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("/*")
        || t.starts_with('*')
        || t.starts_with("//")
        || t.starts_with('#')
        || t.starts_with(';')
        || t.starts_with("--")
}

fn is_copyright_holder_line(line: &str) -> bool {
    let low = line.trim_start().to_ascii_lowercase();
    if let Some(rest) = low.strip_prefix("copyright") {
        let rest = rest.trim_start();
        rest.starts_with("(c)")
            || rest.starts_with('\u{00a9}')
            || rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
            || rest == "by"
            || rest.starts_with("by ")
            || rest.starts_with("by\t")
    } else if let Some(rest) = low.strip_prefix("(c)") {
        rest.trim_start().as_bytes().first().is_some_and(u8::is_ascii_digit)
    } else {
        false
    }
}

/// Pure-Rust port of iDroid's `scripts/source-terms.py`: extract custom license comment blocks from files
/// that carry no `SPDX-License-Identifier`.
pub(crate) fn extract_source_terms(text: &str) -> Option<(String, String)> {
    if text.contains("SPDX-License-Identifier") {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("copyright")?;
    let start = text[..idx].rfind('\n').map_or(0, |p| p + 1);
    let in_block = text[..idx].rfind("/*").is_some_and(|opened| text[opened..idx].find("*/").is_none());

    let mut lines = Vec::new();
    for line in text[start..].lines() {
        if !in_block && !is_comment_line(line) {
            break;
        }
        lines.push(strip_comment_marker(line));
        if in_block && line.contains("*/") {
            break;
        }
    }
    let mut rest = Vec::new();
    let mut in_notice = false;
    for line in &lines {
        in_notice = is_copyright_holder_line(line) || (in_notice && !line.trim().is_empty());
        if !in_notice {
            rest.push(line.as_str());
        }
    }
    let rest_joined = rest.join("\n");
    let rest_low = rest_joined.to_ascii_lowercase();
    if !(rest_low.contains("permission")
        || rest_low.contains("redistribution")
        || rest_low.contains("license")
        || rest_low.contains("licence"))
    {
        return None;
    }
    let body = lines.join("\n").trim_matches('\n').to_owned();
    let key = rest_joined.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
    Some((body, key))
}

fn collect_turnip_notices(mesa_src: &Path, mesa_build: &Path, ndk: &Path) -> Result<String> {
    let mut out = String::new();
    let version = fs::read_to_string(mesa_src.join("VERSION")).unwrap_or_default();
    out.push_str(&format!("== Mesa {} (Turnip, libvulkan_freedreno.so)\n", version.trim()));
    if let Ok(lic) = fs::read_to_string(mesa_src.join("docs/license.rst")) {
        out.push_str(&lic);
        out.push('\n');
    }

    let deps = Command::new("ninja")
        .current_dir(mesa_build)
        .args(["-t", "deps"])
        .output()
        .map_err(|e| format!("ninja -t deps: {e}"))?;
    let ndk_str = ndk.to_string_lossy();
    let mut files = BTreeSet::new();
    for line in String::from_utf8_lossy(&deps.stdout).lines() {
        if let Some(rest) = line.strip_prefix("    ") {
            let p = rest.trim();
            if !p.is_empty() && !p.starts_with(ndk_str.as_ref()) && !p.starts_with("/usr/") {
                files.insert(p.to_owned());
            }
        }
    }

    let mut copyrights = BTreeSet::new();
    let mut spdx_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut custom_terms: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut custom_index: BTreeMap<String, usize> = BTreeMap::new();

    for rel in &files {
        let full = if Path::new(rel).is_absolute() { PathBuf::from(rel) } else { mesa_build.join(rel) };
        let Ok(bytes) = fs::read(&full) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            let stripped = line.trim_start_matches([' ', '\t', '/', '*', '#', ';', '-']).trim_end();
            if stripped.to_ascii_lowercase().starts_with("copyright") {
                copyrights.insert(stripped.to_owned());
            }
            if let Some(pos) = line.find("SPDX-License-Identifier:") {
                let tail = line[pos + "SPDX-License-Identifier:".len()..].trim();
                let id: String = tail
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | ' ' | '(' | ')' | '-'))
                    .collect();
                let id = id.trim().to_owned();
                if !id.is_empty() {
                    *spdx_counts.entry(id).or_default() += 1;
                }
            }
        }
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(40_000)]);
        if let Some((body, key)) = extract_source_terms(&head) {
            if let Some(&idx) = custom_index.get(&key) {
                custom_terms[idx].2.push(rel.clone());
            } else {
                let idx = custom_terms.len();
                custom_index.insert(key.clone(), idx);
                custom_terms.push((key, body, vec![rel.clone()]));
            }
        }
    }

    out.push_str("-- The copyright notices of the sources built into it:\n");
    for c in &copyrights {
        out.push_str(c);
        out.push('\n');
    }
    out.push_str("\n-- The licenses they name:\n");
    let mut sorted_spdx: Vec<_> = spdx_counts.into_iter().collect();
    sorted_spdx.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for (id, count) in sorted_spdx {
        out.push_str(&format!("{count:7} {id}\n"));
    }
    out.push('\n');
    for license_file in ["MIT", "Apache-2.0", "GPL-2.0-only", "exceptions/Linux-Syscall-Note"] {
        let p = mesa_src.join("licenses").join(license_file);
        if !p.is_file() {
            return Err(format!("turnip notices: Mesa is missing {}", p.display()));
        }
        out.push_str(&format!("-- {license_file}\n"));
        out.push_str(&fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?);
        out.push('\n');
    }
    out.push_str("-- The terms of the sources that name no license but carry their own:\n");
    for (_, body, paths) in custom_terms {
        let first = paths[0].split("/mesa/").last().unwrap_or(&paths[0]);
        let more = if paths.len() > 1 { format!(" and {} more", paths.len() - 1) } else { String::new() };
        out.push_str(&format!("--- {first}{more}\n{body}\n\n"));
    }
    Ok(out)
}

fn build_driver(ctx: &Ctx, idroid_src: &Path, adrenotools_src: &Path, mesa_src: &Path) -> Result<Vec<PathBuf>> {
    let (ndk, tools) = ndk_bin()?;
    let cc = tools.join(format!("aarch64-linux-android{GPU_API}-clang"));
    let cxx = tools.join(format!("aarch64-linux-android{GPU_API}-clang++"));
    let strip = tools.join("llvm-strip");

    let driver_out = ctx.out.join("gpu/driver");
    let adrenotools_build = ctx.cache.join("gpu/adrenotools");
    fs::create_dir_all(&driver_out).map_err(|e| e.to_string())?;
    fs::create_dir_all(&adrenotools_build).map_err(|e| e.to_string())?;

    job::step("configure libadrenotools (CMake)");
    logged(
        Command::new("cmake")
            .arg("-S")
            .arg(adrenotools_src)
            .arg("-B")
            .arg(&adrenotools_build)
            .args(["-G", "Ninja", "-DCMAKE_BUILD_TYPE=Release"])
            .arg(format!("-DCMAKE_TOOLCHAIN_FILE={}", ndk.join("build/cmake/android.toolchain.cmake").display()))
            .args(["-DANDROID_ABI=arm64-v8a", &format!("-DANDROID_PLATFORM=android-{ADRENOTOOLS_API}")]),
        &ctx.cache.join("logs/gpu-adrenotools-cmake.log"),
        "cmake (libadrenotools)",
        |_| {},
    )?;

    job::step("compile libadrenotools (Ninja)");
    logged(
        Command::new("ninja").arg("-C").arg(&adrenotools_build).arg("-j").arg(ctx.jobs.to_string()),
        &ctx.cache.join("logs/gpu-adrenotools-ninja.log"),
        "ninja (libadrenotools)",
        ninja_progress("compile libadrenotools"),
    )?;

    let mut outputs = Vec::new();
    for hook in ADRENOTOOLS_HOOKS {
        let src = adrenotools_build.join(format!("src/hook/lib{hook}.so"));
        let dst = driver_out.join(format!("lib{hook}.so"));
        logged(
            Command::new(&strip).arg("-o").arg(&dst).arg(&src),
            &ctx.cache.join("logs/gpu-driver-strip.log"),
            &format!("llvm-strip (lib{hook}.so)"),
            |_| {},
        )?;
        outputs.push(dst);
    }

    job::step("compile libidroid_vulkan.so shim");
    let shim_obj = adrenotools_build.join("vulkan_shim.o");
    let shim_so = adrenotools_build.join("libidroid_vulkan.so");
    logged(
        Command::new(&cc)
            .args(["-std=c11", "-O2", "-Wall", "-Wextra", "-Werror", "-fPIC"])
            .arg("-I")
            .arg(adrenotools_src.join("include"))
            .arg("-c")
            .arg(idroid_src.join("gpu/host/vulkan_shim.c"))
            .arg("-o")
            .arg(&shim_obj),
        &ctx.cache.join("logs/gpu-vulkan-shim.log"),
        "clang (vulkan_shim.c)",
        |_| {},
    )?;
    logged(
        Command::new(&cxx)
            .args(["-shared", "-o"])
            .arg(&shim_so)
            .arg(&shim_obj)
            .arg("-Wl,-soname,libvulkan.so.1")
            .arg(format!("-Wl,--version-script,{}", idroid_src.join("gpu/host/vulkan_shim.map").display()))
            .arg("-Wl,--exclude-libs,ALL")
            .arg(adrenotools_build.join("libadrenotools.a"))
            .arg(adrenotools_build.join("lib/linkernsbypass/liblinkernsbypass.a"))
            .args(["-landroid", "-ldl", "-llog", "-static-libstdc++"]),
        &ctx.cache.join("logs/gpu-vulkan-shim-link.log"),
        "clang++ (libidroid_vulkan.so)",
        |_| {},
    )?;
    let out_shim = driver_out.join("libidroid_vulkan.so");
    logged(
        Command::new(&strip).arg("-o").arg(&out_shim).arg(&shim_so),
        &ctx.cache.join("logs/gpu-driver-strip.log"),
        "llvm-strip (libidroid_vulkan.so)",
        |_| {},
    )?;
    outputs.push(out_shim);

    let turnip_dst = driver_out.join("libvulkan_freedreno.so");
    let mut licenses = String::new();
    if let Some(prebuilt) = std::env::var_os("TURNIP").filter(|v| !v.is_empty()).map(PathBuf::from) {
        let notices_path =
            std::env::var_os("TURNIP_NOTICES").filter(|v| !v.is_empty()).map(PathBuf::from).ok_or_else(|| {
                format!(
                    "TURNIP={} needs TURNIP_NOTICES=FILE (its Mesa version and copyright/license notices)",
                    prebuilt.display()
                )
            })?;
        let notices_text =
            fs::read_to_string(&notices_path).map_err(|e| format!("TURNIP_NOTICES {}: {e}", notices_path.display()))?;
        if notices_text.trim().is_empty() {
            return Err(format!("TURNIP_NOTICES {} is empty", notices_path.display()));
        }
        copy_into_place(&prebuilt, &turnip_dst, 0o644)?;
        licenses.push_str("== Turnip (libvulkan_freedreno.so), built elsewhere\n");
        licenses.push_str(&notices_text);
        licenses.push('\n');
    } else {
        let mesa_cache = ctx.cache.join("gpu/mesa");
        let mesa_build = mesa_cache.join("build");
        let no_pkgconfig = mesa_cache.join("no-pkgconfig");
        fs::create_dir_all(&no_pkgconfig).map_err(|e| e.to_string())?;
        let cross_path = mesa_cache.join("cross.txt");
        fs::write(&cross_path, mesa_cross_file(&tools, &no_pkgconfig)).map_err(|e| e.to_string())?;

        if !mesa_build.join("build.ninja").is_file() {
            let _ = fs::remove_dir_all(&mesa_build);
            job::step("setup Mesa Turnip (Meson)");
            logged(
                Command::new("meson")
                    .arg("setup")
                    .arg(&mesa_build)
                    .arg(mesa_src)
                    .arg("--cross-file")
                    .arg(&cross_path)
                    .args([
                        "-Dbuildtype=release",
                        "-Db_ndebug=true",
                        "-Dplatforms=android",
                        &format!("-Dplatform-sdk-version={GPU_API}"),
                        "-Dandroid-stub=true",
                        "-Dandroid-libbacktrace=disabled",
                        "-Dgallium-drivers=",
                        "-Dvideo-codecs=",
                        "-Dvulkan-drivers=freedreno",
                        "-Dfreedreno-kmds=kgsl",
                        "-Degl=disabled",
                        "-Dzstd=disabled",
                        "-Dandroid-strict=false",
                    ]),
                &ctx.cache.join("logs/gpu-mesa-setup.log"),
                "meson setup (Mesa Turnip)",
                |_| {},
            )?;
        }
        job::step("configure Mesa Turnip");
        logged(
            Command::new("meson").arg("configure").arg(&mesa_build).arg("-Dandroid-strict=false"),
            &ctx.cache.join("logs/gpu-mesa-configure.log"),
            "meson configure (Mesa Turnip)",
            |_| {},
        )?;
        job::step("compile Mesa Turnip (Ninja)");
        logged(
            Command::new("ninja")
                .arg("-C")
                .arg(&mesa_build)
                .arg("-j")
                .arg(ctx.jobs.to_string())
                .arg("src/freedreno/vulkan/libvulkan_freedreno.so"),
            &ctx.cache.join("logs/gpu-mesa-ninja.log"),
            "ninja (Mesa Turnip)",
            ninja_progress("compile Mesa Turnip"),
        )?;
        logged(
            Command::new(&strip)
                .arg("-o")
                .arg(&turnip_dst)
                .arg(mesa_build.join("src/freedreno/vulkan/libvulkan_freedreno.so")),
            &ctx.cache.join("logs/gpu-driver-strip.log"),
            "llvm-strip (libvulkan_freedreno.so)",
            |_| {},
        )?;
        licenses.push_str(&collect_turnip_notices(mesa_src, &mesa_build, &ndk)?);
    }
    outputs.push(turnip_dst);

    licenses.push_str("== libadrenotools\n");
    licenses.push_str(
        &fs::read_to_string(adrenotools_src.join("LICENSE"))
            .map_err(|e| format!("{}: {e}", adrenotools_src.join("LICENSE").display()))?,
    );
    licenses.push_str("\n== linkernsbypass (libadrenotools)\n");
    licenses.push_str(
        &fs::read_to_string(adrenotools_src.join("lib/linkernsbypass/LICENSE"))
            .map_err(|e| format!("{}: {e}", adrenotools_src.join("lib/linkernsbypass/LICENSE").display()))?,
    );
    licenses.push('\n');
    let licenses_path = driver_out.join("LICENSES.txt");
    fs::write(&licenses_path, licenses).map_err(|e| format!("{}: {e}", licenses_path.display()))?;
    outputs.push(licenses_path);
    Ok(outputs)
}

/// Extract `#define RGFX_VERSION <N>` from `reims_graphics_wire.h`.
pub(crate) fn parse_rgfx_version(header: &str) -> Result<String> {
    for line in header.lines() {
        let mut words = line.split_whitespace();
        if words.next() == Some("#define") && words.next() == Some("RGFX_VERSION") {
            if let Some(ver) = words.next().filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())) {
                return Ok(ver.to_owned());
            }
        }
    }
    Err("could not find '#define RGFX_VERSION <N>' in reims_graphics_wire.h".into())
}

/// Extract `<key>CFBundleIdentifier</key><string>...</string>` from an Info.plist, falling back to `default`.
pub(crate) fn parse_bundle_id(plist: &str, default: &str) -> String {
    let Some(pos) = plist.find("<key>CFBundleIdentifier</key>") else { return default.to_owned() };
    let after = &plist[pos + "<key>CFBundleIdentifier</key>".len()..];
    let Some(open) = after.find("<string>") else { return default.to_owned() };
    let body = &after[open + "<string>".len()..];
    let Some(close) = body.find("</string>") else { return default.to_owned() };
    let id = body[..close].trim();
    if id.is_empty() {
        default.to_owned()
    } else {
        id.to_owned()
    }
}

/// Check what the selected iPhoneOS SDK actually declares. The deployment target and
/// the macOS SDK's availability macros do not describe these iOS Metal headers.
fn probe_reims_sdk(clang: impl Fn() -> Command, obj_dir: &Path) -> Result<Vec<&'static str>> {
    let probe = |name: &str, declaration: &str| -> Result<bool> {
        let source = obj_dir.join(format!("sdk-{name}.mm"));
        let log = obj_dir.join(format!("sdk-{name}.log"));
        fs::write(&source, format!("#import <Metal/Metal.h>\n{declaration}\n"))
            .map_err(|e| format!("{}: {e}", source.display()))?;
        let output = clang()
            .args(["-std=c++17", "-fobjc-arc", "-Wno-unguarded-availability-new", "-fsyntax-only"])
            .arg(&source)
            .output()
            .map_err(|e| format!("iOS Metal SDK check ({name}): {e}"))?;
        fs::write(&log, &output.stderr).map_err(|e| format!("{}: {e}", log.display()))?;
        Ok(output.status.success())
    };

    if !probe("metal", "")? {
        return Err(format!(
            "could not import Metal from the iOS SDK (see {})",
            obj_dir.join("sdk-metal.log").display()
        ));
    }

    let mut flags = vec!["-DRGFX_IOS_SDK_PROBED"];
    for (name, declaration, fallback) in [
        ("tensor-plane", "using Probe = MTLTensorPlaneType;", "-DRGFX_NEEDS_TENSOR_PLANE_TYPE"),
        ("forward-progress", "using Probe = MTLForwardProgressUsage;", "-DRGFX_NEEDS_FORWARD_PROGRESS_TYPE"),
        (
            "forward-progress-property",
            "using Probe = decltype(((MTLComputePipelineDescriptor *)nil).forwardProgressUsage);",
            "-DRGFX_NEEDS_FORWARD_PROGRESS_PROPERTY",
        ),
        (
            "texture-view-min-lod",
            "using Probe = decltype(((MTLTextureViewDescriptor *)nil).minLOD);",
            "-DRGFX_NEEDS_TEXTURE_VIEW_MIN_LOD",
        ),
    ] {
        if !probe(name, declaration)? {
            flags.push(fallback);
        }
    }
    Ok(flags)
}

fn build_bundle(ctx: &Ctx, idroid_src: &Path, rvg: &Path) -> Result<Vec<PathBuf>> {
    let bundle_src = rvg.join("guest/bundle");
    let compat = idroid_src.join("gpu/bundle/compat");
    let obj_dir = ctx.cache.join("gpu/bundle/obj");
    let _ = fs::remove_dir_all(&obj_dir);
    fs::create_dir_all(&obj_dir).map_err(|e| format!("{}: {e}", obj_dir.display()))?;

    let clangxx = ctx.root.join("scripts/ios/ios-clang++");
    let ios_min = std::env::var("IOS_MIN").unwrap_or_else(|_| "27.0".to_owned());
    let target = format!("arm64e-apple-ios{ios_min}");
    let clang = || {
        let mut cmd = Command::new(&clangxx);
        cmd.current_dir(&ctx.root).env("IOS_MIN", &ios_min).env("IOS_TARGET", &target).args(["-target", &target]);
        cmd
    };

    let mut units: Vec<(PathBuf, bool)> =
        BUNDLE_CORE_CPP.iter().map(|name| (bundle_src.join("src").join(format!("{name}.cpp")), false)).collect();
    let mut mm_files = Vec::new();
    for entry in fs::read_dir(bundle_src.join("src")).map_err(|e| format!("{}: {e}", bundle_src.display()))? {
        let path = entry.map_err(|e| format!("{}: {e}", bundle_src.display()))?.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("mm") {
            mm_files.push(path);
        }
    }
    mm_files.sort();
    for mm in mm_files {
        units.push((mm, true));
    }
    let dl_inc = ctx.root.join("userland/metal/DisplayLinks.inc");
    if dl_inc.is_file() {
        let dl_mm = obj_dir.join("OneiOSDisplayLinks.mm");
        fs::write(&dl_mm, format!("#include \"{}\"\n", dl_inc.display()))
            .map_err(|e| format!("{}: {e}", dl_mm.display()))?;
        units.push((dl_mm, true));
    }

    job::step("compile reims-graphics.bundle (iOS arm64e)");
    let progress = job::Progress::new("compile reims-graphics.bundle", "objects", units.len() as u64);
    let wire_inc = rvg.join("crates/reims-vgpu-graphics/include");
    let src_inc = bundle_src.join("src");
    let prefix_hdr = compat.join("RgfxIOSPrefix.h");
    let sdk_compat_hdr = src_inc.join("RgfxSdkCompat.h");
    let has_sdk_compat = sdk_compat_hdr.is_file();
    let sdk_flags = if has_sdk_compat { probe_reims_sdk(&clang, &obj_dir)? } else { Vec::new() };

    let compile_result = run_parallel(&units, ctx.jobs, |(src_path, is_objc)| {
        let stem = src_path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("non-UTF-8 source name {}", src_path.display()))?;
        let obj = obj_dir.join(format!("{stem}.o"));
        let log = obj_dir.join(format!("{stem}.log"));
        let mut cmd = clang();
        cmd.args(["-std=c++17", "-Os", "-Wall", "-Wextra", "-Werror", "-Wno-unused-parameter", "-ferror-limit=0"])
            .arg("-I")
            .arg(&compat)
            .arg("-I")
            .arg(&src_inc)
            .arg("-I")
            .arg(&wire_inc);
        if *is_objc {
            cmd.args([
                "-fobjc-arc",
                "-Wno-unguarded-availability-new",
                "-Wno-deprecated-declarations",
                "-Wno-objc-protocol-method-implementation",
                "-Wno-protocol",
                "-Wno-incomplete-implementation",
                "-Wno-objc-protocol-property-synthesis",
                "-include",
            ])
            .arg(&prefix_hdr);
            if has_sdk_compat {
                cmd.args(&sdk_flags).arg("-include").arg(&sdk_compat_hdr);
            }
        }
        cmd.arg("-c").arg(src_path).arg("-o").arg(&obj);
        logged(&mut cmd, &log, &format!("ios-clang++ ({stem})"), |_| {})?;
        progress.add(1);
        Ok(())
    });
    if compile_result.is_ok() {
        progress.finish();
    }
    compile_result?;

    let mut objects = Vec::new();
    for (src_path, _) in &units {
        let stem = src_path.file_stem().and_then(|s| s.to_str()).expect("validated above");
        objects.push(obj_dir.join(format!("{stem}.o")));
    }

    job::step("link & sign reims-graphics.bundle");
    let out_bundle = ctx.out.join("guest/System/Library/Extensions/reims-graphics.bundle");
    let _ = fs::remove_dir_all(&out_bundle);
    fs::create_dir_all(&out_bundle).map_err(|e| format!("{}: {e}", out_bundle.display()))?;
    let binary = out_bundle.join("reims-graphics");

    let mut link = clang();
    link.args([
        "-fobjc-arc",
        "-bundle",
        "-undefined",
        "dynamic_lookup",
        "-framework",
        "Metal",
        "-framework",
        "Foundation",
        "-framework",
        "IOKit",
        "-framework",
        "IOSurface",
        "-F",
    ])
    .arg(&compat)
    .args(["-framework", "IOGPU"])
    .args(&objects)
    .arg("-o")
    .arg(&binary);
    logged(&mut link, &ctx.cache.join("logs/gpu-bundle-link.log"), "ios-clang++ link (reims-graphics)", |_| {})?;

    let wire_hdr = fs::read_to_string(wire_inc.join("reims_graphics_wire.h"))
        .map_err(|e| format!("read reims_graphics_wire.h: {e}"))?;
    let wire_ver = parse_rgfx_version(&wire_hdr)?;

    let plist_raw = fs::read_to_string(bundle_src.join("Info.plist"))
        .map_err(|e| format!("read {}: {e}", bundle_src.join("Info.plist").display()))?;
    let plist_ios = plist_raw.replace("MacOSX", "iPhoneOS");
    let plist_out = out_bundle.join("Info.plist");
    fs::write(&plist_out, &plist_ios).map_err(|e| format!("{}: {e}", plist_out.display()))?;
    let wire_marker = out_bundle.join(format!("wire-version-{wire_ver}"));
    fs::write(&wire_marker, b"").map_err(|e| format!("{}: {e}", wire_marker.display()))?;

    let allocate = ios_allocator(&ctx.root)?;
    let bundle_id = parse_bundle_id(&plist_ios, "org.reims.graphics");
    let binary_text = binary.to_str().ok_or_else(|| format!("{}: non-UTF-8 path", binary.display()))?;
    let signed = oneios_ios::sign::sign(binary_text, &bundle_id, None, &allocate)
        .map_err(|e| format!("sign reims-graphics: {e:#}"))?;
    println!("build ikernel: gpu bundle signed: {}", signed.line());

    Ok(vec![binary, plist_out, wire_marker])
}

/// Resolve the GPU sub-steps to run and which `gpu/sources.lock` entries they require.
pub(crate) fn resolve_parts(requested: &[GpuPart]) -> (Vec<GpuPart>, Vec<&'static str>) {
    let parts: Vec<GpuPart> = if requested.is_empty() { DEFAULT_PARTS.to_vec() } else { requested.to_vec() };
    let need_reims = parts
        .iter()
        .any(|p| matches!(p, GpuPart::Sources | GpuPart::Lib | GpuPart::Host | GpuPart::Record | GpuPart::Bundle));
    let need_m2v = parts.iter().any(|p| matches!(p, GpuPart::Sources | GpuPart::Lib | GpuPart::Host | GpuPart::Record));
    let need_driver = parts.iter().any(|p| matches!(p, GpuPart::Sources | GpuPart::Driver));
    let mut sources = Vec::new();
    if need_reims {
        sources.push("reims-vgpu");
    }
    if need_m2v {
        sources.push("metal2vulkan");
    }
    if need_driver {
        sources.push("libadrenotools");
        if std::env::var_os("TURNIP").filter(|v| !v.is_empty()).is_none() || parts.contains(&GpuPart::Sources) {
            sources.push("mesa");
        }
    }
    (parts, sources)
}

pub(crate) fn build(ctx: &Ctx) -> Result<Vec<PathBuf>> {
    let idroid_src = ctx.source()?;
    let lock_path = idroid_src.join("gpu/sources.lock");
    let lock_text = fs::read_to_string(&lock_path).map_err(|e| format!("{}: {e}", lock_path.display()))?;
    let pins = parse_sources_lock(&lock_text)?;

    let (parts, needed_sources) = resolve_parts(&ctx.gpu_parts);
    let src_root = gpu_src_dir(ctx);
    fs::create_dir_all(&src_root).map_err(|e| format!("{}: {e}", src_root.display()))?;

    let mut dirs: BTreeMap<String, PathBuf> = BTreeMap::new();
    for wanted in &needed_sources {
        let pin = pins
            .iter()
            .find(|p| p.name == *wanted)
            .ok_or_else(|| format!("gpu/sources.lock does not list '{wanted}'"))?;
        let dir = prepare_source(ctx, &idroid_src, &src_root, pin)?;
        dirs.insert(pin.name.clone(), dir);
    }

    let mut outputs = Vec::new();
    if parts.contains(&GpuPart::Sources) && parts.len() == 1 {
        outputs.extend(dirs.into_values());
        return Ok(outputs);
    }

    let need_lib = parts.contains(&GpuPart::Lib)
        || ((parts.contains(&GpuPart::Host) || parts.contains(&GpuPart::Record))
            && !ctx.cache.join("gpu/dist/lib/libreims_vgpu.so").is_file());
    if need_lib {
        outputs.extend(build_lib(ctx, &dirs["reims-vgpu"], &dirs["metal2vulkan"])?);
    }
    if parts.contains(&GpuPart::Host) {
        outputs.extend(build_host(ctx, &idroid_src, &dirs["reims-vgpu"])?);
    }
    if parts.contains(&GpuPart::Record) {
        outputs.extend(build_record(ctx, &idroid_src, &dirs["reims-vgpu"])?);
    }
    if parts.contains(&GpuPart::Driver) {
        let mesa_dir = dirs.get("mesa").cloned().unwrap_or_else(|| src_root.join("mesa"));
        outputs.extend(build_driver(ctx, &idroid_src, &dirs["libadrenotools"], &mesa_dir)?);
    }
    if parts.contains(&GpuPart::Bundle) {
        outputs.extend(build_bundle(ctx, &idroid_src, &dirs["reims-vgpu"])?);
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reims_android_overlays_are_numbered_mail_patches() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
        let directory = repo.join("runtime/ikernel-gpuhost/patches/reims-vgpu");
        let patches = sorted_patch_files(&directory).unwrap();
        for (offset, name) in [
            "0003-android-use-kms-screen-refresh.patch",
            "0004-android-wake-control-ring-producers.patch",
            "0005-android-prefer-compositor-queue-workers.patch",
            "0006-android-pace-poster-command-buffer-parts.patch",
        ]
        .into_iter()
        .enumerate()
        {
            let patch = &patches[offset + 2];
            assert_eq!(patch.file_name().unwrap(), name);
            let body = fs::read_to_string(patch).unwrap();
            assert!(body.contains("\nSubject: [PATCH] "));
            let checked =
                Command::new("git").current_dir(&repo).args(["apply", "--numstat", "--"]).arg(patch).output().unwrap();
            assert!(
                checked.status.success() && !checked.stdout.is_empty(),
                "{name}: {}",
                String::from_utf8_lossy(&checked.stderr)
            );
        }
    }

    /// The Turnip overlays carry the hosted runtime's Adreno 750 render-correctness fixes
    /// (`userland/metal/turnip-*.patch`, ported to Mesa fe24cba): feedback-loop and blit-cache
    /// coherency and the BGRA8 GMEM swap that showed as Control Center open/close glitches.
    #[test]
    fn turnip_overlays_carry_the_hosted_a750_glitch_fixes() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
        let directory = repo.join("runtime/ikernel-gpuhost/patches/mesa");
        let patches = sorted_patch_files(&directory).unwrap();
        let names: Vec<_> = patches.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(
            names,
            [
                "0001-turnip-a750-sysmem-prim-mode.patch",
                "0002-turnip-dynamic-feedback-gmem.patch",
                "0003-turnip-a750-sysmem-clear-coherency.patch",
                "0004-turnip-gmem-mutable-swap.patch",
                "0005-bound-nir-copy-alias-scans.patch",
                "0006-bound-hinted-loop-expansion.patch",
                "0007-android-gralloc-imapper5.patch",
                "0008-bound-ir3-indirect-loop-expansion.patch",
            ]
        );
        for (patch, marker) in patches.iter().zip([
            "prim_order_override",
            "MESA_VK_DYNAMIC_ATTACHMENT_FEEDBACK_LOOP_ENABLE",
            "sysmem_blit_dirty",
            "tu_gmem_transfer_swap_fixup",
            "util_dynarray_num_elements(copies_array, struct copy_entry) >= 128",
            "(uint64_t)info->instr_cost * trips <= 2048",
            "S26_IMAPPER5: verified",
            "compiler->nir_options.max_force_unroll_cost = 2048",
        ]) {
            let body = fs::read_to_string(patch).unwrap();
            assert!(body.contains("\nSubject: [PATCH] "), "{}", patch.display());
            assert!(body.contains(marker), "{}: {marker}", patch.display());
            let checked =
                Command::new("git").current_dir(&repo).args(["apply", "--numstat", "--"]).arg(patch).output().unwrap();
            assert!(checked.status.success() && !checked.stdout.is_empty(), "{}", patch.display());
        }
    }

    #[test]
    fn sources_lock_parses_pins_and_rejects_malformed_lines() {
        let sample = "\
# comment
reims-vgpu https://github.com/steelbrain/reims-vgpu abc5591f05303feed659d4236edfdef15c03aec7
metal2vulkan https://github.com/steelbrain/metal2vulkan ea3ae5c095719234b213ec521b67e16b5dffc6d5
";
        let pins = parse_sources_lock(sample).unwrap();
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[0].name, "reims-vgpu");
        assert_eq!(pins[1].commit, "ea3ae5c095719234b213ec521b67e16b5dffc6d5");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
        let upstream = Path::new("idroid");
        let (metal, patches) = source_base(&root, upstream, &pins[1]).unwrap();
        assert_eq!(metal.commit, METAL_COMMIT);
        assert_eq!(metal.url, pins[1].url);
        assert_eq!(patches, root.join("runtime/ikernel-gpuhost/patches/metal2vulkan-base"));
        let manifest = fs::read_to_string(patches.join("series")).unwrap();
        let (_, steps) = metal_series(&manifest, &patches).unwrap();
        assert_eq!(steps.iter().filter(|p| p.local).count(), 23);
        assert_eq!(steps.iter().filter(|p| !p.local).count(), 32);
        assert!(steps.iter().any(|p| !p.exclude.is_empty()));
        assert!(metal_series(&manifest.replace("local 0001", "# local 0001"), &patches).is_err());
        assert!(source_base(&root.join("missing"), upstream, &pins[1]).is_err());
        assert_eq!(
            source_base(&root, upstream, &pins[0]).unwrap(),
            (pins[0].clone(), upstream.join("gpu/patches/reims-vgpu"))
        );
        assert!(parse_sources_lock("reims-vgpu https://example.com short").is_err());
        assert!(parse_sources_lock("# only comments\n").is_err());
    }

    #[test]
    fn android_as_linux_rewrite_matches_idroid_and_is_idempotent() {
        let input = "\
#[cfg(target_os = \"linux\")]
fn a() {}
#[cfg(any(target_os = \"linux\", target_os = \"android\"))]
fn b() {}
";
        let (first, count) = rewrite_android_as_linux(input);
        assert_eq!(count, 1);
        assert!(first.contains("#[cfg(any(target_os = \"linux\", target_os = \"android\"))]\nfn a()"));
        assert!(first.contains("#[cfg(any(target_os = \"linux\", target_os = \"android\"))]\nfn b()"));
        let (second, count2) = rewrite_android_as_linux(&first);
        assert_eq!(count2, 0);
        assert_eq!(second, first);
    }

    #[test]
    fn mesa_cross_file_uses_ndk_api33_and_empty_pkgconfig() {
        let cross = mesa_cross_file(Path::new("/ndk/bin"), Path::new("/cache/no-pkgconfig"));
        assert!(cross.contains("ar = '/ndk/bin/llvm-ar'"));
        assert!(cross.contains("aarch64-linux-android33-clang"));
        assert!(cross.contains("-static-libstdc++"));
        assert!(cross.contains("PKG_CONFIG_LIBDIR=/cache/no-pkgconfig"));
        assert!(cross.contains("system = 'android'"));
    }

    #[test]
    fn source_terms_extracts_non_spdx_notices_and_skips_spdx() {
        let spdx =
            "/* SPDX-License-Identifier: MIT\n * Copyright 2025 Someone\n * Permission is hereby granted.\n */\n";
        assert!(extract_source_terms(spdx).is_none());

        let custom = "\
/*
 * Copyright (c) 2020 Alice
 *   All rights reserved.
 *
 * Permission is hereby granted, free of charge, to use this software.
 */
int main() {}
";
        let (body, key) = extract_source_terms(custom).unwrap();
        assert!(body.contains("Copyright (c) 2020 Alice"));
        assert!(body.contains("Permission is hereby granted"));
        assert!(!key.contains("alice"), "holder lines must not affect dedup key: {key}");
        assert!(key.contains("permission is hereby granted"));
    }

    #[test]
    fn wire_version_and_bundle_id_parse() {
        assert_eq!(parse_rgfx_version("#define FOO 1\n#define RGFX_VERSION 42\n").unwrap(), "42");
        assert!(parse_rgfx_version("#define RGFX_VERSION nope\n").is_err());
        let plist = "<dict><key>CFBundleIdentifier</key>\n<string>dev.idroid.reims</string></dict>";
        assert_eq!(parse_bundle_id(plist, "fallback"), "dev.idroid.reims");
        assert_eq!(parse_bundle_id("<dict/>", "fallback"), "fallback");
    }

    /// OneiOS's ported Control Center, Liquid Glass backdrop, widget-open, and Lock Screen clock
    /// fixes live in `userland/metal/ikernel-patches/{metal2vulkan,reims-vgpu}` as numbered mail
    /// patches applied on top of iDroid's series and `runtime/ikernel-gpuhost/patches`.
    #[test]
    fn metal_ikernel_patches_carry_cc_widget_and_clock_fixes() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
        let m2v_dir = repo.join("userland/metal/ikernel-patches/metal2vulkan");
        let m2v = sorted_patch_files(&m2v_dir).unwrap();
        let m2v_names: Vec<_> = m2v.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(
            m2v_names,
            [
                "0001-OneiOS-set-rasterization-order-blend-flag-on-dynamic.patch",
                "0002-OneiOS-add-RenderCommandEncoder-texture_barrier-rt-0.patch",
                "0003-OneiOS-dynamic-feedback-loop-pre-move-layout-and-cro.patch",
                "0004-OneiOS-protect-active-pass-attachments-from-mid-pass.patch",
                "0005-OneiOS-allow-swizzled-unknown-usage-textures-and-1D-.patch",
            ]
        );
        for (patch, marker) in m2v.iter().zip([
            "color_blend_flags",
            "pub fn texture_barrier",
            "clear_owed",
            "before_skipping",
            "view_type_check",
        ]) {
            let body = fs::read_to_string(patch).unwrap();
            assert!(body.contains("\nSubject: [PATCH] "), "{}", patch.display());
            assert!(body.contains(marker), "{}: {marker}", patch.display());
            let checked =
                Command::new("git").current_dir(&repo).args(["apply", "--numstat", "--"]).arg(patch).output().unwrap();
            assert!(checked.status.success() && !checked.stdout.is_empty(), "{}", patch.display());
        }

        let rvg_dir = repo.join("userland/metal/ikernel-patches/reims-vgpu");
        let rvg = sorted_patch_files(&rvg_dir).unwrap();
        let rvg_names: Vec<_> = rvg.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(
            rvg_names,
            [
                "0001-OneiOS-map-nil-MTLStencilDescriptor-to-Always-instea.patch",
                "0002-OneiOS-route-MTLBarrierScopeRenderTargets-to-RenderC.patch",
            ]
        );
        for (patch, marker) in rvg.iter().zip(["MTLCompareFunctionAlways", "texture_barrier"]) {
            let body = fs::read_to_string(patch).unwrap();
            assert!(body.contains("\nSubject: [PATCH] "), "{}", patch.display());
            assert!(body.contains(marker), "{}: {marker}", patch.display());
            let checked =
                Command::new("git").current_dir(&repo).args(["apply", "--numstat", "--"]).arg(patch).output().unwrap();
            assert!(checked.status.success() && !checked.stdout.is_empty(), "{}", patch.display());
        }
    }

    #[test]
    fn source_stamp_invalidates_on_metal_ikernel_patches() {
        let base = std::env::temp_dir().join(format!("oneios-gpu-stamp-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let patch_dir = base.join("idroid");
        let overlay_dir = base.join("overlay");
        let metal_dir = base.join("metal");
        fs::create_dir_all(&patch_dir).unwrap();
        fs::create_dir_all(&overlay_dir).unwrap();
        fs::write(patch_dir.join("0001-a.patch"), b"a").unwrap();

        let without = source_stamp("deadbeef", &patch_dir, &overlay_dir, &metal_dir).unwrap();
        fs::create_dir_all(&metal_dir).unwrap();
        fs::write(metal_dir.join("0001-m.patch"), b"m1").unwrap();
        let with_v1 = source_stamp("deadbeef", &patch_dir, &overlay_dir, &metal_dir).unwrap();
        fs::write(metal_dir.join("0001-m.patch"), b"m2").unwrap();
        let with_v2 = source_stamp("deadbeef", &patch_dir, &overlay_dir, &metal_dir).unwrap();

        assert_ne!(without, with_v1);
        assert_ne!(with_v1, with_v2);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_parts_selects_only_required_upstreams() {
        let (parts, sources) = resolve_parts(&[]);
        assert_eq!(parts, DEFAULT_PARTS);
        assert!(sources.contains(&"reims-vgpu"));
        assert!(sources.contains(&"metal2vulkan"));
        assert!(sources.contains(&"libadrenotools"));

        let (parts, sources) = resolve_parts(&[GpuPart::Bundle]);
        assert_eq!(parts, [GpuPart::Bundle]);
        assert_eq!(sources, ["reims-vgpu"]);
    }
}
