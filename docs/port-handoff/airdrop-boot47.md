# Native AirDrop on the S24 Ultra, Boot 47

## Evidence from the phone

The December 14 capture predates this change. In `boot47/shipping.log`,
lines 44–45 show the Wonder radio and the `awdl0` TAP. At lines 235–249
`wifip2pd` sees the expected VMM value of 0. The unhandled set 419 is
`APPLE80211_IOC_LTE_RESTRICTED_CHANNELS` in the local 24B156 IO80211
request table. The same table puts the AWDL service and peer traffic
requests at 120 and 164. There is no evidence that acknowledging 419
would establish a peer.

Five Wonder close records at lines 609, 1056, 1631, 2139 and 2270 report
2,239 action frames sent, 3 data frames sent, 243 retunes, and zero
received AWDL action or data frames. The log shows wildcard traffic
registrations for `catspolicy` and `airplay`. It does not establish that
another discoverable device was present during a survey. A successful
transmit submission cannot establish reception by a peer. The event
stream defect below occurs downstream of radio reception.

## Driver comparison

The [Switch Apple80211 facade](https://github.com/brunostjohn/ios-on-switch-lmao/blob/ba7e0fb06767c24f1c5a6ea8a648b6cad55d60b3/drivers/SwitchWLAN/awdl/awdl_apple80211.c)
and [peer handling](https://github.com/brunostjohn/ios-on-switch-lmao/blob/ba7e0fb06767c24f1c5a6ea8a648b6cad55d60b3/drivers/SwitchWLAN/SwitchWLANAwdl.cpp)
use the IO80211 event ring. OneiOS already carries the portable protocol
code in [drivers/net/awdl](../../drivers/net/awdl). The Switch Broadcom
firmware path is specific to its radio. On the Galaxy, Samsung Wonder
supplies the raw frames.

| Hosted main | Native path |
| --- | --- |
| [Wonder and AWDL](https://github.com/akshaynexus/OneiOS/commit/9c872361eb85077b45152435e3b0d72eadbf84f8), [NECP and completion fixes](https://github.com/akshaynexus/OneiOS/commit/c84c41591be9792168bc06380dfad7590a1ed0f4) | Native uses the same radio and TX completion token. Hosted XNU's NECP policy evaluator has no direct counterpart in iKernel. |
| [Channel scheduling](https://github.com/akshaynexus/OneiOS/commit/ff463128), [IPv6 and TSF](https://github.com/akshaynexus/OneiOS/commit/6ff8d7e8), [link-local translation](https://github.com/akshaynexus/OneiOS/commit/0cc96d48) | The [adapter](../../runtime/xnuhost/src/ikernel_host/awdl_core.c) maps the radio clock and translates between TAP and over-the-air addresses. |
| [MTU and burst handling](https://github.com/akshaynexus/OneiOS/commit/dc80698f), [Bluetooth coexistence and service priority](https://github.com/akshaynexus/OneiOS/commit/472ebe45) | MTU 1560 fits a 1600-byte MPDU. The native bridge shares the scheduling and Bluetooth scan policy. [Passive survey release](boot43-awdl.md) remains in place. |

## Keeping AirLink subscribers connected

The [hosted implementation](../../kernel/patches/oneios-hosted/net/OneiOSAwdl.cpp)
can retry peer publication. In native mode the
[host](../../runtime/xnuhost/src/ikernel_host/awdl_link.rs) must also
deliver peer and service events over a local sequenced-packet socket to
the [guest ring producer](../../runtime/ikernel/src/iokit/awdl.rs).
The host used to close that stream on the first full send buffer. The
guest reader then exited and later events could no longer reach it.

Each subscriber now waits for write readiness only while it has deferred
packets. Delivery remains nonblocking. A stalled reader has a bounded
backlog. Sync notifications coalesce, a departure cancels an unseen
arrival and its queued services, and fresh service frames can displace
stale ones under sustained pressure. Closing a client still removes it.
There is no change to radio dwell times, authentication or visibility.

## Enumerating IPv6-only interfaces

The native iOS log at `boot47/camera-native/ioslog.txt` lines 8657–8658
reports a missing hardware address for `awdl0`, then successful creation
of its CoreWiFi object. On 24B156 that lookup starts in
`CWFSCNetworkInterface` and uses `SCNetworkInterfaceCopyAll` and
`SCNetworkInterfaceGetHardwareAddressString`. The
[hosted service](../../kernel/patches/oneios-hosted/net/OneiOSAwdl.cpp#L1028)
and [native registry](../../runtime/ikernel/src/iokit.rs#L1121) both
expose a virtual Apple80211 service. The warning alone does not show a
failed AirDrop transfer.

A separate issue affected clients using BSD interface queries. Previously
`SIOCGIFCONF` returned only IPv4 records, which omitted the entire AWDL
interface. `SIOCGIFLLADDR` was unhandled. The
[native interface code](../../runtime/ikernel/src/bsd_if.rs) now uses the
same interface roster, link addresses and scoped IPv6 addresses for
`SIOCGIFCONF` and the routing sysctls. Like
[XNU ifconf](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/net/if.c#L5168-L5285),
it advances by the interface name and the full socket address and stops
before a partial record. [Darwin link address allocation](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/net/dlil_subr.c#L228-L248)
rounds to four bytes with a [20-byte minimum](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/net/if_dl.h#L97-L104).
The `awdl0` link entry therefore takes 36 bytes including the name slot.
The routing sysctl keeps its existing padding. The
[link address ioctl](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/net/if.c#L4177-L4195)
returns the address length and six bytes of Ethernet address in the
caller’s `ifreq`. The AWDL address comes from the live TAP. There is no
AWDL entry once the TAP disappears, and no IPv4 or default route is
created for it.

## Validation

From the repository root, with the configured Android NDK and renderer
sources available, run

```sh
drivers/net/awdl/test/run_tests.sh
cd runtime
cargo fmt --all --check
cargo test --locked --offline -p xnuhost --lib
cargo test --locked --offline -p onebridges --lib wifi::
cargo clippy --locked --offline -p xnuhost --lib --tests --no-deps -- -D warnings
cargo check --locked --offline -p xnuhost --target aarch64-linux-android --bin xnuhost
cd ikernel
cargo fmt --all --check
cargo test --locked --offline
cargo check --locked --offline --target aarch64-linux-android
cargo clippy --tests --locked --offline
```

An actual Linux `SOCK_SEQPACKET` with a small send buffer reproduced
the failed 32-peer subscription before the fix. The test now receives
the ACK, sync, all 32 peers in order and a later departure on the same
connection. A separate overload test exercises stale action eviction.
The native host suite passed 635 tests with 3 ignored, the Wi-Fi suite
passed 59 with 1 ignored, and the C AWDL suite passed under ASan and
UBSan. Formatting, strict host Clippy and the Android check passed.

A packed Darwin ioctl request on a mapped guest page reproduced both
missing link queries before the change. The test now gets a complete
`AF_LINK` record and the expected `EADDRNOTAVAIL` on loopback. A TAP
fixture covers attachment, scoped IPv6 assignment, short buffers and
removal, including 35-byte and exact 36-byte capacities for link entries.
The integrated iKernel suite passed 346 tests with 4 ignored. Formatting
and Android compilation checks passed. iKernel Clippy completed with
pre-existing warnings.

Host-tested only. Stage the rebuilt `bin/xnuhost` and `bin/ikernel`. For a phone test
use a nearby discoverable Mac with Wi-Fi and Bluetooth enabled. Check
for rising Wonder RX counts and an `AWDL: peer` reachability event while
the AirDrop sheet is open. Verify actual discovery and, with permission,
a completed transfer in each direction. Repeat the 5 GHz LAN test after
the session and verify passive release. For Android, first confirm the
other device has [Quick Share support for AirDrop](https://support.google.com/android/answer/9286773?hl=en).
Ordinary Quick Share availability alone does not establish interoperability.
