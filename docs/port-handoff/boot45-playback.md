# Native Safari playback across an AirPlay route change

The S24 Ultra runs the 24B156 iPhone guest in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
Private traces and the installed root stay outside Git. Times below are UTC on 2026-12-14.

## Boot 45

The user reported a new YouTube Music track stuck loading after the receiver connected.
The native log shows two separate stalls. The relevant records are in
`boot45/tv-end/ioslog.txt` and `boot45/return-start.log` under the local session logs.

- **11:08:09–11:08:15.** Pair verification and route activation completed. The sender
  started NTP, found a TimeSync clock manager and created buffered audio. Safari left
  the local MediaSource pipeline and opened a URL asset. The custom loader accepted
  two HTTP 206 responses without reporting an error. The first disk-backed block
  never reached the usual ready state in the trace. At 11:09:05 the asset finalized
  and the cache began aborting the load. Later assets queued property requests.
- **11:13:02–11:14:42.** WebKit's GPU process asked the media service to create
  a sample-buffer audio renderer. Route discovery stopped at a property change.
  Safari reported the GPU process unresponsive at 11:13:42. The service terminated
  on its own renderer creation watchdog at 11:14:42. A replacement process created
  the renderer. Aggregate snapshots after that restart describe a different process.

These records establish network and route progress. They do not identify the syscall
or dispatch source responsible for either wait. Neither the stock watchdog nor
the receiver's clock negotiation is overridden.

## Corrections

- [File I/O](../../runtime/ikernel/src/bsd_aio.rs) accepts the 80-byte Darwin
  control block used by the media cache. Each participating task has up to eight
  outstanding requests, one lazy file worker and ordered positional reads,
  writes and synchronization. The worker parks on an empty queue. List waits
  use one monotonic deadline across wakeups and accept null list entries. A
  completed request stays available through status checks until it is reaped.
  Cancellation can stop a queued transfer. A running transfer retains its
  buffer through completion. This implementation handles regular files with
  `SIGEV_NONE`. Signal notification and list submission remain unsupported.
- [Mach IPC](../../runtime/ikernel/src/ipc.rs) retains concurrent receive watches
  for the same port. The [event queue](../../runtime/ikernel/src/kevent.rs)
  checks each registration generation after dropping the lock. Old dispatch
  source deletion cannot remove a replacement, and a delayed callback cannot
  activate a recycled knote. Moving a receive right detaches all former receivers.
- [Process snapshots](media-waits.md) distinguish daemon replacement from
  progress by the original process. The command prints aggregate counters only.

## Test and rollback

Run from the repository root with an installed iPhone root. Save a verified
backup first. The following tests require iOS to be stopped.

```sh
T=tools/oneios-tool/target/debug/oneios-tool
O=out/ikernel
"$T" build ikernel guest --guest-parts tests --out "$O"
"$T" build ikernel rust --out "$O"
"$T" phone ikernel backup --out out/private/before-media
"$T" phone ikernel update --ikernel "$O/bin/ikernel"
"$T" phone ikernel aiocheck --from "$O"
"$T" phone ikernel clockcheck --from "$O"
```

The [signed test](../../runtime/ikernel/tests/aiocheck.c) uses an unlinked file.
With the Boot 45 runtime the first write failed with Darwin error 78. On the
same S24 Ultra, replacing only `bin/ikernel` produced
`aiocheck ok writes=2 reads=2 wait_ms=10 reuse=2`. Both 16 KiB ranges, gap
and guard bytes matched. The clock check measured 10,081 µs for a 10 ms wait
with two local clocks and a stable session identifier. The host suite passed
330 tests twice with four ignored in each run. The Mach handoff regression
failed before the fix and passed with deletion in either order and slot reuse.

During takeover use `phone media-waits` before and during a stall, followed
by [native log collection](native-pull-log.md). Match the service start times.
A file worker's first read or write reports a byte count and an error code
without recording paths or content. Check for sustained audio after a new
track starts and after a route change. A successful receiver connection,
an HTTP response or advancing local PCM counters alone cannot prove playback
on the receiver. Only test a receiver with the owner's permission.

## Boot 46 on the S24 Ultra

Safari played two YouTube Music tracks on the local route. The same media
service handled renderer creation before and after the change. By the pause
all 7,995,904 frames had drained from the native ring, with no reported drops,
slips or AAudio xruns and five cumulative helper underruns. The ring reached
270 ms during playback. See [local playback](boot46-pcm.md) for timing and
[media routing](media-routing.md) for the missing service.

Run `"$T" phone media-sample` during takeover and open the printed URL in
Safari. This serves only generated stereo PCM on a loopback port for a
bounded test. It uses an ephemeral adb reverse and checks that its own
mapping has gone away at exit. The 40-second WAV has 7,680,044 bytes.
Check complete range coverage, let playback reach the end, then replay
and seek after the server closes. Keep the local output volume low.

At 11:49:34 Safari opened the disk-backed stream. The file worker completed
a 65,536-byte write, the cache finished buffering with error 0 and playback
reached 40.000 seconds at 11:50:15. On replay with the listener closed, the
first cached read returned 65,536 bytes with error 0. After a ten-second
seek, the player advanced to 22 seconds. This exercises the local cache
independently of the remote playback session. Output on the receiver and
new tracks after a wireless route change still require a separate test.

## Boot 47 on the S24 Ultra

The stopped-root file test passed again and a 10 ms clock wait measured
10,075 µs. The [stock routing job](media-routing.md) started on demand.
In Safari the first song progressed to 30 seconds. Next started a 120-second
ad, during which the second song's timer stayed at zero. After Skip, a
230-second track advanced to 13 seconds. The same media process created
all three renderers. By the pause, 8,636,928 frames had drained, six
cumulative helper underruns were recorded and no frames were dropped.

The direct URL test covered all 7,680,044 bytes. At 12:04:49 the cache
reported completion with error 0. Playback stopped at 40.000 seconds at
12:05:29. At 12:05:36 the player resumed from cache with a successful
65,536-byte read after the test server and adb reverse were gone. The
owner reported playback working. The automated checks used local output.
They do not establish audible remote playback after track changes.

The first 458.5 seconds of reported scanout windows recorded 50,442
commits for 50,442 requests, zero drops, zero release waits and two logged
50 ms warnings. A continuous busy interval delivered 35,871 commits in
303.5 seconds (118.19 per second). These are compositor statistics, not
physical display measurements. Case temperature peaked at 39.1 °C and the
SoC at 93.9 °C in that sample.

## Rollback

To roll back, stop iOS, verify the saved `SHA256SUMS` in the backup directory
and run `"$T" phone ikernel update --ikernel out/private/before-media/runtime/bin/ikernel`.
