# Boot 39 native speaker volume, stereo and MMAP recovery

S24 Ultra, 2026-12-14, [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
Boot 39 ran the previous helper. Boot 40 ran the [volume and stereo changes](https://github.com/akshaynexus/OneiOS/commit/cff6b152)
and the [MMAP recovery fix](https://github.com/akshaynexus/OneiOS/commit/5648e027).
The speaker retained index 10 of 15. At 520 s all 246,784 input frames had played,
with two underruns, zero drops, zero slips and zero silence cuts. This sample
did not exercise MMAP fallback or establish audible quality.

## What the phone showed

The local records are under `out/session-logs/2026-12-14/boot39/`.

- **Host volume.** `audio-live.log` and `blur-playback.log` show 48 kHz S16 stereo,
  `passthrough=true`, MMAP exclusive, 96-frame bursts and device 3. The helper then raised
  One UI's live speaker index from 10/15 to 15/15. It called the hosted speaker volume
  setup even for native playback. That changed the speaker level independently of the iOS slider.
- **Guest gain.** In `runtime/xnuhost/src/ikernel_host/devices.rs`, `pump_pcm` applies the
  latest IDVL gain to each complete frame before the helper sees it. Only mono input is
  duplicated. The helper copies both channels unchanged on the native path.
  In `blur-playback.log` the peak of 31655 at 790.2 s fell to 23741 at 810.2 and 820.2 s
  after `ikernel: volume 0.75`, consistent with truncating 31655 × 0.75. The recorded
  peaks give no evidence of S16 saturation at the helper input. They cannot exclude
  distortion earlier in the mix or downstream in the speaker path.
- **Channels.** `audio-route.txt` shows front-left and front-right on the MMAP output,
  and `audio-policy.txt` shows `Master mono: off`. Neither proves the samples differed
  or that the speakers reproduced them independently.
- **Timing.** From 790.2 through 840.2 s the underrun count held at 15 with no slips,
  cuts, overflows or AAudio xruns. A separate stall followed. At 841.5 s the ring held
  401 ms, the helper reported no server progress for 300 ms and reopened on the mixer.
  Its next report counted 19 overflows and 8,832 dropped frames (184 ms). These losses
  cannot explain a tinny sound during earlier steady playback.

## Reproducing the loss across the reopen

In `wifi-late.log` lines 2773–2789 the helper stopped with 3,919,936 frames in and
3,900,672 played. The 19,264 frames left included unread MMAP audio the writer had
put back. The new mixer inherited that tail in the same 72,000-frame ring. It
could accept only 52,736 more frames before the mixer started draining it.
Line 2872 shows a 1,500 ms high water mark and 4,213,888 in versus 4,205,056 played
after draining. The ring displaced its oldest samples as new packets arrived.

`native_passthrough_boot39_mixer_backlog` stops fake 96-frame MMAP reads after the
first pull containing PCM. It carries 19,264 frames, then feeds 61,568 more before
allowing the first 960-frame mixer pull. This models the measured pressure. The log
does not give individual packet sizes or arrival times. The old code reproduced
19 overflows and 8,832 lost frames. With the fix, the ring peaked at 80,832 frames
(1,684 ms), drained with zero overflows or drops and delivered both channels in order,
sample for sample. A separate test covers a wrapped tail and repeated reopens.

On native reopen, after the previous writer has joined, the helper grows the ring
only as needed to hold the 72,000-frame burst plus up to 24,000 carried frames.
The 500 ms allowance covers the observed 401 ms and caps the total at two seconds
even after repeated switches. The writer still targets 32 ms by default. Preserving
the tail can extend playback after a stall. The switch itself can still leave a gap,
and sustained input beyond capacity can still overflow. No cause for the HAL stall
has been established.

## Change and next phone check

- **Volume.** Native 48 kHz stereo passthrough reads the speaker index for the open
  report and never writes it. This includes mute, reconnects and MMAP fallback. Closing
  the helper cannot overwrite a later user adjustment. A missing or unreadable Android
  range is left alone and may mean silence. Hosted virtio-snd retains its own volume
  and range initialization. No new gain, EQ, limiter or stereo processing is applied.
- **Signal report.** The existing peak scan also counts active frames (either channel
  nonzero), frames with unequal samples and individual samples equal to −32768 or
  +32767. It reports the independent L/R peaks and largest absolute L−R difference.
  Only interval totals and maxima survive the scan. An isolated endpoint can be valid
  PCM. Identical active samples are consistent with dual mono.
- **Phone proof.** Stage the matching runtime with the rebuilt `bin/oneios-audio`
  using `oneios-tool phone stage runtime-asis DIR`. No image change is needed for the
  helper. With the original One UI level unchanged, check `host volume: kept speaker
  index 10 of 15 (native PCM)` if still at 10, and `PCM passthrough`. Play a known
  alternating left/right source and check `L/R peaks`, `unequal N/M active frames`,
  `max |L-R|` and `full-scale samples` over a steady interval. Check guest mute and a
  lower guest level, listen for separation and distortion, and confirm the One UI level
  on return. Compare the MMAP interval separately from any later mixer fallback.
- **Reopen proof.** Check `PCM passthrough, target 32 ms, burst capacity 1500 ms`
  on the initial stream with default settings. If MMAP stalls again, compare
  `speaker stopped` with the next mixer open (1,901 ms capacity for this tail).
  Require no increase in overflows or dropped frames, `slips +0/-0`, `0 frames of
  silence cut`, no `speaker packet rejected` and matching input and played counts
  once drained. A run without a route switch only tests the normal path.

## Validation

From `runtime/`, with the Android NDK r28c available via `NDK`:

```sh
CARGO_TARGET_DIR=../out/boot39-audio-test-target cargo test --locked -p onebridges --lib audio:: -- --test-threads=1
cargo test --locked -p xnuhost --lib ikernel_host::devices::tests
cargo test --locked -p xnuhost --lib ikernel_host::wire::tests::audio_volume_battery_and_torch_records
cargo clippy --locked -p onebridges --lib --tests -- -D warnings
cargo fmt --all --check
CARGO_TARGET_DIR=target/android cargo check --locked --target aarch64-linux-android -p onebridges --bin oneios-audio
CARGO_TARGET_DIR=target/android cargo build --locked --release --target aarch64-linux-android -p onebridges --bin oneios-audio
```

The three filters passed 27, 6 and 1 tests respectively. They cover guest gain at
unity, half and mute, all S16 values, odd byte splits, unequal channels, quiet samples,
both endpoints, fake MMAP and mixer reads, stalls, muted and 10/15 host policies and
a subsequent volume change before exit. The host xnuhost tests used the 2D build
because this checkout lacks the optional virglrenderer source. The Android helper
built at `runtime/target/android/aarch64-linux-android/release/oneios-audio`.
