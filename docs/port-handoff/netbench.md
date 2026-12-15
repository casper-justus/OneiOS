# Native TCP receive benchmark

[PR 275](https://github.com/akshaynexus/OneiOS/pull/275) uses the same
[netbench.c](../../runtime/ikernel/tests/netbench.c) on Android and in a
standalone arm64e process under iKernel. Run both on the same phone with
iOS stopped. See [Building and testing OneiOS](../building.md) for the
builder and phone commands.

## Binary contract

`netbench [16384|65536]` accepts one optional decimal receive size in bytes.
The default is 16384. Each invocation transfers 64 MiB of synthetic data
over one TCP connection to `127.0.0.1`. The kernel chooses the port. The
program closes the listener after one accept and checks that the peer
matches its own client before sending. It accepts no address, port, file
or user payload.

One thread sends up to 64 KiB and drains the accepted bytes with single-vector
`recvmsg` calls before sending more. Both buffers are 64 KiB. All sockets
are nonblocking. A stalled call waits in `poll` using the time left on
one 15-second monotonic deadline covering setup and transfer. Short reads,
short writes and interruptions never restart the deadline.

Exit 0 prints one result line. This example is from a Linux x86-64 host.

```text
netbench bytes=67108864 elapsed_ns=8577831 mbps=62588.189 recv_size=16384 recv_calls=4096 send_calls=1024
```

- `bytes` counts received bytes. `elapsed_ns` measures from just before the
  first send through the last receive, excluding connection setup and teardown.
- `mbps` is decimal megabits per second, `bytes * 8000 / elapsed_ns`.
- `recv_size` is the maximum request size. `recv_calls` and `send_calls`
  count successful transfers, including partial ones.
- Exit 1 indicates a failed run. The diagnostic gives the operation and
  platform errno. Exit 2 indicates invalid arguments. Discard any run
  without both a successful exit and the full byte count.

## Comparing builds

For each receive size, compare the median of at least three paired runs
under similar thermal conditions. Record both binaries' elapsed times and
call counts. Compare the guest-to-Android elapsed time ratio before and
after a runtime change. A larger gap at 16 KiB can indicate per-call cost
when send counts and the Android baseline stay stable.

The timing includes the sender and local TCP stack. It excludes Wi-Fi, WAN
latency, TLS, QUIC and WebKit. A faster loopback run alone cannot establish
a Safari or Fast.com improvement.

## Validation

Host-tested on Linux x86-64 with GCC and with Clang AddressSanitizer and
UndefinedBehaviorSanitizer at both sizes. Host fault injection covered
partial I/O, interrupted calls, would-block retries, early EOF, poll timeout
and deadline expiry. The iOS arm64e and Android arm64 headers passed Clang
syntax checks. The paired command then ran on an S24 Ultra with iOS stopped.

| Build | Read size | Android Mbps | Guest Mbps |
| --- | ---: | ---: | ---: |
| Boot 39 | 16 KiB | 5,433.6 | 5,682.0 |
| Boot 39 | 64 KiB | 5,391.8 | 5,148.7 |
| Boot 40 | 16 KiB | 4,516.2 | 3,706.9 |
| Boot 40 | 64 KiB | 4,475.6 | 4,919.4 |

Each cell represents a single 64 MiB transfer. The local baselines varied
between runs. See the separate [Safari result](boot39-throughput.md#boot-40-on-the-s24-ultra).
