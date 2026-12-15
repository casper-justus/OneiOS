# Boot 46 local speaker timing

## What the phone recorded

Boot 46 on SM-S928 used native 48 kHz stereo PCM, exclusive MMAP, a 96-frame
burst, 1,920 frames of prefill and a 32 ms target. In the private
`boot46/paused.log`, lines 460–498 place the first PCM, stream open, prefill,
speaker index report and writer startup in that order. The surrounding host
timestamps bound the gap from prefill to the writer message to roughly
0.44–0.69 s. This includes `requestStart`, scheduling and the policy call.
Those calls have no individual timings. At 10 s the ring had peaked at 917 ms
and already drained (line 584).

During playback, the same log shows the following changes. The writer counts
`played` when it takes frames from the ring, before the blocking write. The
hardware queue is estimated separately using the AAudio timestamp.

| Speaker time | Lines | Input frames in interval | Frames taken | Ring at end | AAudio queue at end | New underruns |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 110–120 s | 1003–1045 | 479,744 | 474,176 | 116 ms | 42 ms | 0 |
| 140–150 s | 1144–1198 | 480,256 | 474,000 | 176 ms | 42 ms | 0 |
| 150–160 s | 1198–1244 | 480,256 | 477,120 | 242 ms | 42 ms | 0 |
| 160–170 s | 1244–1302 | 480,256 | 480,000 | 247 ms | 41 ms | 0 |

At 180 s the ring held 12,960 frames (270 ms). By 220 s all 7,995,904 input
frames had left the ring. There were five cumulative helper underruns, zero
reported AAudio xruns, zero overflows, drops, slips or silence cuts. The
ten-second summaries cannot distinguish scheduling gaps from time spent in
AAudio. They cannot establish audible output or explain an AirPlay receiver
timeout. No stream reopen appears in this interval.

## Fixes and limits

- **Startup and route changes.** The read-only Android speaker index and
  maximum used to block the helper's receive loop after AAudio start and
  before spawning the writer. The native writer now starts independently.
  A single outstanding report per helper may run across reopens. It holds
  only the audio API and never writes a volume or keeps a stream or socket
  alive. A late or absent index report does not prevent playback or shutdown.
  Hosted volume setup and restoration are unchanged.
- **Recovery.** If the speaker writer requested reconnect or mixer fallback
  while the receive loop was waiting for messages, a guest START reusing the
  lingering stream could erase the request after the writer had exited.
  START now preserves the request until teardown joins the writer. The
  existing recovery path handles outstanding frames.
- **Scope.** Both defects reproduced on the host. Neither explains the
  continuing queue growth on an already open stream. No change to gain,
  sample rate, channel order, queue trimming, AAudio clock, thermal policy
  or scheduler settings was made.

## Verification

Run from `runtime/` with NDK r28c configured for the Android build.

```sh
cargo test --offline --locked -p onebridges --lib audio:: -- --test-threads=1
cargo clippy --offline --locked -p onebridges --lib --tests -- -D warnings
cargo fmt --all --check
CARGO_TARGET_DIR=target/android cargo build --offline --locked --release --target aarch64-linux-android -p onebridges --bin oneios-audio
```

The final host run passed all 29 matching tests, including three call audio
tests. Strict Clippy, formatting and the Android ARM64 release build passed.

`native_passthrough_while_volume_query_waits` holds the policy reply open.
Before the fix the fake server received zero of 512 stereo frames during
that wait. Afterward it received all 512 samples per channel in order and
the helper could shut down before the reply. The fake policy saw no write.
`guest_start_cannot_cancel_a_pending_speaker_reopen` reproduced a lost
reconnect request and now checks both recovery modes and a normal START.

**Phone-tested on Boot 47.** Both local YouTube Music tracks advanced.
At the pause, all 8,636,928 input frames had left the ring. The helper
reported six cumulative underruns, zero AAudio xruns and zero dropped,
slipped or trimmed frames. The channels had distinct samples. The ring
still reached 164 ms. No actual reconnect was required in that interval.
Hardware separation, stall recovery and remote playback need independent
checks.

To repeat, stage the rebuilt `bin/oneios-audio` in the matching
runtime. No image change is required. Check the first audible sound, then
pause, switch routes and resume. Compare `speaker running` input and played
deltas, ring levels, AAudio queue, xruns, underruns and dropped frames.
After an actual disconnect or stall, confirm a new speaker open and that
played frames advance again. Verify both channels, unchanged One UI volume,
`slips +0/-0` and zero frames of silence cut. Check streamed playback and
receiver progress independently.
