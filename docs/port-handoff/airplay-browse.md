# AirPlay discovery on native iKernel

## Read the kernel evidence

Build the host CLI and check the phone without starting a browse.

```sh
cargo build --locked --manifest-path tools/oneios-tool/Cargo.toml -p oneios-tool
T=tools/oneios-tool/target/debug/oneios-tool
"$T" phone wifi bonjour
```

The first line counts active `wlan0` membership rows for IPv4 `224.0.0.251`
(`FB0000E0` in `/proc/net/igmp`) and IPv6 `ff02::fb` in `/proc/net/igmp6`.
The second counts wildcard local UDP port 5353 binds in `/proc/net/udp` and
`/proc/net/udp6` across the phone's network namespace. Only counts cross adb.
A zero means the readable table contained no matching row. A missing, unreadable
or malformed table gives `unavailable`. The passive command fails if all four
are unavailable. These counts cannot establish which process joined a group
or whether a service was discovered.

## Ask iOS to browse

Use an active native session with the default staged iKernel root. The phone needs
root access and Toybox with `timeout` and `nc -U`. The optional browse can cause
iOS to send normal multicast questions. The host never scans the LAN.

```sh
"$T" phone wifi bonjour --browse --seconds 6
"$T" phone wifi bonjour --browse --seconds 6 --receiver "Example speaker" --receiver "Example TV"
```

The two service types run concurrently for 1 to 30 seconds, default 5.
With no filters, `active=N` counts distinct instances still present per service.
With filters, `receiver[1]=yes` means the first supplied name matched an active
instance for that service on guest `en0`. Names match exactly with ASCII case
ignored. RAOP matching removes a leading twelve-hex-digit identifier followed by
`@`. A removal cancels the corresponding add. A match confirms discovery through
the guest socket. It can come from the daemon's cache and proves neither live
receiver reachability nor selection, pairing, streaming or mirroring.

Receiver filters stay on the host. As with other command arguments, they may be
visible in shell history and local process listings. Replies pass through adb
to memory only. The tool prints no names or device identifiers and has no save
option. No guest file, pairing policy or network setting is changed.

### Transport and failures

iKernel's `Address::read_local` resolves the Unix socket under the guest root.
The CLI opens one binary adb shell stream per service to the fixed
`/data/local/tmp/oneios/ikernel-root/private/var/run/mDNSResponder` socket.
It keeps stdin open to avoid cancelling a browse on EOF. Each stream carries a
standalone [DNS-SD v1 header](https://github.com/apple-oss-distributions/mDNSResponder/blob/main/mDNSShared/dnssd_ipc.h)
and a [browse request](https://github.com/apple-oss-distributions/mDNSResponder/blob/main/mDNSShared/dnssd_clientstub.c)
for `_airplay._tcp` or `_raop._tcp`, domain `local.`, interface 4
(`IFINDEX_WIFI` in `runtime/ikernel/src/bsd_if.rs`). A four-byte success status
must precede any [browse callbacks](https://github.com/apple-oss-distributions/mDNSResponder/blob/main/mDNSShared/uds_daemon.c).

A silent socket, early exit, DNS-SD error, incomplete frame or reply over 128 KiB
per stream makes the browse incomplete and returns failure. The other service's
result remains visible. A complete browse with zero callbacks prints `active=0`.
When filters are supplied, the command also fails if no filter matches either
service.

## Validation

On 2026-12-14 the S24 Ultra Boot 38 preflight reported one wildcard bind
per family and no IPv6 mDNS membership. The original IPv4 parser rejected
long interface names with no padding before the colon. The corrected parser
has a regression fixture for this layout. The [Boot 38 network notes](../airdrop.md#boot-38-and-multicast-membership)
record the missing memberships before the
[multicast fix](https://github.com/akshaynexus/OneiOS/commit/e542ab034efb97d484ffb3275e5705d36678b415).
Neither guest browse returned a complete status on that boot. Receiver discovery
remains unverified. The CLI needs only a host rebuild. Testing the multicast fix
requires the updated native runtime.

Host checks cover table parsing, request bytes, status handling, add and remove
callbacks, filter privacy, malformed frames, transport limits and CLI arguments.

```sh
cd tools/oneios-tool
cargo fmt --all --check
cargo test --locked -p oneios-phone --lib
```
