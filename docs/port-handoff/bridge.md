# Handoff: the driver bridge (`xnuhost --mode ikernel`)

Owner paths: `runtime/xnuhost/src/ikernel_host/`, the hooks in `runtime/xnuhost/src/{lib.rs,main.rs,config.rs,
config/tests.rs,session.rs,session/bridges.rs}`, `runtime/native/`, `docs/booter.md` (2.10), `docs/architecture.md`,
`docs/native-runtime.md`, and the realtime rule in `CLAUDE.md` and `oneos/interface.md`.

## Done

1. Mode switch and settings: `engine=xnu|ikernel` (`--mode ikernel` sets it, `mode=takeover` kept), the `ikernel-*`
   keys (`ikernel_host/options.rs`), `finish_ikernel` (no kernel, disks or RAM sizing; display=drm), ikernel's command
   line, the `ikernel: cpus=...` resources line. Wire codecs of every ikernel host link (`ikernel_host/wire.rs`).
2. Supervisor and resources (`run.rs`, `supervisor.rs`, `childlog.rs`, `realtime.rs`; entered from `session::main`
   right after the versions line): every online CPU claimed by affinity, the resources and realtime lines, child
   subreaper, the stop signals on a signalfd, the panel by `display::init`, the GPU host (waits for its listening
   line, 15 s), ikernel spawned with the realtime limits and `PR_SET_PDEATHSIG`, each child's output to the log on
   its own thread, the main thread as the return guard (FIFO 50 when granted), the graceful stop, then every
   descendant killed and reaped, the panel closed, the exit code. docs/booter.md 2.10.

3. Adapters part 1 (`bridge.rs`, `panel.rs`, `strips.rs`, `touch.rs`, `sensors.rs`): the panel link (IDFB frames into
   `display::scanout_write`, RGBA to B,G,R,X on the persistent strip pool), touch and side keys (no grab), motion
   sensors at the rates iOS asks. `on_event` connects the panel link on its line.
4. Adapters part 2 (`devices.rs`, `unixlink.rs`, `bridge.rs`, `panel.rs`, `touch.rs`): battery (`onebridges::battery` to
   `IDBT`) and torch (`IDTR` to `bin/oneios-camera`, `IDTS` back) connected on inotify + the listener's `PATH.lock`;
   audio (`IDAU` + frame-aligned PCM to `bin/oneios-audio`) and volume (`IDVL` scales the PCM) on their lines; `IDPW`
   wired to `onebridges::brightness` (backlight + touch IC power, restored on stop, woken on power key).
5. Zero-copy GPU scanout receiver (`scanout_link.rs`, `display.rs` KMS dma-buf import + atomic `IN_FENCE_FD`/out-fence
   flip): listens on `@oneios-scanout` (`SOCK_SEQPACKET`) before `ikernel-gpuhost` starts; handles `HELLO`/`BUFFER`/
   `FRAME`/`FORGET` and replies `READY`/`RELEASED` with release fence; caches imported framebuffers per buffer id
   (`PRIME_FD_TO_HANDLE` + `ADDFB2` with modifier, AB24 -> XB24 fallback), logs each buffer's modifier, supports
   mailbox skip on `EBUSY` and deferred destroy on `FORGET`/disconnect/stop.
6. Docs updated: `docs/booter.md` (2.10), `docs/architecture.md`, and `docs/native-runtime.md` describe `xnuhost --mode
   ikernel`, full resources, bounded realtime, hardware adapters, and zero-copy DMA-BUF KMS scanout (plain text, no
   emojis).

## In progress / next

- All host-side units (1-4 and docs) are complete, host-tested, and Android ARM64 compile-checked.
- Next gate (not run in this task): phone boot on SM-S928B (`ANDROID_SERIAL=R5CX315X6FT`) once the Rust `ikernel` and
  `ikernel-gpuhost` binaries are ready, verifying `ikernel: cpus=...`, UBWC modifier import on the S24 Ultra panel,
  zero-copy 120 Hz KMS flips, touch/audio/brightness, and safe return to One UI.

## Test commands

```sh
cd runtime
cargo fmt --all --check
cargo test -p xnuhost --lib ikernel
cargo test -p xnuhost --lib display::scanout_kms_tests
cargo clippy -p xnuhost --all-targets
cargo check -p xnuhost --target aarch64-linux-android
```

43 `ikernel` tests + 1 `display::scanout_kms_tests` test (and 59 total `display::` tests) pass; clippy and Android ARM64
compile check pass with zero warnings in `xnuhost`. Known on the dev host: 4 `config::tests` fail from low free RAM
only (not ikernel's).
