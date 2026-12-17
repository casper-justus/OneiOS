# Boot 42 station traffic and native AWDL

## Phone evidence before the change

The S24 Ultra ran the [Boot 39 split schedule](boot39-awdl.md) in both
captures under `out/session-logs/2026-12-14/`. The reported Safari rates
were [490 Mb/s on Boot 40](boot39-throughput.md#boot-40-on-the-s24-ultra)
and 3–42 Mb/s on Boot 42. These were separate sessions.

| Capture | Station events | AWDL |
|---|---|---|
| `boot40/return-start.log` | 10 completed scans, 8 guest leaves | Lines 825 and 837–842 show Wonder enable failing with `EBUSY` while unassociated, followed by rejoin. No running Wonder session appears in the capture. |
| `boot42/network.log` | 3 completed scans, no guest leave | Lines 626–629 and 971–973 show 71.548 s at 5220 MHz, one wildcard registration, 1,803 action frames sent and 178 successful retunes. |
| Same Boot 42 log | A scan completes at line 976 | Lines 977–979 and 993–997 show another 2.300 s wildcard session with 53 action frames and 2 retunes. A third starts at lines 1000–1002 and remains open at capture end. |

Both completed Boot 42 sessions had zero received frames, data sends and
retune errors. No peer or service activation appears in this capture. The
first session averaged 2.49 retunes/s. Its `0 of 16 slots away` start line
describes the initial home pass only. The nearest scan completions bracket
that session at lines 551 and 976.

The Boot 42 `fast-now.json` through `fast-40.json` snapshots show a station
receive delta of 43,501,407 bytes in 23.02 s, or 15.12 Mb/s. The three
samples show 5220 MHz, −31 to −26 dBm and 866 Mb/s receive PHY. The TCP
out-of-order queue counter grew by 2,196. Those counters cover all station
traffic. Neither the counters nor the radio logs isolate the contribution
of off-channel time to an end-to-end browser test.

## Change in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

The [native adapter](../../runtime/xnuhost/src/ikernel_host/awdl_core.c)
used the same off-channel schedule throughout a bulk transfer as it did
on an idle station. At existing split-search boundaries, about once per
1.049 s, [xnuhost](../../runtime/xnuhost/src/ikernel_host/awdl_link.rs)
now reads the station's sysfs RX and TX byte counters through two reused
descriptors. Combined traffic of at least 2 Mb/s selects the lighter
schedule for that cycle. This threshold is a tuning choice below the
reported slow transfers. Unavailable counters, counter resets and sample
intervals outside 0.5–2 s fall back to ordinary discovery. Roaming and
radio shutdown clear the counter history. This adds no timer, worker or
per-packet operation.

Only native, peerless wildcard discovery with the station on a legal social
channel 44 or 149 qualifies. The [scheduler](../../drivers/net/awdl/awdl_schedule.c)
keeps its channel order and 2.097152 s pass clock. During a transfer it
visits one slot of each pair eight slots apart. Four rounds later it visits
the complementary slot. Idle cycles retain both slots, so changing load
cannot starve a phase. With all three channels available, the worst-case
sweep through every phase grows from 25.165824 to 50.331648 s. A quieter
sample restores both visits at the next cycle boundary.

Explicit activation, service searches, peer traffic, queued data and the
first peer frame retain their existing priority. The advertised sequence
matches the actual tuning. Other station channels, unassociated discovery,
fixed schedules, hosted XNU, station scanning, roaming and thermal policy
are unchanged.

## Host validation

Run from the checkout with the normal runtime build environment.

```sh
drivers/net/awdl/test/run_tests.sh
(cd runtime && cargo test --locked -p xnuhost -p onebridges --lib awdl)
(cd runtime && cargo test --locked -p xnuhost --lib)
(cd runtime && cargo fmt --all --check)
(cd runtime && cargo clippy -p xnuhost --all-targets --locked -- -D warnings)
(cd runtime && cargo clippy -p xnuhost --all-targets --target aarch64-linux-android --locked -- -D warnings)
```

The new [native regression](../../drivers/net/awdl/test/test_native.c)
failed against the original scheduler. The updated C suite passed under
ASan and UBSan. Simulated Wonder callbacks with millisecond timer rounding
measured the following over the same 25.165824 s and 384 MIFs.

| Station | Search | Retunes | Away slots | Simulated time away |
|---|---|---:|---:|---:|
| 5220 or 5745 MHz | Ordinary wildcard | 64 | 32 | 2.089824 s |
| 5220 or 5745 MHz | Wildcard during sustained transfer | 32 | 16 | 1.048000 s |
| 5220 MHz | Explicit during sustained transfer | 128 | 64 | 4.190824 s |

The tests cover legal channel masks, changing load, idle recovery, late
wakeups, roaming, fixed schedules, a queued Bonjour multicast, an AirDrop
browse, timed and untimed peers and peer expiry. All 17 filtered Rust tests
passed. The full xnuhost library suite passed 633 tests with three existing
ignores. Both strict Clippy checks and formatting passed.

## Phone follow-up

**Host-tested only.** Stage a matching runtime copy containing the rebuilt
`bin/xnuhost` with `oneios-tool phone stage runtime-asis DIR`. Keep the prior
binary for rollback. This change needs no image or kernel update.

Compare idle and sustained transfers on the same AP with the same local
server. Capture `oneios-tool phone wifi throughput --save before.json` before
the transfer and `oneios-tool phone wifi throughput --since before.json`
afterwards. Check a wildcard-only `Wonder wonder0 up` to `Wonder wonder0 closed`
interval with zero peer frames. Over complete sweeps with all three channels
available, expect roughly 2.54 retunes/s idle and 1.27/s under sustained load.
Check latency, transfer rates, discovery time, AirDrop in both directions,
AirPlay, roaming, thermal behavior and a clean return to One UI. Slower
background discovery under sustained traffic is the main trade-off.
