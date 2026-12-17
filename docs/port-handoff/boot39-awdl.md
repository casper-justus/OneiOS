# Boot 39 native AWDL and Wi-Fi on SM-S928B

## Phone evidence before the change

Under `out/session-logs/2026-12-14/boot39/`, `aod-live.log` shows two Wonder
sessions on the station's 5220 MHz channel. Both started with `0 of 16 slots away
from infra` and one wildcard `catspolicy` registration. Both closed with zero
data sent, zero action or data frames received and zero retune errors.

| Log lines | Start to Wonder close (s) | Action frames sent | Retunes |
|---|---|---:|---:|
| 4001–4244 | 329186.228–329455.872 | 7164 | 1403 |
| 4247–4381, during the download | 329456.074–329481.745 | 680 | 131 |

`wifi-tcp-now.txt` lines 7, 8 and 12 show about 25 MiB received per socket,
with RTT estimates of 642, 167 and 185 ms. Line 16 shows −23 dBm and an
866 Mb/s receive link rate. Those snapshots cannot establish how much of the
reported Safari throughput gap came from sharing the radio.

## Scheduling change in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

The [native adapter](https://github.com/akshaynexus/OneiOS/commit/fabac5f3bc7583e5e4fe43fdf309f94e64327da2)
links the [shared scheduler](../../drivers/net/awdl/awdl_schedule.c) into xnuhost.
The start line describes just the first search pass. With home channel 44 and all
three social channels available, the next passes visit 149 and 6. Each pass lasts
two 16-slot cycles of 1.048576 s each. Both cycles used the same four visiting
slots. That accounts for about 5.09 requested channel changes per second over a
complete sweep. Wonder counts successful changes, including the return home.
These counters do not measure the time the station actually lost.

For a native wildcard-only search on a legal home channel of 44 or 149, the
scheduler now visits slots 0 and 8 in the first cycle and 4 and 12 in the second,
then shifts these positions by one on each sweep through the channels. An
offset start is aligned to the slot boundary. The radio visits every phase on
every legal channel in the same time, with one opportunity per visiting phase
instead of two. A first peer frame ends this split immediately, even before the
peer supplies usable timing. Service records, peer traffic, queued data and
explicit activation use the existing schedules. Fixed sequences, channel 6,
other station frequencies, unassociated search and hosted XNU retain their
existing search policy.

The native adapter processes expired deadlines before selecting the listening
channel. It passes the time left in the current slot to Wonder, which still
applies its dwell limits. Transmit already selects the frame's channel before
sending. The change adds no worker, lock or polling loop.

## Host checks and phone follow-up

Run from the repository root.

```sh
drivers/net/awdl/test/run_tests.sh
(cd runtime && cargo test --locked -p xnuhost -p onebridges --lib awdl)
(cd runtime && cargo check --locked --target aarch64-linux-android -p xnuhost --lib)
(cd runtime && cargo fmt --all --check)
```

The C suite passed with ASan and UBSan. It drives the native adapter with
simulated Wonder callbacks and millisecond timer rounding. With all channels
legal it emitted 384 MIFs in a 25.165824 s sweep. The wildcard search used 32 away
slots and 64 retunes. Explicit activation used 64 away slots and 128 retunes.
The tests also cover legal masks, a late wake, roaming, a fixed sequence,
an AirDrop browse, timed and untimed peer arrival mid-scan and peer timeout.
The 10 bridge and 6 xnuhost Rust tests, Android target check and format check
passed. The local checkout lacked the optional virglrenderer source, so the
checks used the 2D-only host build.

**Boot 40.** The S24 Ultra ran the [updated native scheduler](https://github.com/akshaynexus/OneiOS/commit/3dfb2b51)
in a renderer-enabled host. Both test receivers appeared in an iOS Bonjour browse.
The [Safari result](boot39-throughput.md#boot-40-on-the-s24-ultra) covers the complete
build. The 64-retune figure above comes from the controlled host test.

For reproduction, stage the rebuilt runtime's `bin/xnuhost`
with `oneios-tool phone stage runtime-asis DIR` using a matching runtime copy.
No image or kernel update is needed for this change. Keep the prior binary for
rollback. In a comparable native session check `awdl: Wonder wonder0 up`,
the wildcard registration, and `Wonder wonder0 closed` totals over a complete
idle sweep. Compare Safari throughput and socket RTTs on the same AP. Verify
peer discovery, AirDrop in both directions, AirPlay, thermal behavior and a
clean return to One UI. The risk to check is a missed first discovery frame
in noisy conditions with fewer duplicate visits.
