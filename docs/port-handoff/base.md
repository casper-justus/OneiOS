# Base part: shared contract of runtime/ikernel

Owner: the base agent. Paths: `runtime/ikernel/{Cargo.toml,build.rs,gen.rs,gen/,src/main.rs,src/entry.S,src/global.rs,
src/sys.rs,src/lock.rs,src/log.rs,src/path.rs,src/macho.rs}`, `runtime/ikernel/PORTING.md`, this note.
`commpage.rs`, `identity.rs` and `isa_compat.rs` moved to two Codex agents (2026-12-13); the base only declares them.
Base drafts of the three (full ports, not committed; identity.rs has one line mangled by a bad edit at
`let text = ...` in `get()`) are archived in `out/session-logs/base-drafts-20261213/` for those agents.

## Done

- All 31 modules of `runtime/ikernel` are ported one-to-one from iDroid `2340844` with zero `todo!()` / `todo_port!()` remaining.
- `main` is built by default (`default = ["main"]` in `Cargo.toml`, `mod main_cpp` compiled unconditionally for non-test builds), `entry.S` is assembled by `build.rs` and linked as `libidroid_entry.a`, and `mach.rs` / `mig.rs` forward directly to `iokit::user_client_trap` and `iokit::serve`.
- `shm::TEST_LOCK` serializes the two host tests (`shm::tests::arena_alloc_free_reuse` and `proc::tests::process_table_lifecycle`) that re-map the global shared arena so parallel `cargo test` passes deterministically.
- Verified on 2026-12-13 (host-tested and Android cross-compiled only; not phone-booted):
  - `cargo fmt --all --check` — pass
  - `cargo test --offline` — 73 passed, 0 failed
  - `cargo build --release --offline --target aarch64-linux-android` — links static aarch64 Android 30 ELF (`target/aarch64-linux-android/release/ikernel`, 5.0M)

## Next

- Phone validation (`oneios-tool phone ikernel diff` against the C++ reference, then launchd / SpringBoard boot).

## Test

```sh
cd runtime/ikernel && cargo fmt --all --check && cargo check --target aarch64-linux-android && cargo test
cargo check --target aarch64-linux-android --features main   # lists what main still misses
```

The shared worktree has other groups' uncommitted edits; to check only committed files plus yours, `git archive HEAD
runtime/ndk-cc runtime/ikernel | tar -x -C DIR`, copy your files over, and build there with its own CARGO_TARGET_DIR.
