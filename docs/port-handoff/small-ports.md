# Small ikernel ports

## isa_compat

- Ported iDroid `kernel/isa_compat.cpp` and `kernel/isa_compat.h` at `2340844`. The Rust module handles FJCVTZS,
  PACGA, address PAuth, LDAPR, and guest timer reads. It uses the existing signal-context types in `sys.rs`.
- All three ISA unit tests and the AArch64 Android check passed in an isolated crate using the port, the shared
  `global`, `log` and `sys` modules, and the guest-range check from `vm.rs`. Commands were
  `cargo fmt --all`, `cargo fmt --all --check`, `cargo test --offline isa_compat::tests`, and
  `cargo check --offline --target aarch64-linux-android`.
- In `runtime/ikernel`, `cargo check --target aarch64-linux-android` reached Rust compilation and reported
  errors in the concurrent GPU, shared-memory, and thread ports. The shared crate's `cargo fmt --all --check`
  reported formatting in `gpu.rs`. `rustfmt --edition 2021 --check src/isa_compat.rs` passed.
- Remaining integration: call `init` at startup and `emulate` from guest SIGILL dispatch. Phone boot pending.

## Commpage and firmware identity

- `runtime/ikernel/src/commpage.rs` ports iDroid's two commpage mappings, Darwin CPU capability fields, wall-clock offset, and 24 MHz guest timebase from commit `2340844`. It keeps the reference offsets, page protections, and load log.
- `runtime/ikernel/src/identity.rs` ports the firmware identity layout, default values, one-time file load, platform detection, and phone display modes from the same commit. Call `configure_display` during startup before retaining identity references or starting other threads.

Both modules are complete. The process port still needs to call `commpage::install` at the reference setup point in `proc.cpp`, after VM reservation. Once integrated, compare the `commpage caps … ncpu … mem … timebase 125/3` line with the reference on the same phone. Not booted.

From `runtime/ikernel`, run `cargo fmt --all --check`, `cargo check --target aarch64-linux-android`, and `cargo test --bin ikernel --offline`. The two files passed formatting, a standalone Android target check, and a Linux smoke test for identity-file parsing, display overrides, and monotonic guest time. The smoke test did not exercise fixed-address commpage mapping. The shared crate's formatting check reported changes in `gpu.rs`. Its Android target check was blocked by the in-progress GPU/IOSurface and thread ports, and the Linux test suite could not compile. The Android check with `--features main` also depends on unfinished device modules.
