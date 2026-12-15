# Native audio clock lifecycle after Boot 42

## S24 Ultra evidence

The Boot 42 capture in `out/session-logs/2026-12-14/boot42/loading/ioslog.txt`
contains 18 speaker and seven actuator runs, each with a start and final
stop. For example, device 4 starts at line 5368817, reaches zero clients at
5370002 and starts again at 5392458. The decoded timestamps in this file
predate the host capture date. The events establish that CoreAudio uses
repeated start and stop cycles. They do not report individual clock seeds.

The host's `network.log` line 219 identifies 48 kHz, two-channel S16 audio.
By line 1324, 704,512 frames had arrived and played, with five underruns,
zero drops, zero slips and zero AAudio xruns. These counters do not
establish the timing of an individual output sample.

## Clock change in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

The [guest builder](../../tools/oneios-tool/crates/oneios-tool/src/build_ikernel_guest.rs)
applies two lifecycle corrections to the [pinned audio driver](https://github.com/tiann/iDroid/blob/3bf37771725bf09e4e95c1e4a2e5e5575ac6e889/guest/audio/idroid_audio.c#L510-L556).
The [hosted driver](../../drivers/audio/README.md) also starts a fresh
generation for each run and stops advancing its engine when IO stops.

- **Restart.** The previous native speaker used its Mach anchor as the
  clock seed. The actuator always returned 1, even when a new anchor reset
  sample time to zero. Both devices now have independent generation
  counters. The first client starts a run and advances the seed under the
  existing lock. Additional clients share the same anchor and seed.
- **Final stop.** The previous timestamp callback kept counting periods
  after the device reported zero running clients. The final stop records
  `mach_absolute_time()` under that lock. Idle reads report the last complete
  period at that instant, including any periods since the previous read.
  A duplicate stop cannot move the timestamp. Restart starts at sample zero
  and the current Mach time.

While a client is active, the clock still counts complete 4,800-frame
periods from the real Mach start time. At 48 kHz and the
[iKernel timebase](../../runtime/ikernel/src/commpage.rs) of 125/3 ns per
tick, a frame spans exactly 500 ticks. A period spans 2,400,000 ticks
(100 ms). The sample and host positions use the same period count. A late
read catches up immediately. The period is independent of `WriteMix`
packet length. PCM, gain, buffer sizes, latency, host output and haptic
delivery are unchanged.

The [native transport](../native-runtime.md) carries PCM without per-block
playout timestamps. This change cannot establish physical speaker latency
or synchronize a remote clock.

## Validation and installation

Run from the checkout with the local iOS toolchain.

```sh
(cd tools/oneios-tool && cargo fmt --all --check)
(cd tools/oneios-tool && cargo test --locked --offline -p oneios-tool --bin oneios-tool build_ikernel_guest::tests)
(cd tools/oneios-tool && cargo test --locked --offline -p oneios-phone --lib sync_v54_cli_and_extra_items_stage_audio_and_camera_provider)
(cd tools/oneios-tool && cargo build --locked --offline -p oneios-tool --bin oneios-tool)
T=tools/oneios-tool/target/debug/oneios-tool
"$T" build ikernel guest --guest-parts audio --out out/boot43-audio-clock
DRIVER=out/boot43-audio-clock/guest/Library/Audio/Plug-Ins/HAL/iDroidAudio.driver
"$T" ios codesign --verify "$DRIVER/iDroidAudio"
"$T" ios macho-check "$DRIVER/iDroidAudio"
```

The lifecycle regression failed against the previous builder. All 13
guest builder tests and the staging CLI test passed after the change.
A host test under ASan and UBSan ran the previous and updated C callbacks with controlled
Mach inputs at 24 MHz, 19.2 MHz and 1 ns per tick. After the actuator
stopped just past period eight and 15 more periods elapsed, the old
callback reported period 23 and retained its seed on restart. The new
callback reported period eight and changed its seed on restart. A speaker
running throughout reported period 23 in both versions. The tests also
cover multiple clients, boundary rounding, skipped periods and two new runs
on the same tick.

The signed arm64e bundle passed signature verification and all 39 symbol
checks. Its `Info.plist` is unchanged. The previous signed artifacts were
preserved.

**Host-tested only.** With iOS stopped, include `--audio-driver "$DRIVER"`
in the matching `oneios-tool phone ikernel sync-v54` operation. It stages
the binary and plist together. This change needs no kernel or host update.
For rollback, stage the saved previous bundle the same way. On the phone
check repeated short speaker and haptic runs, a long uninterrupted stream,
and a clean return to One UI. Check starts after zero clients, concurrent
audio and haptics, the 48 kHz stereo link, input and played totals after
draining, underruns, drops, slips and xruns.
