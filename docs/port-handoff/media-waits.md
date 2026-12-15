# Native media daemon snapshots

On S24 Ultra Boot 45 (24B156), two HTTP 206 responses completed with their
expected byte counts at 11:08:14–15 UTC. CoreMedia reported both custom URL
requests complete, but WebKit never reached `HaveMetadata` for that URL.
Later, at 11:13:02, the WebKit GPU process requested an audio track. The
playback daemon logged creation of the audio sub-renderers, then input
discovery. It did not log completion of the central renderer as it had during
local playback at 11:07:10. Safari terminated the unresponsive GPU process
at 11:13:42. A replacement playback daemon completed renderer creation at
11:14:42. The two stalls may have different causes. Counters read from a
replacement process cannot explain the earlier stall.

## Capture

Run the updated host tool during a live native takeover. Each invocation
reads one snapshot and exits. Capture a baseline before changing the route
and a second sample while playback is stalled.

```sh
oneios-tool phone media-waits
```

The [phone command](../../tools/oneios-tool/crates/oneios-phone/src/media_wait.rs)
in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275) requires root.
It checks the session marker, `xnuhost`, its direct `launchd` child running
`ikernel`, and the matching executable and parent of each selected child.
It checks identities again after sampling. Session changes invalidate the
entire snapshot. This host tool needs no phone install or restart.

## Reading a snapshot

Compare only rows with matching boot time, session and launchd PIDs and
start ticks, daemon name, host PID and daemon start ticks. Linux reports
`boot_s` in epoch seconds and start times in clock ticks since boot.
These are host PIDs. Guest PIDs in iOS logs can differ.

- `mediaplaybackd`, `mediaparserd` and `airplayd` are matched by exact
  process names. Multiple instances get separate rows. Linux truncates
  WebKit process names to the same prefix, so this command omits them.
- `threads` is the number of observed threads. Each contributes to one group.
  `running` includes runnable threads. The other groups cover futex, epoll,
  signal suspension, poll, timer, socket and storage waits. `unknown` means
  the channel was hidden or absent. `other` collects unrecognized channels.
  One wait sample cannot establish a deadlock.
- `rchar` and `wchar` count bytes passed through read and write operations.
  `syscr` and `syscw` count calls. `read_bytes`, `write_bytes` and
  `cancelled_write_bytes` describe storage accounting. All counters are
  cumulative. Shared memory, caching and work in a different process can
  make these figures differ from HTTP transfer sizes.
- `missing` means there was no matching direct child. `reused` means the
  identity did not match. `exited` means the process disappeared or was
  already dead. `inaccessible` marks an incomplete identity, thread or
  counter read. An unreadable child name also prevents declaring absent
  daemons missing. Treat unavailable counters as unknown.

Only the selected names, numeric identities, counters, fixed wait groups
and status labels leave the phone. No command lines, memory, media contents,
receiver details or raw wait channels are included.

## Validation

The built command ran on S24 Ultra Boot 45 on 2026-12-14. It returned start
times and I/O counters for all three daemons, with 12 threads for
`mediaplaybackd`, 10 for `mediaparserd` and 20 for `airplayd`. This
verifies snapshot collection. Playback needs a separate listening test.

From `tools/oneios-tool`, run

```sh
export CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0
cargo fmt --all --check
cargo test --locked --offline -p oneios-phone
```

The package suite passed with 181 tests and 4 ignored. The shell fixture
checks process selection, grouped waits, counter redaction, PID reuse,
an unavailable identity and a changed session. Keep the raw iOS logs private.
