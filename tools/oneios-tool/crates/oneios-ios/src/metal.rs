//! The Metal plug-in build's own steps (userland/metal/build.sh), which were inline Python until 2026-11-21:
//! `stage-edit` (the staged copy's changes against upstream, each said), `record` (NativeAdrenoMetal.build.json)
//! and `gpuaddon` (the bundle as the kernel.kc.gpuaddon sidecar). The kernel base's build scripts that build.sh
//! runs (Droid-VM-UniXNU's build-turnip-darwin.py, build-adreno-metal-bridge.py, build-adreno-metal-plugin.py)
//! are that project's Python, not ours.

use anyhow::{anyhow, bail, Context, Result};
use oneios_json::{Map, Value};
use std::path::Path;

use crate::addon as boot_addon;

/// Replace the one `old` of `path` (under `root`) by `new`, for each pair, and say why.
fn edit(root: &Path, path: &str, pairs: &[(&str, String, &str)]) -> Result<()> {
    let file = root.join(path);
    let mut text = std::fs::read_to_string(&file).with_context(|| file.display().to_string())?;
    for (old, new, why) in pairs {
        if text.matches(old).count() != 1 {
            bail!("{path} no longer has exactly one {old:?}");
        }
        text = text.replacen(old, new, 1);
        println!("metal: staged {path}: {why}");
    }
    std::fs::write(&file, text)?;
    Ok(())
}

fn is_hex(c: char) -> bool {
    c.is_ascii_hexdigit()
}

/// Every `from` of `text` that no hex digit follows, replaced by `to` (Python's `re.subn(re.escape(from) +
/// r'(?![0-9a-fA-F])', to, text)`). Returns the text and the count.
pub fn replace_address(text: &str, from: &str, to: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let (mut rest, mut n) = (text, 0);
    while let Some(i) = rest.find(from) {
        let after = &rest[i + from.len()..];
        out.push_str(&rest[..i]);
        if after.chars().next().is_some_and(is_hex) {
            out.push_str(from);
        } else {
            out.push_str(to);
            n += 1;
        }
        rest = after;
    }
    out.push_str(rest);
    (out, n)
}

fn s<'a>(v: &'a serde_json::Value, key: &str) -> Result<&'a str> {
    v.get(key).and_then(|x| x.as_str()).ok_or_else(|| anyhow!("the hooks file: no string {key:?} in {v}"))
}

/// The line of build-turnip-darwin.py that writes the meson cross file's compile and link arguments.
const TURNIP_CROSS_ARGS: &str =
    r"''.join('%s = %r\n' % (k, flags) for k in ('c_args', 'cpp_args', 'objc_args', 'c_link_args',";
/// The same line with `-D_DARWIN_C_SOURCE` in the three compile arguments (not the link ones).
const TURNIP_CROSS_ARGS_DARWIN: &str = r"''.join('%s = %r\n' % (k, flags + ([] if 'link' in k else ['-D_DARWIN_C_SOURCE'])) for k in ('c_args', 'cpp_args', 'objc_args', 'c_link_args',";
/// Why. flex 2.6.10 (Arch, 2026-11) writes `#define _POSIX_C_SOURCE 1` into every scanner it makes (for
/// fileno()); flex 2.6.4 (macOS's /usr/bin/flex, and the laptop's until 2026-11) does not. With _POSIX_C_SOURCE and
/// no _DARWIN_C_SOURCE, Darwin's sys/cdefs.h lowers __DARWIN_C_LEVEL, and dlfcn.h hides Dl_info and dladdr, which
/// Mesa's disk_cache.h (included by ir3_lexer.c) uses. _DARWIN_C_SOURCE keeps the full Darwin level: what every
/// file that defines no POSIX level gets anyway, so the other files compile as before.
const TURNIP_CROSS_ARGS_WHY: &str =
    "Mesa's cross c/cpp/objc args get -D_DARWIN_C_SOURCE (flex 2.6.10's scanners define _POSIX_C_SOURCE, which hides Darwin's Dl_info from ir3_lexer.c)";

/// OneiOS-owned additions applied after the public UniXNU pin's patch list, in order.
/// Used for both Rust staging and the generated compiler manifest.
pub const MESA_PATCHES: &[&str] = &[
    "trace-turnip-init.patch",
    // userland/metal/turnip-idle-bo-cache.patch: the idle trim of Turnip's BO cache, applied after the trace patch.
    "turnip-idle-bo-cache.patch",
    // userland/metal/turnip-submit-split.patch (Droid-VM/UniXNU fb9fb47): a kernel submission ends only where a
    // command buffer begins, after the idle one.
    "turnip-submit-split.patch",
    // userland/metal/turnip-clear-unused-sp-xs-bases.patch (Mesa 78fd465c, CHIP >= A8XX): clear unused SP_xS_BASEs.
    "turnip-clear-unused-sp-xs-bases.patch",
    // userland/metal/turnip-a8xx-no-fs-tex-prefetch.patch (CHIP.A8XX): disable has_fs_tex_prefetch on a8xx_base (Adreno 830).
    "turnip-a8xx-no-fs-tex-prefetch.patch",
    // userland/metal/turnip-a8xx-bindless-invalidate.patch (CHIP >= A8XX): emit SP_{GFX,CS}_BINDLESS_INVALIDATE on descriptor bind / init / r3d.
    "turnip-a8xx-bindless-invalidate.patch",
    // userland/metal/turnip-a830-double-pvtmem.patch (Mesa 791d6d0f, QCTDD10982019, a8xx gen1 only): double per-SP size of per-wave private memory layout.
    "turnip-a830-double-pvtmem.patch",
    // userland/metal/turnip-gmem-mutable-swap.patch: GMEM swap fixup, linear view->is_mutable, unpadded attachments, lazy BO GMEM preference.
    "turnip-gmem-mutable-swap.patch",
    // userland/metal/turnip-darwin-lazy-mappable-and-ro.patch: lazy BLOB_FLAG_MAPPABLE on BoAlloc, "map"/"idl"/"act" GEM_SET_NAME hints, MSM_BO_GPU_READONLY propagation.
    "turnip-darwin-lazy-mappable-and-ro.patch",
    // userland/metal/turnip-descriptor-set-align.patch (Mesa cd38201d): 64-byte bindless descriptor-set alignment + alloc_high=false on reset.
    "turnip-descriptor-set-align.patch",
    // userland/metal/turnip-dynamic-feedback-gmem.patch: prevent tu6_draw_common early exit skipping dynamic feedback-loop disable_gmem on Adreno 750.
    "turnip-dynamic-feedback-gmem.patch",
    // userland/metal/turnip-a750-sysmem-clear-coherency.patch: Adreno 750 has_generic_clear SYSMEM CCU flush + conditional BLIT cache clean.
    "turnip-a750-sysmem-clear-coherency.patch",
    // userland/metal/turnip-a750-sysmem-prim-mode.patch: Adreno 750 dynamic FLUSH_PER_OVERLAP override on dynamic feedback / input-attachment draws.
    "turnip-a750-sysmem-prim-mode.patch",
    // emiliauh/OneiOS fa97c5b76: bind each client to the address range returned by its live connection.
    "turnip-darwin-device-va-refresh.patch",
    "turnip-darwin-live-va-diagnostic.patch",
    // userland/metal/turnip-darwin-virtgpu-large-bo.patch: dwv BOs above 128 MiB made of pieces (FigMetalAllocator's 260 MiB heap).
    "turnip-darwin-virtgpu-large-bo.patch",
    // userland/metal/turnip-heap-refusal-note.patch: a refusal for the heap's size names the bound (the process's GPU
    // address room or the RAM share), its size and what the process holds (zm38/zm39: the camera daemon's 2 GiB room).
    "turnip-heap-refusal-note.patch",
    // userland/metal/ir3-cs-barrier-waves-refuse.patch: a compute shader with a barrier and more waves than can run
    // fails its pipeline with an error and a line in iOS's log; upstream ir3 ended the process (zm70: cameracaptured
    // in every photograph).
    "ir3-cs-barrier-waves-refuse.patch",
    // userland/metal/ir3-wave-uniform-branches.patch: on a dual-wave device (Adreno 830) a compute branch NIR finds
    // uniform across the workgroup opens no wave-pair reconvergence point, so the branch stack (and the waves a barrier
    // shader can run) is not inflated (zm73: the photo engine's MPPGainMapMax family at 1024 threads, branch stack 37).
    "ir3-wave-uniform-branches.patch",
    // userland/metal/turnip-darwin-fast-queue.patch: with TU_DARWIN_FAST_QUEUE=1 and a host of two priorities or more
    // (gpu-rings=2) the graphics family has one more queue, a second submit queue one priority above the first (its
    // own fence ring); off by default, nothing asks for it yet (zm162: the Camera's preview behind a photograph).
    "turnip-darwin-fast-queue.patch",
];

/// `ios metal-stage-edit ROOT HOOKS JOBS KNOWS [--rt]`: what build.sh's `stage` changes in the staged copy ROOT. With `rt`, the
/// plug-in script links the bridge on metal2vulkan-rt (userland/metal/rt/build.sh ios builds it into the place the script
/// reads) instead of building the old one.
pub fn stage_edit(root: &Path, hooks: &Path, jobs: &str, knows: bool, rt: bool) -> Result<()> {
    let hooks: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(hooks).with_context(|| hooks.display().to_string())?)
            .with_context(|| hooks.display().to_string())?;
    let pins = root.join("scripts/data/adreno-compiler-inputs.json");
    let mut source = oneios_json::read(&pins.to_string_lossy())?;
    match &mut source {
        Value::Object(m) => match m.get_mut("patches") {
            Some(Value::Array(a)) => {
                for name in MESA_PATCHES {
                    let path = format!("patches/mesa/{name}");
                    if !a.iter().any(|entry| matches!(entry, Value::String(existing) if existing == &path)) {
                        a.push(Value::String(path));
                    }
                }
            }
            _ => bail!("{}: no list \"patches\"", pins.display()),
        },
        _ => bail!("{}: not an object", pins.display()),
    }
    std::fs::write(&pins, oneios_json::to_pretty(&source) + "\n")?;

    edit(
        root,
        "scripts/build-turnip-darwin.py",
        &[
            (
                "env.update(CC=find('clang'), CXX=find('clang++'), CFLAGS='', CXXFLAGS='', CPPFLAGS='', LDFLAGS='')",
                "env.update(CC='clang', CXX='clang++', CFLAGS='', CXXFLAGS='', CPPFLAGS='', LDFLAGS='')".into(),
                "meson's build-machine compiler is the host's clang (on a Mac xcrun's clang is both)",
            ),
            ("'-j6'", format!("'-j{jobs}'"), "ninja jobs"),
            (TURNIP_CROSS_ARGS, TURNIP_CROSS_ARGS_DARWIN.into(), TURNIP_CROSS_ARGS_WHY),
            (
                "options += ['-Dtu-build-id=' + build_id]\n",
                "options += ['-Dtu-build-id=' + build_id]\n(OUT / 'oneios-tu-build-id.txt').write_text(build_id + '\\n')\n(ROOT / 'drivers/AdrenoMetal/OneiOSTurnipBuild.h').write_text('#define ONEIOS_TURNIP_BUILD \"%s\"\\n' % build_id)\n".into(),
                "write oneios-tu-build-id.txt and OneiOSTurnipBuild.h from Turnip's -Dtu-build-id so PrimeShaders.h and shader-cache telemetry key by compiler source instead of dylib LC_UUID",
            ),
        ],
    )?;
    edit(
        root,
        "scripts/build-adreno-metal-bridge.py",
        &[
            ("timeout=1800)", "timeout=10800)".into(), "a longer limit for the fat-LTO Rust build"),
            (
                "\n\ndef git_tree(*steps):",
                "\n\nPATCHES.append(ROOT / 'patches/metal2vulkan/trace-metal-vulkan-init.patch')\nPATCHES.append(ROOT / 'patches/metal2vulkan/m2v-spare-command-pools.patch')\nPATCHES.append(ROOT / 'patches/metal2vulkan/m2v-idle-memory.patch')\nPATCHES.append(ROOT / 'patches/metal2vulkan/90101-large-indexed-constants-to-blob.patch')\nPATCHES.append(ROOT / 'patches/metal2vulkan/90102-blob-constant-gep-pointers.patch')\nPATCHES.append(ROOT / 'patches/metal2vulkan/90110-shader-fix-switch.patch')\nPATCHES.append(ROOT / 'patches/metal2vulkan/m2v-compile-deadline.patch')\n\n\ndef git_tree(*steps):".into(),
                "record Vulkan initialization diagnostics in the translator patch stack; spare command pools follow their recent use (m2v-spare-command-pools.patch); the idle trim ages the spare image blocks, the memory census (m2v-idle-memory.patch); the Adreno shader fixes 0101 and 0102 behind their switch, on unless oneios-m2v-shader-fix=0 (90110-shader-fix-switch.patch); the compile deadline per process (m2v-compile-deadline.patch)",
            ),
        ],
    )?;
    let mut plugin_pairs: Vec<(&str, String, &str)> = vec![
        (
            "subprocess.run(['python3', ROOT / 'scripts/gen-turnip-replay.py'], check=True)\n",
            String::new(),
            "no TurnipReplay.h: it is recorded on a Mac's host simulation, and NativeAdrenoUserTest.h includes it only when it exists",
        ),
        (
            "staged_frontend.write_text(frontend)\n",
            "staged_frontend.write_text(frontend)\nsubprocess.run(['patch', '-s', '-F', '0', '-d', OUT, '-p1', '-i', ROOT / 'patches/trace-metal-surfaces.patch'], check=True)\n".into(),
            "instrument the frontend after the upstream replacements",
        ),
    ];
    if rt {
        plugin_pairs.push((
            "subprocess.run(['python3', ROOT / 'scripts/build-adreno-metal-bridge.py', '--target', BRIDGE_TARGET], check=True)\n",
            String::new(),
            "the bridge is metal2vulkan-rt's (userland/metal/rt/build.sh ios put it in build/adreno-metal-bridge/ios27); the old one is not built",
        ));
    }
    if knows {
        plugin_pairs.push((
            "'-Wall', '-Wextra', '-Werror',",
            "'-Wall', '-Wextra', '-Werror', '-Wno-error=unused-but-set-global',".into(),
            "clang 23's -Wunused-but-set-global (gZeroRest), which Xcode's clang does not have, is not an error",
        ));
    }
    edit(root, "scripts/build-adreno-metal-plugin.py", &plugin_pairs)?;

    // The frontend at b0d6a07 has the caller-by-framework answer of supportsFamily: for RenderBox and WebGPU; the
    // base's plug-in script inserts its own, newer one (ANGLE too) before installAnswers and the two collide. The
    // frontend's goes, the script's is inserted.
    let frontend = root.join("drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm");
    let text = std::fs::read_to_string(&frontend).with_context(|| frontend.display().to_string())?;
    let (begin, end) =
        ("static BOOL (*gFamilyAnswer)(id,SEL,NSInteger);\n", "static void installAnswers(Class cls) {\n");
    if text.matches(begin).count() != 1 || text.matches(end).count() != 1 || text.find(begin) > text.find(end) {
        bail!("NativeBridgeMetalFrontend.mm: the supportsFamily: caller block is not where it was");
    }
    let (b, e) = (text.find(begin).unwrap_or(0), text.find(end).unwrap_or(0));
    std::fs::write(&frontend, format!("{}{}", &text[..b], &text[e..]))?;
    println!("metal: staged NativeBridgeMetalFrontend.mm: its supportsFamily: caller block removed; build-adreno-metal-plugin.py inserts the base's (RenderBox, WebGPU, ANGLE)");
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &frontend_camera_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &camera_capture_edits())?;
    edit(root, "drivers/AdrenoMetal/PrimeShaders.h", &prime_shaders_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm", &pool_row_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm", &client_cache_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm", &boot_args_plugin_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &boot_args_frontend_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &surface_heap_frontend_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &gpu_time_frontend_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &surface_copies_frontend_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &imageblock_frontend_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &label_frontend_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &refusal_frontend_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &queue_priority_frontend_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &encode_thread_frontend_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &slow_work_frontend_edits())?;
    edit(root, "drivers/AdrenoMetal/NativeBridgeMetalFrontend.mm", &library_read_frontend_edits())?;

    // The plug-in's shared cache addresses: upstream's are the iPad17,3 24A446 cache's.
    let plugin = root.join("drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm");
    let text = std::fs::read_to_string(&plugin).with_context(|| plugin.display().to_string())?;
    // the bool debug options' numbers first: they follow the upstream address, which the list below then replaces
    let (mut text, said) = hook_options(&text, &hooks)?;
    for line in said {
        println!("metal: staged NativeAdrenoMetalPlugin.mm: {line}");
    }
    let anchor = hooks.get("anchor").ok_or_else(|| anyhow!("the hooks file has no anchor"))?;
    let branch = hooks.get("branch").ok_or_else(|| anyhow!("the hooks file has no branch"))?;
    let list = |k: &str| hooks.get(k).and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let mut items = vec![anchor.clone()];
    items.extend(list("replace"));
    for item in &items {
        let (up, value) = (s(item, "upstream")?, s(item, "value")?);
        let (new, n) = replace_address(&text, up, value);
        if n == 0 {
            bail!("NativeAdrenoMetalPlugin.mm has no {up}: the hooks file is for another revision");
        }
        text = new;
        if up != value {
            let what = item.get("what").or_else(|| item.get("symbol")).and_then(|v| v.as_str()).unwrap_or("None");
            println!("metal: staged NativeAdrenoMetalPlugin.mm: {up} -> {value} ({n} places): {what}");
        }
    }
    for fixed in [s(branch, "address")?.to_string(), format!("word != {}", s(branch, "word")?)] {
        if !text.contains(&fixed) {
            bail!("NativeAdrenoMetalPlugin.mm has no {fixed:?}");
        }
    }
    // Every address the arm64e code uses must now be one the hooks file names.
    let mut known = std::collections::BTreeSet::new();
    for item in list("replace").iter().chain(list("same").iter()).chain([anchor]) {
        known.insert(s(item, "value")?.to_string());
    }
    let cut = |from: &str, to: &str, after: usize| -> Result<(usize, usize)> {
        let a = text.find(from).ok_or_else(|| anyhow!("NativeAdrenoMetalPlugin.mm has no {from:?}"))?;
        let b = a.max(after);
        let z = text[b..]
            .find(to)
            .map(|i| i + b)
            .ok_or_else(|| anyhow!("NativeAdrenoMetalPlugin.mm has no {to:?} after {from:?}"))?;
        Ok((a, z))
    };
    let (a1, z1) = cut("setenv(\"CA_DISABLE_FRAMEBUFFER_COMPRESSION\"", "#endif", 0)?;
    let a2 = text
        .find("static unsigned patchFramebufferBranch")
        .ok_or_else(|| anyhow!("NativeAdrenoMetalPlugin.mm has no patchFramebufferBranch"))?;
    let z2 =
        text.find("static unsigned gReports").ok_or_else(|| anyhow!("NativeAdrenoMetalPlugin.mm has no gReports"))?;
    let arm64e_only = format!("{}{}", &text[a1..z1], text.get(a2..z2).unwrap_or(""));
    let re = regex::Regex::new(r"0x1[0-9a-f]{8}\b").expect("the pattern");
    let unknown: std::collections::BTreeSet<&str> =
        re.find_iter(&arm64e_only).map(|m| m.as_str()).filter(|a| !known.contains(*a)).collect();
    if !unknown.is_empty() {
        bail!(
            "shared cache addresses in the arm64e code that the hooks file does not name: {}",
            unknown.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    // at the top, so that the plug-in's own code and the OneiOS files appended to it (DisplayWide.inc) both see them
    let defines = hook_defines(&hooks)?;
    let text = format!("{defines}{text}");
    println!(
        "metal: staged NativeAdrenoMetalPlugin.mm: this target's QuartzCore constants at the top, for the OneiOS files appended after it ({} defines)",
        defines.matches("#define").count()
    );
    std::fs::write(&plugin, text)?;
    Ok(())
}

/// The hooks file's QuartzCore bool debug options (`"options"`: `base`, the upstream address of `_ca_debug_options`,
/// and `bool`, a list of `name`, `upstream`, `value`): init_debug stores option N at `_ca_debug_options + N`, and the
/// numbers move between builds (24A446: CA_FORCE_FP16_FRAMEBUFFER 128, CA_ALLOW_EDR_MIRRORING 156; 24B156: 129 and
/// 159; read in each build's init_debug table, docs/gpu.md section 7). Every `BASE + N` of the plug-in's text gets the
/// target's number in one pass; an N the file does not name, or a named one the text never has, is refused. The
/// address itself is the `replace` list's (`stage_edit` replaces it after this). A hooks file with no `options`
/// leaves the text as it is. The text, and a line for each number that changed.
pub fn hook_options(text: &str, hooks: &serde_json::Value) -> Result<(String, Vec<String>)> {
    let Some(options) = hooks.get("options") else { return Ok((text.to_string(), Vec::new())) };
    let base = s(options, "base")?;
    let mut map: Vec<(u64, u64, String)> = Vec::new();
    let list = options
        .get("bool")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("the hooks file: \"options\" has no list \"bool\""))?;
    for o in list {
        let n = |k: &str| {
            o.get(k).and_then(|v| v.as_u64()).ok_or_else(|| anyhow!("the hooks file: option {o} has no number {k:?}"))
        };
        map.push((n("upstream")?, n("value")?, s(o, "name")?.to_string()));
    }
    let lead = format!("{base} + ");
    let (mut out, mut rest) = (String::with_capacity(text.len()), text);
    let mut seen = vec![0usize; map.len()];
    while let Some(i) = rest.find(&lead) {
        let after = &rest[i + lead.len()..];
        let digits = after.chars().take_while(char::is_ascii_digit).count();
        out.push_str(&rest[..i + lead.len()]);
        let number: u64 = after[..digits]
            .parse()
            .map_err(|_| anyhow!("NativeAdrenoMetalPlugin.mm: {lead}is not followed by a number"))?;
        let k = map.iter().position(|(up, _, _)| *up == number).ok_or_else(|| {
            anyhow!("NativeAdrenoMetalPlugin.mm has {lead}{number}, an option the hooks file does not name")
        })?;
        seen[k] += 1;
        out.push_str(&map[k].1.to_string());
        rest = &after[digits..];
    }
    out.push_str(rest);
    let mut said = Vec::new();
    for (k, (up, value, name)) in map.iter().enumerate() {
        if seen[k] == 0 {
            bail!("NativeAdrenoMetalPlugin.mm has no {lead}{up} ({name}): the hooks file is for another revision");
        }
        if up != value {
            said.push(format!("{lead}{up} -> {lead}{value} ({} places): {name}, this build's number", seen[k]));
        }
    }
    Ok((out, said))
}

/// The C defines of this target's QuartzCore constants that the OneiOS files appended to the plug-in use
/// (userland/metal/DisplayWide.inc, userland/metal/ScreenRecord.inc), from the hooks file: `ONEIOS_HOOKS_TARGET`,
/// `ONEIOS_CA_RENDER_SERVER_START` (the anchor), `ONEIOS_CA_DEBUG_OPTIONS` (the `replace` value of `options.base`),
/// `ONEIOS_CA_OPTION_<NAME>` for each bool option, and `ONEIOS_CA_SCALER_TOKEN` / `ONEIOS_CA_SCALER_VALUE` /
/// `ONEIOS_CA_SCALER_CHECKS` for `CA::ScalerUtil::get_io_service()` when `"scaler"` is present (0ull otherwise so
/// `ScreenRecord.inc` skips cleanly).
pub fn hook_defines(hooks: &serde_json::Value) -> Result<String> {
    let anchor = hooks.get("anchor").ok_or_else(|| anyhow!("the hooks file has no anchor"))?;
    let mut out = format!(
        "// OneiOS (oneios-tool ios metal-stage-edit): this target's QuartzCore constants (userland/metal/hooks), for the\n// OneiOS files appended to this one.\n#define ONEIOS_HOOKS_TARGET \"{}\"\n#define ONEIOS_CA_RENDER_SERVER_START {}ull\n",
        s(hooks, "target")?,
        s(anchor, "value")?
    );
    if let Some(options) = hooks.get("options") {
        let base = s(options, "base")?;
        let replace = hooks.get("replace").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let item = replace
            .iter()
            .find(|i| i.get("upstream").and_then(|u| u.as_str()) == Some(base))
            .ok_or_else(|| anyhow!("the hooks file: options.base {base} is not in \"replace\""))?;
        out.push_str(&format!("#define ONEIOS_CA_DEBUG_OPTIONS {}ull\n", s(item, "value")?));
        for o in options.get("bool").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
            let name = s(&o, "name")?;
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_') {
                bail!("the hooks file: option name {name:?} is not a C name");
            }
            let value = o
                .get("value")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| anyhow!("the hooks file: option {name} has no number \"value\""))?;
            out.push_str(&format!("#define ONEIOS_CA_OPTION_{name} {value}\n"));
        }
    }
    if let Some(scaler) = hooks.get("scaler") {
        let token = s(scaler, "token")?;
        let value = s(scaler, "value")?;
        let checks = scaler
            .get("checks")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("the hooks file: \"scaler\" has no list \"checks\""))?;
        if checks.is_empty() {
            bail!("the hooks file: \"scaler\" \"checks\" is empty");
        }
        let mut pairs = Vec::with_capacity(checks.len());
        for c in checks {
            pairs.push(format!("{{{}ull, {}u}}", s(c, "address")?, s(c, "word")?));
        }
        out.push_str(&format!("#define ONEIOS_CA_SCALER_TOKEN {token}ull\n"));
        out.push_str(&format!("#define ONEIOS_CA_SCALER_VALUE {value}ull\n"));
        out.push_str(&format!("#define ONEIOS_CA_SCALER_CHECKS {}\n", pairs.join(", ")));
    } else {
        out.push_str("#define ONEIOS_CA_SCALER_TOKEN 0ull\n#define ONEIOS_CA_SCALER_VALUE 0ull\n");
    }
    out.push('\n');
    Ok(out)
}

/// What the camera's pipeline (cameracaptured: CMCapture, CMImaging) needs of the frontend at b0d6a07, as text edits of
/// the staged copy (fix-camera-preview-stream, 2026-11-23; docs/gpu.md, "What the camera needs"):
/// - MTLResourceOptions bits that are neither Metal's three fields (bits 0-9) nor its private bit 24 are taken off
///   before the runtime sees them, once said per set of bits: metal2vulkan refuses such a word whole (UndefinedValue)
///   and FigMetalAllocator's heaps set bits 21 and 22 (0x600200, "native-metal: heap refused", then
///   `Fig assert: "_heap"` and cameracaptured's SIGSEGV two seconds later, phone 2026-11-23);
/// - NBLibrary answers newFunctionWithName:constantValues:pipelineLibrary:error: (and its completionHandler: form):
///   CMImaging's -[FigMetalContext computePipelineStateFor:constants:additionalPipelineOptions:reflection:] asks it,
///   and the unknown selector's nil was `Fig assert: "function" ... function is nil` (FigMetalContext.m:565).
/// NativeMetal b0d6a07's choice of the encode thread's scheduling: round-robin at a fixed priority (54) in the render
/// server, or in any process with /private/var/ngpu/debug/encode-priority.
const ENCODE_PRIORITY_UPSTREAM: &str = concat!(
    "static bool encodePriorityWanted() {\n",
    " if(access(\"/private/var/ngpu/debug/no-encode-priority\",F_OK)==0)return false;\n",
    " return access(\"/private/var/ngpu/debug/encode-priority\",F_OK)==0 || isRenderServer();\n",
    "}\n"
);

/// Ours: the fixed priority only where the file asks for it. v0.1.49 (iOS's log): "thread
/// native-metal-encode [B5E] in process backboardd [63] triggered fail-safe by spinning for at least 1000000us at fixed
/// priority" (policy 2, SCHED_RR, priority 54): a long batch (a shader compile, a heavy frame) at a fixed priority above
/// every app thread ran 1 s without a block, and XNU demoted it. At QOS_CLASS_USER_INTERACTIVE (SCHED_OTHER, decayed
/// and shared) a long batch takes its share and no fail-safe fires.
const ENCODE_PRIORITY_ONEIOS: &str = concat!(
    "// OneiOS (oneios-tool ios metal-stage-edit): not the render server by default. backboardd's encode thread at SCHED_RR 54\n",
    "// ran a long batch (a shader compile, a heavy frame) past 1 s without blocking and XNU's fixed-priority fail-safe fired\n",
    "// (v0.1.49: \"native-metal-encode ... in process backboardd ... spinning for at least 1000000us at fixed priority\"). The\n",
    "// user-interactive QoS everywhere; /private/var/ngpu/debug/encode-priority still asks the fixed priority (its number).\n",
    "static bool encodePriorityWanted() {\n",
    " if(access(\"/private/var/ngpu/debug/no-encode-priority\",F_OK)==0)return false;\n",
    " return access(\"/private/var/ngpu/debug/encode-priority\",F_OK)==0;\n",
    "}\n"
);

/// Which surfaces the render server counts in use (IOSurfaceIsInUse) for a texture's life, and which only while a command
/// buffer uses them (commit to completion, as Apple's GPU driver counts a surface its work reads or writes).
///
/// Why (boot zm35, Galaxy S25 Ultra 24B156, 2026-12-10): in the Camera's VIDEO mode (HDR10 video with an extended-range
/// preview) backboardd's GPU memory grew from 553+136 MiB to 1977+880 MiB in 30 s (`oneios-gpu-kinds`: wired IOSurface
/// 12 -> 73 surfaces of about 11.5 MiB, a 1180x2556 surface at 4 bytes a pixel, and own task 98 -> 152 blobs of about
/// 23 MiB, the RGBA16Float image metal2vulkan keeps for each extended-range texture) until jetsam killed the Camera and
/// cameracaptured for vm-pageshortage. QuartzCore's HDR processor (CA::HDRProcessorInternal, "MSRHDRProcessing" in
/// iOS's log) tone-maps each video frame into a surface of its own pool (create_surface_with_forward_dm's lambda): it
/// reuses or frees a pooled surface only when IOSurfaceIsInUse says no, and makes a new one otherwise. The frontend
/// counted every surface textured in backboardd in use for the texture's whole life (countUse), so a surface whose
/// texture QuartzCore keeps stayed in use for ever: never reused, never freed, a new one each time. A surface this
/// process's own GPU writes (a render target, a blit's destination, a shader write: the command buffer's writtenSurfaces)
/// is one it makes and reuses itself, as that pool's are; from the first commit that writes it, its textures are counted
/// only by command (their lifetime count is given back once the commit's own is taken). Surfaces another process draws
/// (an app's layers) keep the lifetime count: the render server only reads them.
///
/// Switch: `ONEIOS_SURFACE_USE` in the process's environment, else the boot argument `oneios-surface-use=`
/// (`boot-args-add=oneios-surface-use=...` in xnuhost.conf): `written` (the default: two-plane YCbCr and GPU-written
/// surfaces by command), `ycbcr` (only the two-plane YCbCr ones, the rule before 2026-12-10), `all`, `life` (none).
/// The proof, every 10 s in the render server while a figure moved (iOS's log):
/// `native-metal: surface use (written): imports 14 (+3 -3), held 14: in use 2, GPU-written 6; textures +240 (by
/// command +200), lifetime counts given back +4`.
const SURFACE_USE_ONEIOS: &str = concat!(
    "// OneiOS (oneios-tool ios metal-stage-edit, docs/gpu.md \"The surfaces the render server counts in use\"): the render server\n",
    "// counts a surface in use for its textures' life, except two-plane YCbCr surfaces and surfaces its own GPU writes, which\n",
    "// are in use only while a command buffer uses them. QuartzCore's HDR processor reuses or frees a pooled surface only when\n",
    "// IOSurfaceIsInUse says no; counted for a kept texture's life, its tone-mapped surfaces were never reused (zm35: backboardd\n",
    "// 553 -> 1977 MiB in 30 s of the Camera's HDR10 video, then jetsam). Switch: ONEIOS_SURFACE_USE, else the boot argument\n",
    "// oneios-surface-use= (written, the default; ycbcr, the rule before; all; life).\n",
    "static int surfaceUseMode() {\n",
    " static const int mode=[]{\n",
    "  const char *v=getenv(\"ONEIOS_SURFACE_USE\");\n",
    "  static char args[4096];size_t size=sizeof args-1;\n",
    "  if(!v && !sysctlbyname(\"kern.bootargs\",args,&size,NULL,0))\n",
    "   if(const char *w=strstr(args,\"oneios-surface-use=\"))v=w+strlen(\"oneios-surface-use=\");\n",
    "  if(v && !strncmp(v,\"life\",4))return 0;\n",
    "  if(v && !strncmp(v,\"ycbcr\",5))return 1;\n",
    "  if(v && !strncmp(v,\"all\",3))return 2;\n",
    "  return 3;\n",
    " }();\n",
    " return mode;\n",
    "}\n",
    "static const char *surfaceUseModeName() {static const char *const names[]={\"life\",\"ycbcr\",\"all\",\"written\"};return names[surfaceUseMode()];}\n",
    "static bool surfaceUseByCommand(IOSurfaceRef surface,NBBuffer *imported) {\n",
    " if(!surface || !gCountsSurfaceUse)return false;\n",
    " switch(surfaceUseMode()) {\n",
    "  case 0:return false;\n",
    "  case 2:return true;\n",
    "  case 3:if(imported.gpuWritten)return true;break;\n",
    " }\n",
    " if(IOSurfaceGetPlaneCount(surface)!=2)return false;\n",
    " const size_t luma=IOSurfaceGetBytesPerElementOfPlane(surface,0),chroma=IOSurfaceGetBytesPerElementOfPlane(surface,1);\n",
    " return (luma==1 || luma==2) && chroma==2*luma;\n",
    "}\n",
    "static std::atomic<uint64_t> gSurfacesByCommand,gSurfaceUseReturned;\n",
    "static std::mutex &gSurfaceUseLock=*new std::mutex;   // never destroyed (see gAskedLock)\n",
    "// At a commit (mode written): the surfaces its encoders write are marked GPU-written, and each texture of a GPU-written\n",
    "// surface that the command buffer uses and that still holds a lifetime count is counted by command from now on. Those are\n",
    "// returned: the caller gives their lifetime counts back after its own loop has counted them for this command buffer.\n",
    "static NSArray *nbSurfacesWrittenAtCommit(NSSet *surfaces,NSSet *written) {\n",
    " if(!gCountsSurfaceUse || surfaceUseMode()!=3 || !surfaces.count)return nil;\n",
    " for(NBTexture *texture in written) {\n",
    "  NBBuffer *imported=texture.surfaceImport;\n",
    "  if(!imported || imported.gpuWritten)continue;\n",
    "  std::lock_guard<std::mutex> lock(gSurfaceUseLock);\n",
    "  if(!imported.gpuWritten)imported.gpuWritten=YES;\n",
    " }\n",
    " NSMutableArray *givenBack=nil;\n",
    " for(NBTexture *texture in surfaces) {\n",
    "  if(texture.commandUse || !texture.surface || !texture.surfaceImport.gpuWritten)continue;\n",
    "  std::lock_guard<std::mutex> lock(gSurfaceUseLock);\n",
    "  if(texture.commandUse)continue;\n",
    "  if(texture.counted) {\n",
    "   texture.counted=NO;gSurfaceUseReturned++;\n",
    "   if(!givenBack)givenBack=[NSMutableArray array];\n",
    "   [givenBack addObject:texture];\n",
    "  }\n",
    "  texture.commandUse=YES;\n",
    " }\n",
    " return givenBack;\n",
    "}\n",
    "// The render server's surface use line, every 10 s (watchIdleMemory's timer) while a figure other than the textures made\n",
    "// moved: the live surface imports (made, freed), the held ones (their surfaces still retained in the process), how many of\n",
    "// those IOSurfaceIsInUse says are in use and how many this process's GPU wrote, and the textures made over surfaces since\n",
    "// the last line (counted by command at their making) and the lifetime counts given back at a commit. A leak of the kind\n",
    "// above shows as held and in use growing together; fixed, held stays flat through the Camera's video.\n",
    "static void nbSurfaceUseReport() {\n",
    " if(!gCountsSurfaceUse)return;\n",
    " std::vector<IOSurfaceRef> held;uint64_t written=0,inUse=0;\n",
    " {\n",
    "  std::lock_guard<std::mutex> lock(gSurfaceImportLock);\n",
    "  for(auto &entry:gHeldImports){if(entry.second.buffer.gpuWritten)written++;held.push_back((IOSurfaceRef)CFRetain(entry.second.surface));}\n",
    " }\n",
    " for(IOSurfaceRef surface:held){if(IOSurfaceIsInUse(surface))inUse++;CFRelease(surface);}\n",
    " const uint64_t now[8]={gSurfaceImportsMade.load(),gSurfaceImportsReleased.load(),(uint64_t)held.size(),inUse,written,\n",
    "                        gSurfaceUseReturned.load(),gSurfaceTextures.load(),gSurfacesByCommand.load()};\n",
    " static uint64_t shown[8];\n",
    " if(!memcmp(now,shown,6*sizeof now[0]))return;\n",
    " os_log(OS_LOG_DEFAULT,\"native-metal: surface use (%{public}s): imports %llu (+%llu -%llu), held %llu: in use %llu, GPU-written %llu; \"\n",
    "        \"textures +%llu (by command +%llu), lifetime counts given back +%llu\",surfaceUseModeName(),\n",
    "        (unsigned long long)(now[0]-now[1]),(unsigned long long)(now[0]-shown[0]),(unsigned long long)(now[1]-shown[1]),\n",
    "        (unsigned long long)now[2],(unsigned long long)now[3],(unsigned long long)now[4],(unsigned long long)(now[6]-shown[6]),\n",
    "        (unsigned long long)(now[7]-shown[7]),(unsigned long long)(now[5]-shown[5]));\n",
    " memcpy(shown,now,sizeof shown);\n",
    "}\n"
);

