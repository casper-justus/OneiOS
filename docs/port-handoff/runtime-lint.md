# Native runtime lint checks

On 2026-12-14, the Linux and Android arm64 builds of [PR #275](https://github.com/akshaynexus/OneiOS/pull/275)
each reported 77 Clippy errors in `xnuhost` with Rust 1.100.0, including 22 in test code. Both now pass the
strict lint commands from [the runtime host suite](../../runtime/host-tests.sh). The lint policy is unchanged.

## Changes

- The AWDL callbacks document which data the C core owns, how long each buffer lives and when the worker can
  borrow the radio. Codec pool accesses and Bluetooth parameter edits document their bounds and ownership.
- `H4Framer::push` distinguishes `H4FrameError::InvalidHeader` from `H4FrameError::TooLarge`. The stream parser
  still counts rejected frames and resumes at the next indicator. A regression test checks both errors and
  the next valid HCI reset.
- `pack_nv12_rotated` takes source dimensions as `(width, height)`. Parallel row strips and the camera packet
  layout are unchanged. Fixed-size slices express UV pairs, PCM samples, SHA-256 blocks and network words
  directly, retaining the SHA-256 tail and the IP checksum's odd byte.
- Camera and AWDL tests use the shared socket helpers. The haptic test sends a complete waveform, closes
  the write half and waits up to two seconds for the server to finish. This removes the timer-based stats loop.

## Verification

With the pinned virglrenderer checkout in `VIRGL` and Android NDK 28.2.13676358 in `NDK`, run from the repo root.

```sh
cd runtime
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo check --workspace --all-targets --locked --target aarch64-linux-android
cargo clippy --workspace --all-targets --locked --keep-going -- -D warnings
cargo clippy --workspace --all-targets --locked --target aarch64-linux-android -- -D warnings
cargo test --locked -p xnuhost -p onebridges --no-fail-fast
```

The commands above passed. The two packages reported 899 passing tests and 10 already ignored benchmarks
or examples. The standalone Binder tests also passed. The bridge library finished in 153 seconds, including
the audio simulations and other tests that share their environment lock. The 60-second notices were expected.

Other workspace crates reported 339 passing tests and three ignored benchmarks. The camera and encoder
`ndk_numbers` tests require QEMU and were outside this run. Validation was host-only. The Android checks
covered the test targets without running them. No phone boot or QEMU run for this change.
