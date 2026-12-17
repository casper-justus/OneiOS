# AirPlay TCP retransmission timeout

S24 Ultra, 24B156, 2026-12-14. [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

## Boot 41

The first connection attempt in the private `ht-try1` log reached the HTTP client.
At guest times 13:53:11.929 and 13:53:11.942, setting a 60-second TCP timeout
failed with Darwin `ENOPROTOOPT` (42). These errors concern the connected socket.
The separate PTP clock failure and successful playback need their own verification.

## Cause and fix

In the local 24B156 shared cache, CoreUtils `__HTTPClientConnectHandler` calls
`_SocketSetTCPTimeout`. The helper passes the same four-byte signed integer in
seconds to two `IPPROTO_TCP` setters. It continues past an error from the first
and returns the result of the second. Both previously reached the unsupported
option path in [bsd_net.rs](../../runtime/ikernel/src/bsd_net.rs).

- `TCP_RXT_MINIMUM_TIMEOUT` (`0x215`) sets a lower bound on how soon an established
  connection may be dropped. Linux has no corresponding per-socket floor. Native
  iKernel continues to return `ENOPROTOOPT` for this request. Treating it as a
  deadline could shorten a connection that only asked for a minimum.
- `TCP_RXT_CONNDROPTIME` (`0x80`) limits retransmissions of unacknowledged data.
  Native iKernel now sets Linux `TCP_USER_TIMEOUT` in milliseconds. Zero restores
  the Linux default. Negative inputs, short setters and intervals too large for
  the host's signed millisecond field return `EINVAL`. Reads query the socket
  directly and return whole seconds, limited to the caller's output capacity.
  No per-descriptor timeout cache, connect timeout or send/receive timeout is involved.

The option meanings and copy lengths were checked against `tcp_ctloutput`,
`tcp_timers`, `sooptcopyin` and `sooptcopyout` in the local hosted XNU build
from the [pinned source](../../kernel/pins.sh). Linux controls the retransmission
schedule, so the two kernels need not expire a connection at the same instant.

## Verification

The regression test reproduced Darwin 42 for `0x80` before the fix. On connected
IPv4 and IPv6 loopback sockets, it now checks the Linux value of 60,000 ms, guest
readback of 60 seconds, a short read, bad inputs, reset and an update through a
duplicated socket. The unsupported minimum leaves the default unchanged.

```sh
cd runtime/ikernel
cargo fmt --all --check
cargo check --locked --offline --target aarch64-linux-android
cargo test --locked --offline
cargo test --locked --offline -- --test-threads=1
```

Both host suites passed with 287 tests and three existing throughput benchmarks
ignored. The Android arm64 check passed. This change has not been phone-booted.
Stage the rebuilt `bin/ikernel` with the matching runtime while iOS is stopped.
Repeat a connection and verify that HTTPClientCore proceeds past the timeout
setup without a 60-second timeout error. Check PTP and actual playback separately.
Keep the raw log and receiver details private.