/// The GPU pool's tight word from the guest's free memory (2026-12-12, rt patch 0073, the bridge's
/// `nmb_device_set_memory_tight`): every tick of the idle timer (2 s, every Metal process) reads the guest's free pages
/// (one `host_statistics64`); under `oneios-gpu-free-trim-mib=N` MiB the process's pool keeps a surplus idle block at
/// most 250 ms and 32 MiB of them a class, its empty slabs and idle heap blocks go at once, and each tick frees what was
/// idle 250 ms; at 2 N MiB free and after 10 s at least it goes back to its own keep. Why: the system's pressure level,
/// the only trim before (watchImportPressure, WARN or CRITICAL), stayed normal at the Camera's launch (zm188/zm189: the
/// guest 1-90 MiB free for minutes, its compressor 1.6 GiB, the GPU's blobs 660 -> 1412 MiB), while the S25 Ultra's
/// render server keeps up to 512 MiB a class for 2 s (RtSwitches.inc). Without the word (every row but the galaxy-s25-
/// ultra one) or with `=0`, nothing is read and nothing changes; a bridge without the entry (legacy 624bab3) neither.
/// Since perf1/perf2 (2026-12-13) tight also needs the compressor at work: N/4 MiB a second or more compressed since the
/// last tick (`vm.compressions`). Free pages alone are XNU's file cache's leftover (perf1: under 128 MiB through an
/// Instagram feed with the compressor empty, and the tight keep had backboardd allocate 11,000 times a 10 s), and what
/// the compressor holds stays after a Camera session (perf2: 480-540 MiB, tight in bursts through app launches, 0 slabs
/// freed). It ends at 2 N MiB free or 10 s after the last such tick, after 10 s at least. Since perf4 (2026-12-13) an
/// entry that frees nothing (31 tight periods, mostly with 0 slabs freed, while the tight keep had the pools give back
/// each block after 250 ms and make it again) is undone at once and not tried again for 10 s; the next tight line says
/// how many such entries were undone since.
/// The proof, once per change in each process (iOS's log): `native-metal: guest free 52 MiB under 128 MiB, compressing
/// 75 MiB/s (oneios-gpu-free-trim-mib): GPU pool tight (idle 250 ms, 32 MiB a class), 6 slabs and heap blocks freed` and
/// `native-metal: guest free 60 MiB, compressing 0 MiB/s: GPU pool back to its keep after 14.0 s tight (lowest free 31
/// MiB)`.
const FREE_TRIM_ONEIOS: &str = concat!(
    "// OneiOS (rt 0073, oneios-tool ios metal-stage-edit, docs/gpu.md \"The GPU pool under low free memory\"): the pool tight\n",
    "// while the guest's free memory is under oneios-gpu-free-trim-mib= MiB (off without it); weak: an older bridge lacks it.\n",
    "extern \"C\" uint32_t nmb_device_set_memory_tight(NmbDevice *,bool) __attribute__((weak));\n",
    "static void nbFreeTrimTick() {   // on the idle timer's queue only (a dispatch source's handler runs one at a time)\n",
    " static unsigned long limit=~0ul;   // MiB; ~0ul: the boot argument not read yet\n",
    " if(limit==~0ul){\n",
    "  limit=0;\n",
    "  char args[4096]={};size_t size=sizeof(args)-1;\n",
    "  if(!sysctlbyname(\"kern.bootargs\",args,&size,NULL,0)){\n",
    "   if(const char *w=strstr(args,\"oneios-gpu-free-trim-mib=\"))limit=strtoul(w+strlen(\"oneios-gpu-free-trim-mib=\"),NULL,10);\n",
    "  }\n",
    "  if(limit>4096)limit=4096;\n",
    " }\n",
    " if(!limit || !gDevice || !nmb_device_set_memory_tight)return;\n",
    " static mach_port_t host=mach_host_self();\n",
    " static vm_size_t pageSize=0;\n",
    " if(!pageSize && host_page_size(host,&pageSize)!=KERN_SUCCESS)return;\n",
    " vm_statistics64_data_t vm={};mach_msg_type_number_t count=HOST_VM_INFO64_COUNT;\n",
    " if(host_statistics64(host,HOST_VM_INFO64,(host_info64_t)&vm,&count)!=KERN_SUCCESS)return;\n",
    " const uint64_t pages=vm.free_count>vm.speculative_count?vm.free_count-vm.speculative_count:0;\n",
    " const uint64_t freeMib=pages*pageSize>>20;\n",
    " // perf1 (2026-12-13): XNU fills its free pages with the file cache, so free alone stayed under 128 MiB through an Instagram\n",
    " // feed with the compressor empty and 2.9 GiB available, and the tight keep had the render server allocate again and again\n",
    " // (GA al 11000 a 10 s, 3 s of its threads). perf2: what the compressor holds stays after a Camera session (480-540 MiB for\n",
    " // the rest of it), so tight came back in bursts through app launches with nothing to give (0 slabs freed). Tight needs the\n",
    " // compressor at work now: N/4 MiB a second or more compressed since the last tick (a Camera launch: 50 MiB a second and\n",
    " // more); back at 2 N MiB free, or 10 s after the last such tick.\n",
    " static uint64_t lastPacked,lastAt,hotAt;\n",
    " const uint64_t now=clock_gettime_nsec_np(CLOCK_UPTIME_RAW);\n",
    " const uint64_t packedMibs=lastAt && now>lastAt && vm.compressions>=lastPacked?\n",
    "  ((vm.compressions-lastPacked)*pageSize>>20)*NSEC_PER_SEC/(now-lastAt):0;   // MiB a second compressed since the last tick\n",
    " lastPacked=vm.compressions;lastAt=now;\n",
    " const bool hot=packedMibs*4>=limit;\n",
    " if(hot)hotAt=now;\n",
    " static bool tight;static uint64_t since,lowest,notBefore,idle;\n",
    " // perf4 (2026-12-13): 31 tight periods, mostly entered with 0 slabs freed: nothing idle to give, and the tight keep\n",
    " // then had the pools give back each block after 250 ms and make it again. A tight entry that frees nothing is undone at\n",
    " // once and not tried again for 10 s (counted, said with the next tight line).\n",
    " if(!tight && freeMib<limit && hot && now>=notBefore){\n",
    "  const uint32_t r=nmb_device_set_memory_tight(gDevice,true);\n",
    "  if(!(r&0x7fffffffu)){\n",
    "   (void)nmb_device_set_memory_tight(gDevice,false);\n",
    "   notBefore=now+10*NSEC_PER_SEC;idle++;\n",
    "   return;\n",
    "  }\n",
    "  tight=true;since=now;lowest=freeMib;\n",
    "  NBLOG(@\"native-metal: guest free %llu MiB under %lu MiB, compressing %llu MiB/s (oneios-gpu-free-trim-mib): GPU pool tight (idle 250 ms, 32 MiB a class), %u slabs and heap blocks freed (%llu tight entries with nothing to free undone since)\",(unsigned long long)freeMib,limit,(unsigned long long)packedMibs,r&0x7fffffffu,(unsigned long long)idle);idle=0;\n",
    " } else if(tight){\n",
    "  if(freeMib<lowest)lowest=freeMib;\n",
    "  if((freeMib>=2*limit || now-hotAt>=10*NSEC_PER_SEC) && now-since>=10*NSEC_PER_SEC){\n",
    "   (void)nmb_device_set_memory_tight(gDevice,false);\n",
    "   tight=false;\n",
    "   NBLOG(@\"native-metal: guest free %llu MiB, compressing %llu MiB/s: GPU pool back to its keep after %.1f s tight (lowest free %llu MiB)\",(unsigned long long)freeMib,(unsigned long long)packedMibs,(double)(now-since)/1e9,(unsigned long long)lowest);\n",
    "  } else gTrimmedBlocks+=nmb_device_trim_memory(gDevice,250);   // what stayed idle 250 ms, each tick while tight\n",
    " }\n",
    "}\n"
);

/// The frontend's own kernel calls, a line every 30 s (2026-12-13, the trap census of camera-free hitches): each
/// call the frontend makes to the kernel itself is a trap that the hosted kernel hands to a vCPU (5-8 us each way on
/// the S25 Ultra). zm189's backboardd made 33,860 `mach_msg2` and 32,106 `bsdthread_ctl` (syscall 478) traps in 30 s
/// of Spotlight and widgets, and no line said which of them were ours. The frontend's are a display hold taken and
/// ended at each display-thread commit (`displayhold::call`, one IOConnect call each), a surface ticket begun and
/// ended at each commit that uses IOSurfaces (`surfacesync::call`), and a completion handler hop to the client's
/// completion queue or the early-completion queue (`dispatch_async`: a work-queue thread's wake and, for a thread of
/// another QoS or voucher, its `bsdthread_ctl` set-self). The line, iOS's log, every Metal process, only when a
/// count moved: `native-metal: 30 s own kernel calls: display holds 3600, surface tickets 1800, completion hops 0`
/// (each count over the 30 s), to read beside xnuhost's `oneios-top: PROCESS ... calls -47 N ... 478 M` of the same
/// period: what of N and M the GPU path is. The thread clock (`thread_info`, a Mach message) is not counted: the
/// staged frontend reads it only under sheng-diag (trace-metal-surfaces.patch's `traceWanted`).
const OWN_CALLS_ONEIOS: &str = concat!(
    "// OneiOS (oneios-tool ios metal-stage-edit, docs/gpu.md \"The GPU path's own kernel calls\"): the frontend's own traps,\n",
    "// counted where it makes them: [0] display holds (take and end), [1] surface tickets (begin, add, end), [2] completion\n",
    "// handler hops (dispatch_async to a completion queue).\n",
    "static std::atomic<uint64_t> gOneiosOwnCalls[3];\n",
    "static void nbOwnCallsReport() {   // the idle timer's 15th tick (30 s)\n",
    " static uint64_t shown[3];\n",
    " // The host imports (each one vkAllocateMemory of host memory, a host blob, 0.2-0.3 ms on the caller's thread): no-copy\n",
    " // buffers (newBufferWithBytesNoCopy) and surface imports, made and freed in the 30 s (perf1: backboardd's GA al 11000 a 10 s\n",
    " // with 0-16 MiB of blocks through an Instagram feed, and no line said whose).\n",
    " static uint64_t importsShown[4];\n",
    " const uint64_t imports[4]={gNoCopyAll.load(),gNoCopyReleased.load(),gSurfaceImportsMade.load(),gSurfaceImportsReleased.load()};\n",
    " if(memcmp(imports,importsShown,sizeof imports)) {\n",
    "  os_log(OS_LOG_DEFAULT,\"native-metal: 30 s host imports: no-copy buffers +%llu (freed +%llu), surfaces +%llu (freed +%llu)\",\n",
    "         (unsigned long long)(imports[0]-importsShown[0]),(unsigned long long)(imports[1]-importsShown[1]),\n",
    "         (unsigned long long)(imports[2]-importsShown[2]),(unsigned long long)(imports[3]-importsShown[3]));\n",
    "  memcpy(importsShown,imports,sizeof importsShown);\n",
    " }\n",
    " uint64_t now[3];for(int i=0;i<3;i++)now[i]=gOneiosOwnCalls[i].load(std::memory_order_relaxed);\n",
    " if(!memcmp(now,shown,sizeof now))return;\n",
    " os_log(OS_LOG_DEFAULT,\"native-metal: 30 s own kernel calls: display holds %llu, surface tickets %llu, completion hops %llu\",\n",
    "        (unsigned long long)(now[0]-shown[0]),(unsigned long long)(now[1]-shown[1]),(unsigned long long)(now[2]-shown[2]));\n",
    " memcpy(shown,now,sizeof shown);\n",
    "}\n"
);

