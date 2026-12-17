# Handoff: GPU host port (`runtime/ikernel-gpuhost/`)

One-to-one Rust port of iDroid's `gpu/host` (tiann/iDroid `3bf37771`: `gpu-host.cpp`, `display_out.hpp`,
`frame_hint.hpp`, `vulkan_shim.c`), plus the scanout backend that hands each presented frame to xnuhost as a dma-buf
with no copy (`runtime/ikernel-gpuhost/PROTOCOL.md`).

## Done

- `PROTOCOL.md`: the scanout link (GPU host -> xnuhost: HELLO, BUFFER with dma-buf, FRAME with acquire fence,
  FORGET; xnuhost -> GPU host: READY, RELEASED with release fence). The xnuhost side is implemented from it.
- The crate builds (`cargo check`, tests, clippy, `--target aarch64-linux-android` for `-p ikernel-gpuhost`); `wire.rs`, `gpulink.rs`, `display_link.rs` (the kernel headers' wire), `vulkan-shim/` (`vulkan_shim.c`, Rust cdylib; its Android link needs `ADRENOTOOLS_DIR`).
- `src/frame_hint.rs`: `frame_hint.hpp` in full through `3bf37771` (APerformanceHint session over this process's threads, 32-thread session cap `#1047` / `26d5f753`, halving fallback, once-a-second line), with unit tests matching `framehinttest.cpp` (target, idle pad, 32-thread cap & `setThreads` cap, advertised cap fallback, refusal logging).
- `src/scanout.rs`: the PROTOCOL.md sender: `fd:N`, `@name` or path addresses; HELLO at connect; per presented image a BUFFER (dma-buf as SCM_RIGHTS, once per connection) and a FRAME (acquire fence as SCM_RIGHTS); READY and RELEASED on the link's own thread; at most `--scanout-images` frames held (a condition wait, not a poll); reconnect at a frame at most once every 500 ms (never for `fd:N`); every held frame handed back at the link's end; the once-a-second `the scanout:` line. Images are a trait (`Image::release(fence)`), so display_out.rs plugs in its AImage. Tested over a socketpair standing in for xnuhost (buffer once, fences both ways, the ring's wait, a protocol error ending the link).
- `src/rgfx.rs`: one-to-one port of the reims-vgpu `guest/kext/src` headers (`RgfxContextSlots.hpp`, `RgfxIdChunks.hpp`, `RgfxRegionSpans.hpp`, `RgfxSubmitGate.hpp`, `RgfxQueuePublish.hpp`, `RgfxSharedEventPorts.hpp`, `RgfxFeatures.hpp`) plus wire byte field helpers, with unit tests.
- `src/rvg.rs`, `src/ndk.rs`: lazy `dlopen` function tables and `#[repr(C)]` ABI mirrors for `libreims_vgpu.so` (verified against `wire.rs` offsets/sizes), `libmediandk.so`, and `libnativewindow.so` (including `AHardwareBuffer_getNativeHandle` and `native_handle_dmabuf`).
- `src/display_out.rs`: port of `display_out.hpp` supporting both `--scanout` (zero-copy `AImage` -> `AHardwareBuffer_getNativeHandle` dma-buf -> `scanout::Scanout` via `scanout::Image`, with `AImage_deleteAsync` release fence handoff and no CPU pixel copies) and `--display RELAY` (iDroid app relay via `display_link.rs`, `replace_reader`, and `AHardwareBuffer_sendHandleToUnixSocket`).
- `src/host.rs`: one-to-one port of `gpu-host.cpp` through `3bf37771` (`Host`, `GpuPerf`, control ring service loop, clients, region block allocator/coalescing with dedicated `blocks_lock` keeping `madvise(MADV_REMOVE)` reclamation off `Host::lock` and unwatched submit/complete rings on `Free` `#1039` / `fe56b724`, `Submit` with two-generation bucket-retaining size cache `#1028` / `105fea0b` and refusal cache, `SubmitBatch` with queue-destroy routing and `rgfx_queue_publish`, completion delivery latency histogram `#707` / `bab8d819`, shared event ports, surfaces in place, display events & present wired to `display_out.rs` + zero-copy `scanout.rs` + `frame_hint.rs`, verbose/trace accounting, SIGUSR1 ring/state dump), with 11 unit/integration tests over socketpair + mock memfd device. Note: `bb5e85dd` (`#894` IOSurface linear alignment) touched only `kernel/` and `tests/host/iosurfacetest.cpp` (no `gpu/host/` changes).
- `src/main.rs`: one-to-one port of `gpu-host.cpp` `main`, CLI flags (`-v`, `--trace`, `--trace-draws`, `--scanout`, `--scanout-images`, `--scanout-modifier`, `--display`, `--mode`, `--surface-ram`, `--env`, `--no-batch`, `--no-frame-hint`, `--driver`), SIGTERM quiesce-and-exit thread, SIGUSR1 ring dump and SIGUSR2 per-thread stack dump (`_Unwind_Backtrace` + `dladdr`), `SOCK_SEQPACKET` listener loop, and 4 CLI parsing unit tests.
- Zero `todo!()` remaining in `runtime/ikernel-gpuhost/src/`.

## In progress

- None (port complete; host-tested and Android arm64 release binary built, not yet phone-booted).

## Next step

- Stage and test on the S24 Ultra alongside `ikernel` and `xnuhost --mode ikernel` (verifying `the scanout:` and `the frame hint:` lines, and checking the UBWC modifier on the panel).

## Test commands

```sh
cd runtime/ikernel-gpuhost
cargo fmt --all --check
cargo test --offline
cargo clippy --all-targets --offline -- -D warnings
cargo build --release --offline --target aarch64-linux-android -p ikernel-gpuhost
```
