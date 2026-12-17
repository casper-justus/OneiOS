# Native DNS failure handling after the Boot 42 capture

## Phone evidence

In the S24 Ultra capture `out/session-logs/2026-12-14/boot42/loading/ioslog.txt`,
lines 9277560 and 9277562 report resolver `receive_dns` failures with
`NoSuchRecord` after 2.423 and 2.426 seconds. Both paths were satisfied
over IPv4 on en0. Lines 9277569, 9278613 and 9280037 show network and
WebKit error `-1003` immediately afterward. Across that file, 39 of 61
`receive_dns` lines containing `NoSuchRecord` report durations between
2.400 and 2.499 seconds. One lookup can produce several log lines.

The decoded entries are dated 2026-12-13 at 13:46:41, while the host
capture is dated 2026-12-14. The duration is consistent with two 1.2 s
upstream timeouts. The capture cannot identify the upstream replies,
prove a particular lookup hit both deadlines or establish an effect on
the measured browser transfer rate.

## Resolver change in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

The [native uplink](../../runtime/xnuhost/src/ikernel_host/net_uplink.rs)
publishes up to four distinct usable DNS servers for the selected link.
Wi-Fi uses the active DHCP list. During takeover a selected resolver file
remains authoritative even when empty. A timeout, invalid reply or
temporary server error advances to the next configured server. A completed
negative response ends that lookup.

Previously [iKernel](../../runtime/ikernel/src/bsd_net.rs) converted
exhausted direct DNS attempts into a successful empty `net.idroid.resolve4`
result. The [default guest helper](../../tools/oneios-tool/crates/oneios-tool/src/build_ikernel_guest.rs)
also turned a failed sysctl into an empty `NOERROR` reply. Both paths
could tell the client that a record was absent without a usable DNS reply.

| Upstream outcome | Native sysctl | Default loopback UDP reply |
|---|---|---|
| A records | Packed IPv4 addresses in response order | A records in order, up to 16 and the 512-byte packet limit |
| NODATA or NXDOMAIN | Successful zero-length result | Existing `NOERROR` with zero answers |
| No usable response from the configured servers | Darwin `EAGAIN`, zero length | `SERVFAIL`, zero answers |

The private IPv4 ABI has always combined NODATA and NXDOMAIN. The fix
keeps that contract and separates temporary failure. The next lookup
reads the live resolver configuration again. No extra upstream, retry
timer, address sorting or hostname rule was added. Standalone Android
resolver selection, the [stock DNS-SD owner](airplay-resolver.md),
the multicast boundary, the [lease publisher](boot40-routability.md)
and explicit `--fwprep-ref` builds keep their prior behavior.

[Native SAPD](../../tools/sapd/README.md#native-takeover-dns) already
propagates sysctl errors and preserves address order. Its next warm-up
can retry after a network change. It needs no binary change.

## Host validation and build

From the checkout with the normal local build dependencies, including
the host Unicorn library for SAPD, run the following.

```sh
(cd runtime/ikernel && cargo fmt --all --check && cargo test --locked --offline -- --test-threads=1)
(cd runtime/ikernel && cargo check --locked --offline --target aarch64-linux-android)
(cd tools/sapd && cargo test --locked --offline httpc::tests::native_dns)
(cd tools/oneios-tool && cargo fmt --all --check)
(cd tools/oneios-tool && cargo test --locked --offline -p oneios-fwprep --lib)
(cd tools/oneios-tool && cargo test --locked --offline -p oneios-tool --bin oneios-tool build_ikernel_guest::tests)
(cd tools/oneios-tool && cargo build --locked --offline -p oneios-tool --bin oneios-tool)
T=tools/oneios-tool/target/debug/oneios-tool
"$T" build ikernel guest --guest-parts dns --out out/boot43-dns
DNS=out/boot43-dns/guest/usr/libexec/idroid-dns
"$T" ios codesign --verify "$DNS"
"$T" ios macho-check "$DNS"
```

The new failure case reproduced the old helper's incorrect reply.
The updated guest builder passed 13 tests. The fwprep suite passed 101,
SAPD passed both native DNS tests and iKernel passed 299 with three
existing ignores. The ten DNS-filtered iKernel tests, Android target
check and formatting also passed. The generated UDP reply function
handled eight simulated packets under ASan and UBSan, covering two
sysctl failure forms, an empty answer, two ordered IPv4 addresses,
AAAA and local A, SRV and TXT questions. The signed arm64e helper
passed signature verification and all 73 symbol checks.

## Device validation

**Host-tested only.** Update iKernel and the default signed DNS helper
together. With iOS stopped, include `--dns "$DNS"` in the matching
`oneios-tool phone ikernel sync-v54` operation. Keep the previous iKernel,
helper and matching job cache for rollback. Verify ordinary WebKit loads
before and after Wi-Fi rejoin and check DNS-SD discovery. A controlled
upstream timeout should yield a temporary failure. A subsequent lookup
should succeed when the configured resolver responds again.