fn frontend_camera_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "static NSString *lastError() {return [NSString stringWithUTF8String:nmb_last_error()];}\n",
            concat!(
                "static NSString *lastError() {return [NSString stringWithUTF8String:nmb_last_error()];}\n",
                "// OneiOS (oneios-tool ios metal-stage-edit): MTLResourceOptions bits outside Metal's three fields (CPU cache 0-3, storage\n",
                "// 4-7, hazard tracking 8-9) and its private bit 24 are taken off: the runtime refuses such a word whole, and CMCapture's\n",
                "// FigMetalAllocator sets bits 21 and 22 on its heaps (0x600200, iOS 27 24A446). Each new set of bits is said once.\n",
                "static uint64_t nbKnownOptions(uint64_t raw,const char *what) {\n",
                " const uint64_t known=0x3ffull|(1ull<<24),extra=raw&~known;\n",
                " if(extra) {\n",
                "  static std::atomic<uint64_t> told{0};\n",
                "  if((told.fetch_or(extra)&extra)!=extra)\n",
                "   NBLOG(@\"native-metal: %s options 0x%llx: bits 0x%llx are not Metal's known ones; made without them\",what,(unsigned long long)raw,\n",
                "         (unsigned long long)extra);\n",
                " }\n",
                " return raw&known;\n",
                "}\n"
            )
            .into(),
            "unknown MTLResourceOptions bits taken off (nbKnownOptions): FigMetalAllocator's heaps (0x600200)",
        ),
        (
            "(uint64_t)d.usage,(uint64_t)d.resourceOptions,",
            "(uint64_t)d.usage,nbKnownOptions((uint64_t)d.resourceOptions,\"texture\"),".into(),
            "a texture descriptor's options through nbKnownOptions",
        ),
        (
            " NmbHeap *handle=nmb_heap_new(gDevice,d.type,d.size,(uint64_t)d.resourceOptions);\n",
            " const uint64_t heapOptions=nbKnownOptions((uint64_t)d.resourceOptions,\"heap\");\n NmbHeap *handle=nmb_heap_new(gDevice,d.type,d.size,heapOptions);\n".into(),
            "a heap's options through nbKnownOptions",
        ),
        ("heap.options=d.resourceOptions;", "heap.options=(MTLResourceOptions)heapOptions;".into(), "the heap reports the options it was made with"),
        (
            " NmbBuffer *handle=nmb_heap_new_buffer(_handle,length,options,offset);\n",
            " options=(MTLResourceOptions)nbKnownOptions(options,\"heap buffer\");\n NmbBuffer *handle=nmb_heap_new_buffer(_handle,length,options,offset);\n".into(),
            "a heap buffer's options through nbKnownOptions",
        ),
        (
            " NmbBuffer *handle=nmb_buffer_new(gDevice,length,options,nullptr);\n",
            " options=(MTLResourceOptions)nbKnownOptions(options,\"buffer\");\n NmbBuffer *handle=nmb_buffer_new(gDevice,length,options,nullptr);\n".into(),
            "a buffer's options through nbKnownOptions",
        ),
        (
            " NmbBuffer *handle=nmb_buffer_new(gDevice,length,options,bytes);\n",
            " options=(MTLResourceOptions)nbKnownOptions(options,\"buffer\");\n NmbBuffer *handle=nmb_buffer_new(gDevice,length,options,bytes);\n".into(),
            "a buffer of bytes: its options through nbKnownOptions",
        ),
        (
            "nmb_buffer_new_no_copy_releasing(gDevice,pointer,length,options,",
            "nmb_buffer_new_no_copy_releasing(gDevice,pointer,length,nbKnownOptions(options,\"no-copy buffer\"),".into(),
            "a no-copy buffer's options through nbKnownOptions",
        ),
        (
            "nmb_device_heap_buffer_size_and_align(gDevice,length,(uint64_t)options,answer)",
            "nmb_device_heap_buffer_size_and_align(gDevice,length,nbKnownOptions((uint64_t)options,\"heap buffer size\"),answer)".into(),
            "heapBufferSizeAndAlignWithLength:options: through nbKnownOptions",
        ),
        (
            concat!(
                "- (id<MTLFunction>)newFunctionWithName:(NSString *)name constantValues:(MTLFunctionConstantValues *)values error:(NSError **)error {\n",
                " return [self nb_newFunctionWithName:name constantValues:values zeroRest:NO error:error];\n",
                "}\n"
            ),
            concat!(
                "- (id<MTLFunction>)newFunctionWithName:(NSString *)name constantValues:(MTLFunctionConstantValues *)values error:(NSError **)error {\n",
                " return [self nb_newFunctionWithName:name constantValues:values zeroRest:NO error:error];\n",
                "}\n",
                "// OneiOS (oneios-tool ios metal-stage-edit): the form with a pipeline library, which CMImaging's FigMetalContext asks for\n",
                "// every camera pipeline (unanswered: \"function is nil\"). The library holds compiled pipelines; this runtime compiles its\n",
                "// own, so the function is the one without it.\n",
                "- (id<MTLFunction>)newFunctionWithName:(NSString *)name constantValues:(MTLFunctionConstantValues *)values pipelineLibrary:(id)library\n",
                "                                 error:(NSError **)error {\n",
                " (void)library;return [self newFunctionWithName:name constantValues:values error:error];\n",
                "}\n",
                "- (void)newFunctionWithName:(NSString *)name constantValues:(MTLFunctionConstantValues *)values pipelineLibrary:(id)library\n",
                "          completionHandler:(void (^)(id<MTLFunction>,NSError *))handler {\n",
                " (void)library;NSError *error=nil;id<MTLFunction> function=[self newFunctionWithName:name constantValues:values error:&error];\n",
                " if(handler)handler(function,error);\n",
                "}\n"
            )
            .into(),
            "NBLibrary answers newFunctionWithName:constantValues:pipelineLibrary:error: (CMImaging's FigMetalContext)",
        ),
        (
            concat!(
                " // Metal builds a kernel that reads a constant nobody set; the runtime refuses it: once more with those constants zero.\n",
                " if(!handle) {\n",
                "  NBFunction *rebuilt=zeroRestFunction((NBFunction *)d.computeFunction);\n"
            ),
            concat!(
                " // Metal builds a kernel that reads a constant nobody set; the runtime refuses it: once more with those constants zero.\n",
                " // OneiOS (oneios-tool ios metal-stage-edit; Droid-VM/NativeMetal 3c46b5e, MIT): the rebuilt function lives to the end of\n",
                " // the call, as the reflection below reads its handle: held in the block alone, ARC freed it with the block and the\n",
                " // reflection read a released function (cameracaptured's CCPortrait kernels: SIGSEGV at 0 in\n",
                " // nmb_compute_pipeline_reflection during its precompilation, every boot).\n",
                " NBFunction *rebuilt=nil;\n",
                " if(!handle) {\n",
                "  rebuilt=zeroRestFunction((NBFunction *)d.computeFunction);\n"
            )
            .into(),
            "a compute pipeline rebuilt with its unset constants zero keeps its function until the reflection is read (NativeMetal 3c46b5e: cameracaptured's crash)",
        ),
        (
            "- (void)memoryBarrierWithScope:(MTLBarrierScope)s {(void)s;}\n@end\n",
            concat!(
                "// OneiOS (oneios-tool ios metal-stage-edit): forward intra-encoder memory barriers to the rt bridge\n",
                "// (weak so the 624bab3 bridge still links unchanged). Without this, compute dispatches and render-pass\n",
                "// attachment feedback reads after the first feedback_moves never called memory_barrier().\n",
                "extern \"C\" bool nmb_encoder_memory_barrier(NmbEncoder *) __attribute__((weak));\n",
                "- (void)memoryBarrierWithScope:(MTLBarrierScope)s {(void)s;if(nmb_encoder_memory_barrier)ENCODE([self check:nmb_encoder_memory_barrier(self.handle) what:\"memoryBarrier\"]);}\n",
                "- (void)memoryBarrierWithResources:(const id<MTLResource> __unsafe_unretained [])r count:(NSUInteger)n {(void)r;(void)n;if(nmb_encoder_memory_barrier)ENCODE([self check:nmb_encoder_memory_barrier(self.handle) what:\"memoryBarrierWithResources\"]);}\n",
                "- (uint64_t)globalTraceObjectID {return (uint64_t)(uintptr_t)self;}\n",
                "@end\n"
            )
            .into(),
            "NBComputeEncoder forwards memoryBarrierWithScope:/memoryBarrierWithResources:count: to rt and answers globalTraceObjectID",
        ),
        (
            "- (void)updateFence:(id<MTLFence>)fence afterStages:(MTLRenderStages)stages {[self fence:fence stages:stages update:true];}\n- (void)waitForFence:(id<MTLFence>)fence beforeStages:(MTLRenderStages)stages {[self fence:fence stages:stages update:false];}\n@end\n",
            concat!(
                "- (void)updateFence:(id<MTLFence>)fence afterStages:(MTLRenderStages)stages {[self fence:fence stages:stages update:true];}\n",
                "- (void)waitForFence:(id<MTLFence>)fence beforeStages:(MTLRenderStages)stages {[self fence:fence stages:stages update:false];}\n",
                "// OneiOS (oneios-tool ios metal-stage-edit): a barrier on the render targets alone (textureBarrier, or a scope of\n",
                "// MTLBarrierScopeRenderTargets only: 1 << 2, the enum is not in iOS's SDK) is the rt bridge's texture barrier (attachment\n",
                "// writes before later reads in the pass), not the full memory barrier; weak, and the full one where the bridge has none\n",
                "// (the 624bab3 bridge and an rt bridge before it). An empty scope is no barrier. A scope with buffers or textures, and\n",
                "// memoryBarrierWithResources: (its resources may be buffers or textures), stay the full memory barrier.\n",
                "extern \"C\" bool nmb_encoder_texture_barrier(NmbEncoder *) __attribute__((weak));\n",
                "static bool (*nbRenderTargetBarrier())(NmbEncoder *) {return nmb_encoder_texture_barrier?nmb_encoder_texture_barrier:nmb_encoder_memory_barrier;}\n",
                "- (void)memoryBarrierWithScope:(MTLBarrierScope)s afterStages:(MTLRenderStages)a beforeStages:(MTLRenderStages)b {(void)a;(void)b;if(!s)return;",
                "if((s&~(MTLBarrierScope)4)==0){bool (*f)(NmbEncoder *)=nbRenderTargetBarrier();if(f)ENCODE([self check:f(self.handle) what:\"memoryBarrier(renderTargets)\"]);return;}",
                "if(nmb_encoder_memory_barrier)ENCODE([self check:nmb_encoder_memory_barrier(self.handle) what:\"memoryBarrier\"]);}\n",
                "- (void)memoryBarrierWithResources:(const id<MTLResource> __unsafe_unretained [])r count:(NSUInteger)n afterStages:(MTLRenderStages)a beforeStages:(MTLRenderStages)b {(void)r;(void)n;(void)a;(void)b;if(nmb_encoder_memory_barrier)ENCODE([self check:nmb_encoder_memory_barrier(self.handle) what:\"memoryBarrierWithResources\"]);}\n",
                "- (void)textureBarrier {bool (*f)(NmbEncoder *)=nbRenderTargetBarrier();if(f)ENCODE([self check:f(self.handle) what:\"textureBarrier\"]);}\n",
                "@end\n"
            )
            .into(),
            "NBRenderEncoder forwards memoryBarrierWithScope:, memoryBarrierWithResources:count:, and textureBarrier to rt (render targets alone: nmb_encoder_texture_barrier, weak, else the full barrier)",
        ),
        (
            ENCODE_PRIORITY_UPSTREAM,
            ENCODE_PRIORITY_ONEIOS.into(),
            "the encode thread keeps the user-interactive QoS in the render server too (fixed priority only with /private/var/ngpu/debug/encode-priority): backboardd's at SCHED_RR 54 hit XNU's 1 s fixed-priority spin fail-safe",
        ),
        (
            "  dispatch_source_t timer=dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER,0,0,dispatch_get_global_queue(QOS_CLASS_UTILITY,0));\n",
            "  // OneiOS (NativeMetal 0002): retain the idle memory trim timer statically so ARC does not cancel it when dispatch_once returns.\n  static dispatch_source_t timer=dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER,0,0,dispatch_get_global_queue(QOS_CLASS_UTILITY,0));\n".into(),
            "watchIdleMemory keeps its dispatch timer alive under ARC (idle trim runs instead of cancelling immediately)",
        ),
        (
            "static bool textureDescriptor(MTLTextureDescriptor *d,NmbTextureDescriptor *out) {\n",
            [concat!(
                "// OneiOS (NativeMetal 0003, Droid-VM/macOS-DroidVM 4f77b11 / NativeMetal 43f78ae): two-plane YCbCr video/camera surfaces\n",
                "// in backboardd are counted in use only while a command buffer reads them (commit -> finish) instead of for the texture's life.\n",
                "static bool dvmBlockFormat(MTLPixelFormat format, NSUInteger &bytes, NSUInteger &width, NSUInteger &height);\n",
                "// OneiOS: weak rt bridge entry points forwarding MTLTextureDescriptor.swizzle (RenderBox sets swizzle on icons, masks,\n",
                "// glyphs, and ASTC assets). Weak so the legacy 624bab3 bridge still links unchanged.\n",
                "extern \"C\" NmbTexture *nmb_texture_new_swizzle(NmbDevice *,const struct NmbTextureDescriptor *,uint32_t) __attribute__((weak));\n",
                "extern \"C\" NmbTexture *nmb_texture_new_on_buffer_swizzle(NmbBuffer *,const struct NmbTextureDescriptor *,uint64_t,uint64_t,bool,uint32_t) __attribute__((weak));\n",
                "extern \"C\" NmbTexture *nmb_texture_new_on_surface_swizzle(NmbBuffer *,const struct NmbTextureDescriptor *,uint64_t,uint64_t,uint32_t,uint64_t,uint64_t,uint64_t,uint64_t,uint64_t,uint32_t) __attribute__((weak));\n",
                "extern \"C\" NmbTexture *nmb_texture_new_linear_swizzle(NmbBuffer *,const struct NmbTextureDescriptor *,uint64_t,uint64_t,uint64_t,uint32_t) __attribute__((weak));\n",
                "extern \"C\" NmbTexture *nmb_heap_new_texture_swizzle(const NmbHeap *,const struct NmbTextureDescriptor *,uint64_t,uint32_t) __attribute__((weak));\n",
                "static uint32_t nbSwizzleWord(MTLTextureDescriptor *d) {\n",
                " if(!d)return 0;\n",
                " const MTLTextureSwizzleChannels s=d.swizzle;\n",
                " if(s.red==MTLTextureSwizzleRed && s.green==MTLTextureSwizzleGreen && s.blue==MTLTextureSwizzleBlue && s.alpha==MTLTextureSwizzleAlpha)return 0;\n",
                " return (uint32_t)s.red|((uint32_t)s.green<<8)|((uint32_t)s.blue<<16)|((uint32_t)s.alpha<<24);\n",
                "}\n",
                "static uint64_t nbRegionRows(uint64_t format,NSUInteger height) {\n",
                " NSUInteger b=0,bw=1,bh=1;\n",
                " if(dvmBlockFormat((MTLPixelFormat)format,b,bw,bh) && bh>1)return ((uint64_t)height+bh-1)/bh;\n",
                " return (uint64_t)height;\n",
                "}\n",
                "@interface NBTexture ()\n",
                "@property(nonatomic) BOOL commandUse;\n",
                "- (NBBuffer *)surfaceImport;   // the surface's import (the texture's buffer, which -buffer hides for a surface)\n",
                "@end\n"
            ),
            SURFACE_USE_ONEIOS,
            "static bool textureDescriptor(MTLTextureDescriptor *d,NmbTextureDescriptor *out) {\n",
            ]
            .concat(),
            "NBTexture commandUse helpers (YCbCr and GPU-written surfaces, the surface use line), MTLTextureDescriptor.swizzle weak forwarding, and block-row region helper",
        ),
        (
            "@property(nonatomic) IOSurfaceRef importedSurface;\n@end\n",
            concat!(
                "@property(nonatomic) IOSurfaceRef importedSurface;\n",
                "// OneiOS: this process's GPU has written the surface (a render target, a blit's destination, a shader write), so it is\n",
                "// one the process makes and reuses itself: its textures count it in use only while a command buffer uses it.\n",
                "@property(atomic) BOOL gpuWritten;\n",
                "@end\n"
            )
            .into(),
            "a surface import says whether this process's GPU has written its surface (gpuWritten)",
        ),
        (
            "static void watchIdleMemory() {\n",
            [
                "static void nbSurfaceUseReport();   // OneiOS: the render server's surface use line, every 10 s (below)\n",
                FREE_TRIM_ONEIOS,
                OWN_CALLS_ONEIOS,
                "static void watchIdleMemory() {\n",
            ]
            .concat(),
            "declare the surface use line's report for the idle timer, and the GPU pool's tight word from the guest's free memory (oneios-gpu-free-trim-mib=, rt 0073), and the own kernel calls line's counters",
        ),
        (
            "  dispatch_source_set_event_handler(timer,^{if(gDevice)gTrimmedBlocks+=nmb_device_trim_memory(gDevice,2000);});\n",
            concat!(
                "  dispatch_source_set_event_handler(timer,^{\n",
                "   if(gDevice)gTrimmedBlocks+=nmb_device_trim_memory(gDevice,2000);\n",
                "   // OneiOS: held surface imports whose surface only the import still retains go every tick too. They went only at the next\n",
                "   // import, a command buffer's completion or memory pressure, so a process whose GPU work stopped kept them wired: cameracaptured\n",
                "   // held 44 imports (408 MiB, GH sbuf 408M, oneios-gpu-kinds wired IOSurface 408 MiB) for minutes after the Camera closed (zm111).\n",
                "   trimHeldImports(false);\n",
                "   nbFreeTrimTick();   // OneiOS: the GPU pool tight while the guest's free memory is low (rt 0073)\n",
                "   static unsigned tick;if(++tick%5==0)nbSurfaceUseReport();   // OneiOS: every 10 s, when a figure moved\n",
                "   static unsigned own;if(++own%15==0)nbOwnCallsReport();   // OneiOS: every 30 s, when a count moved\n",
                "  });\n"
            )
            .into(),
            "the idle timer lets held surface imports whose surface is gone go every tick, and says the surface use line every fifth tick (10 s) and the own kernel calls line every fifteenth (30 s)",
        ),
        (
            " uint32_t in[4]={0x4e544e4cu,0x7200+10};",
            " gOneiosOwnCalls[0].fetch_add(1,std::memory_order_relaxed);   // OneiOS: the own kernel calls line\n uint32_t in[4]={0x4e544e4cu,0x7200+10};".into(),
            "a display hold's call counted for the own kernel calls line",
        ),
        (
            " in.magic=0x4e544e4cu;in.method=0x7200+11;",
            " gOneiosOwnCalls[1].fetch_add(1,std::memory_order_relaxed);   // OneiOS: the own kernel calls line\n in.magic=0x4e544e4cu;in.method=0x7200+11;".into(),
            "a surface ticket's call counted for the own kernel calls line",
        ),
        (
            " if(queue)dispatch_async(queue,run);else run();\n",
            " if(queue){gOneiosOwnCalls[2].fetch_add(1,std::memory_order_relaxed);dispatch_async(queue,run);}else run();   // OneiOS: counted\n".into(),
            "a completion handler hop to the client's completion queue counted for the own kernel calls line",
        ),
        (
            " dispatch_async(queue,^{for(MTLCommandBufferHandler block in handlers)block((id<MTLCommandBuffer>)self);});\n",
            " gOneiosOwnCalls[2].fetch_add(1,std::memory_order_relaxed);   // OneiOS: the own kernel calls line\n dispatch_async(queue,^{for(MTLCommandBufferHandler block in handlers)block((id<MTLCommandBuffer>)self);});\n".into(),
            "an early completion hop counted for the own kernel calls line",
        ),
        (
            "- (BOOL)isFramebufferOnly {return _descriptor.framebuffer_only!=0;}\n",
            concat!(
                "- (BOOL)isFramebufferOnly {return _descriptor.framebuffer_only!=0;}\n",
                "- (BOOL)isCompressed {NSUInteger b=0,w=0,h=0;return _pvrtc!=0 || dvmBlockFormat((MTLPixelFormat)_descriptor.format,b,w,h);}\n",
                "- (NBBuffer *)surfaceImport {return _surface?_buffer:nil;}\n"
            )
            .into(),
            "NBTexture answers isCompressed (cameracaptured) and its surface's import (surfaceImport)",
        ),
        (
            " if(_surface){view.surface=(IOSurfaceRef)CFRetain(_surface);[view countUse];}\n",
            " if(_surface && _commandUse){view.surface=(IOSurfaceRef)CFRetain(_surface);view.commandUse=YES;}\n else if(_surface){view.surface=(IOSurfaceRef)CFRetain(_surface);[view countUse];}\n".into(),
            "NBTexture views inherit commandUse for two-plane YCbCr surfaces",
        ),
        (
            "- (NSInteger)patchControlPointCount {return _handle?(NSInteger)nmb_function_patch_control_point_count(_handle):0;}\n",
            concat!(
                "- (NSInteger)patchControlPointCount {return _handle?(NSInteger)nmb_function_patch_control_point_count(_handle):0;}\n",
                "- (id)returnType {return nil;}\n",
                "- (NSArray *)arguments {return @[];}\n"
            )
            .into(),
            "NBFunction answers returnType and arguments (cameracaptured)",
        ),
        (
            "@property(nonatomic,strong) NSMutableSet *surfaces;\n",
            concat!(
                "@property(nonatomic,strong) NSMutableArray *completionWaiters;\n",
                "@property(nonatomic) BOOL completionDelivered;\n",
                "@property(nonatomic,strong) NSMutableSet *surfaces;\n",
                "@property(nonatomic,strong) NSMutableArray *surfacesInUse;\n"
            )
            .into(),
            "NBCommandBuffer completionWaiters (async waits) and surfacesInUse (commandUse surfaces)",
        ),
        (
            "- (void)addCompletedHandler:(MTLCommandBufferHandler)block {if(block)@synchronized(self){[_completedHandlers addObject:[block copy]];}}\n",
            concat!(
                "- (void)addCompletedHandler:(MTLCommandBufferHandler)block {if(block)@synchronized(self){[_completedHandlers addObject:[block copy]];}}\n",
                "// OneiOS (NativeMetal 689d937): Swift async `await commandBuffer.completed()` resumes after completion handlers.\n",
                "- (void)__waitUntilCompletedAsync:(MTLCommandBufferHandler)block {\n",
                " if(!block)return;\n",
                " @synchronized(self){\n",
                "  if(!_completionDelivered){\n",
                "   if(!_completionWaiters)_completionWaiters=[NSMutableArray array];\n",
                "   [_completionWaiters addObject:[block copy]];return;\n",
                "  }\n",
                " }\n",
                " block((id<MTLCommandBuffer>)self);\n",
                "}\n"
            )
            .into(),
            "NBCommandBuffer implements __waitUntilCompletedAsync: (NativeMetal 689d937)",
        ),
        (
            " flushSurfaces(_surfaces);\n // Actual GPU completion (or a local refusal that never submitted) is the\n // release point. A retained completed command must not pin every old frame.\n [_surfaces removeAllObjects];",
            concat!(
                " flushSurfaces(_surfaces);\n",
                " // Actual GPU completion (or a local refusal that never submitted) is the\n",
                " // release point. A retained completed command must not pin every old frame.\n",
                " for(NBTexture *texture in _surfacesInUse)IOSurfaceDecrementUseCount(texture.surface);\n",
                " _surfacesInUse=nil;\n",
                " [_surfaces removeAllObjects];"
            )
            .into(),
            "NBCommandBuffer finish decrements IOSurface use count of commandUse surfaces",
        ),
        (
            "  for(MTLCommandBufferHandler block in completedHandlers)block((id<MTLCommandBuffer>)self);\n",
            concat!(
                "  for(MTLCommandBufferHandler block in completedHandlers)block((id<MTLCommandBuffer>)self);\n",
                "  NSArray *waiters;\n",
                "  @synchronized(self){self->_completionDelivered=YES;waiters=self->_completionWaiters;self->_completionWaiters=nil;}\n",
                "  for(MTLCommandBufferHandler block in waiters)block((id<MTLCommandBuffer>)self);\n"
            )
            .into(),
            "NBCommandBuffer finish resumes __waitUntilCompletedAsync: waiters",
        ),
        (
            " self.committedUs=nowUs();\n",
            concat!(
                " self.committedUs=nowUs();\n",
                " // OneiOS: the textures of surfaces this process's GPU writes are counted by command from this commit on\n",
                " NSArray *givenBack=nbSurfacesWrittenAtCommit(_surfaces,_writtenSurfaces);\n",
                " for(NBTexture *texture in _surfaces)\n",
                "  if(texture.commandUse && texture.surface) {\n",
                "   if(!_surfacesInUse)_surfacesInUse=[NSMutableArray array];\n",
                "   IOSurfaceIncrementUseCount(texture.surface);[_surfacesInUse addObject:texture];\n",
                "  }\n",
                " // their lifetime counts go once this command buffer's own are taken: the surface stays in use, without a gap, until it\n",
                " // completes (and with it the earlier work of its queue that the lifetime count covered)\n",
                " for(NBTexture *texture in givenBack)IOSurfaceDecrementUseCount(texture.surface);\n"
            )
            .into(),
            "NBCommandBuffer commit increments IOSurface use count of commandUse surfaces (GPU-written ones among them)",
        ),
        (
            "- (NSUInteger)iosurfaceReadOnlyTextureAlignmentBytes {\n return ((NSUInteger (*)(id,SEL,NSUInteger))objc_msgSend)(self,sel_registerName(\"minimumLinearTextureAlignmentForPixelFormat:\"),MTLPixelFormatRGBA16Float);\n}\n",
            concat!(
                "// OneiOS (NativeMetal c35508d): match iosurfaceTextureAlignmentBytes (16) instead of RGBA16Float's linear alignment (128),\n",
                "// so Core Animation accepts 64-byte-aligned IOSurface layers.\n",
                "- (NSUInteger)iosurfaceReadOnlyTextureAlignmentBytes {\n",
                " return ((NSUInteger (*)(id,SEL))objc_msgSend)(self,sel_registerName(\"iosurfaceTextureAlignmentBytes\"));\n",
                "}\n"
            )
            .into(),
            "iosurfaceReadOnlyTextureAlignmentBytes answers iosurfaceTextureAlignmentBytes (16, NativeMetal c35508d)",
        ),
        (
            " gSurfaceTextures++;texture.surface=(IOSurfaceRef)CFRetain(surface);[texture countUse];return (id<MTLTexture>)texture;\n",
            concat!(
                " if(surfaceUseByCommand(surface,buffer)) {\n",
                "  if(gSurfacesByCommand++<4)NBLOG(@\"native-metal: surface texture %lux%lu format %lu over a %c%c%c%c surface: in use while a command buffer reads it\",\n",
                "   (unsigned long)d.width,(unsigned long)d.height,(unsigned long)d.pixelFormat,(char)(IOSurfaceGetPixelFormat(surface)>>24),\n",
                "   (char)(IOSurfaceGetPixelFormat(surface)>>16),(char)(IOSurfaceGetPixelFormat(surface)>>8),(char)IOSurfaceGetPixelFormat(surface));\n",
                "  gSurfaceTextures++;texture.surface=(IOSurfaceRef)CFRetain(surface);texture.commandUse=YES;return (id<MTLTexture>)texture;\n",
                " }\n",
                " gSurfaceTextures++;texture.surface=(IOSurfaceRef)CFRetain(surface);[texture countUse];return (id<MTLTexture>)texture;\n"
            )
            .into(),
            "two-plane YCbCr IOSurface textures in backboardd use commandUse instead of lifetime IOSurfaceIncrementUseCount",
        ),
        (
            "#define NBLOG(...) do{NSString *nbText=[NSString stringWithFormat:__VA_ARGS__];os_log(OS_LOG_DEFAULT,\"%{public}s\",nbText.UTF8String?:\"?\");\\\n noteProblem(nbText);\\\n if(logToStderr())fprintf(stderr,\"%s: %.140s\\n\",getprogname(),nbText.UTF8String?:\"?\");}while(0)\n",
            "#define NBLOG(...) do{if(!tQuietProblems){NSString *nbText=[NSString stringWithFormat:__VA_ARGS__];os_log(OS_LOG_DEFAULT,\"%{public}s\",nbText.UTF8String?:\"?\");\\\n noteProblem(nbText);\\\n if(logToStderr())fprintf(stderr,\"%s: %.140s\\n\",getprogname(),nbText.UTF8String?:\"?\");}else{gProblems++;}}while(0)\n"
                .into(),
            "NBLOG honors tQuietProblems so background shader priming does not flood ioslog with expected refusals",
        ),
        (
            " const uint64_t length=(r.size.depth>1?image*(r.size.depth-1):0)+row*r.size.height;\n if(gLogTextures && textureLogTurn())",
            " const uint64_t length=(r.size.depth>1?(uint64_t)image*(r.size.depth-1):0)+(uint64_t)row*nbRegionRows(_descriptor.format,r.size.height);\n if(gLogTextures && textureLogTurn())"
                .into(),
            "replaceRegion computes block-row length for ASTC/compressed textures instead of 4x oversized texel height",
        ),
        (
            "- (void)replaceRegion:(MTLRegion)r mipmapLevel:(NSUInteger)level withBytes:(const void *)bytes bytesPerRow:(NSUInteger)row {\n [self replaceRegion:r mipmapLevel:level slice:0 withBytes:bytes bytesPerRow:row bytesPerImage:row*r.size.height];\n}\n",
            "- (void)replaceRegion:(MTLRegion)r mipmapLevel:(NSUInteger)level withBytes:(const void *)bytes bytesPerRow:(NSUInteger)row {\n [self replaceRegion:r mipmapLevel:level slice:0 withBytes:bytes bytesPerRow:row bytesPerImage:(NSUInteger)((uint64_t)row*nbRegionRows(_descriptor.format,r.size.height))];\n}\n"
                .into(),
            "2D replaceRegion computes block-row bytesPerImage for ASTC/compressed textures",
        ),
        (
            " const uint64_t length=(r.size.depth>1?image*(r.size.depth-1):0)+row*r.size.height;\n if(!nmb_texture_get_bytes(",
            " const uint64_t length=(r.size.depth>1?(uint64_t)image*(r.size.depth-1):0)+(uint64_t)row*nbRegionRows(_descriptor.format,r.size.height);\n if(!nmb_texture_get_bytes("
                .into(),
            "getBytes computes block-row length for ASTC/compressed textures instead of 4x oversized texel height",
        ),
        (
            "- (void)getBytes:(void *)bytes bytesPerRow:(NSUInteger)row fromRegion:(MTLRegion)r mipmapLevel:(NSUInteger)level {\n [self getBytes:bytes bytesPerRow:row bytesPerImage:row*r.size.height fromRegion:r mipmapLevel:level slice:0];\n}\n",
            "- (void)getBytes:(void *)bytes bytesPerRow:(NSUInteger)row fromRegion:(MTLRegion)r mipmapLevel:(NSUInteger)level {\n [self getBytes:bytes bytesPerRow:row bytesPerImage:(NSUInteger)((uint64_t)row*nbRegionRows(_descriptor.format,r.size.height)) fromRegion:r mipmapLevel:level slice:0];\n}\n"
                .into(),
            "2D getBytes computes block-row bytesPerImage for ASTC/compressed textures",
        ),
        (
            " NmbTexture *handle=nmb_texture_new_on_buffer(buffer.handle,&descriptor,offset,row,surface);\n",
            " const uint32_t sw=nbSwizzleWord(d);\n NmbTexture *handle=(sw && nmb_texture_new_on_buffer_swizzle)?nmb_texture_new_on_buffer_swizzle(buffer.handle,&descriptor,offset,row,surface,sw):nmb_texture_new_on_buffer(buffer.handle,&descriptor,offset,row,surface);\n"
                .into(),
            "textureOnBuffer forwards MTLTextureDescriptor.swizzle to rt",
        ),
        (
            " NmbTexture *handle=nmb_texture_new_on_surface(buffer.handle,&descriptor,offset,row,IOSurfaceGetPixelFormat(surface),plane,\n  IOSurfaceGetWidth(surface),IOSurfaceGetHeight(surface),chromaOffset,chromaRow);\n",
            " const uint32_t sw=nbSwizzleWord(d);\n NmbTexture *handle=(sw && nmb_texture_new_on_surface_swizzle)?nmb_texture_new_on_surface_swizzle(buffer.handle,&descriptor,offset,row,IOSurfaceGetPixelFormat(surface),plane,IOSurfaceGetWidth(surface),IOSurfaceGetHeight(surface),chromaOffset,chromaRow,sw):nmb_texture_new_on_surface(buffer.handle,&descriptor,offset,row,IOSurfaceGetPixelFormat(surface),plane,IOSurfaceGetWidth(surface),IOSurfaceGetHeight(surface),chromaOffset,chromaRow);\n"
                .into(),
            "textureOnSurface forwards MTLTextureDescriptor.swizzle to rt",
        ),
        (
            " NmbTexture *handle=nmb_texture_new_linear(self.handle,&descriptor,offset,row,image);\n",
            " const uint32_t sw=nbSwizzleWord(d);\n NmbTexture *handle=(sw && nmb_texture_new_linear_swizzle)?nmb_texture_new_linear_swizzle(self.handle,&descriptor,offset,row,image,sw):nmb_texture_new_linear(self.handle,&descriptor,offset,row,image);\n"
                .into(),
            "newLinearTextureWithDescriptor forwards MTLTextureDescriptor.swizzle to rt",
        ),
        (
            " NmbTexture *handle=nmb_heap_new_texture(_handle,&descriptor,offset);\n",
            " const uint32_t sw=nbSwizzleWord(d);\n NmbTexture *handle=(sw && nmb_heap_new_texture_swizzle)?nmb_heap_new_texture_swizzle(_handle,&descriptor,offset,sw):nmb_heap_new_texture(_handle,&descriptor,offset);\n"
                .into(),
            "NBHeap textureWithDescriptor forwards MTLTextureDescriptor.swizzle to rt",
        ),
        (
            "  handle=nmb_texture_new(gDevice,&descriptor);\n",
            "  handle=(sw && nmb_texture_new_swizzle)?nmb_texture_new_swizzle(gDevice,&descriptor,sw):nmb_texture_new(gDevice,&descriptor);\n"
                .into(),
            "NBHeap fallback texture creation forwards MTLTextureDescriptor.swizzle to rt",
        ),
        (
            " NmbTexture *handle=nmb_texture_new(gDevice,&descriptor);noteFormat((uint32_t)descriptor.format,handle!=nullptr);\n",
            " const uint32_t sw=nbSwizzleWord(d);\n NmbTexture *handle=(sw && nmb_texture_new_swizzle)?nmb_texture_new_swizzle(gDevice,&descriptor,sw):nmb_texture_new(gDevice,&descriptor);noteFormat((uint32_t)descriptor.format,handle!=nullptr);\n"
                .into(),
            "newTextureWithDescriptor forwards MTLTextureDescriptor.swizzle to rt",
        ),
        (
            "static std::string gLoaderPath;   // the Turnip library the runtime loaded (its own handle is local to it)\n",
            "static std::string gLoaderPath;   // the Turnip library the runtime loaded (its own handle is local to it)\nstatic std::string gCacheDir;     // the shader-cache directory the device opened in (prewarm2.log)\n"
                .into(),
            "record the opened shader-cache directory in gCacheDir for prewarm2.log",
        ),
        (
            concat!(
                "@property(nonatomic) size_t length;\n",
                "- (id<MTLFunction>)nb_newFunctionWithName:(NSString *)name constantValues:(MTLFunctionConstantValues *)values zeroRest:(BOOL)zeroRest\n",
                "                                    error:(NSError **)error;\n",
                "@end\n",
                "@interface NBFunction : NBObject\n",
                "@property(nonatomic) NmbFunction *handle;\n",
                "@property(nonatomic,copy) NSString *name;\n"
            ),
            concat!(
                "@property(nonatomic) size_t length;\n",
                "@property(nonatomic) std::string contentPrint;\n",
                "- (id<MTLFunction>)nb_newFunctionWithName:(NSString *)name constantValues:(MTLFunctionConstantValues *)values zeroRest:(BOOL)zeroRest\n",
                "                                    error:(NSError **)error;\n",
                "@end\n",
                "@interface NBFunction : NBObject\n",
                "@property(nonatomic) NmbFunction *handle;\n",
                "@property(nonatomic,copy) NSString *name;\n",
                "@property(nonatomic,copy) NSString *sourceName;\n"
            )
            .into(),
            "NBLibrary caches contentPrint and NBFunction keeps sourceName for SOURCE@SPECIALIZED prewarm keys",
        ),
        (
            concat!(
                " NBFunction *function=[NBFunction new];function.handle=handle;function.name=name;function.functionType=(MTLFunctionType)nmb_function_type(handle);\n",
                " function.constantsText=text;function.library=self;function.constantValues=snapshot;if(error)*error=nil;return (id<MTLFunction>)function;\n"
            ),
            concat!(
                " NBFunction *function=[NBFunction new];function.handle=handle;function.name=name;function.sourceName=name;function.functionType=(MTLFunctionType)nmb_function_type(handle);\n",
                " function.constantsText=text;function.library=self;function.constantValues=snapshot;if(error)*error=nil;return (id<MTLFunction>)function;\n"
            )
            .into(),
            "nb_newFunctionWithName: sets NBFunction.sourceName",
        ),
        (
            concat!(
                " NBFunction *function=[NBFunction new];function.handle=handle;function.name=name;function.functionType=(MTLFunctionType)nmb_function_type(handle);\n",
                " function.library=self;return (id<MTLFunction>)function;\n"
            ),
            concat!(
                " NBFunction *function=[NBFunction new];function.handle=handle;function.name=name;function.sourceName=name;function.functionType=(MTLFunctionType)nmb_function_type(handle);\n",
                " function.library=self;return (id<MTLFunction>)function;\n"
            )
            .into(),
            "newFunctionWithName: sets NBFunction.sourceName",
        ),
        (
            concat!(
                " NBFunction *function=[NBFunction new];function.handle=handle;function.name=name;function.functionType=(MTLFunctionType)nmb_function_type(handle);\n",
                " return (id<MTLFunction>)function;\n"
            ),
            concat!(
                " NBFunction *function=[NBFunction new];function.handle=handle;function.name=name;function.sourceName=name;function.functionType=(MTLFunctionType)nmb_function_type(handle);\n",
                " return (id<MTLFunction>)function;\n"
            )
            .into(),
            "nb_newFunctionWithZeroConstants: sets NBFunction.sourceName",
        ),
        (
            concat!(
                "- (id<MTLRenderPipelineState>)newRenderPipelineStateWithDescriptor:(MTLRenderPipelineDescriptor *)d options:(MTLPipelineOption)options\n",
                "                                                        reflection:(MTLAutoreleasedRenderPipelineReflection *)reflection error:(NSError **)error {\n",
                " if(reflection)*reflection=nil;\n",
                " auto *p=new NBRenderDescriptor();\n"
            ),
            concat!(
                "- (id<MTLRenderPipelineState>)newRenderPipelineStateWithDescriptor:(MTLRenderPipelineDescriptor *)d options:(MTLPipelineOption)options\n",
                "                                                        reflection:(MTLAutoreleasedRenderPipelineReflection *)reflection error:(NSError **)error {\n",
                " if(reflection)*reflection=nil;\n",
                " // OneiOS: opt-in kept render pipeline states (oneios-prewarm=1) and async binary-archive compile (oneios-prewarm-archive=1).\n",
                " id oneiosKeptState(MTLRenderPipelineDescriptor *,MTLPipelineOption);\n",
                " if(!reflection)if(id kept=oneiosKeptState(d,options)){if(error)*error=nil;return (id<MTLRenderPipelineState>)kept;}\n",
                " auto *p=new NBRenderDescriptor();\n"
            )
            .into(),
            "newRenderPipelineStateWithDescriptor: checks opt-in oneiosKeptState before compiling",
        ),
        (
            concat!(
                " NBRenderPipeline *state=[NBRenderPipeline new];state.handle=handle;state.stateFormat=(uint32_t)d.colorAttachments[0].pixelFormat;gPipelines++;if(error)*error=nil;\n",
                " if(dumpDescribes())state.dumpInfo=renderDumpInfo(d);\n",
                " return (id<MTLRenderPipelineState>)state;\n"
            ),
            concat!(
                " NBRenderPipeline *state=[NBRenderPipeline new];state.handle=handle;state.stateFormat=(uint32_t)d.colorAttachments[0].pixelFormat;gPipelines++;if(error)*error=nil;\n",
                " if(dumpDescribes())state.dumpInfo=renderDumpInfo(d);\n",
                " void oneiosKeepState(MTLRenderPipelineDescriptor *,id,bool);\n",
                " oneiosKeepState(d,state,!reflection);\n",
                " return (id<MTLRenderPipelineState>)state;\n"
            )
            .into(),
            "newRenderPipelineStateWithDescriptor: notifies oneiosKeepState (opt-in prewarm/archive + always-on shader cache proof line)",
        ),
        (
            " if(cache && logGpuOn()){gJournalPath=std::string(cache)+\"/pipelines.log\";gJournalBegan=nowUs();}\n",
            " if(cache && cache[0])gCacheDir=cache;\n if(cache && logGpuOn()){gJournalPath=std::string(cache)+\"/pipelines.log\";gJournalBegan=nowUs();}\n"
                .into(),
            "native_bridge_metal_open stores cache path in gCacheDir",
        ),
        (
            concat!(
                "#if defined(__arm64e__)\n",
                " if(!base){NBLOG(@\"native-metal: no _MTLDevice\");return nil;}\n",
                "#else\n",
                " if(!base || class_getInstanceSize(base)!=536){NBLOG(@\"native-metal: unexpected _MTLDevice ABI\");return nil;}\n",
                "#endif\n"
            ),
            concat!(
                " // OneiOS (oneios-tool ios metal-stage-edit, NoNameBuilder 6f875ea6): the dynamic subclass adds no instance variables\n",
                " // and reads none of the base's, so the guest's own _MTLDevice is the one to allocate with. 536 is iPadOS 17.7.11's;\n",
                " // iOS 16.5 20F66's is 528, and != 536 refused every 20F66 device silently. As on arm64e (iOS 27), only a missing class is refused.\n",
                " if(!base){NBLOG(@\"native-metal: no _MTLDevice\");return nil;}\n"
            )
            .into(),
            "accept the guest's _MTLDevice size on non-arm64e too (iOS 16.5 20F66 is 528 vs 536; zero effect on arm64e iOS 27)",
        ),
        (
            concat!(
                "extern \"C\" size_t native_bridge_metal_formats(char *out,size_t size) {\n",
                " std::lock_guard<std::mutex> lock(gProblemLock);\n",
                " return native_bridge_metal_formats_locked(out,size);\n",
                "}"
            ),
            concat!(
                "extern \"C\" size_t native_bridge_metal_formats(char *out,size_t size) {\n",
                " std::lock_guard<std::mutex> lock(gProblemLock);\n",
                " return native_bridge_metal_formats_locked(out,size);\n",
                "}\n",
                "\n",
                "// ---- OneiOS: opt-in render pipeline prewarm (oneios-prewarm=1), opt-in async binary-archive compile\n",
                "// ---- (oneios-prewarm-archive=1), and always-on once-per-boot shader-cache telemetry line.\n",
                "// Ported from YumikoHayamato/OneiOS 5da0d970 (0009), 6b8d8b4d (SOURCE@SPECIALIZED), d80d0198 + 72dc37cb (0011),\n",
                "// and 3d3e37f2 (0012); BOTH prewarm and prewarm-archive stay strictly OPT-IN (default OFF on S24 Ultra).\n",
                "#include <fstream>\n",
                "#include <sstream>\n",
                "#include <pwd.h>\n",
                "#if __has_include(\"OneiOSTurnipBuild.h\")\n",
                "#include \"OneiOSTurnipBuild.h\"\n",
                "#endif\n",
                "#ifndef ONEIOS_TURNIP_BUILD\n",
                "#define ONEIOS_TURNIP_BUILD \"\"\n",
                "#endif\n",
                "static bool oneiosPrewarmOn(void) {\n",
                " static const bool on=[](){const char *v=getenv(\"ONEIOS_PREWARM\");return v && !strcmp(v,\"1\") && isRenderServer();}();\n",
                " return on;\n",
                "}\n",
                "static bool oneiosArchiveOn(void) {\n",
                " static const bool on=[](){const char *v=getenv(\"ONEIOS_PREWARM_ARCHIVE\");return v && !strcmp(v,\"1\") && isRenderServer();}();\n",
                " return on;\n",
                "}\n",
                "static std::mutex &gKeptLock=*new std::mutex;\n",
                "static std::unordered_map<std::string,id> &gKept=*new std::unordered_map<std::string,id>;\n",
                "static std::unordered_set<std::string> &gRecorded=*new std::unordered_set<std::string>;\n",
                "static std::unordered_set<std::string> &gArchiveQueued=*new std::unordered_set<std::string>;\n",
                "static std::atomic<uint64_t> gKeptHits{0},gKeptMade{0},gLastAsked{0};\n",
                "static std::atomic<uint64_t> gArchiveAsks{0},gArchiveHits{0},gArchiveMade{0},gArchiveFailed{0},gArchiveFull{0};\n",
                "static std::atomic<bool> gPrewarmStarted{false};\n",
                "static thread_local bool tPrewarming;\n",
                "static size_t oneiosKeptMost(void) {\n",
                " static const size_t most=[](){const char *v=getenv(\"ONEIOS_PREWARM_MAX\");long n=v?atol(v):1024;return (size_t)(n>0 && n<16384?n:1024);}();\n",
                " return most;\n",
                "}\n",
                "static std::string oneiosLibraryPrint(NBLibrary *library) {\n",
                " if(!library || !library.bytes || !library.length)return std::string();\n",
                " if(!library.contentPrint.empty())return library.contentPrint;\n",
                " const uint8_t *b=library.bytes;const size_t n=library.length,edge=n<65536?n:65536;uint64_t h=1469598103934665603ull;\n",
                " for(size_t i=0;i<edge;i++)h=(h^b[i])*1099511628211ull;\n",
                " for(size_t i=n-edge;i<n;i++)h=(h^b[i])*1099511628211ull;\n",
                " char text[48];snprintf(text,sizeof text,\"%zu.%016llx\",n,(unsigned long long)h);\n",
                " library.contentPrint=text;\n",
                " return library.contentPrint;\n",
                "}\n",
                "static std::string oneiosSortedWords(const std::string &text) {\n",
                " std::istringstream in(text);std::vector<std::string> words;std::string word;while(in>>word)words.push_back(word);\n",
                " std::sort(words.begin(),words.end());std::string out;for(const std::string &w:words){if(!out.empty())out+=\" \";out+=w;}\n",
                " return out;\n",
                "}\n",
                "static std::string oneiosFnToken(NBFunction *f) {\n",
                " const char *s=f.sourceName.UTF8String,*n=f.name.UTF8String;\n",
                " if(!s || !*s)return n && *n?n:\"-\";\n",
                " std::string t=s;\n",
                " if(n && *n && strcmp(n,s)){t+=\"@\";t+=n;}\n",
                " return t;\n",
                "}\n",
                "static id<MTLFunction> oneiosPrewarmFunction(id<MTLLibrary> library,const std::string &token,MTLFunctionConstantValues *values) {\n",
                " NSError *e=nil;(void)e;\n",
                " const size_t at=token.find('@');\n",
                " if(at==std::string::npos)\n",
                "  return values?[library newFunctionWithName:[NSString stringWithUTF8String:token.c_str()] constantValues:values error:&e]\n",
                "               :[library newFunctionWithName:[NSString stringWithUTF8String:token.c_str()]];\n",
                " MTLFunctionDescriptor *fd=[MTLFunctionDescriptor new];\n",
                " fd.name=[NSString stringWithUTF8String:token.substr(0,at).c_str()];\n",
                " fd.specializedName=[NSString stringWithUTF8String:token.substr(at+1).c_str()];\n",
                " fd.constantValues=values;\n",
                " return [library newFunctionWithDescriptor:fd error:&e];\n",
                "}\n",
                "static std::string oneiosPrewarmLine(MTLRenderPipelineDescriptor *d,NBFunction *vf,NBFunction *ff,bool sorted=false) {\n",
                " char head[160];\n",
                " snprintf(head,sizeof head,\"R t=0 us=0 ok=1 samples=%lu topo=%lu ds=%lu/%lu label=\",(unsigned long)d.rasterSampleCount,(unsigned long)d.inputPrimitiveTopology,\n",
                "     (unsigned long)d.depthAttachmentPixelFormat,(unsigned long)d.stencilAttachmentPixelFormat);\n",
                " std::string line=head;line+=d.label.length?d.label.UTF8String:\"-\";\n",
                " for(unsigned i=0;i<8;i++) {\n",
                "  MTLRenderPipelineColorAttachmentDescriptor *a=d.colorAttachments[i];if(a.pixelFormat==MTLPixelFormatInvalid)continue;\n",
                "  snprintf(head,sizeof head,\" c%u=%lu:%lu:%d:%lu:%lu:%lu:%lu:%lu:%lu\",i,(unsigned long)a.pixelFormat,(unsigned long)a.writeMask,(int)a.blendingEnabled,\n",
                "      (unsigned long)a.sourceRGBBlendFactor,(unsigned long)a.destinationRGBBlendFactor,(unsigned long)a.rgbBlendOperation,(unsigned long)a.sourceAlphaBlendFactor,\n",
                "      (unsigned long)a.destinationAlphaBlendFactor,(unsigned long)a.alphaBlendOperation);\n",
                "  line+=head;\n",
                " }\n",
                " if(MTLVertexDescriptor *v=d.vertexDescriptor)for(unsigned i=0;i<31;i++) {\n",
                "  MTLVertexAttributeDescriptor *a=v.attributes[i];if(a.format==MTLVertexFormatInvalid)continue;\n",
                "  MTLVertexBufferLayoutDescriptor *l=v.layouts[a.bufferIndex<31?a.bufferIndex:0];\n",
                "  snprintf(head,sizeof head,\" a%u=%lu:%lu:%lu:%lu:%lu:%lu\",i,(unsigned long)a.format,(unsigned long)a.offset,(unsigned long)a.bufferIndex,(unsigned long)l.stride,\n",
                "      (unsigned long)l.stepFunction,(unsigned long)l.stepRate);\n",
                "  line+=head;\n",
                " }\n",
                " line+=\" | v \";line+=oneiosFnToken(vf);line+=\" \";line+=sorted?oneiosSortedWords(vf.constantsText):vf.constantsText;\n",
                " line+=\" | f \";line+=ff?oneiosFnToken(ff):std::string(\"-\");line+=\" \";line+=ff?(sorted?oneiosSortedWords(ff.constantsText):ff.constantsText):std::string();\n",
                " for(char &c:line)if(c=='\\n')c=' ';\n",
                " return line;\n",
                "}\n",
                "static std::string oneiosKeptKey(MTLRenderPipelineDescriptor *d,std::string *line) {\n",
                " NBFunction *vf=[(id)d.vertexFunction isKindOfClass:[NBFunction class]]?(NBFunction *)d.vertexFunction:nil;\n",
                " NBFunction *ff=[(id)d.fragmentFunction isKindOfClass:[NBFunction class]]?(NBFunction *)d.fragmentFunction:nil;\n",
                " if(!vf || (d.fragmentFunction && !ff))return std::string();\n",
                " if(d.vertexLinkedFunctions.functions.count || d.vertexLinkedFunctions.privateFunctions.count || d.fragmentLinkedFunctions.functions.count ||\n",
                "    d.fragmentLinkedFunctions.privateFunctions.count || d.vertexPreloadedLibraries.count || d.fragmentPreloadedLibraries.count)return std::string();\n",
                " if(d.maxTessellationFactor!=16 || d.tessellationPartitionMode!=MTLTessellationPartitionModePow2 || d.maxVertexAmplificationCount>1)return std::string();\n",
                " const std::string vp=oneiosLibraryPrint(vf.library),fp=ff?oneiosLibraryPrint(ff.library):std::string(\"-\");\n",
                " if(vp.empty() || fp.empty())return std::string();\n",
                " *line=oneiosPrewarmLine(d,vf,ff);\n",
                " const std::string key=oneiosPrewarmLine(d,vf,ff,true);\n",
                " char raster[96];\n",
                " snprintf(raster,sizeof raster,\" @%s/%s a2c=%d a2o=%d rast=%d icb=%d\",vp.c_str(),fp.c_str(),(int)d.alphaToCoverageEnabled,(int)d.alphaToOneEnabled,\n",
                "     (int)d.rasterizationEnabled,(int)d.supportIndirectCommandBuffers);\n",
                " return key+raster;\n",
                "}\n",
                "static std::string oneiosPrewarmPath(void) {\n",
                " static const std::string path=[](){\n",
                "  if(!gCacheDir.empty())return gCacheDir+\"/prewarm2.log\";\n",
                "  if(!gJournalPath.empty())return gJournalPath.substr(0,gJournalPath.rfind('/'))+\"/prewarm2.log\";\n",
                "  const passwd *user=getpwuid(getuid());\n",
                "  const std::string home=user && user->pw_dir && user->pw_dir[0]?user->pw_dir:\"/var/mobile\";\n",
                "  return home+\"/Library/Caches/com.apple.backboardd/m2v/prewarm2.log\";\n",
                " }();\n",
                " return path;\n",
                "}\n",
                "static void oneiosPrewarmRecord(const std::string &line) {\n",
                " static dispatch_queue_t queue=dispatch_queue_create(\"oneios.prewarm.record\",DISPATCH_QUEUE_SERIAL);\n",
                " const std::string copy=line,path=oneiosPrewarmPath();\n",
                " dispatch_async(queue,^{if(FILE *f=fopen(path.c_str(),\"a\")){fwrite(copy.data(),1,copy.size(),f);fputc('\\n',f);fclose(f);}});\n",
                "}\n",
                "static void oneiosCacheSay(const char *when) {\n",
                " uint64_t work[10]={};\n",
                " if(!gDevice || !nmb_device_work_stats(gDevice,work))return;\n",
                " const char *turnip=ONEIOS_TURNIP_BUILD;\n",
                " NBLOG(@\"native-metal: shader cache (%s): %llu found, %llu not found, %llu written; kept by translator %.12s, Turnip %.12s\",when,\n",
                "       (unsigned long long)work[7],(unsigned long long)work[8],(unsigned long long)work[9],nmb_runtime_build(),turnip[0]?turnip:\"(its LC_UUID)\");\n",
                "}\n",
                "static void oneiosArchiveSay(const char *when) {\n",
                " NBLOG(@\"native-metal: archive asks (%s): %llu asked, %llu answered from the kept states, %llu made in the background (%llu failed), %llu not queued (the %zu kept states' limit)\",\n",
                "       when,(unsigned long long)gArchiveAsks.load(),(unsigned long long)gArchiveHits.load(),(unsigned long long)gArchiveMade.load(),\n",
                "       (unsigned long long)gArchiveFailed.load(),(unsigned long long)gArchiveFull.load(),oneiosKeptMost());\n",
                "}\n",
                "static void oneiosArchiveMake(MTLRenderPipelineDescriptor *d,const std::string &queuedKey) {\n",
                " static dispatch_queue_t queue=dispatch_queue_create(\"oneios.prewarm.archive\",dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL,QOS_CLASS_UTILITY,0));\n",
                " MTLRenderPipelineDescriptor *copy=[d copy];\n",
                " if(!copy)return;\n",
                " copy.binaryArchives=nil;\n",
                " const std::string key=queuedKey;\n",
                " dispatch_async(queue,^{\n",
                "  struct Flag {Flag(){tPrewarming=true;} ~Flag(){tPrewarming=false;}} flag;\n",
                "  while(nowUs()-gLastAsked.load()<100000)usleep(20000);\n",
                "  id<MTLDevice> device=gDeviceObject;if(!device)return;\n",
                "  @autoreleasepool {\n",
                "   NSError *e=nil;(void)e;\n",
                "   id<MTLRenderPipelineState> state=[device newRenderPipelineStateWithDescriptor:copy error:&e];\n",
                "   if(state)gArchiveMade++;else gArchiveFailed++;\n",
                "   if(state){std::lock_guard<std::mutex> lock(gKeptLock);gArchiveQueued.erase(key);}\n",
                "  }\n",
                "  const uint64_t done=gArchiveMade.load()+gArchiveFailed.load();\n",
                "  if(done==1 || done%64==0)oneiosArchiveSay(\"so far\");\n",
                "  usleep(4000);\n",
                " });\n",
                "}\n",
                "static void oneiosPrewarmStart(void);\n",
                "id oneiosKeptState(MTLRenderPipelineDescriptor *d,MTLPipelineOption options) {\n",
                " const bool wantPrewarm=oneiosPrewarmOn(),wantArchive=oneiosArchiveOn();\n",
                " if(!wantPrewarm && !wantArchive)return nil;\n",
                " const bool archiveAsk=(options & MTLPipelineOptionFailOnBinaryArchiveMiss)!=0;\n",
                " if(archiveAsk && !wantArchive)return nil;\n",
                " if(!tPrewarming)gLastAsked=nowUs();\n",
                " if(wantPrewarm && !gPrewarmStarted.exchange(true))oneiosPrewarmStart();\n",
                " std::string queued;\n",
                " {std::string line;std::lock_guard<std::mutex> lock(gKeptLock);\n",
                "  const std::string key=oneiosKeptKey(d,&line);if(key.empty())return nil;\n",
                "  if(archiveAsk)gArchiveAsks++;\n",
                "  auto it=gKept.find(key);\n",
                "  if(it!=gKept.end()) {\n",
                "   const uint64_t hits=++gKeptHits;\n",
                "   if(archiveAsk)gArchiveHits++;\n",
                "   if(hits%1000==0)NBLOG(@\"native-metal: kept states: %llu returned, %llu made\",(unsigned long long)hits,(unsigned long long)gKeptMade.load());\n",
                "   return it->second;\n",
                "  }\n",
                "  if(!archiveAsk)return nil;\n",
                "  if(gKept.size()+gArchiveQueued.size()>=oneiosKeptMost()){gArchiveFull++;return nil;}\n",
                "  if(!gArchiveQueued.insert(key).second)return nil;\n",
                "  queued=key;\n",
                " }\n",
                " oneiosArchiveMake(d,queued);\n",
                " return nil;\n",
                "}\n",
                "void oneiosKeepState(MTLRenderPipelineDescriptor *d,id state,bool keep) {\n",
                " if(isRenderServer()) {\n",
                "  static std::atomic<bool> asked{false};\n",
                "  if(!asked.exchange(true))\n",
                "   dispatch_after(dispatch_time(DISPATCH_TIME_NOW,(int64_t)(60*NSEC_PER_SEC)),dispatch_get_global_queue(QOS_CLASS_UTILITY,0),^{\n",
                "    oneiosCacheSay(\"60 s after the first render pipeline\");});\n",
                " }\n",
                " if(!keep || !state)return;\n",
                " const bool wantPrewarm=oneiosPrewarmOn(),wantArchive=oneiosArchiveOn();\n",
                " if(!wantPrewarm && !wantArchive)return;\n",
                " std::string line;bool record=false;\n",
                " {std::lock_guard<std::mutex> lock(gKeptLock);\n",
                "  const std::string key=oneiosKeptKey(d,&line);if(key.empty() || gKept.size()>=oneiosKeptMost())return;\n",
                "  if(!gKept.emplace(key,state).second)return;\n",
                "  gKeptMade++;if(wantPrewarm)record=gRecorded.insert(line).second;}\n",
                " if(record)oneiosPrewarmRecord(line);\n",
                "}\n",
                "struct OneiOSPrewarmLine {std::string vertex,vertexConstants,fragment,fragmentConstants;};\n",
                "static bool oneiosPrewarmParse(const std::string &text,MTLRenderPipelineDescriptor *d,OneiOSPrewarmLine *out) {\n",
                " const size_t v=text.find(\" | v \"),f=text.find(\" | f \");if(v==std::string::npos || f==std::string::npos || f<v)return false;\n",
                " if(text.find(\" ok=1 \")==std::string::npos)return false;\n",
                " const std::string fields=text.substr(0,v);\n",
                " auto stage=[](const std::string &part,std::string *name,std::string *constants) {\n",
                "  const size_t space=part.find(' ');*name=part.substr(0,space);*constants=space==std::string::npos?std::string():part.substr(space+1);\n",
                "  const size_t bar=constants->find(\" | \");if(bar!=std::string::npos)constants->resize(bar);\n",
                "  while(!constants->empty() && constants->back()==' ')constants->pop_back();\n",
                " };\n",
                " stage(text.substr(v+5,f-v-5),&out->vertex,&out->vertexConstants);\n",
                " stage(text.substr(f+5),&out->fragment,&out->fragmentConstants);\n",
                " if(out->vertex.empty() || out->vertex==\"-\")return false;\n",
                " std::istringstream words(fields);std::string word;\n",
                " while(words>>word) {\n",
                "  const size_t eq=word.find('=');if(eq==std::string::npos)continue;\n",
                "  const std::string k=word.substr(0,eq),value=word.substr(eq+1);\n",
                "  unsigned long n[9]={};\n",
                "  if(k==\"samples\")d.rasterSampleCount=strtoul(value.c_str(),nullptr,10);\n",
                "  else if(k==\"topo\")d.inputPrimitiveTopology=(MTLPrimitiveTopologyClass)strtoul(value.c_str(),nullptr,10);\n",
                "  else if(k==\"ds\"){if(sscanf(value.c_str(),\"%lu/%lu\",&n[0],&n[1])==2){d.depthAttachmentPixelFormat=(MTLPixelFormat)n[0];d.stencilAttachmentPixelFormat=(MTLPixelFormat)n[1];}}\n",
                "  else if(k==\"label\"){if(value!=\"-\")d.label=[NSString stringWithUTF8String:value.c_str()];}\n",
                "  else if(k.size()==2 && k[0]=='c' && k[1]>='0' && k[1]<='7') {\n",
                "   if(sscanf(value.c_str(),\"%lu:%lu:%lu:%lu:%lu:%lu:%lu:%lu:%lu\",&n[0],&n[1],&n[2],&n[3],&n[4],&n[5],&n[6],&n[7],&n[8])!=9)return false;\n",
                "   MTLRenderPipelineColorAttachmentDescriptor *a=d.colorAttachments[k[1]-'0'];\n",
                "   a.pixelFormat=(MTLPixelFormat)n[0];a.writeMask=(MTLColorWriteMask)n[1];a.blendingEnabled=n[2]!=0;a.sourceRGBBlendFactor=(MTLBlendFactor)n[3];\n",
                "   a.destinationRGBBlendFactor=(MTLBlendFactor)n[4];a.rgbBlendOperation=(MTLBlendOperation)n[5];a.sourceAlphaBlendFactor=(MTLBlendFactor)n[6];\n",
                "   a.destinationAlphaBlendFactor=(MTLBlendFactor)n[7];a.alphaBlendOperation=(MTLBlendOperation)n[8];\n",
                "  } else if(k.size()>=2 && k[0]=='a' && isdigit((unsigned char)k[1])) {\n",
                "   const unsigned i=(unsigned)atoi(k.c_str()+1);if(i>=31)return false;\n",
                "   if(sscanf(value.c_str(),\"%lu:%lu:%lu:%lu:%lu:%lu\",&n[0],&n[1],&n[2],&n[3],&n[4],&n[5])!=6 || n[2]>=31)return false;\n",
                "   if(!d.vertexDescriptor)d.vertexDescriptor=[MTLVertexDescriptor vertexDescriptor];\n",
                "   MTLVertexAttributeDescriptor *a=d.vertexDescriptor.attributes[i];a.format=(MTLVertexFormat)n[0];a.offset=n[1];a.bufferIndex=n[2];\n",
                "   MTLVertexBufferLayoutDescriptor *l=d.vertexDescriptor.layouts[n[2]];l.stride=n[3];l.stepFunction=(MTLVertexStepFunction)n[4];l.stepRate=n[5];\n",
                "  }\n",
                " }\n",
                " return true;\n",
                "}\n",
                "static bool oneiosPrewarmConstants(const std::string &text,MTLFunctionConstantValues **out) {\n",
                " *out=nil;if(text.empty())return true;\n",
                " MTLFunctionConstantValues *values=[MTLFunctionConstantValues new];\n",
                " std::istringstream words(text);std::string word;\n",
                " while(words>>word) {\n",
                "  const size_t c1=word.find(':'),c2=c1==std::string::npos?std::string::npos:word.find(':',c1+1);if(c2==std::string::npos)return false;\n",
                "  const std::string name=word.substr(0,c1),hex=word.substr(c2+1);const unsigned long type=strtoul(word.c_str()+c1+1,nullptr,10);\n",
                "  if(hex.size()%2 || hex.size()>128)return false;\n",
                "  uint8_t bytes[64]={};for(size_t i=0;i<hex.size()/2;i++)bytes[i]=(uint8_t)strtoul(hex.substr(i*2,2).c_str(),nullptr,16);\n",
                "  if(!name.empty() && name[0]=='#')[values setConstantValue:bytes type:(MTLDataType)type atIndex:(NSUInteger)strtoul(name.c_str()+1,nullptr,10)];\n",
                "  else [values setConstantValue:bytes type:(MTLDataType)type withName:[NSString stringWithUTF8String:name.c_str()]];\n",
                " }\n",
                " *out=values;return true;\n",
                "}\n",
                "static std::string oneiosPrewarmLineKey(const std::string &text) {\n",
                " const size_t at=text.find(\" samples=\"),f=text.find(\" | f \");\n",
                " if(at==std::string::npos || f==std::string::npos || f<at)return std::string();\n",
                " std::string key=text.substr(at);const size_t callers=key.rfind(\" | \");\n",
                " if(callers!=std::string::npos && callers>key.find(\" | f \"))key.resize(callers);\n",
                " return key;\n",
                "}\n",
                "static void oneiosPrewarmStart(void) {\n",
                " const std::string path=oneiosPrewarmPath(),dir=path.substr(0,path.rfind('/'));\n",
                " std::vector<std::string> own;\n",
                " {std::ifstream in(path);std::string text;std::unordered_set<std::string> keys;\n",
                "  while(std::getline(in,text))if(!text.compare(0,2,\"R \")){const std::string key=oneiosPrewarmLineKey(text);if(!key.empty() && keys.insert(key).second)own.push_back(text);}\n",
                "  std::lock_guard<std::mutex> lock(gKeptLock);for(const std::string &l:own)gRecorded.insert(l);}\n",
                " dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY,0),^{\n",
                "  struct Flag {Flag(){tPrewarming=true;} ~Flag(){tPrewarming=false;}} flag;\n",
                "  struct stat st={};\n",
                "  if(stat(path.c_str(),&st)==0 && st.st_size>(1<<20)){\n",
                "   const std::string fresh=path+\".new\";\n",
                "   if(FILE *f=fopen(fresh.c_str(),\"w\")){for(const std::string &l:own){fwrite(l.data(),1,l.size(),f);fputc('\\n',f);}fclose(f);rename(fresh.c_str(),path.c_str());}\n",
                "  }\n",
                "  sleep(20);\n",
                "  const uint64_t began=nowUs();\n",
                "  std::vector<std::string> lines=own;std::vector<std::string> libraries={\"/System/Library/Frameworks/QuartzCore.framework/default.metallib\"};\n",
                "  std::unordered_set<std::string> seen;for(const std::string &l:own)seen.insert(oneiosPrewarmLineKey(l));\n",
                "  {std::ifstream in(dir+\"/pipelines.log\");std::string text;\n",
                "   while(std::getline(in,text)) {\n",
                "    if(!text.compare(0,2,\"R \")) {\n",
                "     const std::string key=oneiosPrewarmLineKey(text);\n",
                "     if(!key.empty() && seen.insert(key).second)lines.push_back(text);\n",
                "    } else if(!text.compare(0,2,\"L \")) {\n",
                "     const size_t at=text.find(\" src=file:\"),end=text.find(\" fns=\");\n",
                "     if(at!=std::string::npos && end!=std::string::npos && end>at+10) {\n",
                "      const std::string library=text.substr(at+10,end-at-10);\n",
                "      if(std::find(libraries.begin(),libraries.end(),library)==libraries.end())libraries.push_back(library);\n",
                "     }\n",
                "    }\n",
                "   }}\n",
                "  id<MTLDevice> device=gDeviceObject;if(!device)return;\n",
                "  std::vector<id<MTLLibrary>> loaded;\n",
                "  for(const std::string &file:libraries){NSError *e=nil;id<MTLLibrary> l=[device newLibraryWithFile:[NSString stringWithUTF8String:file.c_str()] error:&e];if(l)loaded.push_back(l);}\n",
                "  // This cache is private to replay; foreground/archive callers and pipeline keys are unchanged.\n",
                "  using FunctionCache=std::unordered_map<std::string,id<MTLFunction>>;\n",
                "  std::vector<FunctionCache> functions(loaded.size());\n",
                "  const size_t maxFunctions=256;size_t cached=0,resolved=0,reused=0;\n",
                "  auto resolve=[&](size_t i,const std::string &token,const std::string &constants,MTLFunctionConstantValues *values) {\n",
                "   // token includes SOURCE@SPECIALIZED, and library slot is part of the identity.\n",
                "   std::string key=token;key.push_back('\\0');key+=constants;\n",
                "   auto &cache=functions[i];auto it=cache.find(key);\n",
                "   if(it!=cache.end()){reused++;return it->second;}\n",
                "   resolved++;id<MTLFunction> function=oneiosPrewarmFunction(loaded[i],token,values);\n",
                "   if(function && cached<maxFunctions){cache.emplace(std::move(key),function);cached++;}\n",
                "   return function;  // preserve lookup order, and retry every miss as before\n",
                "  };\n",
                "  unsigned made=0,refused=0,kept=0;size_t done=0;\n",
                "  for(const std::string &text:lines) {\n",
                "   if(++done>oneiosKeptMost())break;\n",
                "   while(nowUs()-gLastAsked.load()<100000)usleep(20000);\n",
                "   @autoreleasepool {\n",
                "    MTLRenderPipelineDescriptor *d=[MTLRenderPipelineDescriptor new];OneiOSPrewarmLine p;\n",
                "    if(!oneiosPrewarmParse(text,d,&p)){refused++;continue;}\n",
                "    MTLFunctionConstantValues *vc=nil,*fc=nil;\n",
                "    if(!oneiosPrewarmConstants(p.vertexConstants,&vc) || !oneiosPrewarmConstants(p.fragmentConstants,&fc)){refused++;continue;}\n",
                "    bool found=false;\n",
                "    for(size_t i=0;i<loaded.size();i++) {\n",
                "     id<MTLFunction> vf=resolve(i,p.vertex,p.vertexConstants,vc);\n",
                "     if(!vf)continue;\n",
                "     id<MTLFunction> ff=nil;\n",
                "     if(p.fragment!=\"-\" && !p.fragment.empty()) {\n",
                "      ff=resolve(i,p.fragment,p.fragmentConstants,fc);\n",
                "      if(!ff)continue;\n",
                "     }\n",
                "     d.vertexFunction=vf;d.fragmentFunction=ff;found=true;break;\n",
                "    }\n",
                "    if(!found){refused++;continue;}\n",
                "    {std::string line;std::lock_guard<std::mutex> lock(gKeptLock);const std::string key=oneiosKeptKey(d,&line);if(key.empty()){refused++;continue;}\n",
                "     if(gKept.count(key)){kept++;continue;}}\n",
                "    NSError *e=nil;(void)e;\n",
                "    id<MTLRenderPipelineState> state=[device newRenderPipelineStateWithDescriptor:d error:&e];\n",
                "    if(state)made++;else refused++;\n",
                "   }\n",
                "   usleep(4000);\n",
                "  }\n",
                "  NBLOG(@\"native-metal: prewarm: %u of %zu descriptors made in %llu ms (%u refused, %u already kept)\",made,lines.size(),\n",
                "        (unsigned long long)((nowUs()-began)/1000),refused,kept);\n",
                "  NBLOG(@\"native-metal: prewarm functions: %zu resolved, %zu reused, %zu retained\",resolved,reused,cached);\n",
                "  if(oneiosArchiveOn())oneiosArchiveSay(\"at the boot pass's end\");\n",
                "  oneiosCacheSay(\"at the boot pass's end\");\n",
                " });\n",
                "}"
            )
            .into(),
            "append opt-in render pipeline prewarm (SOURCE@SPECIALIZED), opt-in async binary-archive compile, and always-on shader-cache proof line",
        ),
        (
            "@implementation NBComputeEncoder\n- (MTLDispatchType)dispatchType {return MTLDispatchTypeSerial;}\n",
            concat!(
                "@implementation NBComputeEncoder\n- (MTLDispatchType)dispatchType {return MTLDispatchTypeSerial;}\n",
                "// OneiOS (oneios-tool ios metal-stage-edit, zm68: CMCapture's photo fusion asked it, answered nil through the forwarder):\n",
                "// Metal's flush before a texture's compressed bytes are read through a view of another format. In Vulkan a view of\n",
                "// another format reads the image's bytes as written with no such step (Turnip leaves UBWC off an image whose views\n",
                "// cannot share it), so there is nothing to flush.\n",
                "- (void)insertCompressedTextureReinterpretationFlush {}\n",
            )
            .into(),
            "NBComputeEncoder answers insertCompressedTextureReinterpretationFlush (zm68), nothing to flush",
        ),
        (
            "- (BOOL)isDrawable {return _descriptor.is_drawable!=0;}\n",
            concat!(
                "- (BOOL)isDrawable {return _descriptor.is_drawable!=0;}\n",
                "// OneiOS (zm68: CMCapture's photo fusion asked it, answered nil through the forwarder): Metal's compression feedback\n",
                "// for the texture (an option set, GPUTools' GetMTLTextureCompressionFeedbackAsString takes it as an integer). The\n",
                "// runtime's images carry no lossless compression Metal could report on: none of its flags.\n",
                "- (NSUInteger)compressionFeedback {return 0;}\n"
            )
            .into(),
            "NBTexture answers compressionFeedback (zm68) with no flags",
        ),
        (
            " if(!handle){\n  noteProblem([NSString stringWithFormat:@\"specialized function %@: %@\",name,lastError()]);\n",
            concat!(
                " if(!handle){\n",
                "  // OneiOS (oneios-tool ios metal-stage-edit, zm66/zm68): Core Image asks its 233-function library for each kernel by\n",
                "  // name first (_blendWithAlphaMask, _radialGradient, CMCapture's _previewStitcherTwoY ...) and takes nil for one\n",
                "  // it does not hold, as Metal answers; iOS logs nothing for these. Each was a client problem row of three or\n",
                "  // four parts (zm66: 79 rows of the 250 a process has for its GT rows). A function absent from its library is\n",
                "  // said in iOS's log, the first 24 times, and is no problem row; any other refusal is one, as before.\n",
                "  NSString *oneiosWhy=lastError();\n",
                "  if([oneiosWhy containsString:@\"EntryNotFound\"]) {\n",
                "   static std::atomic<unsigned> oneiosTold{0};\n",
                "   if(oneiosTold.fetch_add(1)<24)\n",
                "    os_log(OS_LOG_DEFAULT,\"native-metal: function %{public}s is not in its library: nil, as Metal answers (%{public}s)\",\n",
                "           name.UTF8String?:\"?\",oneiosWhy.UTF8String?:\"?\");\n",
                "  } else noteProblem([NSString stringWithFormat:@\"specialized function %@: %@\",name,oneiosWhy]);\n",
            )
            .into(),
            "a function absent from its library answers nil with a log line, not a client problem row (zm66/zm68)",
        ),
    ]
}

