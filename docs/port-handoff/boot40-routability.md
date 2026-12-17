# Native Wi-Fi routability after Boot 40

Galaxy S24 Ultra, iOS 27.2.1 (24B156), [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
Boot 40 on 2026-12-14 reproduced the original failure. Boot 41 on the same phone and day
held one association for at least 136 seconds with the revised publisher.

## Why the guest left a working network

- **Host radio.** In the private Boot 40 `live.log`, six completed associations were followed
  by `guest leave req=22 bytes=12 (/usr/sbin/wifid)` after 60.115–60.213 seconds. On the
  first two, xnuhost already had a lease lasting 86,400 seconds with renewal at 43,200 seconds
  and rebinding at 75,600 seconds. Subsequent joins sometimes finished before DHCP. Timing
  followed association in both cases. The phone-initiated supplicant disconnect and the
  next scan followed the guest request.
- **Guest configuration.** In `post-fast/ioslog.txt`, configd reported 72
  `Transmitter: bpf_fd() failed` and `DHCP en0: INIT transmit failed` pairs. The independent
  guest DHCP attempts never supplied an address. The bridge's original service became the
  IPv4 primary on en0, but all 27 CoreWiFi IPv4 updates reported
  `addresses((null)), router((null))`. There were seven
  `WiFi(en0) failed to become routable interface` errors. Wi-Fi policy requested
  disassociation with reason `<1:1005:1005>`.
- **DNS symptoms.** Seven DPS/DNS probe cancellations explicitly cited link down. Ten
  `NSURLErrorDomain Code=-1003` log entries clustered within six seconds of three of the
  routability failures. These counts include repeated reports. Timing alone cannot identify
  a separate resolver or AirPlay pairing error.

In the local 24B156 wifid, the IPv4 change handler looks up the corresponding Setup service's
Interface and checks `DeviceName` before taking the address from `Addresses` and reading the
default gateway from `Router`. The routability check reads that saved IPv4 address. The original
`dev.idroid.en0` service had no matching Setup record. The
[seeded en0 network service](../../tools/oneios-tool/crates/oneios-fwprep/src/data.rs) already
has one. Its ID can vary on existing roots.

## Changes

- **Guest lease.** The [guest builder](../../tools/oneios-tool/crates/oneios-tool/src/build_ikernel_guest.rs)
  uses the host-backed interface address and subnet mask plus the matching interface's
  IPv4 default gateway from Darwin's route table. Loopback, link-local, multicast and
  unspecified addresses cannot become the bridge's Wi-Fi lease. A direct link stays
  routerless. The [publisher](../../userland/ikernel-dns/lease.inc) finds a single configured
  en0 DHCP service and publishes the IPv4 and loopback DNS records together under that service ID.
  Cellular-only and early startup before en0 Setup use the helper's original private service.
- **Ownership.** The [signing entitlements](../../userland/ikernel-dns/entitlements.plist)
  allow only the two private State keys and UUID service IPv4 and DNS State keys. The publisher
  leaves Setup untouched, skips manual or ambiguous Wi-Fi services, respects user-selected DNS
  servers and leaves records written by other publishers on the configured service intact.
  It tags its own records and retires stale ones when the service changes or disappears.
  The reference helper selected with `--fwprep-ref` keeps its original entitlements and code.
- **Updates.** Interface and Setup changes trigger a fresh snapshot. A ten-second fallback
  covers lost notifications, route-only changes and configd recovery. Unchanged records
  cause no writes. A failed interface snapshot preserves the prior lease. A successful
  offline snapshot removes the bridge's IPv4 and DNS values. The bridge starts no second
  DHCP client and never filters explicit leave or power requests. Stock configd can still
  log failures from its own packet-device path.

## Boot 41 on the S24 Ultra

The signed helper in the staged sync log matches the build under `out/boot41-wifi`.
The private `home-ready.log` shows one association at 333444.268 and a DHCP lease at
333444.931. The capture extends 136.330 seconds past association with no guest leave
or supplicant disconnect. The guest's `first/ioslog.txt` shows five
`{IP+} IPV4 State change for en0` callbacks on the configured service, a real
`{IP*} Default Gateway IP Address` and nine
`WiFiDeviceIsInterfaceRoutable: interface is IPv4 routable` lines. There were no
routability failures or `NSURLErrorDomain Code=-1003` entries. All observed
`-1009` and `-1001` entries preceded the join.

One transient remains. After ten failed guest DHCP transmissions, configd reported
`DHCP en0: status = 'no server'` at about 69.6 seconds and cleared the service.
The IPv4 state returned about 30 ms later with the same address, mask and gateway.
Global primary changed briefly twice and settled on en0 within 81 ms of the first
null primary. These captures verify association and routability across two previous
timeout intervals. They cannot prove lossless traffic, manual disconnect, long lease
renewal, cellular failover or successful AirPlay playback.

## Current network during association

On Boot 41, CoreWiFi selected a 5 GHz channel 44 candidate at −39 dBm. Before station
data arrived, the current record showed the old channel 36 and −50 dBm defaults. The
radio later reported a 2.4 GHz association. [Guest Wi-Fi](../../runtime/ikernel/src/wifi.rs)
now keeps the matched scan's channel and signal until each station measurement arrives.
Both the SSID and a nonzero BSSID must match. The 24B156 IO80211 association request
places a forced BSSID at byte 52 of 656, as the existing parser expects. A scan candidate
alone does not establish that the guest requested a specific BSSID.

This follow-up is host-tested and **not booted**. In `runtime/ikernel`,
`cargo test --offline --locked wifi::tests -- --test-threads=1` passed nine tests and
`cargo check --offline --locked --target aarch64-linux-android` passed. Stage the rebuilt
iKernel and compare the first current record with the selected scan and actual station.

## Verification

From the repository root, with the pinned iDroid source and the iOS build toolchain available,
run the following checks.

```sh
(
  cd tools/oneios-tool
  cargo fmt --all --check
  cargo test --offline --locked -p oneios-tool --bin oneios-tool build_ikernel_guest::tests
  cargo build --offline --locked --bin oneios-tool
)
T=tools/oneios-tool/target/debug/oneios-tool
"$T" build ikernel guest --guest-parts dns --out out/boot41-wifi
```

All 13 guest builder tests passed on Linux. The [lease fixture](../../userland/ikernel-dns/test_lease.c)
ran with Swift's CoreFoundation and separately with AddressSanitizer and UndefinedBehaviorSanitizer.
It covers service migration, foreign ownership, manual DNS, roaming, gateway changes, direct
links, missing records, withdrawal, reuse and cellular fallback. The fixture requires macOS
or Linux with Swift and Clang. The build produced a signed arm64e helper.

With iOS stopped, use the [matching DNS-SD migration and rollback steps](airplay-resolver.md)
and the rebuilt CLI for the existing native root.

```sh
"$T" phone ikernel sync-v54 --dns out/boot41-wifi/guest/usr/libexec/idroid-dns
```

On the phone, check for `{IP+} IPV4 State change`, `{IP*} IP Address` and
`{IP*} Default Gateway IP Address` on a routed network. Confirm at least 120 seconds
of continuous association and traffic without a routability failure or repeated guest leave.
Exercise an explicit disconnect and reconnect, then verify ordinary hostname resolution,
Bonjour and sustained AirPlay playback independently. Keep raw network details private.
