# Native AirPlay connections after discovery

S24 Ultra, 24B156, 2026-12-14, [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
The owner saw both receivers in Boot 39 and “Unable to Connect” for each.
[Hosted XNU](airplay-main.md) reached TV playback with its own BSD stack.
Boot 40 ran the native networking changes below. The guest found both receivers
over Bonjour. Connection, pairing and sustained playback require separate checks.

## Evidence

In `out/session-logs/2026-12-14/boot39/airplay-failed.log`, lines 404–406 show the
lease and multicast routes, line 770 shows `airplayd`, and lines 905–974 show
short AirPlay traffic registrations and clears. These records do not establish
a TCP handshake, a receiver response or the cause of the picker error.

The later native log recovery captured two IPv6 connections to port 7000.
At guest times 13:41:02 and 13:41:10, CoreUtils reported
`SocketGetInterfaceInfo interface not found` for the local socket address.
The connection handler then returned `-6727` (`kNotFoundErr`). The old
interface list included a link-local IPv6 address and omitted the selected
interface's other assigned IPv6 addresses.

The decoded archive in `ios-fail/fmt.jsonl` shows Network.framework reporting
“Protocol not available” for `TCP_CONNECTION_INFO` (101770, 108960) and
`IP_DONTFRAG` (104718). Those records are dated December 13. They establish
client use of the options, without tying either failure to these two attempts.
Host tests reproduced Darwin error 42 for both. The
[pinned iDroid implementation](https://github.com/tiann/iDroid/blob/3bf37771725bf09e4e95c1e4a2e5e5575ac6e889/kernel/bsd_net.cpp#L1508-L1549)
also rejects initial vectors in `connectx`. Native returned error 45 before
contacting the loopback test server.

## Changes

- **Wi-Fi addresses.** Darwin interface enumeration now includes the selected
  Wi-Fi interface's stable and temporary IPv6 unicast addresses with their masks.
  It keeps the scoped link-local address, excludes other interfaces, and leaves
  the hot packet path free of address-list allocation. A regression test for
  both route-list formats failed with one address before the fix and passed
  with all four expected addresses afterwards. The phone had two Wi-Fi
  unicast IPv6 addresses during Boot 40.

- **Resolution.** The unicast `resolve4` sysctl returns zero addresses for a
  final `local` label, case insensitive with an optional trailing dot, before
  invoking Android or configured resolvers. Stock mDNSResponder remains
  responsible for multicast lookups. The sysctl cannot resolve these names
  for a guest helper that only uses unicast.
- **Routing.** An unscoped NECP remote IPv4 or mapped IPv4 endpoint on the
  connected Wi-Fi subnet follows `en0` even with a cellular default. The live
  mask and lease determine the match. IPv6 address and mask ioctls expose the
  link-local address from the interface list. Socket translation removes the
  embedded Darwin zone and maps it to a Linux interface, rejecting conflicting
  explicit zones. `SIOCGCONNINFO64` shares the tuple lookup used by
  [TCP_INFO and IP_OUT_IF](https://github.com/akshaynexus/OneiOS/commit/36f83a85).
- **Connections.** `connectx` validates the source, destination and vector
  descriptors before binding. A repeated scope can reuse a verified binding.
  A failed scope cannot silently switch uplinks. On synchronous success the
  socket sends once and reports the accepted byte count. On `EINPROGRESS`
  it reports zero bytes and the caller retains the write. This uses a normal
  handshake without Fast Open or deferred replay.
- **Options.** Public `TCP_CONNECTION_INFO` uses the 112-byte Darwin arm64
  layout and Linux TCP statistics. Private `TCP_INFO` retains its separate layout.
  `TCP_NOPUSH` maps to Linux corking. `IP_DONTFRAG` translates a boolean to
  Linux path MTU discovery modes and `IPV6_DONTFRAG` passes through.
  Listener admission, authentication and pairing rules are unchanged.

## Verification and staging

In `runtime/ikernel`, `cargo fmt --all --check`, `cargo test --locked --offline`
and `cargo test --locked --offline -- --test-threads=1` passed (281 tests each).
`cargo check --locked --offline --target aarch64-linux-android` passed. The
additional `cargo clippy --locked --offline --all-targets` check stops on the
existing raw argv dereference in `src/main.rs` at line 165.

From the repository root, `oneios-tool build ikernel rust --out out/airplay-connect`
built a static Android arm64 executable. Stage `out/airplay-connect/bin/ikernel`
in the matching runtime with iOS stopped. This socket change requires no root
refresh. Guest resolver and service updates have separate staging requirements.

On a fresh phone boot verify scoped target resolution and a connection on
`en0`, complete normal pairing and check audio and [moving video](airplay-codec.md)
on the receivers. Stop and reconnect, then return to One UI. Keep receiver
addresses, names, pairing material and raw logs private.