/// What CMCapture's SoftISP and CMImaging's style engine (cameracaptured, Galaxy S25 Ultra 24B156, 2026-12-09) need of the
/// frontend at b0d6a07, as text edits of the staged copy after `frontend_camera_edits` (docs/gpu.md, "What the camera needs"):
/// - NBFunction answers functionConstantsDictionary from the bridge (`nmb_function_constant_count`/`_at`, weak):
///   -[SoftISPKernelWithFunctionConstants _loadWithMetalContext:kernelName:functionConstantNamespace:paramCombinations:]
///   reads it for every kernel before it gives a value; nil was "SoftISP signalled err=-73633 at <>:396" and every SoftISP
///   stage refused (H13FastDemosaic, H13FastRawScale, H13FastPostDemosaicProc);
/// - the device answers newResidencySetWithDescriptor:error: (NBResidencySet), the queue and command buffer take residency
///   sets: -[CMIMetalResourceCache initWithMetalDevice:] makes one (+_enableResidencySets is YES) and returns nil without
///   it, before CVMetalTextureCacheCreate is ever called ("Unable to create a metal texture cache", CMIStyleEngineProcessor.m:508).
/// - the device answers newBufferWithIOSurface: (a buffer over the surface import its textures share): NRFV4's
///   -[UBProcessorV4 setOutput:] asks it for the still photo's output; unanswered, cameracaptured died at the first photo (zm31).
fn camera_capture_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "@implementation NBFunction\n",
            concat!(
                "// OneiOS (oneios-tool ios metal-stage-edit): MTLFunction.functionConstantsDictionary. CMCapture's SoftISP\n",
                "// (SoftISPKernelWithFunctionConstants) reads it for every kernel before it gives a value and checks each constant's\n",
                "// type and index; unanswered (nil) it signalled err=-73633 at <>:396 and refused every SoftISP stage (S25 Ultra, 24B156).\n",
                "// The bridge reads the constants once (the metallib's CNST tag, or the AIR); weak, so the 624bab3 bridge still links.\n",
                "struct NmbFunctionConstantInfo {uint64_t data_type,index,required;};\n",
                "extern \"C\" int64_t nmb_function_constant_count(const NmbFunction *) __attribute__((weak));\n",
                "extern \"C\" size_t nmb_function_constant_at(const NmbFunction *,uint32_t,struct NmbFunctionConstantInfo *,char *,size_t) __attribute__((weak));\n",
                "@interface NBFunctionConstant : MTLFunctionConstant\n",
                "- (instancetype)initWithName:(NSString *)name type:(MTLDataType)type index:(NSUInteger)index required:(BOOL)required;\n",
                "@end\n",
                "@implementation NBFunctionConstant {\n",
                " NSString *_nbName;MTLDataType _nbType;NSUInteger _nbIndex;BOOL _nbRequired;\n",
                "}\n",
                "- (instancetype)initWithName:(NSString *)name type:(MTLDataType)type index:(NSUInteger)index required:(BOOL)required {\n",
                " if((self=[super init])){_nbName=[name copy];_nbType=type;_nbIndex=index;_nbRequired=required;}\n",
                " return self;\n",
                "}\n",
                "- (NSString *)name {return _nbName;}\n",
                "- (MTLDataType)type {return _nbType;}\n",
                "- (NSUInteger)index {return _nbIndex;}\n",
                "- (BOOL)required {return _nbRequired;}\n",
                "- (NSString *)description {\n",
                " return [NSString stringWithFormat:@\"<NBFunctionConstant %@ type %lu index %lu%s>\",_nbName,(unsigned long)_nbType,(unsigned long)_nbIndex,\n",
                "         _nbRequired?\" required\":\"\"];\n",
                "}\n",
                "@end\n",
                "static char kFunctionConstantsKey;\n",
                "// The function's constants by name (made once per function object), an empty dictionary for a Core Image kernel (no\n",
                "// runtime handle: stitched, never specialized), nil when the bridge has no answer (said in the log, 64 times at most).\n",
                "static NSDictionary *nbFunctionConstants(NBFunction *function) {\n",
                " if(!function.handle)return @{};\n",
                " if(NSDictionary *kept=objc_getAssociatedObject(function,&kFunctionConstantsKey))return kept;\n",
                " static std::atomic<int> told{0};\n",
                " if(!nmb_function_constant_count || !nmb_function_constant_at) {\n",
                "  if(told.fetch_add(1)<1)NBLOG(@\"native-metal: functionConstantsDictionary: the bridge has no function constants (nil answered)\");\n",
                "  return nil;\n",
                " }\n",
                " const int64_t count=nmb_function_constant_count(function.handle);\n",
                " NSMutableDictionary *answer=[NSMutableDictionary dictionaryWithCapacity:count>0?(NSUInteger)count:0];\n",
                " for(int64_t i=0;i<count;i++) {\n",
                "  NmbFunctionConstantInfo info={};std::string name(128,'\\0');\n",
                "  size_t length=nmb_function_constant_at(function.handle,(uint32_t)i,&info,name.data(),name.size());\n",
                "  if(length>=name.size()){name.assign(length+1,'\\0');length=nmb_function_constant_at(function.handle,(uint32_t)i,&info,name.data(),name.size());}\n",
                "  NSString *key=length?[[NSString alloc] initWithBytes:name.data() length:length encoding:NSUTF8StringEncoding]:nil;\n",
                "  if(!key){answer=nil;break;}\n",
                "  answer[key]=[[NBFunctionConstant alloc] initWithName:key type:(MTLDataType)info.data_type index:(NSUInteger)info.index required:info.required!=0];\n",
                " }\n",
                " if(count<0 || !answer) {\n",
                "  if(told.fetch_add(1)<64)NBLOG(@\"native-metal: function constants of %@ refused: %@\",function.name,lastError());\n",
                "  return nil;\n",
                " }\n",
                " NSDictionary *made=[answer copy];\n",
                " objc_setAssociatedObject(function,&kFunctionConstantsKey,made,OBJC_ASSOCIATION_RETAIN);\n",
                " return made;\n",
                "}\n",
                "// A specialized function refused before the runtime saw it (the constant values' ABI, a constant type this frontend does\n",
                "// not size): said in the log, 64 times at most. It was a silent nil: cameracaptured's FigMetalContext.m:565 \"function is\n",
                "// nil\" (the portrait prewarm's _downscaleGaussian3x3, _gaussianFilter3x3) came with no runtime line at all.\n",
                "static id nbRefusedSpecialization(NSString *name,NSString *why,NSError **error) {\n",
                " static std::atomic<int> told{0};\n",
                " if(told.fetch_add(1)<64)NBLOG(@\"native-metal: specialized function %@ refused: %@\",name,why);\n",
                " if(error)*error=nbError(why);\n",
                " return nil;\n",
                "}\n",
                "@implementation NBFunction\n"
            )
            .into(),
            "NBFunctionConstant and the bridge's function constants (weak), for functionConstantsDictionary",
        ),
        (
            "  if(error)*error=nbError(@\"unqualified function constant values\");return nil;\n",
            "  return nbRefusedSpecialization(name,@\"unqualified function constant values\",error);\n".into(),
            "a specialized function refused for its constant values' ABI is said in the log",
        ),
        (
            "   if(error)*error=nbError(@\"unqualified constant value ABI\");return nil;\n",
            "   return nbRefusedSpecialization(name,@\"unqualified constant value ABI\",error);\n".into(),
            "a specialized function refused for a constant value's ABI is said in the log",
        ),
        (
            "  if(!bytes || !v.data){if(error)*error=nbError([NSString stringWithFormat:@\"constant type %lu is not qualified\",(unsigned long)v.dataType]);return nil;}\n",
            concat!(
                "  if(!bytes || !v.data)return nbRefusedSpecialization(name,[NSString stringWithFormat:@\"constant %@ #%lu: type %lu is not qualified\",\n",
                "   group?v.name:@\"\",(unsigned long)(group?0:v.index),(unsigned long)v.dataType],error);\n"
            )
            .into(),
            "a specialized function refused for a constant type the frontend does not size is said in the log, with the constant",
        ),
        (
            "- (id)returnType {return nil;}\n- (NSArray *)arguments {return @[];}\n",
            concat!(
                "- (id)returnType {return nil;}\n",
                "- (NSArray *)arguments {return @[];}\n",
                "- (NSDictionary *)functionConstantsDictionary {return nbFunctionConstants(self);}\n"
            )
            .into(),
            "NBFunction answers functionConstantsDictionary (CMCapture's SoftISP: err=-73633 at <>:396)",
        ),
        (
            "@interface NBDeviceMethods : NSObject\n@end\n",
            concat!(
                "// OneiOS (oneios-tool ios metal-stage-edit): MTLResidencySet. CMImaging's CMIMetalResourceCache (the style engine's\n",
                "// texture cache) makes one in initWithMetalDevice: and returns nil without it (\"Unable to create a metal texture cache\",\n",
                "// CMIStyleEngineProcessor.m:508); _MTLDevice's own newResidencySetWithDescriptor:error: answers nil for a plug-in device.\n",
                "// Every allocation of this runtime stays resident (residency does not page Vulkan memory out), so a set only keeps its\n",
                "// list, weakly (it never extends an allocation's life): requestResidency, endResidency and commit do nothing.\n",
                "@interface NBResidencySet : NBObject\n",
                "@end\n",
                "@implementation NBResidencySet {\n",
                " NSHashTable *_allocations;\n",
                "}\n",
                "- (instancetype)init {if((self=[super init]))_allocations=[NSHashTable weakObjectsHashTable];return self;}\n",
                "- (void)requestResidency {}\n",
                "- (void)endResidency {}\n",
                "- (void)commit {}\n",
                "- (void)addAllocation:(id)a {if(a)@synchronized(self){[_allocations addObject:a];}}\n",
                "- (void)addAllocations:(const id __unsafe_unretained [])a count:(NSUInteger)n {@synchronized(self){for(NSUInteger i=0;i<n;i++)if(a[i])[_allocations addObject:a[i]];}}\n",
                "- (void)removeAllocation:(id)a {if(a)@synchronized(self){[_allocations removeObject:a];}}\n",
                "- (void)removeAllocations:(const id __unsafe_unretained [])a count:(NSUInteger)n {@synchronized(self){for(NSUInteger i=0;i<n;i++)if(a[i])[_allocations removeObject:a[i]];}}\n",
                "- (void)removeAllAllocations {@synchronized(self){[_allocations removeAllObjects];}}\n",
                "- (BOOL)containsAllocation:(id)a {BOOL held=NO;if(a)@synchronized(self){held=[_allocations containsObject:a];}return held;}\n",
                "- (NSArray *)allocations {NSArray *all=nil;@synchronized(self){all=_allocations.allObjects;}return all;}\n",
                "- (NSUInteger)allocationCount {return self.allocations.count;}\n",
                "- (uint64_t)allocatedSize {\n",
                " uint64_t total=0;\n",
                " for(id a in self.allocations)if([a respondsToSelector:@selector(allocatedSize)])total+=((NSUInteger (*)(id,SEL))objc_msgSend)(a,@selector(allocatedSize));\n",
                " return total;\n",
                "}\n",
                "@end\n",
                "@interface NBDeviceMethods : NSObject\n",
                "@end\n"
            )
            .into(),
            "NBResidencySet: an MTLResidencySet that keeps its list (CMImaging's CMIMetalResourceCache)",
        ),
        (
            "- (NSUInteger)gpuCoreCount {return 8;}\n",
            concat!(
                "- (NSUInteger)gpuCoreCount {return 8;}\n",
                "// OneiOS: a residency set (NBResidencySet above): CMIMetalResourceCache's, without which the style engine has no texture cache.\n",
                "- (id)newResidencySetWithDescriptor:(id)d error:(NSError **)error {\n",
                " NBResidencySet *set=[NBResidencySet new];\n",
                " if([d respondsToSelector:@selector(label)])set.label=[d label];\n",
                " if(error)*error=nil;return set;\n",
                "}\n"
            )
            .into(),
            "the device answers newResidencySetWithDescriptor:error: (CMImaging's CMIMetalResourceCache)",
        ),
        // -[MTLDevice newBufferWithIOSurface:] (SPI): NRFV4's -[UBProcessorV4 setOutput:] asks it for the still photo's
        // output surface through CMImaging's CMMTLDevice, which forwards what it does not answer to the device; unanswered,
        // cameracaptured died at the first photo ("-[CMMTLDevice newBufferWithIOSurface:]: unrecognized selector", S25
        // Ultra zm31). The buffer is the same import of the surface's pages that its textures use (surfaceBuffer).
        (
            "- (id<MTLTexture>)newTextureWithDescriptor:(MTLTextureDescriptor *)d iosurface:(IOSurfaceRef)surface plane:(NSUInteger)plane {\n",
            concat!(
                "// OneiOS: a buffer over a surface's memory (SPI; NRFV4's UBProcessorV4 output): the import its textures share.\n",
                "- (id<MTLBuffer>)newBufferWithIOSurface:(IOSurfaceRef)surface {\n",
                " void *base=surface?IOSurfaceGetBaseAddress(surface):nullptr;\n",
                " const size_t page=(size_t)getpagesize(),allocation=surface?IOSurfaceGetAllocSize(surface):0;\n",
                " if(!base || !page || (page&(page-1)) || ((uintptr_t)base&(page-1)) || !allocation || allocation>SIZE_MAX-(page-1)) {\n",
                "  NBLOG(@\"native-metal: newBufferWithIOSurface: refused: surface %p base %p, %zu bytes\",surface,base,allocation);return nil;\n",
                " }\n",
                " NBBuffer *buffer=surfaceBuffer(surface,base,(allocation+page-1)&~(page-1));\n",
                " if(!buffer)NBLOG(@\"native-metal: newBufferWithIOSurface: the import of surface %u (%zu bytes) refused\",IOSurfaceGetID(surface),allocation);\n",
                " return (id<MTLBuffer>)buffer;\n",
                "}\n",
                "- (id<MTLTexture>)newTextureWithDescriptor:(MTLTextureDescriptor *)d iosurface:(IOSurfaceRef)surface plane:(NSUInteger)plane {\n"
            )
            .into(),
            "the device answers newBufferWithIOSurface: (NRFV4's still photo output, through CMImaging's CMMTLDevice)",
        ),
        (
            "@implementation NBQueue\n",
            concat!(
                "@implementation NBQueue\n",
                "// OneiOS: residency sets on a queue (NBResidencySet: every allocation stays resident); taken, nothing to do.\n",
                "- (void)addResidencySet:(id)set {(void)set;}\n",
                "- (void)addResidencySets:(const id __unsafe_unretained [])sets count:(NSUInteger)n {(void)sets;(void)n;}\n",
                "- (void)removeResidencySet:(id)set {(void)set;}\n",
                "- (void)removeResidencySets:(const id __unsafe_unretained [])sets count:(NSUInteger)n {(void)sets;(void)n;}\n"
            )
            .into(),
            "NBQueue takes residency sets (nothing to do)",
        ),
        (
            "@implementation NBCommandBuffer\n",
            concat!(
                "@implementation NBCommandBuffer\n",
                "// OneiOS: residency sets on a command buffer (NBResidencySet: every allocation stays resident); taken, nothing to do.\n",
                "- (void)useResidencySet:(id)set {(void)set;}\n",
                "- (void)useResidencySets:(const id __unsafe_unretained [])sets count:(NSUInteger)n {(void)sets;(void)n;}\n"
            )
            .into(),
            "NBCommandBuffer takes residency sets (nothing to do)",
        ),
        (
            "{\"NBHeap\",\"MTLHeap\"},",
            "{\"NBHeap\",\"MTLHeap\"},{\"NBResidencySet\",\"MTLResidencySet\"},".into(),
            "NBResidencySet conforms to MTLResidencySet",
        ),
        // The frontend sized no 3-component vector, so a specialization with one was refused before the runtime saw
        // it: cameracaptured's portrait prewarm (downscaleGaussian3x3, gaussianFilter3x3) gives kWeights2DRow0_half3
        // as MTLDataTypeUShort3 (43) and FigMetalContext.m:565 said "function is nil" (S25 Ultra, 2026-12-09). The
        // bridge reads them packed (nmb constant_bytes: components x scalar), which the first bytes of any storage
        // Metal keeps for them are.
        (
            "  case 19:case 40:case 44:return 8;\n",
            concat!(
                "  case 19:case 40:case 44:return 8;\n",
                "  case 5:case 31:case 35:return 12;\n",
                "  case 18:case 39:case 43:return 6;\n",
                "  case 47:case 51:case 55:return 3;\n",
                "  case 83:case 87:return 24;\n"
            )
            .into(),
            "3-component vector function constants are sized (packed, as the bridge reads them)",
        ),
    ]
}

/// Key shader priming (`PrimeShaders.h::buildId`) by Turnip's `-Dtu-build-id` (`OneiOSTurnipBuild.h`, written by
/// `build-turnip-darwin.py`) rather than the dylib's per-link `LC_UUID`, so rebuilds whose Mesa/Turnip sources did not
/// change keep primed caches instead of re-priming every metallib on first boot.
fn prime_shaders_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "static std::string buildId() {\n    return std::string(nmb_runtime_build()) + \"-\" + imageUuid(\"/libvulkan_freedreno.dylib\");\n}\n",
            concat!(
                "#if __has_include(\"OneiOSTurnipBuild.h\")\n",
                "#include \"OneiOSTurnipBuild.h\"\n",
                "#endif\n",
                "#ifndef ONEIOS_TURNIP_BUILD\n",
                "#define ONEIOS_TURNIP_BUILD \"\"\n",
                "#endif\n",
                "static std::string buildId() {\n",
                "    const std::string turnip = ONEIOS_TURNIP_BUILD;\n",
                "    return std::string(nmb_runtime_build()) + \"-\" + (turnip.empty() ? imageUuid(\"/libvulkan_freedreno.dylib\") : turnip);\n",
                "}\n"
            )
            .into(),
            "PrimeShaders.h keys buildId() by ONEIOS_TURNIP_BUILD (falling back to libvulkan_freedreno.dylib LC_UUID)",
        ),
        (
            "        waited += waitForQuiet();\n        native_prime_compiling = 3;\n        id<MTLLibrary> lib = [device newLibraryWithURL:[NSURL fileURLWithPath:@(path.c_str())] error:&error];\n",
            concat!(
                "        // OneiOS: skip Apple-GPU Mach-O binary archives (MH_MAGIC_64 0xfeedfacf, e.g. *_bin.metallib),\n",
                "        // which carry AGX machine code instead of AIR bitcode and are not MTLB libraries.\n",
                "        if (FILE *fp = fopen(path.c_str(), \"rb\")) {\n",
                "            uint32_t magic = 0;\n",
                "            const bool got = fread(&magic, sizeof magic, 1, fp) == 1;\n",
                "            fclose(fp);\n",
                "            if (got && (magic == MH_MAGIC_64 || magic == MH_CIGAM_64)) return path + \" skipped=binary-archive\";\n",
                "        }\n",
                "        waited += waitForQuiet();\n",
                "        native_prime_compiling = 3;\n",
                "        id<MTLLibrary> lib = [device newLibraryWithURL:[NSURL fileURLWithPath:@(path.c_str())] error:&error];\n"
            )
            .into(),
            "PrimeShaders.h skips MH_MAGIC_64 Apple-GPU binary archives (*_bin.metallib) before opening them as MTLB",
        ),
        (
            "                if (type != MTLFunctionTypeKernel && type != MTLFunctionTypeVertex) continue;\n",
            concat!(
                "                if (type != MTLFunctionTypeKernel && type != MTLFunctionTypeVertex) continue;\n",
                "                // OneiOS: tile shaders need TileAttachments and are unused when supportsTileShaders is false.\n",
                "                if (type == MTLFunctionTypeKernel && [name hasPrefix:@\"tile_\"]) {++skipped; continue;}\n"
            )
            .into(),
            "PrimeShaders.h skips tile_* kernels that require TileAttachments when tile shaders are unsupported",
        ),
    ]
}

