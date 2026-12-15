# Native Wi-Fi primary interface loss during guest DHCP retries

Galaxy S24 Ultra, iOS 27.2.1 (24B156), [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
The observations below precede this change. Boot 48 ran the updated helper
and joined the 5220 MHz network. The repeated DHCP-clear test remains open.

## What the phone recorded

In the private capture under `out/session-logs/2026-12-14/boot47`, `before-camera.log`
lines 337, 386 and 389 show 5220 MHz selection, an 86,400-second DHCP lease and a
completed association. There was no subsequent host disconnect in that log.

The guest's independent DHCP client kept retrying. In `camera-native/ioslog.txt`
lines 87772–87773 show the first of 50 `Transmitter: bpf_fd() failed` and
`DHCP en0: INIT transmit failed` pairs. Line 208734 reports `DHCP en0: status = 'no server'`
at 12:00:31.836915 UTC. The captive controller marked en0 inactive and set the
`WiFi is unavailable` advisory (209923–209925). CoreWiFi logged two transitions
from en0 to a null primary interface and back (208846, 208902, 208918, 209159).
The decoded log interleaves processes, so compare timestamps.

Across that capture, all eight en0-to-null transitions fell within 150 ms of one
of five guest DHCP failures. The null intervals lasted 34–99 ms. The same sequence
appears across earlier captures. Counts below use one `ioslog.txt` per boot and count
each CoreWiFi `primary interface changed (en0 -> (null))` entry within 250 ms after
a `no server` entry, including repeated transitions.

| Boot | Guest capture | DHCP failures | Primary losses in window |
| --- | --- | ---: | ---: |
| 42 | loading | 4 | 5 |
| 43 | yt-live | 7 | 8 |
| 44 | rejoin | 5 | 7 |
| 45 | tv-end | 16 | 23 |
| 46 | range-playback | 5 | 8 |
| 47 | camera-native | 5 | 8 |

These events establish intermittent loss of guest primary state. They do not establish
the cause of every slow load or [upstream DNS failure](boot42-dns.md).

## Lease publication

The [previous publisher](https://github.com/akshaynexus/OneiOS/commit/1eda001d)
moved the only IPv4 and DNS records to the configured en0 service as soon as Setup
appeared. [wifid needs that service](boot40-routability.md). When configd cleared it,
there was no host-backed record left for IPMonitor until the next refresh.

The [publisher](../../userland/ikernel-dns/lease.inc) now retains the existing private
service alongside that UUID for a routed en0 DHCP lease with automatic DNS. Both
receive the same dictionary values in one store transaction. A successful offline
snapshot withdraws both. A routerless link, manual servers, a manual or ambiguous
Wi-Fi setup or a foreign IPv4 or DNS record on the configured service prevents
the extra pair. Cellular still uses the private service alone. No Setup writes,
new resolver, new timer, radio selection change or status override is involved.

## Reproduction and verification

The [CoreFoundation fixture](../../userland/ikernel-dns/test_lease.c) removes the UUID
records before the next callback. The original publisher left neither private record.
The updated fixture checks the surviving route, resolver, recovery and no-op refresh,
plus roaming, manual and foreign state, cellular and withdrawal. It passed under
ASan and UBSan on Linux with Swift CoreFoundation. All 13 guest builder tests passed.
The signed arm64e helper passed signature verification and all 73 symbol checks.

```sh
(
  cd tools/oneios-tool
  cargo fmt --all --check
  cargo test --locked --offline -p oneios-tool --bin oneios-tool build_ikernel_guest::tests
  cargo build --locked --offline -p oneios-tool --bin oneios-tool
)
T=tools/oneios-tool/target/debug/oneios-tool
"$T" build ikernel guest --guest-parts dns --out out/boot47-wifi
DNS=out/boot47-wifi/guest/usr/libexec/idroid-dns
"$T" ios codesign --verify "$DNS"
"$T" ios macho-check "$DNS"
```

With iOS stopped, include `--dns "$DNS"` in the [native sync](airplay-resolver.md).
Keep the prior signed helper and job cache for rollback. A phone run must check
IPMonitor's choice when both records exist. Exercise hostname lookups and traffic
through at least two guest `no server` events (allow 210 seconds after association).
Check for a continuous en0 primary, no correlated unavailability advisory, and
`WiFiDeviceIsInterfaceRoutable: interface is IPv4 routable`. The independent guest
DHCP errors can still occur. Verify an explicit disconnect withdraws the route,
then reconnect and check DNS again.
