# AirPlay from hosted XNU to native iKernel

S24 Ultra, 24B156, 2026-12-14. [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)
already contains local [main at c801314e](https://github.com/akshaynexus/OneiOS/commit/c801314e).
The [2026-11-23 handoff](https://github.com/akshaynexus/OneiOS/commit/7f180c9f) listed TV playback as untested.
The [2026-12-08 status](https://github.com/akshaynexus/OneiOS/commit/ebfd438a) records hosted TV success.
The owner confirmed both receivers on hosted XNU. Native Boot 38 stalled before discovery.

## Boot 38 evidence

Under `out/session-logs/2026-12-14/boot38/`, `airplay.log` lines 178, 235 and 1223 show
`bluetoothd=1`, `wifip2pd=0` and `airplayd=0` for `kern.hv_vmm_present`. Lines 333–334 and
804–807 show DHCP, both multicast routes and `allmulti=on`. Lines 770 and 1397 record leaves.
Lines 435–436 show only the 96×96 HEVC warm-up.

`bonjour-before-final.txt` shows one wildcard UDP 5353 bind per family, zero mDNS memberships
on wlan0 and no DNS-SD status word for either browse. This differs from a successful browse
with zero receivers. The [live inspection](../airdrop.md#boot-38-and-multicast-membership)
found a 284-byte receive in `SysEventCallBack` while holding the mDNS lock.

## Discovery checklist

| Hosted history | Native parity and next check |
| --- | --- |
| 2026-11-12 [924a0d9a](https://github.com/akshaynexus/OneiOS/commit/924a0d9a), 2026-11-23 [998b45d3](https://github.com/akshaynexus/OneiOS/commit/998b45d3) request all multicast on the packet socket in `runtime/bridges/wifi/wlan.rs`. XNU owns group membership. | Native Linux sockets must join individually. [6fc91bac](https://github.com/akshaynexus/OneiOS/commit/6fc91bac) (2026-12-13) added routing and ancillary data. [e542ab03](https://github.com/akshaynexus/OneiOS/commit/e542ab03) (2026-12-14) translates Darwin options 80/81 and packed `group_req` in `bsd_net.rs`. Boot 38 predates that fix. |
| 2026-11-12 [04ab8940](https://github.com/akshaynexus/OneiOS/commit/04ab8940) and [a034098c](https://github.com/akshaynexus/OneiOS/commit/a034098c) fix Apple event submission and large association events in hosted XNU. | Native `kevent.rs` must retire stale readability after another reader drains the event. The mDNS subscription in `wifi.rs` must return `EAGAIN` on an empty queue. Verify a fresh event still wakes the client. |
| 2026-11-28 [98977e93](https://github.com/akshaynexus/OneiOS/commit/98977e93) and 2026-12-03 [fc833875](https://github.com/akshaynexus/OneiOS/commit/fc833875) add `wifip2pd` and `airplayd` to `owner-hide-vmm` in `runtime/xnuhost/src/session/bridges.rs`. | [8c862337](https://github.com/akshaynexus/OneiOS/commit/8c862337) (2026-12-14) covers named and numeric sysctls in `bsd_sysctl.rs`. Only bridged `bluetoothd` gets 1. `AirPlayXPCHelper`, `mediaremoted`, `sharingd` and `rapportd` also get 0 by code. Boot 38 confirms the discovery callers above. |
| 2026-11-29 [c84c4159](https://github.com/akshaynexus/OneiOS/commit/c84c4159) ([PR 99](https://github.com/akshaynexus/OneiOS/pull/99)), hosted patch 0113, retries signing-identifier policy evaluation on a flagged NECP drop affecting AirDrop. | iKernel synthesizes NECP path results. It has no matching XNU policy loop. [0fd53f03](https://github.com/akshaynexus/OneiOS/commit/0fd53f03) and [8c862337](https://github.com/akshaynexus/OneiOS/commit/8c862337) (2026-12-14) cover interface binding, multicast capability, scoped paths and lease changes in `bsd_net.rs` and `bsd_if.rs`. Verify infrastructure `en0` with cellular primary. AWDL peer discovery is separate. |

## If browsing works but the picker or pairing fails

Compared a stock V54 launchd cache with a prepared Boot 32 replica. These are fixture findings.
They do not establish which service AirPlay called on Boot 38.

1. **Resolution.** [5d02fc97](https://github.com/akshaynexus/OneiOS/commit/5d02fc97) (2026-12-13),
   [fwprep `own_jobs`](../../tools/oneios-tool/crates/oneios-fwprep/src/launchd.rs), originally kept
   `com.apple.mDNSResponder.reloaded` and its Unix socket but transferred `com.apple.dnssd.service`
   to the legacy `dev.idroid.dns`. The [Boot 40 resolver](airplay-resolver.md) keeps
   both discovery transports on mDNSResponder with the new UDP helper.
   The [pinned helper](https://github.com/tiann/iDroid/blob/3bf37771725bf09e4e95c1e4a2e5e5575ac6e889/guest/dns/idroid-dns.c#L73-L113)
   accepts only `getaddrinfo` and `stop`, returns -65544 for other commands and resolves IPv4
   with interface index zero. Check scoped SRV/TXT and target A/AAAA resolution through the
   actual client. Keep local names with stock mDNSResponder and preserve unicast service.
2. **Pairing.** Hosted [95889eee](https://github.com/akshaynexus/OneiOS/commit/95889eee)
   (2026-11-23) relaxed daemon pruning. Native retains the AirPlay discovery broker,
   MediaRemote agent, sharing PIN, secure pairing and PTP manager listeners.
   [Policy v18](airplay-services.md) restores `rapportd` on demand for
   `com.apple.PairingManager` and `com.apple.rapport.RPPairing`. It still prunes `homed`,
   `identityservicesd` and `cloudpaird`. If an actual failed lookup implicates one, restore
   only that stock job on demand for fresh and migrated iPhone roots using the
   [wifip2pd pattern](https://github.com/akshaynexus/OneiOS/commit/4e8f8e39) (2026-12-14).
   Preserve user settings, normal prompts, trust checks and listener restrictions.

## Connected sessions and playback

- **TCP fix in this change.** [6fc91bac](https://github.com/akshaynexus/OneiOS/commit/6fc91bac)
  (2026-12-13) counted every index above 1 as Wi-Fi. [8f6154f2](https://github.com/akshaynexus/OneiOS/commit/8f6154f2)
  (2026-12-14) supplied index 2 for every non-loopback TCP connection.
  [`connected_out_if`](../../runtime/ikernel/src/bsd_net.rs) now serves both `TCP_INFO.last_outif`
  and `IP_OUT_IF` using the source IPv4 address, including mapped IPv4, or IPv6 scope, binding
  and primary route. A listener has no connected path. [`translate_tcp_info`](../../runtime/ikernel/src/carplay.rs)
  counts Wi-Fi only on `en0` (4) and `awdl0` (6), preserving totals on `lo0` (1) and
  `pdp_ip0` (5). These counters classify the socket snapshot, without per-packet route history.
- **Audio.** [fc833875](https://github.com/akshaynexus/OneiOS/commit/fc833875) (2026-12-03)
  warns about a stalled Buffered AirPlay PTP clock in Safari when `mediaplaybackd` gets 0.
  [db553c07](https://github.com/akshaynexus/OneiOS/commit/db553c07) (2026-12-04) removes
  `audiomxd` from the hosted hide list for haptics. Native returns 0 to both. Check local
  speaker and haptics before and after output changes. [6290c0e0](https://github.com/akshaynexus/OneiOS/commit/6290c0e0)
  (2026-12-14) fixes native local PCM delivery. Receiver sound still needs a listening test.
- **Mirroring.** [0cc96d48](https://github.com/akshaynexus/OneiOS/commit/0cc96d48) (2026-12-03)
  added MediaCodec streaming, bitrate and sync controls in `runtime/bridges/encoder/`.
  Native [ec43aad8](https://github.com/akshaynexus/OneiOS/commit/ec43aad8),
  [3490d56e](https://github.com/akshaynexus/OneiOS/commit/3490d56e) and
  [a097aac2](https://github.com/akshaynexus/OneiOS/commit/a097aac2) (2026-12-14) cover BGRA,
  timestamps, stream properties and keyframes in `codec.rs` and `ikernel_host/codec_link.rs`.
  Use the [VideoToolbox delivery checks](airplay-codec.md#phone-proof-still-needed).

## Validation

Host-tested only, **not booted**. In `runtime/ikernel`, `cargo fmt --all --check`,
`cargo test --locked --offline -- --test-threads=1` (274 passed in the shared worktree) and
`cargo check --locked --offline --target aarch64-linux-android` passed. Regressions compare
both socket options on a listener and both sides of a loopback connection, check mapped IPv4
byte order and classify synthetic interface counters.

Stage the rebuilt `bin/ikernel` with matching `bin/xnuhost` and `bin/oneios-encoder`.
The TCP change needs no root refresh. After DHCP run the [guest browse](airplay-browse.md)
from [202d9a59](https://github.com/akshaynexus/OneiOS/commit/202d9a59) (2026-12-14) with
`oneios-tool phone wifi bonjour --browse --seconds 6`. Require DNS-SD status and receiver
callbacks, then confirm picker visibility after rejoining. Pair normally, listen on the
speaker, verify moving TV video with delivered samples, IDR and zero failures, then stop,
reconnect and return to One UI.