fn first_line(cmd: &[&str], stderr: bool) -> String {
    let Some((prog, args)) = cmd.split_first() else { return String::new() };
    match std::process::Command::new(prog).args(args).output() {
        Ok(o) => String::from_utf8_lossy(if stderr { &o.stderr } else { &o.stdout })
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string(),
        Err(_) => String::new(),
    }
}

fn git_head(path: &Path) -> String {
    match std::process::Command::new("git").arg("-C").arg(path).args(["rev-parse", "HEAD"]).output() {
        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Err(_) => String::new(),
    }
}

fn env(k: &str) -> Result<String> {
    std::env::var(k).map_err(|_| anyhow!("{k} is not set (scripts/ios/env.sh sets it)"))
}

/// `ios metal-record ROOT BUNDLE RECORD HOOKS TARGET`: NativeAdrenoMetal.build.json, the SDK, the stubs, the pins,
/// the sizes and the CDHashes (the environment is scripts/ios/env.sh's).
pub fn record(root: &Path, bundle: &Path, record: &Path, hooks: &Path, target: &str) -> Result<()> {
    let mut files = Map::new();
    for name in ["NativeAdrenoMetal", "libvulkan_freedreno.dylib"] {
        let path = bundle.join(name);
        let data = std::fs::read(&path).with_context(|| path.display().to_string())?;
        let info = oneios_tweaks::macho::describe(&data)
            .map_err(|e| anyhow!("{}: {e}", path.display()))?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("{}: no slice", path.display()))?;
        let mut f = Map::new();
        f.insert("bytes".into(), Value::Number(data.len().into()));
        f.insert("cdhash".into(), Value::String(info.cdhash));
        f.insert("arch".into(), Value::String(info.arch));
        f.insert("page_size".into(), Value::Number(info.page_size.into()));
        f.insert("identifier".into(), Value::String(info.identifier));
        f.insert("minos".into(), info.minos.map(Value::String).unwrap_or(Value::Null));
        files.insert(name.into(), Value::Object(f));
    }
    let mut cdhashes: Vec<String> = files
        .values()
        .filter_map(|f| if let Value::Object(m) = f { m.get("cdhash").map(Value::text) } else { None })
        .collect();
    cdhashes.sort();
    let tbd_root = std::path::PathBuf::from(env("IOS_TBD")?);
    let tbd = tbd_root.join("tbd.json");
    let checked_with_guest_stubs = tbd_root.join("usr/lib/libSystem.B.tbd").is_file();
    let stubs = if tbd.exists() { oneios_json::read(&tbd.to_string_lossy())? } else { Value::Null };
    let mut sdk = Map::new();
    sdk.insert("path".into(), Value::String(env("IOS_SDK")?));
    sdk.insert("version".into(), Value::String(env("IOS_SDK_VERSION")?));
    let mut sources = Map::new();
    for name in ["NativeMetal", "metal2vulkan", "mesa-droidvm", "Droid-VM-UniXNU", "NativeAdreno", "AdrenoPM4"] {
        sources.insert(name.into(), Value::String(git_head(&root.join("external").join(name))));
    }
    let ld_version = std::env::var("IOS_LD_VERSION").unwrap_or_default();
    let mut r = Map::new();
    r.insert("bundle".into(), Value::String("NativeAdrenoMetal.bundle".into()));
    r.insert("target".into(), Value::String(target.into()));
    r.insert("files".into(), Value::Object(files.clone()));
    r.insert("cdhashes".into(), Value::Array(cdhashes.into_iter().map(Value::String).collect()));
    r.insert("sdk".into(), Value::Object(sdk));
    r.insert("stubs".into(), stubs);
    r.insert("deployment_target".into(), Value::String(env("IOS_MIN")?));
    r.insert("clang".into(), Value::String(first_line(&[&env("IOS_CLANG")?, "--version"], false)));
    r.insert("ld64".into(), if ld_version.is_empty() { Value::Null } else { Value::String(ld_version) });
    r.insert("linker".into(), Value::String(first_line(&[&env("IOS_LD")?, "-v"], true)));
    r.insert("rustc".into(), Value::String(first_line(&["rustc", "+1.98.0", "--version"], false)));
    r.insert("sources".into(), Value::Object(sources));
    let hooks_rel =
        hooks.strip_prefix(root).map(|p| p.display().to_string()).unwrap_or_else(|_| hooks.display().to_string());
    r.insert("hooks".into(), Value::String(hooks_rel));
    let check = if checked_with_guest_stubs {
        "ios macho-check passed against the guest's shared-cache stubs"
    } else {
        "ios macho-check passed against the iPhoneOS SDK's stubs"
    };
    r.insert("check".into(), Value::String(check.into()));
    std::fs::write(record, oneios_json::to_pretty(&Value::Object(r)))?;
    println!("metal: built for {target}");
    for (name, f) in &files {
        if let Value::Object(m) = f {
            let g = |k: &str| m.get(k).map(Value::text).unwrap_or_default();
            println!(
                "metal:   {name}: {} bytes, CDHash {} ({}, {}-byte pages)",
                g("bytes"),
                g("cdhash"),
                g("arch"),
                g("page_size")
            );
        }
    }
    println!("metal:   SDK {} {}", env("IOS_SDK_VERSION")?, env("IOS_SDK")?);
    Ok(())
}

/// The sidecar's limit in xnuhost.
pub use crate::addon::ADDON_MAX;

/// A file of a sidecar: its name below /private/var/ngpu, its mode and its bytes.
type AddonFile = crate::addon::AddonFile;

fn file_mode(p: &Path) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(if std::fs::metadata(p).with_context(|| p.display().to_string())?.permissions().mode() & 0o111 != 0 {
        0o755
    } else {
        0o644
    })
}

/// The Galaxy A56's Metal plug-in (userland/metal-amd): a bundle folder of this name keeps it under addons/.
const RADEON_BUNDLE: &str = "OneiOSRadeonMetal";
/// The Galaxy A56's OpenGL ES (userland/metal-amd/gl, docs/a56-gpu.md 4a): a bundle folder of this name keeps it too.
const RADEON_GL_BUNDLE: &str = "OneiOSRadeonGL";

/// The name a Metal bundle has under addons/: the A56's plug-in (a folder named `OneiOSRadeonMetal.bundle`) keeps its
/// own; every other folder is the Adreno plug-in, NativeAdrenoMetal, whatever the folder is called (as before the
/// A56's plug-in existed: out/userland and out/userland-rt both hold one).
fn addon_bundle_name(bundle: &Path) -> &'static str {
    match bundle.file_name().and_then(|n| n.to_str()) {
        Some(n) if n.strip_suffix(".bundle") == Some(RADEON_BUNDLE) => RADEON_BUNDLE,
        Some(n) if n.strip_suffix(".bundle") == Some(RADEON_GL_BUNDLE) => RADEON_GL_BUNDLE,
        _ => "NativeAdrenoMetal",
    }
}

/// The Metal plug-in's files as the kernel's 0031 union wants them: `addons/<name>.bundle/...` in os.walk's order, then
/// the `addons/<name>.publish` marker (the name: [`addon_bundle_name`]).
fn metal_files(bundle: &Path) -> Result<Vec<AddonFile>> {
    if addon_bundle_name(bundle) == RADEON_GL_BUNDLE {
        bail!("{}: the A56's OpenGL ES bundle is not a Metal plug-in: give it with --gl", bundle.display());
    }
    bundle_files(bundle, true)
}

/// The A56's OpenGL ES bundle (a folder named `OneiOSRadeonGL.bundle`) under addons/ beside the Metal plug-in:
/// `addons/OneiOSRadeonGL.bundle/...`, which 0031's union puts in /System/Library/Extensions, where libGFXShared loads
/// the accelerator's IOGLESBundleName. No .publish marker (that is the Metal plug-in's).
fn gl_files(bundle: &Path) -> Result<Vec<AddonFile>> {
    if addon_bundle_name(bundle) != RADEON_GL_BUNDLE {
        bail!("{}: not an OneiOSRadeonGL.bundle folder (userland/metal-amd/gl/build.sh plugin)", bundle.display());
    }
    bundle_files(bundle, false)
}

fn bundle_files(bundle: &Path, publish: bool) -> Result<Vec<AddonFile>> {
    let mut files: Vec<AddonFile> = Vec::new();
    let name = addon_bundle_name(bundle);
    fn walk(dir: &Path, rel: &str, bundle: &str, out: &mut Vec<AddonFile>) -> Result<()> {
        let mut entries: Vec<_> =
            std::fs::read_dir(dir).with_context(|| dir.display().to_string())?.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        // os.walk's order: this folder's files (by name), then each folder (by name)
        let (mut dirs, mut names) = (Vec::new(), Vec::new());
        for e in entries {
            let p = e.path();
            if p.is_dir() {
                dirs.push(e);
            } else {
                names.push(e);
            }
        }
        for e in names {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            out.push((format!("addons/{bundle}.bundle/{r}"), file_mode(&p)?, std::fs::read(&p)?));
        }
        for e in dirs {
            let name = e.file_name().to_string_lossy().into_owned();
            walk(&e.path(), &if rel.is_empty() { name } else { format!("{rel}/{name}") }, bundle, out)?;
        }
        Ok(())
    }
    walk(bundle, "", name, &mut files)?;
    if publish {
        files.push((format!("addons/{name}.publish"), 0o644, b"1\n".to_vec()));
    }
    Ok(files)
}

/// The capture plug-in as the kernel's 0090 wants it: `camera/MediaCapture/H9ISP.mediacapture`, from DIR (the
/// output folder of userland/camera/build.sh) or from the file itself.
fn camera_files(dir: &Path) -> Result<Vec<AddonFile>> {
    let file = if dir.is_dir() { dir.join("H9ISP.mediacapture") } else { dir.to_path_buf() };
    if file.file_name().and_then(|n| n.to_str()) != Some("H9ISP.mediacapture") {
        bail!("{}: not H9ISP.mediacapture (or a folder that holds it)", file.display());
    }
    let data =
        std::fs::read(&file).with_context(|| format!("{}: run userland/camera/build.sh first", file.display()))?;
    Ok(vec![("camera/MediaCapture/H9ISP.mediacapture".into(), file_mode(&file)?, data)])
}

/// `ios gpuaddon BUNDLE OUTPUT`: the Metal bundle alone as the boot addon (byte for byte what it was before
/// `ios addon`).
pub fn gpuaddon(bundle: &Path, output: &Path, gl: Option<&Path>) -> Result<()> {
    let mut files = metal_files(bundle)?;
    if let Some(gl) = gl {
        files.extend(gl_files(gl)?);
    }
    let blob = boot_addon::pack(&files)?;
    std::fs::write(output, &blob).with_context(|| output.display().to_string())?;
    println!("metal: {}: {} files, {} bytes", output.display(), files.len(), blob.len());
    Ok(())
}

/// `ios addon OUTPUT [--metal BUNDLE] [--camera DIR] [--compat DIR]`: the boot addon (the kernel.kc.gpuaddon sidecar)
/// with the Metal plug-in under addons/ (hosted 0031's union), the capture plug-in under camera/ (hosted 0090's),
/// the 3 compat shims under addons/ (hosted 0031), or any combination; and OUTPUT.cdhashes, one `CDHASH NAME` line
/// for each Mach-O file in it: the CDHashes the image's owner-trust.json must list (`oneios-tool phone addon OUTPUT`
/// adds them).
pub fn addon(output: &Path, metal: Option<&Path>, camera: Option<&Path>, gl: Option<&Path>) -> Result<()> {
    addon_with(output, metal, camera, gl, None, None, false, None)
}

/// The composable form of [`addon`]. `compat` adds the 3 signed compatibility shim dylibs under `addons/`;
/// `merge` keeps an existing sidecar's Metal/camera (or other) files; `service_tree` adds the OneiOS service
/// namespace from a TREE/oneios layout (hosted 0121).
#[allow(clippy::too_many_arguments)]
pub fn addon_with(
    output: &Path,
    metal: Option<&Path>,
    camera: Option<&Path>,
    gl: Option<&Path>,
    compat: Option<&Path>,
    merge: Option<&Path>,
    replace: bool,
    service_tree: Option<&Path>,
) -> Result<()> {
    if metal.is_none() && camera.is_none() && compat.is_none() && merge.is_none() && service_tree.is_none() {
        bail!("ios addon OUTPUT --metal BUNDLE and/or --camera DIR, --compat DIR, --service-tree DIR or --merge ADDON: nothing to put in it");
    }
    let mut files = if let Some(path) = merge {
        let bytes = std::fs::read(path).with_context(|| path.display().to_string())?;
        boot_addon::read(&bytes).with_context(|| format!("{}: invalid existing addon", path.display()))?
    } else {
        Vec::new()
    };
    let mut added = Vec::new();
    if let Some(bundle) = metal {
        added.extend(metal_files(bundle)?);
    }
    if let Some(bundle) = gl {
        added.extend(gl_files(bundle)?);
    }
    if let Some(dir) = camera {
        added.extend(camera_files(dir)?);
    }
    if let Some(dir) = compat {
        added.extend(boot_addon::compat_files(dir)?);
    }
    if let Some(tree) = service_tree {
        added.extend(boot_addon::service_tree_files(tree)?);
    }
    if replace {
        let Some(path) = merge else { bail!("ios addon --replace needs --merge ADDON: there is nothing to replace") };
        let dropped = boot_addon::replace(&mut files, &added, camera.is_some());
        println!(
            "addon: --replace: {} of {}'s files left out for the ones given ({})",
            dropped.len(),
            path.display(),
            if dropped.is_empty() { "none matched".to_owned() } else { dropped.join(", ") }
        );
    }
    files.extend(added);
    // Refuse collisions before writing either output. A service addon must never displace a Metal/camera file.
    files = boot_addon::merge(&[], &files)?;
    let (blob, cdhashes) = boot_addon::write(output, &files)?;
    let list = format!("{}.cdhashes", output.display());
    let count = |prefix: &str| files.iter().filter(|(name, _, _)| name.starts_with(prefix)).count();
    println!(
        "addon: {}: {} files ({} under addons/, {} under camera/, {} OneiOS service files), {} bytes; {} CDHashes in {list}",
        output.display(),
        files.len(),
        count("addons/"),
        count("camera/"),
        count("oneios/"),
        blob.len(),
        cdhashes.lines().count()
    );
    Ok(())
}

/// The Galaxy A56's boot addon in memory: the Metal plug-in (`OneiOSRadeonMetal.bundle`) and, when given, its OpenGL ES
/// (`OneiOSRadeonGL.bundle`) under addons/, as `ios gpuaddon BUNDLE OUT --gl GL` writes it, and the CDHash of every Mach-O
/// in it (sorted, each once): what the image's owner-trust.json must list. The phone's Update the kernel and Make iOS image
/// build it from the staged runtime's lib/guest/ (oneios-imagebuild a56gpu; docs/a56-gpu.md 6).
pub fn a56_addon(metal: &Path, gl: Option<&Path>) -> Result<(Vec<u8>, Vec<String>)> {
    if addon_bundle_name(metal) != RADEON_BUNDLE {
        bail!("{}: not an OneiOSRadeonMetal.bundle folder (userland/metal-amd/air/build.sh plugin)", metal.display());
    }
    let mut files = metal_files(metal)?;
    if let Some(gl) = gl {
        files.extend(gl_files(gl)?);
    }
    let mut cdhashes: Vec<String> = Vec::new();
    for (_, _, data) in &files {
        if data.get(..4) == Some(&[0xcf, 0xfa, 0xed, 0xfe]) {
            let slices = oneios_tweaks::macho::describe(data).map_err(|e| anyhow!("{e}"))?;
            cdhashes.extend(slices.into_iter().map(|s| s.cdhash));
        }
    }
    cdhashes.sort();
    cdhashes.dedup();
    Ok((boot_addon::pack(&files)?, cdhashes))
}

/// `ios bundle-record ROOT BUNDLE RECORD TARGET [SOURCE...]`: the build record of one of our guest bundles (the Galaxy
/// A56's OneiOSRadeonMetal and OneiOSRadeonGL), in the shape of NativeAdrenoMetal.build.json that runtime/package.sh
/// and the package's guest check read: "bundle", "target", "files" (each Mach-O of the bundle: bytes, cdhash, arch,
/// page_size, identifier, minos), "cdhashes" and "sources" (each SOURCE `NAME` is external/NAME's HEAD in ROOT, or
/// `NAME=COMMIT` as given: a source outside external/, as iOSPlus10's NegroniGL).
pub fn bundle_record(root: &Path, bundle: &Path, record: &Path, target: &str, sources: &[String]) -> Result<()> {
    let mut files = Map::new();
    let mut stack = vec![(bundle.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let mut entries: Vec<_> =
            std::fs::read_dir(&dir).with_context(|| dir.display().to_string())?.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            if p.is_dir() {
                stack.push((p, r));
                continue;
            }
            let data = std::fs::read(&p).with_context(|| p.display().to_string())?;
            if data.get(..4) != Some(&[0xcf, 0xfa, 0xed, 0xfe]) {
                continue;
            }
            let info = oneios_tweaks::macho::describe(&data)
                .map_err(|e| anyhow!("{}: {e}", p.display()))?
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("{}: no slice", p.display()))?;
            let mut f = Map::new();
            f.insert("bytes".into(), Value::Number(data.len().into()));
            f.insert("cdhash".into(), Value::String(info.cdhash));
            f.insert("arch".into(), Value::String(info.arch));
            f.insert("page_size".into(), Value::Number(info.page_size.into()));
            f.insert("identifier".into(), Value::String(info.identifier));
            f.insert("minos".into(), info.minos.map(Value::String).unwrap_or(Value::Null));
            files.insert(r, Value::Object(f));
        }
    }
    if files.is_empty() {
        bail!("{}: no Mach-O in the bundle", bundle.display());
    }
    let mut cdhashes: Vec<String> = files
        .values()
        .filter_map(|f| if let Value::Object(m) = f { m.get("cdhash").map(Value::text) } else { None })
        .collect();
    cdhashes.sort();
    let mut pins = Map::new();
    for s in sources {
        match s.split_once('=') {
            Some((name, commit)) => pins.insert(name.into(), Value::String(commit.into())),
            None => pins.insert(s.clone(), Value::String(git_head(&root.join("external").join(s)))),
        };
    }
    let mut r = Map::new();
    // The native guest bundle is separate from the hosted kernel add-ons.
    let name = if bundle.ends_with("reims-graphics.bundle") { "reims-graphics" } else { addon_bundle_name(bundle) };
    r.insert("bundle".into(), Value::String(name.to_string() + ".bundle"));
    r.insert("target".into(), Value::String(target.into()));
    r.insert("files".into(), Value::Object(files));
    r.insert("cdhashes".into(), Value::Array(cdhashes.into_iter().map(Value::String).collect()));
    r.insert("sources".into(), Value::Object(pins));
    let text = oneios_json::to_pretty(&Value::Object(r)) + "\n";
    std::fs::write(record, text).with_context(|| record.display().to_string())?;
    println!("metal: {}: the build record of {}", record.display(), bundle.display());
    Ok(())
}

/// The files of a sidecar: (name, mode, the unpacked bytes). The fully validating reader the tests check `gpuaddon` with.
pub use crate::addon::read as read_gpuaddon;

#[cfg(test)]
mod tests {
    use super::*;

