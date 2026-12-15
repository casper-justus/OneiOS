# iKernel build tooling

## Done

- Repaired the CLI module declarations, the build-all source check, and the build planner's result type.
- Defaulted `oneios-tool build ikernel` to the Rust pair (`rust` + `gpuhost` -> `bin/ikernel` and
  `bin/ikernel-gpuhost`; explicit `all` selects every target) and wired `--with-ikernel` / `WITH_IKERNEL=1` and
  `IKERNEL_DIR` reuse across `build runtime`, `build package` (including `LICENSE.ikernel`, `NOTICE`, executable
  validation, and archive/manifest layout tests), and `build all`.
- Implemented `oneios-tool build ikernel gpu` (`build_ikernel_gpu.rs`) from iDroid's `gpu/sources.lock` and
  `gpu/patches`: clones/fetches `reims-vgpu`, `metal2vulkan`, `libadrenotools`, and `mesa` into
  `out/ikernel-cache/gpu/src` (override `IDROID_GPU_SRC`), runs the mechanical Linux->Android rewrite and Turnip
  notice collection in pure Rust (no Python glue), applies each patch series, and builds `libreims_vgpu.so`,
  `reims-vgpu-compile`, `gpu-host`, `record-device`, `libadrenotools` + `libidroid_vulkan.so` + Mesa Turnip (or
  prebuilt `TURNIP`/`TURNIP_NOTICES`), and `reims-graphics.bundle` (with `--gpu-parts` for targeted sub-steps).
- Implemented `oneios-tool build ikernel guest` (`build_ikernel_guest.rs`, wired into `build_ikernel.rs`): builds and
  ad-hoc signs all five iOS guest helpers (`audio`, `camera`, `clipboard`, `dns`, `installer`) plus `tests/guest` and
  `tests/abi` using OneiOS's iOS toolchain (`scripts/ios/ios-clang` + `oneios_ios::sign`), preserving each helper's
  architecture (`arm64e` / `arm64`), minimum iOS version (`27.0` / `16.0` / `15.0`), entitlements (`idroid-dns`,
  `idroid-installd`), bundle plists, and root layout under `guest/`. Shares SHA-256 stamped build caches under
  `out/ikernel-cache/guest`, honors `--jobs` (all CPUs by default), supports `--guest-parts`, and skips the four
  Metal-shader tests cleanly on Linux when neither macOS Xcode nor `IOS_METALLIB` is present.
- Wired `oneios-tool build ikernel fwprep` to default to the Rust `oneios-fwprep` crate (building standalone
  GPL-3.0-or-later Android `bin/fwprep` and host `host/fwprep` binaries via a cached wrapper seeded from
  `tools/oneios-tool/Cargo.lock`, or directly from the workspace if `oneios-fwprep` declares a `fwprep` binary), with
  `--fwprep-ref` preserving the pinned Go `tools/fwprep` fallback.
- Hardened `build ikernel ref` (validates NDK CMake toolchain and output binary; resets stale CMake caches cleanly
  when switching `--src`) and verified top-level CLI wiring and unit tests for `oneios-tool phone ikernel diff` and
  `build ikernel ref|fwprep|guest`.
- Updated `docs/building.md` and `docs/references.md`.

## Next

- Hardware validation on the S24 Ultra (`oneios-tool build ikernel`, `phone ikernel stage`, `phone ikernel diff`, and
  boot testing) once the team begins phone bring-up.

## Host checks

From `tools/oneios-tool` (all offline):

```sh
cargo fmt --all && cargo fmt --all --check
cargo check --workspace --offline
cargo clippy -p oneios-tool --offline
cargo test -p oneios-tool --bin oneios-tool --offline
cargo test -p oneios-fwprep --offline
cargo test -p oneios-phone --lib ikernel --offline
```

No phone boot was run.

Results:
- `cargo fmt --all && cargo fmt --all --check`: passed.
- `cargo check --workspace --offline`: passed.
- `cargo clippy -p oneios-tool --offline`: passed (0 warnings in touched files; 2 pre-existing `needless_borrow`
  warnings in untouched `build_metal.rs`).
- `cargo test -p oneios-tool --bin oneios-tool --offline`: 54 passed, 0 failed, 1 ignored (`turnip_patch_stack_at_pin`).
- `cargo test -p oneios-fwprep --offline`: 62 passed, 0 failed.
- `cargo test -p oneios-phone --lib ikernel --offline`: 9 passed, 0 failed.
