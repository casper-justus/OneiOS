# Boot 44 Wonder channel programming

## What the S24 Ultra reported

These [local LAN measurements](boot42-lan.md) are from the pre-fix
`out/session-logs/2026-12-14/boot44/` capture. The PC and phone both
used Wi-Fi. Each transfer sent 64 MiB.

| File, lines 1–3 | State | Mbps | TCP retransmissions | Timeouts | Time in timeout recovery |
| --- | --- | ---: | ---: | ---: | ---: |
| `oneui-lan.log` | One UI | 271.15 | 0 | 0 | 0 s |
| `oneui-lan2.log` | One UI | 183.86 | 21 | 0 | 0 s |
| `lan-fast1.log` | Native iOS before Wonder | 122.85 | 6 | 0 | 0 s |
| `lan-awdl.log` | Native iOS with Wonder | 7.35 | 2,397 | 35 | 54.282 s |

`current-awdl.log` lines 618 and 1122 show two opens targeting 5220 MHz
with the station on 5220 MHz. The first close at line 1119 counted 2,941
transmitted action frames, no received action or data frames, 170 retunes
and zero reported retune errors. The correlation warrants examining
peerless radio use. It does not identify the RF channel during the stalls
or establish that a retune failed.

## What 2437 MHz means

Both `activep2p.log` and `p2p-second.log` show 5220 MHz for the station
and 2437 MHz for the monitor (lines 30–31). The [p2p reader](../../runtime/bridges/wifi/p2p.rs)
decodes `NL80211_ATTR_WIPHY_FREQ` from `GET_INTERFACE`. Its list of vendor
commands includes subcommand 9, but the report never calls it.

Linux [initializes the monitor channel](https://github.com/torvalds/linux/blob/v6.1/net/mac80211/main.c#L1000-L1020)
from the first enabled channel. The [mac80211 channel getter](https://github.com/torvalds/linux/blob/v6.1/net/mac80211/cfg.c#L3809-L3840)
returns the channel definition maintained by the soft MAC. Samsung's
[published channel list](https://github.com/samsung-sm8650/opensource/blob/6be2ff6f6c27/vendor/qcom/opensource/wlan/wonder/band_config.c#L4-L10)
starts at 2437 MHz. Its [configuration callback](https://github.com/samsung-sm8650/opensource/blob/6be2ff6f6c27/vendor/qcom/opensource/wlan/wonder/mac80211.c#L622-L628)
logs the change while [vendor SET_FREQUENCY](https://github.com/samsung-sm8650/opensource/blob/6be2ff6f6c27/vendor/qcom/opensource/wlan/wonder/nl80211_ven_cmd.c#L62-L88)
takes a separate path through Wondertap. Treat 2437 MHz as a monitor setting.
It cannot confirm the current firmware channel.

The public Samsung tree above predates the hopping module on this phone.
Google's [Wonder schedule handler](https://android.googlesource.com/kernel/common-modules/wonder/+/refs/heads/android14-6.1/nl80211_ven_cmd.c#547)
uses the current MAC TSF plus the maximum switch time and the requested
offset. A zero offset still allows a future switch. This handler returns
success after calling the provider without propagating its return value.
The [provider interface](https://android.googlesource.com/kernel/common-modules/wonder/+/refs/heads/android14-6.1/include/wondertap.h#96)
defines a separate status report with channel start and end times.
The installed module's exact behavior remains unverified. In the bridge,
`sched=1` means scheduling is enabled, and `active_freq()` tracks the last
accepted target. Neither proves an on-air switch.

## Bridge fixes in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

- The [session](../../runtime/bridges/wifi/awdl.rs) used the advertised
  hopping capability as enabled state even after `SET_FEATURES` failed.
  With a feature setter present, a failed negotiation now uses the existing
  direct frequency path for that session. Reopening retries negotiation.
  Older providers without a setter retain their previous behavior.
- The shared sender previously submitted a frame on the old channel after
  both retune paths failed. It now returns the radio error without sending.
  A busy unicast operation gets the existing retryable completion.
  Re-enabling a running session after a failed retune still reports its
  working channel. The hosted guest treats a state error as a stopped radio.
- The [capability decoder](../../runtime/bridges/wifi/wonder.rs) names
  attribute 5 as HBS support per the [Wonder header](https://android.googlesource.com/kernel/common-modules/wonder/+/refs/heads/android14-6.1/wonder_ven_cmd.h#188).
  This flag conveys no transmit completion.

The frequency, 20 MHz bandwidth, explicit-channel role, zero-based next
index and dwell in 1024 µs units agree with the public ABI. No channel
override, new schedule, capability change or backend default was justified
by the monitor report. Boot 44 did not show the two rejected-command paths
reproduced on the host, so these corrections alone cannot explain its speed.

## Host validation

From `runtime/` with the Android target and configured NDK available, run

```sh
cargo fmt --all --check
cargo test --locked --offline -p onebridges --lib wifi:: -- --include-ignored
cargo clippy --locked --offline -p onebridges --lib --tests --no-deps -- -D warnings
cargo check --locked --offline --target aarch64-linux-android -p onebridges --lib
cargo clippy --locked --offline --target aarch64-linux-android -p onebridges --lib --no-deps -- -D warnings
```

Before the fix, the rejected feature test still sent two schedule requests
and the failed-retune test returned success. After the fix all 60 Wi-Fi
tests passed, including the optional in-memory checksum benchmark. Formatting,
host and Android Clippy, and the Android library check passed. Boot 45 ran
the new bridge with [passive radio release](boot43-awdl.md). The controlled
failure paths above were exercised on the host. The phone accepted hopping
and did not report a failed retune.