    fn hooks_file(target: &str) -> serde_json::Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../../userland/metal/hooks")
            .join(format!("{}.json", target.replace(' ', "-")));
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
    }

    #[test]
    fn each_build_gets_its_own_option_numbers() {
        let text = "a(0x1e702116c + 156 + slide); b(0x1e702116c + 128 + gSlide); c(0x1e702116c + 156 + gSlide); 0x1e702116c + 128)\n";
        // 24A446: the numbers are upstream's, nothing said
        let (same, said) = hook_options(text, &hooks_file("iPhone18,2 24A446")).unwrap();
        assert!(same == text && said.is_empty());
        // 24B156: 128 -> 129, 156 -> 159, in one pass (no number is changed twice)
        let (b, said) = hook_options(text, &hooks_file("iPhone18,2 24B156")).unwrap();
        assert_eq!(b, "a(0x1e702116c + 159 + slide); b(0x1e702116c + 129 + gSlide); c(0x1e702116c + 159 + gSlide); 0x1e702116c + 129)\n");
        assert_eq!(said.len(), 2);
        assert!(said[0].contains("+ 128 -> 0x1e702116c + 129 (2 places): CA_FORCE_FP16_FRAMEBUFFER"), "{said:?}");
        // an option the file does not name, or a named one not in the text: refused
        assert!(hook_options("x(0x1e702116c + 140)", &hooks_file("iPhone18,2 24B156"))
            .unwrap_err()
            .to_string()
            .contains("+ 140, an option the hooks file does not name"));
        assert!(hook_options("x(0x1e702116c + 128)", &hooks_file("iPhone18,2 24B156"))
            .unwrap_err()
            .to_string()
            .contains("no 0x1e702116c + 156 (CA_ALLOW_EDR_MIRRORING)"));
        // no "options": the text as it was
        assert_eq!(hook_options("0x1e702116c + 140", &serde_json::json!({})).unwrap().0, "0x1e702116c + 140");
    }

    #[test]
    fn the_defines_are_the_targets() {
        let a = hook_defines(&hooks_file("iPhone18,2 24A446")).unwrap();
        for line in [
            "#define ONEIOS_HOOKS_TARGET \"iPhone18,2 24A446\"",
            "#define ONEIOS_CA_RENDER_SERVER_START 0x1846dce88ull",
            "#define ONEIOS_CA_DEBUG_OPTIONS 0x1e702516cull",
            "#define ONEIOS_CA_OPTION_CA_FORCE_FP16_FRAMEBUFFER 128",
            "#define ONEIOS_CA_SCALER_TOKEN 0x1e7020ae0ull",
            "#define ONEIOS_CA_SCALER_VALUE 0x1e7020ae8ull",
            "#define ONEIOS_CA_SCALER_CHECKS {0x184548980ull, 0x903156d4u}",
        ] {
            assert!(a.contains(line), "{a}");
        }
        let b = hook_defines(&hooks_file("iPhone18,2 24B156")).unwrap();
        for line in [
            "#define ONEIOS_HOOKS_TARGET \"iPhone18,2 24B156\"",
            "#define ONEIOS_CA_RENDER_SERVER_START 0x1845ce544ull",
            "#define ONEIOS_CA_DEBUG_OPTIONS 0x1edf3e5ccull",
            "#define ONEIOS_CA_OPTION_CA_FORCE_FP16_FRAMEBUFFER 129",
            "#define ONEIOS_CA_OPTION_CA_ALLOW_EDR_MIRRORING 159",
            "#define ONEIOS_CA_SCALER_TOKEN 0x1edf39ea0ull",
            "#define ONEIOS_CA_SCALER_VALUE 0x1edf39ea8ull",
            "#define ONEIOS_CA_SCALER_CHECKS {0x184434d14ull, 0xb034d834u}",
        ] {
            assert!(b.contains(line), "{b}");
        }
        // A hooks file without "scaler" defines 0ull so ScreenRecord.inc skips cleanly
        let minimal = serde_json::json!({"target": "test", "anchor": {"value": "0x180000000"}});
        let m = hook_defines(&minimal).unwrap();
        assert!(
            m.contains("#define ONEIOS_CA_SCALER_TOKEN 0ull\n")
                && m.contains("#define ONEIOS_CA_SCALER_VALUE 0ull\n")
                && !m.contains("ONEIOS_CA_SCALER_CHECKS"),
            "{m}"
        );
        // DisplayWide.inc and ScreenRecord.inc use the defines, and no build's addresses of their own
        let addr_re = regex::Regex::new(r"0x1[0-9a-f]{8}").unwrap();
        let inc = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../userland/metal/DisplayWide.inc"),
        )
        .unwrap();
        let code: String = inc.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        assert!(
            code.contains("ONEIOS_CA_DEBUG_OPTIONS + ONEIOS_CA_OPTION_CA_FORCE_FP16_FRAMEBUFFER + slide")
                && code.contains("- ONEIOS_CA_RENDER_SERVER_START;")
        );
        assert!(addr_re.find(&code).is_none(), "an address in DisplayWide.inc's code");
        let sr = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../userland/metal/ScreenRecord.inc"),
        )
        .unwrap();
        let sr_code: String = sr.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        assert!(
            sr_code.contains("ONEIOS_CA_SCALER_TOKEN")
                && sr_code.contains("ONEIOS_CA_SCALER_VALUE")
                && sr_code.contains("ONEIOS_CA_SCALER_CHECKS")
        );
        assert!(
            sr_code.contains("(token & 3) != 2"),
            "ScreenRecord.inc must treat arm64 libdispatch generation tokens as done"
        );
        assert!(addr_re.find(&sr_code).is_none(), "an address in ScreenRecord.inc's code");
    }

    /// Both hooks files against the plug-in of the pinned NativeMetal (when external/ has it): every address and option
    /// the arm64e code uses is named, and what stage_edit makes of it holds only the target's.
    #[test]
    fn both_hooks_files_fit_the_pinned_plugin() {
        let upstream =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../external/NativeMetal/NativeAdrenoMetalPlugin.mm");
        let Ok(text) = std::fs::read_to_string(&upstream) else {
            eprintln!("skipped: no {} (scripts/setup/get-references.sh NativeMetal)", upstream.display());
            return;
        };
        for target in ["iPhone18,2 24A446", "iPhone18,2 24B156"] {
            let hooks = hooks_file(target);
            let (mut t, _) = hook_options(&text, &hooks).unwrap();
            let mut items = vec![hooks["anchor"].clone()];
            items.extend(hooks["replace"].as_array().unwrap().iter().cloned());
            for item in &items {
                let (new, n) = replace_address(&t, item["upstream"].as_str().unwrap(), item["value"].as_str().unwrap());
                assert!(n > 0, "{target}: no {}", item["upstream"]);
                t = new;
            }
            assert!(t.contains(&format!("{} + slide", hooks["branch"]["address"].as_str().unwrap())), "{target}");
            if target.ends_with("24B156") {
                for gone in [
                    "0x1846dce88",
                    "0x184461928",
                    "0x184461838",
                    "0x1e7021014",
                    "0x1e7021104",
                    "0x1e702116c",
                    "0x1e701bdd9",
                    "0x1e7020780",
                    "0x1e9021680",
                ] {
                    assert!(!t.contains(gone), "{target}: {gone} is still there");
                }
                assert!(t.contains("0x1edf3e5cc + 159 + slide") && t.contains("0x1edf3e5cc + 129 + gSlide"));
            }
        }
    }

    #[test]
    fn addresses_not_followed_by_a_hex_digit() {
        let (t, n) = replace_address("a 0x1e7021014; b 0x1e70210145 c 0x1e7021014)", "0x1e7021014", "0x1e7025014");
        assert_eq!(t, "a 0x1e7025014; b 0x1e70210145 c 0x1e7025014)");
        assert_eq!(n, 2);
        assert_eq!(replace_address("none", "0x1", "0x2"), ("none".into(), 0));
        assert_eq!(replace_address("0x1", "0x1", "0x2"), ("0x2".into(), 1));
    }

    #[test]
    fn a_sidecar_reads_back() {
        let dir = std::env::temp_dir().join(format!("oneios-ios-addon-{}", std::process::id()));
        let b = dir.join("B.bundle");
        std::fs::create_dir_all(b.join("sub")).unwrap();
        std::fs::write(b.join("Info.plist"), b"<plist/>").unwrap();
        std::fs::write(b.join("bin"), vec![7u8; 100_000]).unwrap();
        std::fs::write(b.join("sub/x"), b"x").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(b.join("bin"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = dir.join("a.gpuaddon");
        gpuaddon(&b, &out, None).unwrap();
        let blob = std::fs::read(&out).unwrap();
        let files = read_gpuaddon(&blob).unwrap();
        let names: Vec<(&str, u32, usize)> = files.iter().map(|(n, m, d)| (n.as_str(), *m, d.len())).collect();
        assert_eq!(
            names,
            vec![
                ("addons/NativeAdrenoMetal.bundle/Info.plist", 0o644, 8),
                ("addons/NativeAdrenoMetal.bundle/bin", 0o755, 100_000),
                ("addons/NativeAdrenoMetal.bundle/sub/x", 0o644, 1),
                ("addons/NativeAdrenoMetal.publish", 0o644, 2),
            ]
        );
        assert_eq!(files[1].2, vec![7u8; 100_000]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_a56_gl_bundle_goes_beside_the_metal_plugin() {
        // userland/metal-amd/gl's OneiOSRadeonGL.bundle (docs/a56-gpu.md 4a): its own name under addons/, after the Metal
        // plug-in and its .publish marker, with no marker of its own (xnuhost's gl_in_addon looks for its executable)
        let dir = std::env::temp_dir().join(format!("oneios-ios-addon-a56gl-{}", std::process::id()));
        let (m, g) = (dir.join("OneiOSRadeonMetal.bundle"), dir.join("OneiOSRadeonGL.bundle"));
        for (b, exe) in [(&m, "OneiOSRadeonMetal"), (&g, "OneiOSRadeonGL")] {
            std::fs::create_dir_all(b).unwrap();
            std::fs::write(b.join("Info.plist"), b"<plist/>").unwrap();
            std::fs::write(b.join(exe), b"mach-o").unwrap();
            std::fs::write(b.join("oneios-target"), b"iPhone10,3 20F66\n").unwrap();
        }
        let out = dir.join("a.gpuaddon");
        gpuaddon(&m, &out, Some(&g)).unwrap();
        let names: Vec<String> =
            read_gpuaddon(&std::fs::read(&out).unwrap()).unwrap().into_iter().map(|f| f.0).collect();
        assert_eq!(
            names,
            vec![
                "addons/OneiOSRadeonMetal.bundle/Info.plist",
                "addons/OneiOSRadeonMetal.bundle/OneiOSRadeonMetal",
                "addons/OneiOSRadeonMetal.bundle/oneios-target",
                "addons/OneiOSRadeonMetal.publish",
                "addons/OneiOSRadeonGL.bundle/Info.plist",
                "addons/OneiOSRadeonGL.bundle/OneiOSRadeonGL",
                "addons/OneiOSRadeonGL.bundle/oneios-target",
            ]
        );
        // the same through `ios addon --gl`; a folder of another name is refused as --gl, the GL bundle as the Metal one
        addon(&dir.join("b.gpuaddon"), Some(&m), None, Some(&g)).unwrap();
        assert_eq!(read_gpuaddon(&std::fs::read(dir.join("b.gpuaddon")).unwrap()).unwrap().len(), 7);
        assert!(gpuaddon(&m, &out, Some(&m)).is_err());
        assert!(gpuaddon(&g, &out, None).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_a56_bundle_keeps_its_name_in_the_sidecar() {
        // userland/metal-amd's OneiOSRadeonMetal.bundle: its own name under addons/ and its own .publish marker
        let dir = std::env::temp_dir().join(format!("oneios-ios-addon-a56-{}", std::process::id()));
        let b = dir.join("OneiOSRadeonMetal.bundle");
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("Info.plist"), b"<plist/>").unwrap();
        std::fs::write(b.join("OneiOSRadeonMetal"), b"mach-o").unwrap();
        let out = dir.join("a.gpuaddon");
        gpuaddon(&b, &out, None).unwrap();
        let files = read_gpuaddon(&std::fs::read(&out).unwrap()).unwrap();
        let names: Vec<&str> = files.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "addons/OneiOSRadeonMetal.bundle/Info.plist",
                "addons/OneiOSRadeonMetal.bundle/OneiOSRadeonMetal",
                "addons/OneiOSRadeonMetal.publish",
            ]
        );
        // any other folder name is the Adreno plug-in, as before
        assert_eq!(addon_bundle_name(Path::new("out/userland-rt/NativeAdrenoMetal.bundle")), "NativeAdrenoMetal");
        assert_eq!(addon_bundle_name(Path::new("x/OneiOSRadeonMetalX.bundle")), "NativeAdrenoMetal");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The render encoder's barriers: render targets alone go to nmb_encoder_texture_barrier (weak, the full barrier where
    /// the bridge has none), an empty scope to none, any other scope and the resource form to the full one; the encode
    /// thread's fixed priority only with the debug file.
    fn check_barrier_and_priority(text: &str) {
        assert_eq!(
            text.matches("extern \"C\" bool nmb_encoder_texture_barrier(NmbEncoder *) __attribute__((weak));").count(),
            1
        );
        assert!(
            text.contains("return nmb_encoder_texture_barrier?nmb_encoder_texture_barrier:nmb_encoder_memory_barrier;")
        );
        // the texture barrier is declared after the memory barrier it falls back to
        assert!(
            text.find("extern \"C\" bool nmb_encoder_memory_barrier(").unwrap()
                < text.find("extern \"C\" bool nmb_encoder_texture_barrier(").unwrap()
        );
        assert!(text.contains("- (void)textureBarrier {bool (*f)(NmbEncoder *)=nbRenderTargetBarrier();if(f)ENCODE([self check:f(self.handle) what:\"textureBarrier\"]);}"));
        let scope = text
            .lines()
            .find(|l| l.starts_with("- (void)memoryBarrierWithScope:(MTLBarrierScope)s afterStages:"))
            .unwrap();
        let (empty, rt, full) = (
            scope.find("if(!s)return;").unwrap(),
            scope.find("if((s&~(MTLBarrierScope)4)==0){").unwrap(),
            scope.find("nmb_encoder_memory_barrier(self.handle)").unwrap(),
        );
        assert!(empty < rt && rt < full, "{scope}");
        assert!(scope[rt..full].contains("nbRenderTargetBarrier()") && scope[rt..full].contains("return;}"), "{scope}");
        let resources =
            text.lines().find(|l| l.contains("memoryBarrierWithResources:") && l.contains("afterStages:")).unwrap();
        assert!(
            resources.contains("nmb_encoder_memory_barrier(self.handle)") && !resources.contains("texture_barrier")
        );
        // the compute encoder's stay the full barrier
        assert!(text.contains(
            "- (void)memoryBarrierWithScope:(MTLBarrierScope)s {(void)s;if(nmb_encoder_memory_barrier)ENCODE("
        ));
        assert!(!text.contains("|| isRenderServer();"));
        assert!(text.contains(" return access(\"/private/var/ngpu/debug/encode-priority\",F_OK)==0;\n}\n"));
        assert!(text.contains(" if(access(\"/private/var/ngpu/debug/no-encode-priority\",F_OK)==0)return false;\n"));
    }

    /// The surface use rule as `frontend_camera_edits` leaves the frontend (SURFACE_USE_ONEIOS): the import says whether the
    /// process's GPU wrote its surface, a commit marks the written ones before its use-count loop and gives the converted
    /// textures' lifetime counts back only after that loop, a texture over a written surface is made counted by command,
    /// and the idle timer says the surface use line every fifth tick, its report declared before the timer and defined
    /// after the state it reads.
    /// The GT and GQ rows' window: defined before the completion that adds to it, which adds each command buffer once.
    fn check_gpu_time(text: &str) {
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("no {needle:?}"));
        assert!(
            at("static void oneiosGpuWindowAdd(NBCommandBuffer *commandBuffer) {")
                < at("static void completed(void *context) {")
        );
        assert!(text.contains(
            "extern \"C\" size_t native_bridge_metal_gpu_window(uint64_t *out,size_t count,char *labels,size_t size) {"
        ));
        assert_eq!(text.matches("  oneiosGpuWindowAdd(commandBuffer);\n").count(), 1);
        assert!(at("  oneiosGpuWindowAdd(commandBuffer);\n") > at("static void completed(void *context) {"));
    }

    fn check_surface_copies(text: &str) {
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("no {needle:?}"));
        // The announcer and the timers come before every use: the commit, the submit and the iosurface texture method.
        let defined = at("static void oneiosAnnounceSurfaceWrites(NSMutableSet *surfaces) {");
        assert!(defined < at("@implementation NBCommandBuffer"));
        assert!(at("@property(atomic) uint32_t oneiosSeenSeed;") < defined);
        assert!(at("@property(atomic) BOOL oneiosSeedMoves;") < defined);
        // the import (surfaceImport, declared with NBTexture), never -buffer, which is nil for a texture over a surface
        assert!(at("- (NBBuffer *)surfaceImport;") < defined);
        assert!(text.contains("  NBBuffer *buffer=texture.surfaceImport;IOSurfaceRef surface=texture.surface;\n"));
        assert!(text.contains("  if(seen==seed && buffer.oneiosSeedMoves)continue;\n"));
        // the bytes are compared only after the seed rule kept nothing, and before the announcement
        assert!(
            at("  if(seen==seed && buffer.oneiosSeedMoves)continue;\n")
                < at("  if(compared && nmb_buffer_host_bytes_moved && !nmb_buffer_host_bytes_moved(buffer.handle,256u<<10))")
        );
        assert!(
            at("!nmb_buffer_host_bytes_moved(buffer.handle,256u<<10)")
                < at("  nmb_buffer_host_writes_done(buffer.handle);gOneiosSurfacesAnnounced++;\n")
        );
        // zm64: the thread clock (syscall 482) killed backboardd, whose sandbox denies it fatally. The
        // command buffer's CPU stamps stay the pinned frontend's thread_info ones, which every sandbox allowed.
        assert!(text.contains("createCpu=threadCpuUs();") && text.contains(" commitCpu=threadCpuUs();commitTid="));
        let submit = at("- (void)submit {\n OneiosTimer oneiosTimed(gOneiosSubmitUs);\n");
        assert!(submit < at("  oneiosAnnounceSurfaceWrites(_surfaces);\n  flushSurfaces(_surfaces);\n"));
        assert!(at("{OneiosTimer oneiosTimed(gOneiosSyncUs);surfaceTicket=surfacesync::begin(") > defined);
        assert!(at(" OneiosTimer oneiosTimed(gOneiosSurfaceTextureUs);") > defined);
        // The window reads the timers, defined before it.
        assert!(at("out[5]=gOneiosSubmitUs.exchange(0);") > defined);
        assert_eq!(text.matches("oneiosAnnounceSurfaceWrites(_surfaces);").count(), 1);
    }

    /// The compute encoder implements the setters NRFV4 and CMImaging send it (the dyld cache's call sites, 24B156), each
    /// in its own `@implementation NBComputeEncoder`: a selector its protocol declares and it lacks is dropped by
    /// `forwardInvocation:` (zm73-zm75: setImageblockWidth:height:, every photograph green), now said once a process.
    fn check_imageblock(text: &str) {
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("no {needle:?}"));
        let begin = at("@implementation NBComputeEncoder\n");
        let end = begin + text[begin..].find("\n@end\n").expect("the implementation's end");
        let encoder = &text[begin..end];
        for selector in [
            "- (void)setComputePipelineState:(id<MTLComputePipelineState>)state {",
            "- (void)setTexture:(id<MTLTexture>)t atIndex:(NSUInteger)i {",
            "- (void)setBuffer:(id<MTLBuffer>)b offset:(NSUInteger)o atIndex:(NSUInteger)i {",
            "- (void)setBytes:(const void *)p length:(NSUInteger)n atIndex:(NSUInteger)i {",
            "- (void)setThreadgroupMemoryLength:(NSUInteger)n atIndex:(NSUInteger)i {",
            "- (void)setImageblockWidth:(NSUInteger)w height:(NSUInteger)h {",
            "- (void)dispatchThreads:(MTLSize)t threadsPerThreadgroup:(MTLSize)g {",
            "- (void)dispatchThreadgroups:(MTLSize)t threadsPerThreadgroup:(MTLSize)g {",
        ] {
            assert_eq!(encoder.matches(selector).count(), 1, "NBComputeEncoder: {selector}");
        }
        assert!(encoder.contains("nmb_compute_set_imageblock_size(self.handle,(uint32_t)w,(uint32_t)h)"));
        // the weak declaration and the drop note come before every use
        let declared = at(
            "extern \"C\" bool nmb_compute_set_imageblock_size(NmbEncoder *,uint32_t,uint32_t) __attribute__((weak));",
        );
        assert!(declared < begin);
        let noted = at("static void oneiosNoteDropped(NSInvocation *invocation) {");
        assert!(noted < at("static void answerMissing(NSInvocation *invocation) {\n oneiosNoteDropped(invocation);\n"));
        assert_eq!(text.matches(" oneiosNoteDropped(invocation);\n").count(), 1);
    }

    /// A command buffer's `setLabel:` keeps the label and gives it to the rt bridge (the GPU readback tool), declared weak
    /// before the implementation.
    fn check_label(text: &str) {
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("no {needle:?}"));
        let begin = at("@implementation NBCommandBuffer\n");
        let end = begin + text[begin..].find("\n@end\n").expect("the implementation's end");
        assert_eq!(text[begin..end].matches("- (void)setLabel:(NSString *)label {[super setLabel:label];").count(), 1);
        assert!(
            at("extern \"C\" void nmb_command_buffer_set_label(NmbCommandBuffer *,const char *) __attribute__((weak));")
                < begin
        );
    }

    fn check_queue_priority(text: &str) {
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("no {needle:?}"));
        // The bridge's call is declared weak and tested before it is called; the note is defined after the queue's
        // interface and before its implementation, and each of the two setters calls it once, before the process-wide
        // forward, which stays.
        let declared =
            at("extern \"C\" void nmb_queue_set_gpu_priority(NmbQueue *,uint32_t,uint32_t) __attribute__((weak));");
        let defined = at("static void oneiosQueueAsk(NBQueue *queue,uint32_t priority,uint32_t background) {");
        let begin = at("@implementation NBQueue\n");
        assert!(declared < defined && at("@interface NBQueue : NBObject\n") < defined && defined < begin);
        assert!(at("if(nmb_queue_set_gpu_priority && queue.handle)nmb_queue_set_gpu_priority(") > defined);
        let end = begin + text[begin..].find("\n@end\n").expect("the implementation's end");
        let body = &text[begin..end];
        assert_eq!(body.matches(" oneiosQueueAsk(self,(uint32_t)priority,0);\n gAskFg.store(").count(), 1);
        assert_eq!(body.matches(" oneiosQueueAsk(self,(uint32_t)priority,1);\n gAskBg.store(").count(), 1);
        assert_eq!(body.matches("nbForwardPriority(").count(), 2);
        // the lines keep the prefixes the frontend's harmlessProblem knows
        assert!(text.contains("background?\"setBackgroundGPUPriority\":\"setGPUPriority\""));
        assert!(text.contains("NBLOG(@\"native-metal: %s:%u of queue %p"));
    }

    fn check_encode_thread(text: &str) {
        assert!(text.contains(" bool workerWaiting=false;\n uint32_t drainWaiters=0;\n};"));
        assert!(text.contains("    if(t.batches.empty()) {\n     t.workerWaiting=true;\n     t.work.wait(lock,[&]{return !t.batches.empty();});\n     t.workerWaiting=false;\n    }\n"));
        assert!(text.contains("lock.lock();t.spare.push_back(batch);t.done++;if(t.drainWaiters)t.idle.notify_all();"));
        assert!(text.contains(" bool wake=false;\n {std::lock_guard<std::mutex> lock(t.lock);t.batches.push_back(tBatch);t.queued++;tBatch=nullptr;if(t.workerWaiting){t.workerWaiting=false;wake=true;}}\n if(wake)t.work.notify_one();\n"));
        // The batch size and the flush at endEncoding stay (the worker starts on an encoder while the next records).
        assert!(text.contains(" if(tBatch->count>=64)encodeFlush();\n"));
        assert!(text.contains(" if(t.done<target) {\n  t.drainWaiters++;\n  t.idle.wait(lock,[&]{return t.done>=target;});\n  t.drainWaiters--;\n }\n"));
        assert!(text.contains("[self check:nmb_encoder_end(handle) what:\"endEncoding\"]);\n encodeFlush();\n"));
        // commit and encodeDrain still flush
        assert!(text.contains(" ENCODE([self submit]);\n encodeFlush();\n"));
        assert!(text.contains(
            "static void encodeDrain() {\n if(!encodeThreadOn() || onEncodeQueue())return;\n encodeFlush();\n"
        ));
    }

    #[test]
    fn encode_thread_batching_and_conditional_wake() {
        let exact_snippet = concat!(
            "struct EncodeThread {\n",
            " std::mutex lock;\n",
            " std::condition_variable work,idle;\n",
            " std::deque<EncodeBatch *> batches;\n",
            " std::vector<EncodeBatch *> spare;\n",
            " uint64_t queued=0,done=0;\n",
            "};\n",
            "   for(;;) {\n",
            "    t.work.wait(lock,[&]{return !t.batches.empty();});\n",
            "    EncodeBatch *batch=t.batches.front();t.batches.pop_front();\n",
            "    lock.unlock();\n",
            "    @autoreleasepool {batch->run();}\n",
            "    lock.lock();t.spare.push_back(batch);t.done++;t.idle.notify_all();\n",
            "   }\n",
            "static void encodeFlush() {\n",
            " if(!tBatch || !tBatch->count)return;\n",
            " EncodeThread &t=encodeThread();\n",
            " {std::lock_guard<std::mutex> lock(t.lock);t.batches.push_back(tBatch);t.queued++;tBatch=nullptr;}\n",
            " t.work.notify_one();\n",
            "}\n",
            "template<class F> static void encodeLater(F &&work) {\n",
            " tBatch->add(std::forward<F>(work));\n",
            " if(tBatch->count>=64)encodeFlush();\n",
            "}\n",
            "static void encodeDrain() {\n",
            " if(!encodeThreadOn() || onEncodeQueue())return;\n",
            " encodeFlush();\n",
            " EncodeThread &t=encodeThread();\n",
            " std::unique_lock<std::mutex> lock(t.lock);\n",
            " const uint64_t target=t.queued;\n",
            " t.idle.wait(lock,[&]{return t.done>=target;});\n",
            "}\n",
            "- (void)endEncoding {\n",
            " ENCODE(NmbEncoder *handle=self->_handle;self->_handle=nullptr;\n",
            "        if(!handle){[self->_commandBuffer refuse:@\"endEncoding twice\"];return;}\n",
            "        [self check:nmb_encoder_end(handle) what:\"endEncoding\"]);\n",
            " encodeFlush();\n",
            "}\n",
            "- (void)commit {\n",
            " ENCODE([self submit]);\n",
            " encodeFlush();\n",
            "}\n",
        );
        let dir = std::env::temp_dir().join(format!("oneios-ios-encode-thread-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("d/F.mm"), exact_snippet).unwrap();
        edit(&dir, "d/F.mm", &encode_thread_frontend_edits()).unwrap();
        let after = std::fs::read_to_string(dir.join("d/F.mm")).unwrap();
        check_encode_thread(&after);

        // Fails loudly if upstream context changes (e.g. threshold or flush call shifted).
        let drifted = exact_snippet.replace(" t.work.notify_one();\n", " t.work.notify_all();\n");
        std::fs::write(dir.join("d/F.mm"), drifted).unwrap();
        let err = edit(&dir, "d/F.mm", &encode_thread_frontend_edits()).unwrap_err();
        assert!(err.to_string().contains("no longer has exactly one"), "{err}");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn check_refusals(text: &str) {
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("no {needle:?}"));
        // The note is defined at file scope before the command buffer's implementation, and called once from each of
        // the two ends: the frontend's refusal and the runtime's error at the completion.
        let defined = at("static void oneiosNoteRefusal(const char *what) {");
        assert!(defined < at("@implementation NBCommandBuffer\n"));
        assert!(at("extern \"C\" uint64_t native_bridge_metal_refusals(char *why,size_t size) {") > defined);
        assert_eq!(text.matches("oneiosNoteRefusal(what.UTF8String);").count(), 1);
        assert_eq!(text.matches("oneiosNoteRefusal(oneiosWhy[0]?oneiosWhy:\"runtime error\");").count(), 1);
        // a refused command buffer has no runtime handle to ask by then; the runtime's error is asked before it goes
        assert!(
            at("if(!self.failedLocally && _handle && nmb_command_buffer_status(_handle)==MTLCommandBufferStatusError)")
                < at("  NmbCommandBuffer *handle=_handle;_handle=nullptr;\n")
        );
    }

    fn check_surface_use(text: &str) {
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("no {needle:?}"));
        assert_eq!(text.matches("@property(atomic) BOOL gpuWritten;").count(), 1);
        assert!(at("@property(atomic) BOOL gpuWritten;") < at("@implementation NBBuffer\n"));
        assert!(text.contains("- (NBBuffer *)surfaceImport {return _surface?_buffer:nil;}"));
        assert!(at("- (NBBuffer *)surfaceImport;") < at("@implementation NBTexture\n"));
        // the default is the new rule; the rule before stays as a switch
        assert!(text.contains("  return 3;\n }();"));
        assert!(text.contains("if(v && !strncmp(v,\"ycbcr\",5))return 1;"));
        assert!(text.contains("strstr(args,\"oneios-surface-use=\")"));
        assert!(text.contains("  case 3:if(imported.gpuWritten)return true;break;\n"));
        assert!(text.contains(" if(surfaceUseByCommand(surface,buffer)) {\n"));
        // commit: mark, count by command, then give the lifetime counts back
        let (mark, count, back) = (
            at(" NSArray *givenBack=nbSurfacesWrittenAtCommit(_surfaces,_writtenSurfaces);\n"),
            at("   IOSurfaceIncrementUseCount(texture.surface);[_surfacesInUse addObject:texture];\n"),
            at(" for(NBTexture *texture in givenBack)IOSurfaceDecrementUseCount(texture.surface);\n"),
        );
        assert!(at(" self.committedUs=nowUs();\n") < mark && mark < count && count < back);
        assert!(at("static NSArray *nbSurfacesWrittenAtCommit(") < mark);
        // the report: declared before the idle timer, defined after the held imports and the counters it reads
        let (declared, timer, defined) = (
            at("static void nbSurfaceUseReport();"),
            at("static unsigned tick;if(++tick%5==0)nbSurfaceUseReport();"),
            at("static void nbSurfaceUseReport() {\n"),
        );
        assert!(declared < timer && timer < defined);
        assert!(at("struct HeldImport {NBBuffer *buffer;IOSurfaceRef surface;};") < defined);
        assert!(
            text.contains("native-metal: surface use (%{public}s): imports %llu (+%llu -%llu), held %llu: in use %llu")
        );
    }

    #[test]
    fn render_target_barriers_and_encode_priority() {
        let dir = std::env::temp_dir().join(format!("oneios-ios-barrier-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        let edits = frontend_camera_edits();
        let stand_in: String = edits.iter().map(|(old, _, _)| format!("{old}\n/* between */\n")).collect();
        std::fs::write(dir.join("d/F.mm"), &stand_in).unwrap();
        edit(&dir, "d/F.mm", &edits).unwrap();
        check_barrier_and_priority(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_stage_edit_makes_a_call_a_sandbox_denies() {
        // zm64: the frontend and the plug-in run in every Metal process, backboardd among them, whose sandbox ends the
        // process at a syscall it denies (`deny(1) syscall-unix 482`, OS_REASON_SANDBOX: the thread clock a GW stamp read
        // killed it every 10 s and iOS never came up). A stage edit uses only calls the pinned code already makes in
        // every process (mapped reads, mach_absolute_time, thread_info): none of these. The names are built from pieces
        // so .github/scripts/check-invariants.sh, which greps this file for them, finds only real uses.
        let banned = [
            ["CLOCK_THREAD", "_CPUTIME_ID"],
            ["CLOCK_PROCESS", "_CPUTIME_ID"],
            ["thread_self", "usage"],
            ["thread_self", "counts"],
            ["proc_pid", "_rusage"],
            ["getrusage", "("],
            ["syscall", "("],
        ]
        .map(|parts| parts.concat());
        let lists = [
            frontend_camera_edits(),
            camera_capture_edits(),
            prime_shaders_edits(),
            pool_row_edits(),
            client_cache_edits(),
            boot_args_plugin_edits(),
            boot_args_frontend_edits(),
            surface_heap_frontend_edits(),
            gpu_time_frontend_edits(),
            surface_copies_frontend_edits(),
            imageblock_frontend_edits(),
            label_frontend_edits(),
            refusal_frontend_edits(),
            queue_priority_frontend_edits(),
            encode_thread_frontend_edits(),
            slow_work_frontend_edits(),
            library_read_frontend_edits(),
        ];
        for (old, new, why) in lists.iter().flatten() {
            for name in &banned {
                assert!(!new.contains(name.as_str()) || old.contains(name.as_str()), "{why}: adds {name}");
            }
        }
    }

    /// Every frontend edit against the pinned NativeMetal's NativeBridgeMetalFrontend.mm (when external/ has it), as
    /// stage_edit makes them: the supportsFamily: block out, then each anchor found exactly once, in order.
    #[test]
    fn the_frontend_edits_fit_the_pinned_frontend() {
        let upstream =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../external/NativeMetal/NativeBridgeMetalFrontend.mm");
        let Ok(text) = std::fs::read_to_string(&upstream) else {
            eprintln!("skipped: no {} (scripts/setup/get-references.sh NativeMetal)", upstream.display());
            return;
        };
        let (begin, end) =
            ("static BOOL (*gFamilyAnswer)(id,SEL,NSInteger);\n", "static void installAnswers(Class cls) {\n");
        let (b, e) = (text.find(begin).unwrap(), text.find(end).unwrap());
        let dir = std::env::temp_dir().join(format!("oneios-ios-frontend-pin-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("d/F.mm"), format!("{}{}", &text[..b], &text[e..])).unwrap();
        edit(&dir, "d/F.mm", &frontend_camera_edits()).unwrap();
        edit(&dir, "d/F.mm", &camera_capture_edits()).unwrap();
        edit(&dir, "d/F.mm", &boot_args_frontend_edits()).unwrap();
        edit(&dir, "d/F.mm", &surface_heap_frontend_edits()).unwrap();
        edit(&dir, "d/F.mm", &gpu_time_frontend_edits()).unwrap();
        edit(&dir, "d/F.mm", &surface_copies_frontend_edits()).unwrap();
        edit(&dir, "d/F.mm", &imageblock_frontend_edits()).unwrap();
        edit(&dir, "d/F.mm", &label_frontend_edits()).unwrap();
        edit(&dir, "d/F.mm", &refusal_frontend_edits()).unwrap();
        edit(&dir, "d/F.mm", &queue_priority_frontend_edits()).unwrap();
        edit(&dir, "d/F.mm", &encode_thread_frontend_edits()).unwrap();
        edit(&dir, "d/F.mm", &slow_work_frontend_edits()).unwrap();
        edit(&dir, "d/F.mm", &library_read_frontend_edits()).unwrap();
        let staged = std::fs::read_to_string(dir.join("d/F.mm")).unwrap();
        assert!(
            !staged.contains("nmb_library_new(gDevice,bytes,size,false)"),
            "a data library goes through oneiosLibraryNew"
        );
        assert!(
            !staged.contains("nmb_library_new(gDevice,bytes.bytes,"),
            "a file library goes through oneiosLibraryNew"
        );
        assert_eq!(staged.matches("oneiosLibraryNew(gDevice,").count(), 2);
        assert!(
            staged.contains("native-metal: library make %llu ms on %{public}s, %llu KiB from %{public}s: read %llu ms")
        );
        assert_eq!(staged.matches("oneiosLibraryTimed(how,length,").count(), 1, "one timing line per make");
        // lib1: the process's kept library asked before the read, a made one kept
        assert_eq!(staged.matches("handle=nmb_library_find(device,bytes,length);").count(), 1);
        assert_eq!(staged.matches("(void)nmb_library_keep(handle);").count(), 1);
        // lib2: a file's first make from its mapping, before the read; the line has the functions asked and the makes' kinds
        assert_eq!(staged.matches("handle=nmb_library_new_file(device,path,length,bytes,").count(), 1);
        assert!(
            staged.find("nmb_library_new_file(device,path").unwrap()
                < staged.find("const int fd=open(path,O_RDONLY|O_CLOEXEC);").unwrap()
        );
        assert!(staged.contains("functions asked %llu of %llu made; makes from a file's mapping %llu, copied %llu"));
        assert!(staged.contains("the process's library cache: %{public}s %llu given, %llu not found"));
        assert!(std::fs::read_to_string(dir.join("d/F.mm"))
            .unwrap()
            .contains("if(took>=30000)oneiosSlowWork(this,took);"));
        assert!(!std::fs::read_to_string(dir.join("d/F.mm")).unwrap().contains("char args[1100]"));
        check_barrier_and_priority(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        check_camera_capture(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        check_surface_use(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        check_gpu_time(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        check_surface_copies(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        check_imageblock(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        check_label(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        check_refusals(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        check_queue_priority(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        check_encode_thread(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        // the own kernel calls line's counters are declared before the namespaces that count
        let staged = std::fs::read_to_string(dir.join("d/F.mm")).unwrap();
        // the host imports line reads the import counters the pinned frontend declares before it
        let report = staged.find("static void nbOwnCallsReport() {").unwrap();
        assert!(staged.find("static std::atomic<uint64_t> gNoCopyAll,").unwrap() < report);
        for counter in ["gNoCopyReleased", "gSurfaceImportsMade", "gSurfaceImportsReleased"] {
            assert!(staged.find(counter).unwrap() < report, "{counter} declared after the report");
        }
        assert!(
            staged.find("static std::atomic<uint64_t> gOneiosOwnCalls[3];") < staged.find("namespace displayhold {")
                && staged.contains("namespace displayhold {")
        );
        // The plug-in script applies userland/metal/trace-metal-surfaces.patch to the edited frontend with no fuzz
        // (patch -F 0): its context must still be there after these edits (when the host has patch(1)).
        let trace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../userland/metal/trace-metal-surfaces.patch");
        std::fs::copy(dir.join("d/F.mm"), dir.join("NativeBridgeMetalFrontend.mm")).unwrap();
        match std::process::Command::new("patch")
            .args(["-s", "-F", "0", "-p1", "--dry-run", "-d"])
            .arg(&dir)
            .arg("-i")
            .arg(&trace)
            .output()
        {
            Ok(out) => assert!(
                out.status.success(),
                "trace-metal-surfaces.patch no longer applies after the edits: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
            Err(e) => eprintln!("skipped the trace patch check: no patch(1): {e}"),
        }
        // Also verify client_cache_edits and pool_row_edits against the pinned NativeAdrenoMetalPlugin.mm.
        let plugin =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../external/NativeMetal/NativeAdrenoMetalPlugin.mm");
        if let Ok(ptext) = std::fs::read_to_string(&plugin) {
            std::fs::write(dir.join("d/P.mm"), &ptext).unwrap();
            edit(&dir, "d/P.mm", &pool_row_edits()).unwrap();
            edit(&dir, "d/P.mm", &client_cache_edits()).unwrap();
            let patched = std::fs::read_to_string(dir.join("d/P.mm")).unwrap();
            assert!(patched.contains("clientPersistentCache(candidates[1], candidates[2]"));
            assert!(patched.contains("if (!device && !usable) {"));
            // zm68: a missing selector's problem row names the selector whole
            assert!(patched.contains("oneiosMissing = std::string(\"missing \") + (selector + 1);"));
            assert!(patched.contains("if (length <= room) strlcpy(shown, detail, room + 1);"));
            assert!(patched.contains("if (!strcmp(step, \"problem\") && length > room)"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mesa_cross_compile_args_get_darwin_c_source() {
        // the upstream line as Droid-VM-UniXNU's build-turnip-darwin.py has it
        let dir = std::env::temp_dir().join(format!("oneios-ios-turnip-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("s")).unwrap();
        let line = "        ''.join('%s = %r\\n' % (k, flags) for k in ('c_args', 'cpp_args', 'objc_args', 'c_link_args', 'cpp_link_args',\n";
        std::fs::write(dir.join("s/t.py"), line).unwrap();
        edit(&dir, "s/t.py", &[(TURNIP_CROSS_ARGS, TURNIP_CROSS_ARGS_DARWIN.into(), TURNIP_CROSS_ARGS_WHY)]).unwrap();
        let text = std::fs::read_to_string(dir.join("s/t.py")).unwrap();
        assert!(text.contains("(k, flags + ([] if 'link' in k else ['-D_DARWIN_C_SOURCE'])) for k in ('c_args',"));
        assert!(text.ends_with("'cpp_link_args',\n"));
        // a second stage of the same copy finds no upstream line: refused, as every other edit
        assert!(edit(&dir, "s/t.py", &[(TURNIP_CROSS_ARGS, TURNIP_CROSS_ARGS_DARWIN.into(), TURNIP_CROSS_ARGS_WHY)])
            .is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// functionConstantsDictionary and the residency sets, as `camera_capture_edits` leaves the frontend: the class and its
    /// helper before NBFunction's implementation (which answers through it), the set before the device methods that make it.
    fn check_camera_capture(text: &str) {
        let helper = text.find("static NSDictionary *nbFunctionConstants(NBFunction *function) {").unwrap();
        assert!(helper < text.find("@implementation NBFunction\n").unwrap());
        assert!(
            text.find("- (NSDictionary *)functionConstantsDictionary {return nbFunctionConstants(self);}").unwrap()
                > helper
        );
        assert!(text
            .contains("extern \"C\" int64_t nmb_function_constant_count(const NmbFunction *) __attribute__((weak));"));
        assert!(text.contains("if(!nmb_function_constant_count || !nmb_function_constant_at) {"));
        let set = text.find("@interface NBResidencySet : NBObject\n").unwrap();
        assert!(set < text.find("@interface NBDeviceMethods : NSObject\n").unwrap());
        assert!(set < text.find("- (id)newResidencySetWithDescriptor:(id)d error:(NSError **)error {").unwrap());
        assert!(text.contains("_allocations=[NSHashTable weakObjectsHashTable]"));
        assert!(text.contains("- (void)addResidencySet:(id)set {(void)set;}"));
        assert!(text.contains("- (void)useResidencySet:(id)set {(void)set;}"));
        assert!(text.contains("{\"NBResidencySet\",\"MTLResidencySet\"}"));
        assert!(text.contains("- (id<MTLBuffer>)newBufferWithIOSurface:(IOSurfaceRef)surface {"));
        assert!(
            text.find("static id nbRefusedSpecialization(").unwrap()
                < text.find("@implementation NBFunction\n").unwrap()
        );
        assert_eq!(text.matches("return nbRefusedSpecialization(name,").count(), 3);
    }

    #[test]
    fn the_plugin_reads_the_whole_boot_args() {
        let upstream =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../external/NativeMetal/NativeAdrenoMetalPlugin.mm");
        let Ok(text) = std::fs::read_to_string(&upstream) else {
            eprintln!("skipped: no {} (scripts/setup/get-references.sh NativeMetal)", upstream.display());
            return;
        };
        let dir = std::env::temp_dir().join(format!("oneios-ios-plugin-bootargs-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("d/P.mm"), text).unwrap();
        edit(&dir, "d/P.mm", &boot_args_plugin_edits()).unwrap();
        let edited = std::fs::read_to_string(dir.join("d/P.mm")).unwrap();
        assert!(!edited.contains("char args[1024]") && !edited.contains("char args[1100]"));
        assert_eq!(edited.matches("char args[4096]").count(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn the_camera_capture_edits_apply_once_each() {
        let dir = std::env::temp_dir().join(format!("oneios-ios-capture-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        let edits = camera_capture_edits();
        let stand_in: String = edits.iter().map(|(old, _, _)| format!("{old}\n/* between */\n")).collect();
        std::fs::write(dir.join("d/F.mm"), &stand_in).unwrap();
        edit(&dir, "d/F.mm", &edits).unwrap();
        check_camera_capture(&std::fs::read_to_string(dir.join("d/F.mm")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn the_camera_edits_apply_once_each() {
        let dir = std::env::temp_dir().join(format!("oneios-ios-frontend-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        let edits = frontend_camera_edits();
        let stand_in: String = edits.iter().map(|(old, _, _)| format!("{old}\n/* between */\n")).collect();
        std::fs::write(dir.join("d/F.mm"), &stand_in).unwrap();
        edit(&dir, "d/F.mm", &edits).unwrap();
        let text = std::fs::read_to_string(dir.join("d/F.mm")).unwrap();
        assert_eq!(text.matches("static uint64_t nbKnownOptions(uint64_t raw,const char *what) {").count(), 1);
        assert_eq!(text.matches("nbKnownOptions(").count(), 8);
        assert!(
            text.contains("pipelineLibrary:(id)library\n                                 error:(NSError **)error {")
        );
        assert!(text.contains("heap.options=(MTLResourceOptions)heapOptions;"));
        // NativeMetal 3c46b5e: the rebuilt function is declared before the retry's block, not inside it
        assert!(text.contains(
            " NBFunction *rebuilt=nil;\n if(!handle) {\n  rebuilt=zeroRestFunction((NBFunction *)d.computeFunction);\n"
        ));
        assert!(!text.contains("  NBFunction *rebuilt=zeroRestFunction((NBFunction *)d.computeFunction);"));
        assert!(text.contains("static dispatch_source_t timer=dispatch_source_create("));
        assert!(text.contains("- (BOOL)isCompressed {"));
        // zm68: CMCapture's photo fusion asks these; each answered nil through the forwarder
        assert!(text.contains("- (NSUInteger)compressionFeedback {return 0;}"));
        assert!(text.contains(
            "@implementation NBComputeEncoder\n- (MTLDispatchType)dispatchType {return MTLDispatchTypeSerial;}\n"
        ));
        assert!(text.contains("- (void)insertCompressedTextureReinterpretationFlush {}\n"));
        // zm66/zm68: a function absent from its library is nil with a log line, not a problem row
        assert!(text.contains("  if([oneiosWhy containsString:@\"EntryNotFound\"]) {\n"));
        assert!(text.contains(
            "  } else noteProblem([NSString stringWithFormat:@\"specialized function %@: %@\",name,oneiosWhy]);\n"
        ));
        assert!(!text
            .contains("noteProblem([NSString stringWithFormat:@\"specialized function %@: %@\",name,lastError()]);"));
        assert!(text.contains("- (id)returnType {return nil;}"));
        assert!(text.contains("- (NSArray *)arguments {return @[];}"));
        assert!(text.contains("- (uint64_t)globalTraceObjectID {"));
        assert!(text.contains("- (void)__waitUntilCompletedAsync:(MTLCommandBufferHandler)block {"));
        assert!(text.contains("sel_registerName(\"iosurfaceTextureAlignmentBytes\")"));
        assert!(text.contains("if(surfaceUseByCommand(surface,buffer))"));
        assert!(text.contains("NSArray *givenBack=nbSurfacesWrittenAtCommit(_surfaces,_writtenSurfaces);"));
        assert!(text.contains("@property(atomic) BOOL gpuWritten;"));
        assert!(text.contains("if(++tick%5==0)nbSurfaceUseReport();"));
        assert!(text.contains("   trimHeldImports(false);\n   nbFreeTrimTick();"));
        // the GPU pool tight under low guest free memory (rt 0073): defined before the idle timer, off without the word
        assert!(text.contains("static void nbFreeTrimTick() {"));
        assert!(text.find("static void nbFreeTrimTick() {") < text.find("static void watchIdleMemory() {"));
        assert!(text.contains("strstr(args,\"oneios-gpu-free-trim-mib=\")"));
        assert!(text.contains("if(!limit || !gDevice || !nmb_device_set_memory_tight)return;"));
        // perf1/perf2: tight only while the compressor works now (N/4 MiB a second), not from free pages or what it holds
        assert!(text.contains("if(!tight && freeMib<limit && hot && now>=notBefore){"));
        // perf4: an entry that frees nothing is undone at once and not tried again for 10 s
        assert!(text.contains("   (void)nmb_device_set_memory_tight(gDevice,false);\n   notBefore=now+10*NSEC_PER_SEC;idle++;\n   return;"));
        assert!(text.contains("if((freeMib>=2*limit || now-hotAt>=10*NSEC_PER_SEC) && now-since>=10*NSEC_PER_SEC){"));
        assert!(text.contains(" const bool hot=packedMibs*4>=limit;\n"));
        assert!(!text.contains("compressor_page_count"));
        assert!(!text.contains("if(!tight && freeMib<limit){"));
        // the host imports line beside it, from the frontend's own import counters
        assert!(text.contains(
            "native-metal: 30 s host imports: no-copy buffers +%llu (freed +%llu), surfaces +%llu (freed +%llu)"
        ));
        // the own kernel calls line: counters declared before the idle timer and the namespaces that count, one count at
        // each call site, said every 15th tick
        let own = text.find("static std::atomic<uint64_t> gOneiosOwnCalls[3];").unwrap();
        assert!(Some(own) < text.find("static void watchIdleMemory() {"));
        assert!(text.contains("   static unsigned own;if(++own%15==0)nbOwnCallsReport();"));
        assert_eq!(text.matches("gOneiosOwnCalls[0].fetch_add(1,").count(), 1);
        assert_eq!(text.matches("gOneiosOwnCalls[1].fetch_add(1,").count(), 1);
        assert_eq!(text.matches("gOneiosOwnCalls[2].fetch_add(1,").count(), 2);
        assert!(text.contains(
            " gOneiosOwnCalls[0].fetch_add(1,std::memory_order_relaxed);   // OneiOS: the own kernel calls line\n uint32_t in[4]={0x4e544e4cu,0x7200+10};"
        ));
        assert!(text.contains(
            "native-metal: 30 s own kernel calls: display holds %llu, surface tickets %llu, completion hops %llu"
        ));
        assert!(text.contains("if(!tQuietProblems)"));
        assert!(text.contains("nbRegionRows(_descriptor.format,r.size.height)"));
        assert!(text.contains("nmb_texture_new_swizzle("));
        assert!(text.contains("nmb_texture_new_on_buffer_swizzle("));
        assert!(text.contains("nmb_texture_new_on_surface_swizzle("));
        assert!(text.contains("nmb_heap_new_texture_swizzle("));
        assert!(text.contains("@property(nonatomic,copy) NSString *sourceName;"));
        assert!(text.contains("prewarm2.log"));
        assert!(text.contains("std::vector<FunctionCache> functions(loaded.size())"));
        assert!(text.contains("if(function && cached<maxFunctions)"));
        assert!(text.contains("resolve(i,p.vertex,p.vertexConstants,vc)"));
        assert!(text.contains("resolve(i,p.fragment,p.fragmentConstants,fc)"));
        assert!(text.contains("native-metal: prewarm functions:"));

        assert!(text.contains("getenv(\"ONEIOS_PREWARM\");return v && !strcmp(v,\"1\")"));
        assert!(text.contains("getenv(\"ONEIOS_PREWARM_ARCHIVE\");return v && !strcmp(v,\"1\")"));
        assert!(text.contains("native-metal: shader cache (%s):"));
        assert!(!text.contains("class_getInstanceSize(base)!=536"));
        // client_cache_edits apply cleanly to a stand-in plugin
        let c_edits = client_cache_edits();
        let c_stand_in: String = c_edits.iter().map(|(old, _, _)| format!("{old}\n/* between */\n")).collect();
        std::fs::write(dir.join("d/P.mm"), &c_stand_in).unwrap();
        edit(&dir, "d/P.mm", &c_edits).unwrap();
        let c_text = std::fs::read_to_string(dir.join("d/P.mm")).unwrap();
        assert!(c_text.contains("clientPersistentCache(candidates[1], candidates[2]"));
        assert!(c_text.contains("static const unsigned order[] = {2, 0, 1};"));
        assert!(c_text.contains("ONEIOS_CLIENT_CACHE"));
        // PrimeShaders.h edits apply once cleanly.
        let prime_edits = prime_shaders_edits();
        let prime_stand_in: String = prime_edits.iter().map(|(old, _, _)| format!("{old}\n/* between */\n")).collect();
        std::fs::write(dir.join("d/P.h"), &prime_stand_in).unwrap();
        edit(&dir, "d/P.h", &prime_edits).unwrap();
        let prime_text = std::fs::read_to_string(dir.join("d/P.h")).unwrap();
        assert!(prime_text.contains("#include \"OneiOSTurnipBuild.h\""));
        assert!(prime_text.contains("ONEIOS_TURNIP_BUILD"));
        assert!(prime_text.contains("MH_MAGIC_64"));
        assert!(prime_text.contains("hasPrefix:@\"tile_\""));
        // a frontend that no longer has an anchor is refused, not built without the fix
        std::fs::write(dir.join("d/F.mm"), "nothing").unwrap();
        assert!(edit(&dir, "d/F.mm", &edits).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_addon_holds_the_camera_plugin_and_the_metal_bundle() {
        let dir = std::env::temp_dir().join(format!("oneios-ios-addon2-{}", std::process::id()));
        let (b, cam) = (dir.join("B.bundle"), dir.join("camera"));
        std::fs::create_dir_all(&b).unwrap();
        std::fs::create_dir_all(&cam).unwrap();
        std::fs::write(b.join("Info.plist"), b"<plist/>").unwrap();
        std::fs::write(cam.join("H9ISP.mediacapture"), b"not a Mach-O").unwrap();
        // the camera plug-in alone: one file under camera/, no Metal file (hosted 0090 keeps the seed's Metal plug-in)
        let out = dir.join("c.gpuaddon");
        addon(&out, None, Some(&cam), None).unwrap();
        let files = read_gpuaddon(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(
            files.iter().map(|f| (f.0.as_str(), f.1)).collect::<Vec<_>>(),
            vec![("camera/MediaCapture/H9ISP.mediacapture", 0o644)]
        );
        assert_eq!(files[0].2, b"not a Mach-O");
        // no Mach-O in it: an empty CDHash list
        assert_eq!(std::fs::read_to_string(dir.join("c.gpuaddon.cdhashes")).unwrap(), "");
        // both: the Metal files first (as `ios gpuaddon` writes them), then the camera's; the file itself is taken too
        let both = dir.join("b.gpuaddon");
        addon(&both, Some(&b), Some(&cam.join("H9ISP.mediacapture")), None).unwrap();
        let names: Vec<String> =
            read_gpuaddon(&std::fs::read(&both).unwrap()).unwrap().into_iter().map(|f| f.0).collect();
        assert_eq!(
            names,
            [
                "addons/NativeAdrenoMetal.bundle/Info.plist",
                "addons/NativeAdrenoMetal.publish",
                "camera/MediaCapture/H9ISP.mediacapture"
            ]
        );
        // the Metal part is byte for byte `ios gpuaddon`'s
        let metal = dir.join("m.gpuaddon");
        gpuaddon(&b, &metal, None).unwrap();
        addon(&dir.join("m2.gpuaddon"), Some(&b), None, None).unwrap();
        assert_eq!(std::fs::read(&metal).unwrap(), std::fs::read(dir.join("m2.gpuaddon")).unwrap());
        // refusals: nothing asked for, a file of another name
        assert!(addon(&dir.join("x"), None, None, None).is_err());
        std::fs::write(dir.join("other.dylib"), b"x").unwrap();
        assert!(addon(&dir.join("x"), None, Some(&dir.join("other.dylib")), None).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn addon_with_compat_packs_dylibs_and_writes_cdhashes() {
        use sha2::Digest;
        let dir = std::env::temp_dir().join(format!("oneios-ios-addon-compat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let compat = dir.join("compat");
        std::fs::create_dir_all(&compat).unwrap();

        let make_signed = |ident: &str| -> Vec<u8> {
            let payload = ident.as_bytes();
            let mut ident_z = ident.as_bytes().to_vec();
            ident_z.push(0);
            let hash_offset = 44 + ident_z.len() as u32;
            let code_hash = sha2::Sha256::digest(payload).to_vec();
            let mut fields = Vec::new();
            for value in [0x20400u32, 0x2, hash_offset, 44, 0, 1, payload.len() as u32] {
                fields.extend_from_slice(&value.to_be_bytes());
            }
            fields.extend_from_slice(&[32, 2, 0, 12]);
            fields.extend_from_slice(&0u32.to_be_bytes());
            let mut directory = vec![0xFADE0C02u32.to_be_bytes().as_slice()].concat();
            directory.extend_from_slice(&((8 + fields.len() + ident_z.len() + code_hash.len()) as u32).to_be_bytes());
            directory.extend_from_slice(&fields);
            directory.extend_from_slice(&ident_z);
            directory.extend_from_slice(&code_hash);
            let mut signature = Vec::new();
            for value in [0xFADE0CC0u32, 20 + directory.len() as u32, 1, 0, 20] {
                signature.extend_from_slice(&value.to_be_bytes());
            }
            signature.extend_from_slice(&directory);
            let build: Vec<u8> =
                [0x32u32, 24, 2, 27 << 16, 27 << 16, 0].into_iter().flat_map(u32::to_le_bytes).collect();
            let commands_size = build.len() as u32 + 16;
            let signature_offset = 32 + commands_size + payload.len() as u32;
            let mut data = Vec::new();
            for value in [0xFEEDFACFu32, 0x0100000C, 0x8000_0002u32, 6, 2, commands_size, 0, 0] {
                data.extend_from_slice(&value.to_le_bytes());
            }
            data.extend_from_slice(&build);
            for value in [0x1Du32, 16, signature_offset, signature.len() as u32] {
                data.extend_from_slice(&value.to_le_bytes());
            }
            data.extend_from_slice(payload);
            data.extend_from_slice(&signature);
            data
        };

        let mut expected_hashes = String::new();
        for (name, id) in [
            ("liboneios-appleid.dylib", "org.oneios.compat.appleid"),
            ("liboneios-activation.dylib", "org.oneios.compat.activation"),
            ("liboneios-location.dylib", "org.oneios.compat.location"),
        ] {
            let bytes = make_signed(id);
            let cd = oneios_tweaks::macho::describe(&bytes).unwrap()[0].cdhash.clone();
            expected_hashes.push_str(&format!("{cd} addons/{name}\n"));
            std::fs::write(compat.join(name), bytes).unwrap();
        }

        let out = dir.join("compat.gpuaddon");
        addon_with(&out, None, None, None, Some(&compat), None, false, None).unwrap();
        let files = read_gpuaddon(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(
            files.iter().map(|(n, m, _)| (n.as_str(), *m)).collect::<Vec<_>>(),
            vec![
                ("addons/liboneios-appleid.dylib", 0o755),
                ("addons/liboneios-activation.dylib", 0o755),
                ("addons/liboneios-location.dylib", 0o755),
            ]
        );
        assert_eq!(std::fs::read_to_string(dir.join("compat.gpuaddon.cdhashes")).unwrap(), expected_hashes);

        // Unsigned compat dylib is refused
        std::fs::write(compat.join("liboneios-activation.dylib"), b"unsigned").unwrap();
        assert!(addon_with(&dir.join("bad1.gpuaddon"), None, None, None, Some(&compat), None, false, None).is_err());

        // Missing compat dylib is refused
        std::fs::remove_file(compat.join("liboneios-activation.dylib")).unwrap();
        assert!(addon_with(&dir.join("bad2.gpuaddon"), None, None, None, Some(&compat), None, false, None).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// The command pool row (userland/metal/CommandPoolRow.inc, appended by build.sh after this edit): its start declared
/// near the top of the plug-in and called where a process gets its device, the render server's path and a client's
/// (docs/gpu.md, "Who keeps a blob").
fn pool_row_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "static unsigned gClientPort;\n",
            "static unsigned gClientPort;\nextern \"C\" void oneios_gpu_pool_row_start(unsigned port);   // CommandPoolRow.inc (OneiOS)\n".into(),
            "declare the command pool row's start (CommandPoolRow.inc)",
        ),
        (
            "        gpu->mark(0x6802);\n        startMemoryWriter();\n",
            "        gpu->mark(0x6802);\n        startMemoryWriter();\n        oneios_gpu_pool_row_start(gpu->port);\n".into(),
            "the render server's command pool row",
        ),
        (
            "        startPassReporter(port);\n        startMemoryWriter();\n",
            "        startPassReporter(port);\n        startMemoryWriter();\n        oneios_gpu_pool_row_start(port);\n".into(),
            "a client's command pool row",
        ),
        (
            concat!(
                "        if (!strncmp(detail, \"native-metal: \", 14)) detail += 14;\n",
                "        char shown[48];\n",
                "        const size_t length = strlen(detail);\n",
                "        if (length <= 46) strlcpy(shown, detail, sizeof shown);\n",
                "        else snprintf(shown, sizeof shown, \"%.18s~%s\", detail, detail + length - 27);\n",
            ),
            concat!(
                "        if (!strncmp(detail, \"native-metal: \", 14)) detail += 14;\n",
                "        // OneiOS (oneios-tool ios metal-stage-edit, zm68: \"missing NBComputeE~etationFlush (answered nil)\" named\n",
                "        // neither the class nor the selector, and the process ended before the rest's rows): a missing selector's\n",
                "        // row is `missing <selector>`, its class and \"(answered nil)\" dropped (iOS's log keeps them), and a problem\n",
                "        // row shows up to the 55 characters the row has after its step.\n",
                "        std::string oneiosMissing;\n",
                "        if (!strncmp(detail, \"missing \", 8)) {\n",
                "            if (const char *selector = strchr(detail + 8, ' ')) {\n",
                "                oneiosMissing = std::string(\"missing \") + (selector + 1);\n",
                "                const size_t answered = oneiosMissing.find(\" (answered nil)\");\n",
                "                if (answered != std::string::npos) oneiosMissing.erase(answered);\n",
                "                detail = oneiosMissing.c_str();\n",
                "            }\n",
                "        }\n",
                "        const size_t room = !strcmp(step, \"problem\") ? 55 : 46;\n",
                "        char shown[56];\n",
                "        const size_t length = strlen(detail);\n",
                "        if (length <= room) strlcpy(shown, detail, room + 1);\n",
                "        else snprintf(shown, sizeof shown, \"%.18s~%s\", detail, detail + length - 27);\n",
            )
            .into(),
            "a problem row names a missing selector whole (zm68), up to 55 characters",
        ),
        (
            "        if (!strcmp(step, \"problem\") && length > 46)\n",
            "        if (!strcmp(step, \"problem\") && length > room)   // OneiOS: a problem shown whole has no parts\n".into(),
            "a problem row shown whole sends no continuation rows",
        ),
    ]
}

/// The plug-in's own readers of `kern.bootargs` (upstream's `ca-triple-buffer=1`, `bootArgSet`, `sheng-tu-debug=`) asked
/// for at most 1023 or 1099 bytes, so `sysctlbyname` failed with ENOMEM on a longer line and the word read as absent:
/// the S25 Ultra's boot-args are 1113 bytes (zm50; docs/gpu.md, "The boot-args read whole"). 4096, all the kernel keeps.
fn boot_args_plugin_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "    char args[1024] = {};\n    size_t size = sizeof(args) - 1;\n    if (strcmp(getprogname(), \"backboardd\") || sysctlbyname(\"kern.bootargs\", args, &size, nullptr, 0) || !strstr(args, \"ca-triple-buffer=1\"))\n",
            "    char args[4096] = {};\n    size_t size = sizeof(args) - 1;\n    if (strcmp(getprogname(), \"backboardd\") || sysctlbyname(\"kern.bootargs\", args, &size, nullptr, 0) || !strstr(args, \"ca-triple-buffer=1\"))\n".into(),
            "ca-triple-buffer= reads the whole boot-args (4096 bytes)",
        ),
        (
            "static bool bootArgSet(const char *key) {\n    char args[1100] = {};\n",
            "static bool bootArgSet(const char *key) {\n    char args[4096] = {};\n".into(),
            "bootArgSet reads the whole boot-args (4096 bytes)",
        ),
        (
            "            char args[1100] = {};\n            size_t size = sizeof args - 1;\n            if (sysctlbyname(\"kern.bootargs\", args, &size, nullptr, 0) == 0)\n                if (const char *at = strstr(args, \"sheng-tu-debug=\")) {\n",
            "            char args[4096] = {};\n            size_t size = sizeof args - 1;\n            if (sysctlbyname(\"kern.bootargs\", args, &size, nullptr, 0) == 0)\n                if (const char *at = strstr(args, \"sheng-tu-debug=\")) {\n".into(),
            "sheng-tu-debug= reads the whole boot-args (4096 bytes)",
        ),
    ]
}

/// The surface ID under a two-plane YCbCr texture's converted image and the always-on refusal of a placed heap texture
/// (zm51, docs/gpu.md "The surfaces under the converted images" and "Textures in a Shared heap"):
/// - a two-plane surface's import is named by its IOSurface ID for the rt bridge at each texture over it
///   (`textureOnSurface`, `nmb_buffer_set_surface_id`, weak: an older bridge has none), which keys rt 0049's shared images on it, not on the mapped address, and counts the surfaces under
///   the images (the GY row);
/// - `-[NBHeap textureWithDescriptor:offset:]` at an explicit offset gives the caller nil when rt refuses the placement,
///   and only said so under log-gpu (GLOG): CMImaging's FigMetalAllocator then failed its photo pyramids with no line of
///   ours (zm51). Said now always, the first 8 and every 256th, with the reason and the texture.
fn surface_heap_frontend_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "static NBTexture *textureOnSurface(NBBuffer *buffer,MTLTextureDescriptor *d,IOSurfaceRef surface,NSUInteger plane,NSUInteger offset,NSUInteger row) {\n",
            concat!(
                "// OneiOS (oneios-tool ios metal-stage-edit): the import named by its IOSurface ID (rt bridge; weak, an older one has none).\n",
                "extern \"C\" void nmb_buffer_set_surface_id(NmbBuffer *,uint32_t) __attribute__((weak));\n",
                "static NBTexture *textureOnSurface(NBBuffer *buffer,MTLTextureDescriptor *d,IOSurfaceRef surface,NSUInteger plane,NSUInteger offset,NSUInteger row) {\n",
                " if(buffer && surface && nmb_buffer_set_surface_id)nmb_buffer_set_surface_id(buffer.handle,IOSurfaceGetID(surface));\n",
            )
            .into(),
            "textureOnSurface names the surface import by its IOSurface ID for rt (nmb_buffer_set_surface_id, weak)",
        ),
        (
            "  GLOG(@\"native-metal: heap texture refused: %@ | fmt",
            concat!(
                "  // OneiOS: a placed texture (an explicit offset) that rt refuses comes back nil: said always, the first 8 and every 256th.\n",
                "  static std::atomic<uint64_t> placedRefused{0};\n",
                "  if(offset!=UINT64_MAX){const uint64_t n=++placedRefused;if(n<=8 || !(n&255))NBLOG(@\"native-metal: placed heap texture refused, nil to the caller (%llu so far): %@ | fmt %lu %lux%lu L%lu usage %lu at %#llx heap %#lx storage %lu type %lu\",\n",
                "   (unsigned long long)n,why,(unsigned long)d.pixelFormat,(unsigned long)d.width,(unsigned long)d.height,(unsigned long)d.mipmapLevelCount,(unsigned long)d.usage,\n",
                "   (unsigned long long)offset,(unsigned long)nmb_heap_size(_handle),(unsigned long)self.storageMode,(unsigned long)_heapType);}\n",
                "  GLOG(@\"native-metal: heap texture refused: %@ | fmt",
            )
            .into(),
            "a placed heap texture's refusal is said always (NBLOG, the first 8 and every 256th)",
        ),
    ]
}

/// The process's GPU time per command buffer and label, for the GT and GQ rows (`userland/metal/CommandPoolRow.inc`, the
/// gpu-time-row thread; docs/gpu.md "Where a client's GPU time goes"). zm55: cameracaptured's preview fell to 1.5-6 fps
/// after each lens switch and no line said whether its GPU work, its encoding or something else took the time (the only GPU
/// times were the render server's, xnuhost's `frame:` and `gpu:` lines). At each completion the runtime's own timestamps
/// (`nmb_command_buffer_gpu_time`, `GPUStartTime`/`GPUEndTime`), the time from the command buffer's making to its commit and
/// its label go into a window, and `native_bridge_metal_gpu_window` reads the window and starts the next.
fn gpu_time_frontend_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "// The runtime's completion: the command buffer's own reference, taken at commit, is given back here.\nstatic void completed(void *context) {\n",
            concat!(
                "// OneiOS (oneios-tool ios metal-stage-edit): the GT and GQ rows' window (userland/metal/CommandPoolRow.inc): the command\n",
                "// buffers completed, their GPU microseconds by the runtime's timestamps, the longest, their making-to-commit microseconds,\n",
                "// and the same by label for the 16 labels of the most GPU time (an unlabelled one is \"-\").\n",
                "struct OneiosGpuWindow {uint64_t n=0,gpuUs=0,maxUs=0,encUs=0,cpuUs=0;struct Label {char name[24];uint64_t n,us,maxUs;} labels[16];unsigned used=0;};\n",
                "static std::mutex &gOneiosGpuWindowLock=*new std::mutex;   // never destroyed (see gAskedLock)\n",
                "static OneiosGpuWindow gOneiosGpuWindow;\n",
                "static void oneiosGpuWindowAdd(NBCommandBuffer *commandBuffer) {\n",
                " const double began=commandBuffer.GPUStartTime,ended=commandBuffer.GPUEndTime;\n",
                " const uint64_t gpu=began>0 && ended>began?(uint64_t)((ended-began)*1e6):0;\n",
                " const uint64_t encode=commandBuffer.committedUs>commandBuffer->createdUs?commandBuffer.committedUs-commandBuffer->createdUs:0;\n",
                " char name[24];NSString *label=commandBuffer.label;const char *text=label.length?label.UTF8String:nullptr;strlcpy(name,text?text:\"-\",sizeof name);\n",
                " std::lock_guard<std::mutex> lock(gOneiosGpuWindowLock);\n",
                " OneiosGpuWindow &w=gOneiosGpuWindow;\n",
                " w.n++;w.gpuUs+=gpu;w.encUs+=encode;if(gpu>w.maxUs)w.maxUs=gpu;\n",
                " if(commandBuffer->commitTid==commandBuffer->createTid)w.cpuUs+=(uint32_t)(commandBuffer->commitCpu-commandBuffer->createCpu);\n",
                " unsigned i=0;while(i<w.used && strcmp(w.labels[i].name,name))i++;\n",
                " if(i==w.used) {\n",
                "  if(w.used<16)w.used++;else{i=0;for(unsigned j=1;j<16;j++)if(w.labels[j].us<w.labels[i].us)i=j;}\n",
                "  strlcpy(w.labels[i].name,name,sizeof w.labels[i].name);w.labels[i].n=0;w.labels[i].us=0;w.labels[i].maxUs=0;\n",
                " }\n",
                " w.labels[i].n++;w.labels[i].us+=gpu;if(gpu>w.labels[i].maxUs)w.labels[i].maxUs=gpu;\n",
                "}\n",
                "// The window since the last call, and a new one begun: [0] command buffers completed, [1] their GPU microseconds, [2] the\n",
                "// longest one's, [3] their making-to-commit microseconds, and where `count` is 13 or more (rt 0053's GW row, zm60:\n",
                "// 29.8 s of making-to-commit in 10 s): [4] the encoding thread's CPU microseconds of those made and committed on one\n",
                "// thread, then over the window, all threads: [5] microseconds in the runtime half of commits (submit: the surfaces'\n",
                "// seed checks and the runtime's commit), [6] in surfacesync::begin (the kernel's surface tickets), [7] making textures\n",
                "// over IOSurfaces, [8] surfaces checked and [9] announced as written (oneiosAnnounceSurfaceWrites), [10] microseconds\n",
                "// in waitUntilCompleted, [11] in waitUntilScheduled, [12] in resource waits. `labels` the three labels of the most GPU\n",
                "// time, each \"name n us maxUs\" on a line of its own. Returns the words written (4 or 13), 0 where `count` is under 4.\n",
                "extern \"C\" size_t native_bridge_metal_gpu_window(uint64_t *out,size_t count,char *labels,size_t size) {\n",
                " if(!out || count<4)return 0;\n",
                " OneiosGpuWindow w;\n",
                " {std::lock_guard<std::mutex> lock(gOneiosGpuWindowLock);w=gOneiosGpuWindow;gOneiosGpuWindow=OneiosGpuWindow();}\n",
                " out[0]=w.n;out[1]=w.gpuUs;out[2]=w.maxUs;out[3]=w.encUs;\n",
                " size_t words=4;\n",
                " if(count>=13) {\n",
                "  static uint64_t last[3];   // one caller, the row's thread\n",
                "  const uint64_t waits[3]={gTimeWaitCompleted.total.load(),gTimeWaitScheduled.total.load(),gTimeResourceWait.total.load()};\n",
                "  out[4]=w.cpuUs;out[5]=gOneiosSubmitUs.exchange(0);out[6]=gOneiosSyncUs.exchange(0);out[7]=gOneiosSurfaceTextureUs.exchange(0);\n",
                "  out[8]=gOneiosSurfacesChecked.exchange(0);out[9]=gOneiosSurfacesAnnounced.exchange(0);\n",
                "  for(int i=0;i<3;i++){out[10+i]=waits[i]-last[i];last[i]=waits[i];}\n",
                "  words=13;\n",
                " }\n",
                " if(labels && size) {\n",
                "  labels[0]=0;size_t at=0;\n",
                "  std::sort(w.labels,w.labels+w.used,[](const OneiosGpuWindow::Label &a,const OneiosGpuWindow::Label &b){return a.us>b.us;});\n",
                "  for(unsigned i=0;i<w.used && i<3;i++) {\n",
                "   const int n=snprintf(labels+at,size-at,\"%s %llu %llu %llu\\n\",w.labels[i].name,(unsigned long long)w.labels[i].n,\n",
                "    (unsigned long long)w.labels[i].us,(unsigned long long)w.labels[i].maxUs);\n",
                "   if(n<=0 || (size_t)n>=size-at)break;\n",
                "   at+=(size_t)n;\n",
                "  }\n",
                " }\n",
                " return words;\n",
                "}\n",
                "// The runtime's completion: the command buffer's own reference, taken at commit, is given back here.\nstatic void completed(void *context) {\n",
            )
            .into(),
            "the GT and GQ rows' window of GPU time per command buffer and label (native_bridge_metal_gpu_window)",
        ),
        (
            "  gTimeEncodeToCommit.count++;gTimeEncodeToCommit.total+=took;\n",
            "  gTimeEncodeToCommit.count++;gTimeEncodeToCommit.total+=took;\n  oneiosGpuWindowAdd(commandBuffer);\n".into(),
            "each completion adds its GPU time to the GT and GQ rows' window",
        ),
    ]
}

/// rt 0053 (2026-12-10, zm59/zm60: cameracaptured decoded 1860-3970 two-plane surfaces a 10 s, GT cp, for 9-30 camera
/// pictures a second, and its command buffers spent 1.1-29.8 s a 10 s from making to commit, GT enc): the frontend tells rt
/// when the host wrote a surface (its IOSurface seed moved since a commit last used it: the camera hub's write lock, a CPU
/// write), so rt decodes a two-plane texture over it once per picture, not at every submission
/// (`nmb_buffer_host_writes_done`, weak: an older bridge has none; only with METAL2VULKAN_SURFACE_COPIES_KEPT=1, the
/// boot word oneios-camera-surface-copies=1, cameracaptured on the S25 Ultra's row); and it times a commit's phases for the
/// GW row (userland/metal/CommandPoolRow.inc): the runtime half (submit), surfacesync::begin, and making textures over
/// IOSurfaces.
fn surface_copies_frontend_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "@property(nonatomic) IOSurfaceRef importedSurface;\n",
            concat!(
                "@property(nonatomic) IOSurfaceRef importedSurface;\n",
                "// OneiOS (oneios-tool ios metal-stage-edit): a surface import's IOSurface seed + 1 at the last commit that used it (0:\n",
                "// none yet), and whether a commit saw it move, for rt 0053's announcements (oneiosAnnounceSurfaceWrites).\n",
                "@property(atomic) uint32_t oneiosSeenSeed;\n",
                "@property(atomic) BOOL oneiosSeedMoves;\n",
            )
            .into(),
            "NBBuffer keeps the seed its surface had at the last commit that used it, and whether it moved (rt 0053)",
        ),
        (
            "static void completed(void *context);\n",
            concat!(
                "// OneiOS (oneios-tool ios metal-stage-edit): rt 0053's announcements of the host's writes to surfaces, and the GW\n",
                "// row's phases of a commit (native_bridge_metal_gpu_window).\n",
                "static std::atomic<uint64_t> gOneiosSurfacesChecked,gOneiosSurfacesAnnounced,gOneiosSubmitUs,gOneiosSyncUs,gOneiosSurfaceTextureUs;\n",
                "struct OneiosTimer {std::atomic<uint64_t> &sum;const uint64_t began;\n",
                " explicit OneiosTimer(std::atomic<uint64_t> &to):sum(to),began(nowUs()){}\n",
                " ~OneiosTimer(){sum+=nowUs()-began;}};\n",
                "extern \"C\" void nmb_buffer_host_writes_done(NmbBuffer *) __attribute__((weak));\n",
                "extern \"C\" uint32_t nmb_buffer_host_bytes_moved(NmbBuffer *, uint64_t) __attribute__((weak));\n",
                "// Each surface the command buffer uses is announced to rt as written (rt decodes the two-plane textures over it again\n",
                "// at the next submission that reads them) unless its IOSurface seed is the one the last commit saw and was seen to\n",
                "// move before. IOSurfaceUnlock of a write lock moves it (the camera hub's frames, any CPU write under a lock); a\n",
                "// surface whose writer never moves it (another process's GPU, a write without a lock) is announced at every commit and\n",
                "// decodes at every use, as without rt 0053, and so is an import at its first commit: when in doubt, decode (zm61\n",
                "// showed stale pictures). Only with METAL2VULKAN_SURFACE_COPIES_KEPT=1 (read once, after RtSwitches set it) and a\n",
                "// bridge that has the call.\n",
                "static void oneiosAnnounceSurfaceWrites(NSMutableSet *surfaces) {\n",
                " static const bool on=[]{const char *v=getenv(\"METAL2VULKAN_SURFACE_COPIES_KEPT\");return v && !strcmp(v,\"1\");}();\n",
                " // METAL2VULKAN_SURFACE_BYTES_COMPARED=1 (the boot word oneios-render-surface-copies=1, backboardd): a surface of up\n",
                " // to 256 KiB that would be announced (its seed moved, is new, or never moved) is not where its bytes are those of the\n",
                " // last look (nmb_buffer_host_bytes_moved, a mark of the bytes kept with the import): zm124, backboardd copied in about\n",
                " // 8 textures over surfaces a frame, masks and labels whose seed never moves while it looks.\n",
                " static const bool compared=[]{const char *v=getenv(\"METAL2VULKAN_SURFACE_BYTES_COMPARED\");return v && !strcmp(v,\"1\");}();\n",
                " if(!on || !nmb_buffer_host_writes_done || !surfaces.count)return;\n",
                " for(NBTexture *texture in surfaces) {\n",
                "  // the import: -buffer is nil for a texture over a surface (zm61: an 0/0, every surface skipped and never announced)\n",
                "  NBBuffer *buffer=texture.surfaceImport;IOSurfaceRef surface=texture.surface;\n",
                "  if(!surface || !buffer.handle)continue;\n",
                "  gOneiosSurfacesChecked++;\n",
                "  const uint32_t seed=IOSurfaceGetSeed(surface)+1,seen=buffer.oneiosSeenSeed;\n",
                "  if(seen && seen!=seed)buffer.oneiosSeedMoves=YES;\n",
                "  if(seen==seed && buffer.oneiosSeedMoves)continue;\n",
                "  if(compared && nmb_buffer_host_bytes_moved && !nmb_buffer_host_bytes_moved(buffer.handle,256u<<10)){buffer.oneiosSeenSeed=seed;continue;}\n",
                "  nmb_buffer_host_writes_done(buffer.handle);gOneiosSurfacesAnnounced++;\n",
                "  buffer.oneiosSeenSeed=seed;   // after the announcement: a commit that reads it here finds rt told\n",
                " }\n",
                "}\n",
                "static void completed(void *context);\n",
            )
            .into(),
            "rt 0053: a commit announces the surfaces whose seed moved, is new or never moved (oneiosAnnounceSurfaceWrites), and the GW row's timers",
        ),
        (
            "- (void)submit {\n if(!self.encodeFailure) {\n  flushSurfaces(_surfaces);\n",
            "- (void)submit {\n OneiosTimer oneiosTimed(gOneiosSubmitUs);\n if(!self.encodeFailure) {\n  oneiosAnnounceSurfaceWrites(_surfaces);\n  flushSurfaces(_surfaces);\n".into(),
            "the runtime half of a commit announces its surfaces' writes and is timed (GW sub)",
        ),
        (
            " surfaceTicket=surfacesync::begin(_surfaces,_writtenSurfaces);   // before the commit returns: the caller may lock a surface next\n",
            " {OneiosTimer oneiosTimed(gOneiosSyncUs);surfaceTicket=surfacesync::begin(_surfaces,_writtenSurfaces);}   // before the commit returns: the caller may lock a surface next\n".into(),
            "a commit's surface tickets are timed (GW sy)",
        ),
        (
            "- (id<MTLTexture>)newTextureWithDescriptor:(MTLTextureDescriptor *)d iosurface:(IOSurfaceRef)surface plane:(NSUInteger)plane {\n",
            "- (id<MTLTexture>)newTextureWithDescriptor:(MTLTextureDescriptor *)d iosurface:(IOSurfaceRef)surface plane:(NSUInteger)plane {\n OneiosTimer oneiosTimed(gOneiosSurfaceTextureUs);   // OneiOS: the GW row's tx\n".into(),
            "making a texture over an IOSurface is timed (GW tx)",
        ),
    ]
}

/// `setImageblockWidth:height:` on the compute encoder (2026-12-11, zm73-zm75: every photograph green, the fused
/// output Y 0 but one texel of each 32 by 32 block). The frontend had no such method; the encoder declares
/// `MTLComputeCommandEncoder`, so the protocol gave the selector its signature, `missingSignature` never saw it and
/// `forwardInvocation:` dropped the call without a word. rt then ran every kernel's explicit imageblock 1 by 1 (Metal's
/// size for an encoder that never sets one): NRF's `LTM` (imageblock 32x32, threadgroups 16x16) stages its luma 2x2 a
/// thread in the imageblock and thread 0 writes the slice of the imageblock's size, 1x1, so one luma texel of each
/// 32x32 block reached the output and the rest stayed 0. NRFV4 calls the setter 119 times and CMImaging 84 (the
/// fusion's kernels, the pyramid's, the warps). Now it goes to rt (`nmb_compute_set_imageblock_size`, the rt bridge,
/// weak: an older bridge refuses the command buffer, as a tile call does), and a selector the protocol answers but the
/// object lacks is said once a process (`native-metal: dropped CLASS SELECTOR (no method; answered 0)`).
fn imageblock_frontend_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "static void answerMissing(NSInvocation *invocation) {\n const NSUInteger length=invocation.methodSignature.methodReturnLength;\n",
            concat!(
                "// OneiOS (oneios-tool ios metal-stage-edit): a selector the object lacks whose signature its Metal protocol gave\n",
                "// (missingSignature never saw it) was dropped without a word (zm73-zm75: setImageblockWidth:height:, every photograph\n",
                "// green). Each one is said once a process, as missingSignature says its own.\n",
                "static void oneiosNoteDropped(NSInvocation *invocation) {\n",
                " static std::mutex &lock=*new std::mutex;   // never destroyed (see gAskedLock)\n",
                " static std::unordered_set<std::string> &seen=*new std::unordered_set<std::string>;\n",
                " std::string key=std::string(class_getName(object_getClass(invocation.target)))+\" \"+sel_getName(invocation.selector);\n",
                " {std::lock_guard<std::mutex> hold(lock);if(!seen.insert(key).second)return;}\n",
                " os_log(OS_LOG_DEFAULT,\"native-metal: dropped %{public}s (no method; answered 0)\",key.c_str());\n",
                "}\n",
                "// setImageblockWidth:height: (the rt bridge's abi/command.rs); weak: an older bridge has none.\n",
                "extern \"C\" bool nmb_compute_set_imageblock_size(NmbEncoder *,uint32_t,uint32_t) __attribute__((weak));\n",
                "static void answerMissing(NSInvocation *invocation) {\n",
                " oneiosNoteDropped(invocation);\n",
                " const NSUInteger length=invocation.methodSignature.methodReturnLength;\n",
            )
            .into(),
            "a selector the objects lack is said once a process even where the protocol gave its signature (zm73-zm75's setImageblockWidth:height:)",
        ),
        (
            "- (void)setThreadgroupMemoryLength:(NSUInteger)n atIndex:(NSUInteger)i {\n ENCODE([self check:nmb_compute_set_threadgroup_memory(self.handle,(uint32_t)n,(uint32_t)i) what:\"setThreadgroupMemoryLength\"]);\n}\n",
            concat!(
                "- (void)setThreadgroupMemoryLength:(NSUInteger)n atIndex:(NSUInteger)i {\n ENCODE([self check:nmb_compute_set_threadgroup_memory(self.handle,(uint32_t)n,(uint32_t)i) what:\"setThreadgroupMemoryLength\"]);\n}\n",
                "// OneiOS (oneios-tool ios metal-stage-edit): the explicit imageblock's size of the later dispatches. Without it rt runs\n",
                "// every imageblock 1 by 1 and a kernel that writes its imageblock's slice writes one texel a threadgroup (zm73-zm75).\n",
                "- (void)setImageblockWidth:(NSUInteger)w height:(NSUInteger)h {\n",
                " if(!nmb_compute_set_imageblock_size){[self.commandBuffer refuse:@\"setImageblockWidth:height: needs a newer rt bridge\"];return;}\n",
                " ENCODE([self check:nmb_compute_set_imageblock_size(self.handle,(uint32_t)w,(uint32_t)h) what:\"setImageblockWidth:height:\"]);\n",
                "}\n",
            )
            .into(),
            "the compute encoder sets its imageblock size in rt (setImageblockWidth:height:, zm73-zm75's green photographs)",
        ),
    ]
}

/// A command buffer's label reaches the rt bridge (`nmb_command_buffer_set_label`, weak), for the GPU readback tool's
/// `oneios-gpu-stat-labels=` (the bridge's `stat.rs`, docs/gpu.md "The GPU readback tool"): NRF's fusion runs in labelled
/// command buffers, and the tool reads back every dispatch and pass of the first one a label names. With the tool off
/// the bridge reads one `OnceLock` and returns.
fn label_frontend_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "extern \"C\" bool nmb_compute_set_imageblock_size(NmbEncoder *,uint32_t,uint32_t) __attribute__((weak));\n",
            concat!(
                "extern \"C\" bool nmb_compute_set_imageblock_size(NmbEncoder *,uint32_t,uint32_t) __attribute__((weak));\n",
                "// A command buffer's label, for the GPU readback tool (the rt bridge's stat.rs); weak: an older bridge has none.\n",
                "extern \"C\" void nmb_command_buffer_set_label(NmbCommandBuffer *,const char *) __attribute__((weak));\n",
            )
            .into(),
            "the rt bridge's label call is declared (the GPU readback tool)",
        ),
        (
            "// IOGPUMetalCommandBuffer's userDictionary: a mutable dictionary per command buffer",
            concat!(
                "// OneiOS (oneios-tool ios metal-stage-edit): the label also reaches the rt bridge, for oneios-gpu-stat-labels=.\n",
                "- (void)setLabel:(NSString *)label {[super setLabel:label];if(nmb_command_buffer_set_label && self.handle)nmb_command_buffer_set_label(self.handle,label.UTF8String);}\n",
                "// IOGPUMetalCommandBuffer's userDictionary: a mutable dictionary per command buffer",
            )
            .into(),
            "a command buffer's label reaches the rt bridge (the GPU readback tool)",
        ),
    ]
}

/// Each Metal queue's own `setGPUPriority:` and `setBackgroundGPUPriority:` (2026-12-12). The pinned frontend logs the
/// process's first ask alone and gives every ask to Turnip for the whole process; zm153's log has cameracaptured asking
/// `setGPUPriority:4` and no line says of which queue, nor what its other queues asked. Each queue now keeps its last
/// asks; a changed one is logged with the queue and its label (`native-metal: setGPUPriority:4 of queue 0x... (label),
/// its ask before -1`, at most 64 lines a process) and given to the rt bridge (`nmb_queue_set_gpu_priority`, weak: an
/// older bridge has none), where rt 0062 keeps a lowered queue to one submission in flight
/// (`METAL2VULKAN_QUEUE_YIELD_MS`). The process-wide forward and the answer NO stay as they were.
fn queue_priority_frontend_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "extern \"C\" void nmb_command_buffer_set_label(NmbCommandBuffer *,const char *) __attribute__((weak));\n",
            concat!(
                "extern \"C\" void nmb_command_buffer_set_label(NmbCommandBuffer *,const char *) __attribute__((weak));\n",
                "// A queue's own setGPUPriority: (background 0) or setBackgroundGPUPriority: (1), for rt 0062's yielding queues;\n",
                "// weak: an older bridge has none.\n",
                "extern \"C\" void nmb_queue_set_gpu_priority(NmbQueue *,uint32_t,uint32_t) __attribute__((weak));\n",
            )
            .into(),
            "the rt bridge's per-queue priority call is declared",
        ),
        (
            "@interface NBQueue : NBObject\n@property(nonatomic) NmbQueue *handle;\n",
            concat!(
                "@interface NBQueue : NBObject\n@property(nonatomic) NmbQueue *handle;\n",
                "// OneiOS (oneios-tool ios metal-stage-edit): the queue's last setGPUPriority: and setBackgroundGPUPriority:, each\n",
                "// plus one; 0 while it asked none.\n",
                "@property(nonatomic) uint32_t oneiosAskFg,oneiosAskBg;\n",
            )
            .into(),
            "a queue keeps its own last priority asks",
        ),
        (
            "@implementation NBQueue\n",
            concat!(
                "// OneiOS (oneios-tool ios metal-stage-edit): a queue's ask that differs from its last is logged with the queue\n",
                "// (at most 64 lines a process) and given to the rt bridge, which keeps a lowered queue to one submission in\n",
                "// flight where METAL2VULKAN_QUEUE_YIELD_MS is set (rt 0062).\n",
                "static void oneiosQueueAsk(NBQueue *queue,uint32_t priority,uint32_t background) {\n",
                " static std::atomic<uint32_t> lines{0};\n",
                " const uint32_t before=background?queue.oneiosAskBg:queue.oneiosAskFg;\n",
                " if(before==priority+1)return;\n",
                " if(background)queue.oneiosAskBg=priority+1;else queue.oneiosAskFg=priority+1;\n",
                " if(lines.fetch_add(1)<64)NBLOG(@\"native-metal: %s:%u of queue %p (%@), its ask before %d\",background?\"setBackgroundGPUPriority\":\"setGPUPriority\",priority,queue,queue.label?:@\"-\",(int)before-1);\n",
                " if(nmb_queue_set_gpu_priority && queue.handle)nmb_queue_set_gpu_priority(queue.handle,priority,background);\n",
                "}\n",
                "@implementation NBQueue\n",
            )
            .into(),
            "each queue's changed priority ask is logged and reaches the rt bridge",
        ),
        (
            " gAskFg.store((uint32_t)priority);\n nbForwardPriority((uint32_t)priority,0xffffffffu);\n",
            " oneiosQueueAsk(self,(uint32_t)priority,0);\n gAskFg.store((uint32_t)priority);\n nbForwardPriority((uint32_t)priority,0xffffffffu);\n"
                .into(),
            "setGPUPriority: notes the queue's own ask",
        ),
        (
            " gAskBg.store((uint32_t)priority);\n nbForwardPriority(0xffffffffu,(uint32_t)priority);\n",
            " oneiosQueueAsk(self,(uint32_t)priority,1);\n gAskBg.store((uint32_t)priority);\n nbForwardPriority(0xffffffffu,(uint32_t)priority);\n"
                .into(),
            "setBackgroundGPUPriority: notes the queue's own ask",
        ),
    ]
}

/// `EncodeThread` conditional wakes in `NativeBridgeMetalFrontend.mm` (2026-12-12): each `encodeFlush()` (every
/// `endEncoding`, every 64 calls, `commit`) and each finished batch signalled a condition variable, a
/// `psynch_cvsignal` trap (about 8 us here, zm189 `oneios-perf` bsd 304) even while the worker was busy draining or no
/// one waited. The batch size (64) and the flush at `endEncoding` stay as they were, so the worker still starts on an
/// encoder while the app records the next one.
/// - Tracks `workerWaiting` and `drainWaiters` under `t.lock` so `t.work.notify_one()` is called only when the encode
///   worker is actually waiting, and `t.idle.notify_all()` is called only when a drainer is waiting.
/// A Metal call that blocks its thread long (2026-12-13): ig2 and chk1 have Instagram's main thread held 1.1 s at the
/// start of a story recording, with Core Image's queues made inside that second and no line saying whether a library,
/// function or pipeline make (MSL/AIR -> SPIR-V -> Turnip), a shader compile, or a `waitUntilCompleted`/resource wait
/// held it. Each such wait already goes through `Timed::add`; one that takes at least 30 ms on the main thread, or
/// 100 ms on another, is now said (`native-metal: slow pipeline make: 312 ms on the main thread (3 so far)`): the first
/// 40 of a process, then every 100th. Unified log only (not a problem row); costs nothing for a fast call.
fn slow_work_frontend_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            " void add(uint64_t began){const uint64_t took=nowUs()-began;count++;total+=took;uint64_t seen=slowest.load();while(took>seen && !slowest.compare_exchange_weak(seen,took)){}}};\n",
            concat!(
                " void add(uint64_t began){const uint64_t took=nowUs()-began;count++;total+=took;uint64_t seen=slowest.load();while(took>seen && !slowest.compare_exchange_weak(seen,took)){}\n",
                "  if(took>=30000)oneiosSlowWork(this,took);}};\n",
            )
            .into(),
            "a Metal call that held its thread 30 ms (main) or 100 ms (other) is said (native-metal: slow ...)",
        ),
        (
            "struct Timed {std::atomic<uint64_t> count{0},total{0},slowest{0};\n",
            concat!(
                "static void oneiosSlowWork(const void *timed,uint64_t tookUs);\n",
                "struct Timed {std::atomic<uint64_t> count{0},total{0},slowest{0};\n",
            )
            .into(),
            "the slow Metal call's line is declared before Timed",
        ),
        (
            "static Timed gTimeSurfaceFlush;\n",
            concat!(
                "static Timed gTimeSurfaceFlush;\n",
                "// OneiOS (oneios-tool ios metal-stage-edit): which Metal call held a thread (Instagram's 1.1 s main-thread stall, ig2).\n",
                "static void oneiosSlowWork(const void *timed,uint64_t tookUs) {\n",
                " const bool main=pthread_main_np()!=0;\n",
                " if(!main && tookUs<100000)return;\n",
                " const char *what=timed==&gTimePipeline?\"pipeline make\":timed==&gTimeLibrary?\"library make\":timed==&gTimeFunction?\"function make\":\n",
                "  timed==&gTimeCompile?\"shader compile\":timed==&gTimeWaitCompleted?\"waitUntilCompleted\":timed==&gTimeWaitScheduled?\"waitUntilScheduled\":\n",
                "  timed==&gTimeResourceWait?\"resource wait\":timed==&gTimeSurfaceFlush?\"surface flush\":nullptr;\n",
                " if(!what)return;   // encode to commit: not a wait\n",
                " static std::atomic<uint64_t> said{0};\n",
                " const uint64_t n=++said;\n",
                " if(n>40 && n%100)return;\n",
                " os_log(OS_LOG_DEFAULT,\"native-metal: slow %{public}s: %llu ms on %{public}s (%llu so far)\",what,(unsigned long long)(tookUs/1000),\n",
                "        main?\"the main thread\":\"another thread\",(unsigned long long)n);\n",
                "}\n",
            )
            .into(),
            "the slow Metal call's line: which wait, how long, on which thread",
        ),
    ]
}

fn encode_thread_frontend_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            concat!(
                "struct EncodeThread {\n",
                " std::mutex lock;\n",
                " std::condition_variable work,idle;\n",
                " std::deque<EncodeBatch *> batches;\n",
                " std::vector<EncodeBatch *> spare;\n",
                " uint64_t queued=0,done=0;\n",
                "};\n",
            ),
            concat!(
                "struct EncodeThread {\n",
                " std::mutex lock;\n",
                " std::condition_variable work,idle;\n",
                " std::deque<EncodeBatch *> batches;\n",
                " std::vector<EncodeBatch *> spare;\n",
                " uint64_t queued=0,done=0;\n",
                " // OneiOS (oneios-tool ios metal-stage-edit): conditional condvar wake state (under lock).\n",
                " bool workerWaiting=false;\n",
                " uint32_t drainWaiters=0;\n",
                "};\n",
            )
            .into(),
            "EncodeThread tracks workerWaiting and drainWaiters under lock",
        ),
        (
            "    t.work.wait(lock,[&]{return !t.batches.empty();});\n",
            concat!(
                "    if(t.batches.empty()) {\n",
                "     t.workerWaiting=true;\n",
                "     t.work.wait(lock,[&]{return !t.batches.empty();});\n",
                "     t.workerWaiting=false;\n",
                "    }\n",
            )
            .into(),
            "EncodeThread worker marks workerWaiting while sleeping on t.work",
        ),
        (
            "    lock.lock();t.spare.push_back(batch);t.done++;t.idle.notify_all();\n",
            "    lock.lock();t.spare.push_back(batch);t.done++;if(t.drainWaiters)t.idle.notify_all();\n".into(),
            "EncodeThread worker only signals t.idle when drainWaiters > 0",
        ),
        (
            concat!(
                " {std::lock_guard<std::mutex> lock(t.lock);t.batches.push_back(tBatch);t.queued++;tBatch=nullptr;}\n",
                " t.work.notify_one();\n",
            ),
            concat!(
                " bool wake=false;\n",
                " {std::lock_guard<std::mutex> lock(t.lock);t.batches.push_back(tBatch);t.queued++;tBatch=nullptr;if(t.workerWaiting){t.workerWaiting=false;wake=true;}}\n",
                " if(wake)t.work.notify_one();\n",
            )
            .into(),
            "encodeFlush only signals t.work when workerWaiting is true",
        ),
        (
            " t.idle.wait(lock,[&]{return t.done>=target;});\n",
            concat!(
                " if(t.done<target) {\n",
                "  t.drainWaiters++;\n",
                "  t.idle.wait(lock,[&]{return t.done>=target;});\n",
                "  t.drainWaiters--;\n",
                " }\n",
            )
            .into(),
            "encodeDrain tracks drainWaiters around t.idle.wait",
        ),
    ]
}

/// The GF row (userland/metal/CommandPoolRow.inc, 2026-12-12): the command buffers that ended without their work done,
/// and why. zm126 (`oneios-surface-in-place=2`): the render server's frames reached the GPU in a few of each hundred
/// for seven minutes (`oneios-gpu-report: frames +0` beside 43-1195 display frames a 10 s), its render targets piled
/// up to the task's limit (`GK rt 15979/2703M`), and xnuhost.log had no line for it: the frontend's `command buffer
/// refused:` lines go to iOS's log alone. The frontend counts each refusal of its own (`-refuse:`: an encoder the
/// runtime did not make, a commit it did not take) and each command buffer the runtime completed with an error, and
/// keeps the first reason since the row last read them (`native_bridge_metal_refusals`).
fn refusal_frontend_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "static void completed(void *context);\nstatic void scheduled(void *context);\n",
            concat!(
                "static void completed(void *context);\nstatic void scheduled(void *context);\n",
                "// OneiOS (oneios-tool ios metal-stage-edit): the GF row (userland/metal/CommandPoolRow.inc): the command buffers that\n",
                "// ended without their work done (a refusal of the frontend's, or the runtime's error at the completion), and the\n",
                "// first reason since the row last read them.\n",
                "static std::atomic<uint64_t> gOneiosRefused;\n",
                "static std::mutex &gOneiosRefusedLock=*new std::mutex;   // never destroyed (see gAskedLock)\n",
                "static char gOneiosRefusedWhy[48];\n",
                "static void oneiosNoteRefusal(const char *what) {\n",
                " gOneiosRefused++;\n",
                " std::lock_guard<std::mutex> lock(gOneiosRefusedLock);\n",
                " if(!gOneiosRefusedWhy[0])strlcpy(gOneiosRefusedWhy,what?what:\"?\",sizeof gOneiosRefusedWhy);\n",
                "}\n",
                "extern \"C\" uint64_t native_bridge_metal_refusals(char *why,size_t size) {\n",
                " std::lock_guard<std::mutex> lock(gOneiosRefusedLock);\n",
                " if(why && size){strlcpy(why,gOneiosRefusedWhy,size);gOneiosRefusedWhy[0]=0;}\n",
                " return gOneiosRefused.load();\n",
                "}\n",
            )
            .into(),
            "the GF row's count of command buffers that ended without their work, and the first reason",
        ),
        (
            " if(!self.encodeFailure){self.encodeFailure=what;NBLOG(@\"native-metal: command buffer refused: %@\",what);}\n",
            " if(!self.encodeFailure){self.encodeFailure=what;NBLOG(@\"native-metal: command buffer refused: %@\",what);oneiosNoteRefusal(what.UTF8String);}\n"
                .into(),
            "a refused command buffer is counted for the GF row",
        ),
        (
            " surfacesync::end(surfaceTicket);   // its GPU work is done: a lock of its surfaces waits for it no more\n",
            concat!(
                " surfacesync::end(surfaceTicket);   // its GPU work is done: a lock of its surfaces waits for it no more\n",
                " // OneiOS: a command buffer the runtime completed with an error, for the GF row.\n",
                " if(!self.failedLocally && _handle && nmb_command_buffer_status(_handle)==MTLCommandBufferStatusError) {\n",
                "  char oneiosWhy[48]={};nmb_command_buffer_error(_handle,oneiosWhy,sizeof oneiosWhy);\n",
                "  oneiosNoteRefusal(oneiosWhy[0]?oneiosWhy:\"runtime error\");\n",
                " }\n",
            )
            .into(),
            "a command buffer the runtime completed with an error is counted for the GF row",
        ),
    ]
}

/// The frontend's reader of `kern.bootargs` (upstream's `sheng-gpu-sample=1`), as [`boot_args_plugin_edits`].
fn boot_args_frontend_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![(
        "  char args[1100]={};size_t size=sizeof args-1;\n  return !sysctlbyname(\"kern.bootargs\",args,&size,NULL,0) && strstr(args,\"sheng-gpu-sample=1\");\n",
        "  char args[4096]={};size_t size=sizeof args-1;\n  return !sysctlbyname(\"kern.bootargs\",args,&size,NULL,0) && strstr(args,\"sheng-gpu-sample=1\");\n".into(),
        "sheng-gpu-sample= reads the whole boot-args (4096 bytes)",
    )]
}

/// Persistent shader-cache directory fallback for clients whose confstr temp directory is emptied at boot
/// (`/var/mobile/tmp`, `/var/tmp`, `/tmp`) or empty/unwritable in a sandbox (`$HOME/Library/Caches/<app>/m2v`;
/// ported from YumikoHayamato/OneiOS 5da0d970 `0008`). `ONEIOS_CLIENT_CACHE=temp` (`oneios-client-cache=temp`)
/// disables it. Keeps `candidates[0]` (user cache) and `candidates[1]` (user temp) intact so upstream's
/// `build-adreno-metal-plugin.py` fallback check stays unchanged.
fn client_cache_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "static id clientDevice(unsigned port) {\n",
            concat!(
                "// OneiOS (oneios-tool ios metal-stage-edit): persistent $HOME/Library/Caches/<app>/m2v fallback for\n",
                "// clients whose confstr temp dir is emptied at boot by dirs_cleaner or empty/unwritable in a sandbox.\n",
                "static size_t clientTempEmptiedAtBoot(const char *dir) {\n",
                "    static const char *const emptied[] = {\"/private/var/mobile/tmp/\", \"/var/mobile/tmp/\", \"/private/var/tmp/\", \"/var/tmp/\", \"/private/tmp/\", \"/tmp/\"};\n",
                "    for (const char *prefix : emptied)\n",
                "        if (!strncmp(dir, prefix, strlen(prefix))) return strlen(prefix);\n",
                "    return 0;\n",
                "}\n",
                "static bool clientCacheName(const char *name) {\n",
                "    if (!name[0] || !strcmp(name, \".\") || !strcmp(name, \"..\")) return false;\n",
                "    for (const char *c = name; *c; ++c)\n",
                "        if (!((*c >= 'a' && *c <= 'z') || (*c >= 'A' && *c <= 'Z') || (*c >= '0' && *c <= '9') || *c == '.' || *c == '_' || *c == '-')) return false;\n",
                "    return true;\n",
                "}\n",
                "static void clientPersistentCache(const char *temp, char *out, size_t size) {\n",
                "    out[0] = 0;\n",
                "    if (const char *mode = getenv(\"ONEIOS_CLIENT_CACHE\"); mode && !strcmp(mode, \"temp\")) return;\n",
                "    const size_t prefix = temp[0] ? clientTempEmptiedAtBoot(temp) : 0;\n",
                "    if (temp[0] && !prefix && access(temp, W_OK) == 0) return;\n",
                "    const char *home = getenv(\"HOME\");\n",
                "    if (!home || home[0] != '/')\n",
                "        if (const passwd *user = getpwuid(getuid()); user && user->pw_dir) home = user->pw_dir;\n",
                "    if (!home || home[0] != '/' || clientTempEmptiedAtBoot(home) || !strncmp(home, \"/var/empty\", 10) || !strncmp(home, \"/private/var/empty\", 18)) return;\n",
                "    char name[128] = {};\n",
                "    if (prefix) {\n",
                "        strlcpy(name, temp + prefix, sizeof name);\n",
                "        name[strcspn(name, \"/\")] = 0;\n",
                "    }\n",
                "    if (!clientCacheName(name)) {\n",
                "        name[0] = 0;\n",
                "        if (CFBundleRef bundle = CFBundleGetMainBundle())\n",
                "            if (CFStringRef identifier = CFBundleGetIdentifier(bundle)) CFStringGetCString(identifier, name, sizeof name, kCFStringEncodingUTF8);\n",
                "        if (!clientCacheName(name)) strlcpy(name, getprogname(), sizeof name);\n",
                "        if (!clientCacheName(name)) return;\n",
                "    }\n",
                "    char caches[512];\n",
                "    snprintf(caches, sizeof caches, \"%s/Library/Caches\", home);\n",
                "    struct stat st = {};\n",
                "    if (stat(caches, &st) != 0 || !S_ISDIR(st.st_mode)) return;\n",
                "    char folder[512];\n",
                "    if ((size_t)snprintf(folder, sizeof folder, \"%s/%s\", caches, name) >= sizeof folder - 8) return;\n",
                "    mkdir(folder, 0700);\n",
                "    if (access(folder, W_OK) != 0) return;\n",
                "    if (strlcpy(out, folder, size) >= size - 1) {out[0] = 0; return;}\n",
                "    strlcat(out, \"/\", size);\n",
                "}\n",
                "static id clientDevice(unsigned port) {\n"
            )
            .into(),
            "add clientPersistentCache helper for $HOME/Library/Caches/<app>/m2v",
        ),
        (
            concat!(
                "    char candidates[2][512] = {};\n",
                "    if (!confstr(_CS_DARWIN_USER_CACHE_DIR, candidates[0], sizeof candidates[0] - 16)) candidates[0][0] = 0;\n",
                "    if (!confstr(_CS_DARWIN_USER_TEMP_DIR, candidates[1], sizeof candidates[1] - 16)) candidates[1][0] = 0;\n",
                "    id device = nil;\n",
                "    const char *lastError = \"\";\n",
                "    unsigned usable = 0;\n",
                "    for (unsigned i = 0; i < 2 && !device; ++i) {\n",
                "        if (!candidates[i][0]) continue;\n",
                "        strlcat(candidates[i], \"m2v\", sizeof candidates[i]);\n",
                "        mkdir(candidates[i], 0700);\n",
                "        if (access(candidates[i], W_OK) != 0) continue;\n",
                "        ++usable;\n",
                "        @try {\n",
                "            device = native_bridge_metal_open(turnip, candidates[i], registryID, nullptr);\n",
                "        } @catch (NSException *exception) {\n",
                "            device = nil;\n",
                "            lastError = \"exception\";\n",
                "        }\n",
                "        if (!device && !lastError[0]) lastError = nmb_last_error();\n",
                "    }\n"
            ),
            concat!(
                "    char candidates[3][512] = {};\n",
                "    if (!confstr(_CS_DARWIN_USER_CACHE_DIR, candidates[0], sizeof candidates[0] - 16)) candidates[0][0] = 0;\n",
                "    if (!confstr(_CS_DARWIN_USER_TEMP_DIR, candidates[1], sizeof candidates[1] - 16)) candidates[1][0] = 0;\n",
                "    clientPersistentCache(candidates[1], candidates[2], sizeof candidates[2] - 16);\n",
                "    id device = nil;\n",
                "    const char *lastError = \"\";\n",
                "    unsigned usable = 0;\n",
                "    static const unsigned order[] = {2, 0, 1};\n",
                "    for (unsigned i : order) {\n",
                "        if (device) break;\n",
                "        if (!candidates[i][0]) continue;\n",
                "        strlcat(candidates[i], \"m2v\", sizeof candidates[i]);\n",
                "        mkdir(candidates[i], 0700);\n",
                "        if (access(candidates[i], W_OK) != 0) continue;\n",
                "        ++usable;\n",
                "        @try {\n",
                "            device = native_bridge_metal_open(turnip, candidates[i], registryID, nullptr);\n",
                "        } @catch (NSException *exception) {\n",
                "            device = nil;\n",
                "            lastError = \"exception\";\n",
                "        }\n",
                "        if (!device && !lastError[0]) lastError = nmb_last_error();\n",
                "        if (device && i == 2)\n",
                "            if (Gpu *gpu = makeGpu(port)) {\n",
                "                char text[64];\n",
                "                const char *shown = strstr(candidates[i], \"/Library/Caches/\");\n",
                "                snprintf(text, sizeof text, \"cache %.56s\", shown ? shown + 1 : candidates[i]);\n",
                "                streamText(*gpu, text);\n",
                "                delete gpu;\n",
                "            }\n",
                "    }\n"
            )
            .into(),
            "clientDevice tries persistent $HOME/Library/Caches/<app>/m2v before emptied/unwritable temp dirs",
        ),
    ]
}

/// A library's bytes read in large requests before the runtime's make copies them (ig6, 2026-12-13). The make copies the
/// whole metallib (the runtime keeps its own bytes); from a file opened as a mapping (`newLibraryWithFile:`, `URL:`,
/// `newDefaultLibrary...`) that copy faulted the file in one page at a time: ig5's Instagram story camera made 36 libraries
/// at 336-511 ms each on other threads (`native-metal: slow library make`), four at once finishing one after another,
/// while the system volume served 32250 requests of about 5 KiB in 10 s (`oneios-disk: systemos +32250 requests ...
/// 158784 KiB`) and Instagram took 106487 page faults (2.5 s) in 30 s; the parse itself is 2-5 ms on the PC (rt 0074). A
/// file of 64 KiB or more is now read with `pread` into a buffer the make copies (the file's own mapping stays the
/// library's storage, untouched until a Core Image tag or a function's bitcode is read from it); bytes handed in as data
/// are asked in ahead with `madvise(MADV_WILLNEED)` (the kernel reads a mapped file's pages in clusters). Off with the
/// boot argument `oneios-library-read=0` (the make copies from the mapping as before). ig7 (all1: the makes still took
/// 101-701 ms with ig6) says where a slow make's time goes, as the slow line is said (30 ms main, 100 ms other):
/// `native-metal: library make T ms on another thread, K KiB from a file read: read R ms, make (copy and parse) M ms;
/// thread cpu C ms; task faults +F, page-ins +P (N so far)` (task faults and page-ins are the whole task's).
/// lib1 (trap2/blob0: Instagram made its 749-4935 KiB libraries several times in each process, 300-706 ms each): a make
/// first asks the bridge for the library made before in this process from the same bytes (`nmb_library_find`, rt 0074's
/// `quick_key`), and keeps what it made (`nmb_library_keep`); the line ends `the process's library cache: on, H given, M
/// not found, K kept (X MiB), E let go` (`oneios-library-cache=0`: off, every make as before).
fn library_read_frontend_edits() -> Vec<(&'static str, String, &'static str)> {
    vec![
        (
            "static Timed gTimeSurfaceFlush;\n",
            concat!(
                "static Timed gTimeSurfaceFlush;\n",
                "// OneiOS (oneios-tool ios metal-stage-edit, ig6): a library's bytes read in large requests, not faulted in a page\n",
                "// at a time by the make's copy (ig5: Instagram's story camera made 36 libraries at 336-511 ms each, the system\n",
                "// volume serving 32250 requests of about 5 KiB in 10 s). oneios-library-read=0: from the mapping as before.\n",
                "static bool oneiosLibraryReadOn() {\n",
                " static const bool on=[]{char args[4096]={};size_t n=sizeof args-1;\n",
                "  if(sysctlbyname(\"kern.bootargs\",args,&n,nullptr,0)!=0)return true;\n",
                "  return strstr(args,\"oneios-library-read=0\")==nullptr;}();\n",
                " return on;\n",
                "}\n",
                "// OneiOS (ig7): where a slow library make's time goes (all1: ig6's pread left Instagram's makes at 101-701 ms): the\n",
                "// read, the runtime's make (its copy and parse), this thread's CPU time over both, and the task's faults and\n",
                "// page-ins over both (the whole task's: other threads' too). Said as the slow line is (30 ms on the main thread,\n",
                "// 100 ms on another; the first 40 of a process, then every 100th): a fast make costs two thread_info calls and a task_info.\n",
                "static uint64_t oneiosThreadCpuUs() {\n",
                " // thread_info of this thread (a Mach call every Metal process makes), not the thread clock: backboardd's sandbox\n",
                " // denies that system call and ends the process (zm64; check-invariants M-3).\n",
                " thread_basic_info_data_t info;mach_msg_type_number_t n=THREAD_BASIC_INFO_COUNT;const mach_port_t self=mach_thread_self();\n",
                " const kern_return_t kr=thread_info(self,THREAD_BASIC_INFO,(thread_info_t)&info,&n);mach_port_deallocate(mach_task_self(),self);\n",
                " if(kr!=KERN_SUCCESS)return 0;\n",
                " return (uint64_t)info.user_time.seconds*1000000u+(uint64_t)info.user_time.microseconds+\n",
                "        (uint64_t)info.system_time.seconds*1000000u+(uint64_t)info.system_time.microseconds;\n",
                "}\n",
                "static void oneiosTaskFaults(uint64_t out[2]) {\n",
                " task_events_info_data_t e;mach_msg_type_number_t n=TASK_EVENTS_INFO_COUNT;\n",
                " if(task_info(mach_task_self(),TASK_EVENTS_INFO,(task_info_t)&e,&n)==KERN_SUCCESS){out[0]=(uint64_t)(uint32_t)e.faults;out[1]=(uint64_t)(uint32_t)e.pageins;}\n",
                " else out[0]=out[1]=0;\n",
                "}\n",
                "// OneiOS (lib1): a library made once in this process is given again for the same bytes, not copied and parsed\n",
                "// again (trap2/blob0: Instagram made its 749-4935 KiB libraries several times in each process, 300-706 ms a\n",
                "// make, +5000-11000 task faults): asked before the bytes are read (nmb_library_find: their header and 32 bytes of\n",
                "// every 64 KiB), kept after a make (nmb_library_keep). Weak: an older bridge has neither. oneios-library-cache=0:\n",
                "// every make copies and parses as before.\n",
                "extern \"C\" NmbLibrary *nmb_library_find(NmbDevice *,const void *,size_t) __attribute__((weak));\n",
                "extern \"C\" bool nmb_library_keep(const NmbLibrary *) __attribute__((weak));\n",
                "extern \"C\" size_t nmb_library_cache_counts(uint64_t *,size_t) __attribute__((weak));\n",
                "// OneiOS (lib2): a library file's first make in a process kept as the file's read-only mapping, not read into a\n",
                "// buffer and copied again (some 2400 fresh pages for 4.9 MB): its functions' bitcode is faulted in from the page\n",
                "// cache only when a pipeline compiles it. Weak; null (another size, no plain metallib): read and copied as\n",
                "// before. oneios-library-map=0: read and copied as before.\n",
                "extern \"C\" NmbLibrary *nmb_library_new_file(NmbDevice *,const char *,size_t,const void *,size_t) __attribute__((weak));\n",
                "static bool oneiosLibraryMapOn() {\n",
                " static const bool on=[]{char args[4096]={};size_t n=sizeof args-1;\n",
                "  if(sysctlbyname(\"kern.bootargs\",args,&n,nullptr,0)!=0)return true;\n",
                "  return strstr(args,\"oneios-library-map=0\")==nullptr;}();\n",
                " return on && nmb_library_new_file;\n",
                "}\n",
                "static bool oneiosLibraryCacheOn() {\n",
                " static const bool on=[]{char args[4096]={};size_t n=sizeof args-1;\n",
                "  if(sysctlbyname(\"kern.bootargs\",args,&n,nullptr,0)!=0)return true;\n",
                "  return strstr(args,\"oneios-library-cache=0\")==nullptr;}();\n",
                " return on && nmb_library_find && nmb_library_keep;\n",
                "}\n",
                "static void oneiosLibraryTimed(const char *how,size_t length,uint64_t tookUs,uint64_t readUs,uint64_t makeUs,uint64_t cpuUs,\n",
                "                               const uint64_t faultsBegan[2]) {\n",
                " const bool main=pthread_main_np()!=0;\n",
                " if(tookUs<(main?30000u:100000u))return;\n",
                " static std::atomic<uint64_t> said{0};\n",
                " const uint64_t n=++said;\n",
                " if(n>40 && n%100)return;\n",
                " uint64_t faults[2];oneiosTaskFaults(faults);\n",
                " uint64_t kept[9]={};const bool cache=oneiosLibraryCacheOn() && nmb_library_cache_counts && nmb_library_cache_counts(kept,9)>=5;\n",
                " os_log(OS_LOG_DEFAULT,\"native-metal: library make %llu ms on %{public}s, %llu KiB from %{public}s: read %llu ms, make (copy and parse) %llu ms; \"\n",
                "        \"thread cpu %llu ms; task faults +%llu, page-ins +%llu (%llu so far); the process's library cache: %{public}s %llu given, %llu not found, \"\n",
                "        \"%llu kept (%llu MiB), %llu let go; functions asked %llu of %llu made; makes from a file's mapping %llu, copied %llu\",\n",
                "        (unsigned long long)(tookUs/1000),\n",
                "        main?\"the main thread\":\"another thread\",(unsigned long long)(length>>10),how,(unsigned long long)(readUs/1000),\n",
                "        (unsigned long long)(makeUs/1000),(unsigned long long)(cpuUs/1000),(unsigned long long)(uint32_t)(faults[0]-faultsBegan[0]),\n",
                "        (unsigned long long)(uint32_t)(faults[1]-faultsBegan[1]),(unsigned long long)n,cache?\"on,\":\"off (oneios-library-cache=0 or an older bridge),\",\n",
                "        (unsigned long long)kept[0],(unsigned long long)kept[1],(unsigned long long)kept[2],(unsigned long long)(kept[3]>>20),(unsigned long long)kept[4],\n",
                "        (unsigned long long)kept[6],(unsigned long long)kept[5],(unsigned long long)kept[7],(unsigned long long)kept[8]);\n",
                "}\n",
                "static NmbLibrary *oneiosLibraryNew(NmbDevice *device,const char *path,const void *bytes,size_t length) {\n",
                " const uint64_t began=nowUs(),cpuBegan=oneiosThreadCpuUs();uint64_t faultsBegan[2];oneiosTaskFaults(faultsBegan);\n",
                " uint64_t readUs=0,makeUs=0;const char *how=path?\"a mapped file\":\"data\";NmbLibrary *handle=nullptr;bool made=false;\n",
                " if(oneiosLibraryCacheOn() && length>=(64u<<10)) {\n",
                "  const uint64_t findBegan=nowUs();handle=nmb_library_find(device,bytes,length);\n",
                "  if(handle){oneiosLibraryTimed(\"the process's kept library\",length,nowUs()-began,0,nowUs()-findBegan,oneiosThreadCpuUs()-cpuBegan,faultsBegan);\n",
                "   return handle;}\n",
                " }\n",
                " if(oneiosLibraryReadOn() && length>=(64u<<10)) {\n",
                "  const uint64_t readBegan=nowUs();\n",
                "  if(path && oneiosLibraryMapOn()) {\n",
                "   const uint64_t makeBegan=nowUs();handle=nmb_library_new_file(device,path,length,bytes,std::min<size_t>(length,64));\n",
                "   if(handle){makeUs=nowUs()-makeBegan;made=true;how=\"the file's mapping\";}\n",
                "  }\n",
                "  if(path && !made) {\n",
                "   const int fd=open(path,O_RDONLY|O_CLOEXEC);\n",
                "   if(fd>=0) {\n",
                "    uint8_t *copy=(uint8_t *)malloc(length);size_t got=0;\n",
                "    while(copy && got<length){const ssize_t n=pread(fd,copy+got,length-got,(off_t)got);\n",
                "     if(n<0 && errno==EINTR)continue;if(n<=0)break;got+=(size_t)n;}\n",
                "    close(fd);\n",
                "    if(copy && got==length && !memcmp(copy,bytes,std::min<size_t>(length,64))) {\n",
                "     readUs=nowUs()-readBegan;how=\"a file read\";\n",
                "     const uint64_t makeBegan=nowUs();handle=nmb_library_new(device,copy,length,false);makeUs=nowUs()-makeBegan;made=true;\n",
                "    }\n",
                "    free(copy);\n",
                "   }\n",
                "  } else if(!path) {\n",
                "   const uintptr_t page=(uintptr_t)getpagesize(),start=(uintptr_t)bytes&~(page-1);\n",
                "   (void)madvise((void *)start,(uintptr_t)bytes+length-start,MADV_WILLNEED);\n",
                "   how=\"data asked ahead\";\n",
                "  }\n",
                "  if(!made)readUs=nowUs()-readBegan;\n",
                " }\n",
                " if(!made){const uint64_t makeBegan=nowUs();handle=nmb_library_new(device,bytes,length,false);makeUs=nowUs()-makeBegan;}\n",
                " if(handle && oneiosLibraryCacheOn())(void)nmb_library_keep(handle);\n",
                " oneiosLibraryTimed(how,length,nowUs()-began,readUs,makeUs,oneiosThreadCpuUs()-cpuBegan,faultsBegan);\n",
                " return handle;\n",
                "}\n",
            )
            .into(),
            "a library's bytes read in large requests before the make's copy (oneios-library-read=0: from the mapping)",
        ),
        (
            " NmbLibrary *handle=nmb_library_new(gDevice,bytes,size,false);gTimeLibrary.add(libraryBegan);\n",
            " NmbLibrary *handle=oneiosLibraryNew(gDevice,nullptr,bytes,size);gTimeLibrary.add(libraryBegan);\n".into(),
            "newLibraryWithData: asks its bytes in ahead (MADV_WILLNEED) before the make's copy",
        ),
        (
            " NmbLibrary *handle=nmb_library_new(gDevice,bytes.bytes,bytes.length,false);gTimeLibrary.add(libraryBegan);\n",
            " NmbLibrary *handle=oneiosLibraryNew(gDevice,path.fileSystemRepresentation,bytes.bytes,bytes.length);gTimeLibrary.add(libraryBegan);\n".into(),
            "newLibraryWithFile: reads the file with pread for the make's copy, not through its mapping",
        ),
    ]
}
