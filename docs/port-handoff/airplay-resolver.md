# AirPlay receiver resolution on native iKernel

Galaxy S24 Ultra, iOS 27.2.1 (24B156), [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
Boot 40 ran the signed UDP helper and stock DNS-SD owner. Guest Bonjour
found both test receivers by their advertised names.

## What Boot 39 proves

On 2026-12-14, `boot39/bonjour2.txt` showed both mDNS groups joined and a receiver callback.
`services.txt` counted two active AirPlay services and one RAOP service. The owner saw both
receivers and reported that both failed to connect. In `airplay-failed.log` lines 905–974
each AirPlay traffic registration was cleared within about 0.2–2.2 seconds. These events
do not identify a particular DNS query or prove a pairing failure.

The [browse check](airplay-browse.md) uses the Unix socket. In a local 24B156 prepared-root
replica, [the previous launchd policy](https://github.com/akshaynexus/OneiOS/commit/5d02fc97)
left that socket with mDNSResponder but gave the Mach service `com.apple.dnssd.service`
to `dev.idroid.dns`. The [pinned helper](https://github.com/tiann/iDroid/blob/3bf37771725bf09e4e95c1e4a2e5e5575ac6e889/guest/dns/idroid-dns.c#L35-L114)
accepts only `getaddrinfo` and `stop`, sends all lookups to the unicast IPv4 resolver
and reports interface zero. That path has no access to the multicast cache populated by
the socket browse. The Boot 39 log does not show which client path the receivers used.

## Routing and migration

- [Rust fwprep](../../tools/oneios-tool/crates/oneios-fwprep/src/launchd.rs)
  keeps both transports with stock `com.apple.mDNSResponder.reloaded`. Its other listeners
  and sockets stay intact. The helper still starts as mobile at load and stays alive.
- The [guest build](../../tools/oneios-tool/crates/oneios-tool/src/build_ikernel_guest.rs)
  removes the helper's XPC listener in the build cache. It retains the loopback UDP server
  on 127.0.0.1 port 53. The [lease publisher](boot40-routability.md) has scoped IPv4 and DNS
  State entitlements for the configured en0 DHCP service and the original cellular fallback.
  Interface and Setup changes trigger updates, with a ten-second recovery check. A successful
  snapshot with neither en0 nor pdp_ip0 online withdraws the bridge's records.
  Ordinary A requests still use
  [net.idroid.resolve4](../../runtime/ikernel/src/bsd_net.rs). A selected resolver file is
  authoritative even when empty. Without one, Android resolver policy applies first,
  including VPN and Private DNS. A negative answer stays negative. The helper refuses
  unicast queries ending in the label `local` regardless of case. The runtime also guards
  the unicast sysctl for older callers. The unicast bridge remains IPv4-only.
- On existing roots, the queue label `dev.idroid.dns.udp.oneios.v1` identifies a compatible
  helper. Refreshing the job cache with that binary restores the stock Mach owner even
  without a backup plist. A legacy binary still needs its Mach listener and retains its
  old job until upgraded. Removing the helper restores the stock owner. Explicit
  `--fwprep-ref` builds use the original helper for compatibility with Go fwprep. Pass
  that flag to both guest and fwprep builds when using the reference pair.

## Validation and staging

From `tools/oneios-tool` run these host checks.

```sh
cargo fmt --all --check
cargo test --locked --offline -p oneios-fwprep --lib
cargo test --locked --offline -p oneios-tool --bin oneios-tool build_ikernel_guest::tests
```

All 100 fwprep and 12 guest builder tests passed. In `runtime/ikernel`,
`cargo test --locked --offline dns -- --test-threads=1` passed all nine selected tests.
The launchd regression covers fresh, legacy, upgraded, repeated, rolled-back and removed
helper states. The guest tests exercise the C routing branch with a recording resolver,
lease selection and separate cache stamps. A local test with stock and prepared 24B156
fixtures verified single ownership, rollback and byte-identical reapplication. Nine
packets through the generated pinned UDP reply function under ASan/UBSan with stubbed
sysctl and sendto verified A records, empty answers, local A/SRV/TXT refusal and similar
non-local names. These checks do not exercise configd or a live upstream server.

Build the default helper and stage it with the rebuilt CLI from the repository root,
with iOS stopped. Include the matching runtime's iKernel update for the sysctl guard.

```sh
oneios-tool build ikernel guest --guest-parts dns
oneios-tool phone ikernel sync-v54 --dns out/ikernel/guest/usr/libexec/idroid-dns
```

Check the staged helper and launchd plist updates. For rollback restore the saved helper
and matching launchd cache together with iOS stopped. On the next boot require both mDNS
memberships and receiver callbacks from `oneios-tool phone wifi bonjour --browse --seconds 6`.
Check a fresh ordinary hostname on Wi-Fi, cellular alone, offline and after rejoining,
including the configured VPN or Private DNS where applicable. Confirm scoped receiver
resolution, successful connection, audible playback, moving TV video, stop and reconnect.
A browse count alone cannot confirm resolution or streaming. See the [AirPlay handoff](airplay-main.md).
