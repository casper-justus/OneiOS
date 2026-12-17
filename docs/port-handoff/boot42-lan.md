# Local PC-to-phone Wi-Fi download

S24 Ultra, [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
The WebKit and AirPlay sessions produced widely varying Internet download
rates. This check measures a separate path over the LAN so the phone's
Wi-Fi and local TCP performance can be compared with Safari on the same
association. It needs no website, receiver or streaming account.

## Use

Connect the PC and the phone to the same private IPv4 subnet, preferably
with the PC on wired Ethernet. Select the authorized root-enabled phone
through ADB as usual and run

```sh
oneios-tool phone wifi lan
```

If the PC cannot accept incoming connections, keep the firewall settings
and ask the PC to initiate the connection instead. The data direction stays
PC to phone.

```sh
oneios-tool phone wifi lan --phone-listen
```

The command sends 64 MiB of zero bytes over TCP from the PC. ADB carries
setup, control and numeric results. The Android receiver counts the first
byte separately, reads `/proc/uptime`, counts the rest through EOF with
`wc -c` and takes a final uptime reading. Both listener modes now exclude
the connection or final ADB handshake from the headline seconds and decimal
Mbps. The interval includes receiver counting overhead and has 10 ms
resolution. Comparing very fast runs requires allowing for that granularity.

The original, wider receiver interval must cover the PC writes. The PC
interval through receipt of the report must cover the timed payload. Both
checks allow 20 ms for timestamp rounding. A bad interval, failed receiver
cleanup or byte count other than exactly 64 MiB fails the command.

## Read the timing and socket counters

The [sender](../../tools/oneios-tool/crates/oneios-phone/src/wifi/lan.rs)
keeps its socket open after `shutdown(Write)` until Android confirms delivery.
`LAN timing` reports four separate measurements.

| Field | Meaning |
| --- | --- |
| `setup_to_first_ms` | Phone time from starting the client or announcing acceptance to counting the first payload byte. |
| `enqueue_us` | PC time from starting the payload to the last successful socket write. Data may still be queued. |
| `max_write_us` | Longest blocking write, up to 128 KiB per call. Scheduling and partial writes affect it. |
| `enqueue_to_report_us` | Time from that last write until the PC reads the receiver report. This upper bound on the remaining delivery time includes EOF handling and ADB latency. |

On Linux with glibc or musl the [TCP_INFO helper](../../tools/oneios-tool/crates/oneios-phone/src/wifi/lan/tcp.rs)
samples the existing socket before writing, after completed writes and after
receipt. It never polls for ACKs. Other systems retain the timing lines.
Unavailable fields are omitted.

- `retrans`, `reord_seen`, `rehash`, `timeouts` and `rto_recovery_ms`
  are final socket totals. They include setup where applicable. A rehash
  can also be a load-balancing decision.
- `rtt_us`, `min_rtt_us`, `cwnd_segs` and `rto_us` are the final smoothed
  RTT, minimum RTT, congestion window and retransmission timeout.
  `max_sample_rto_us` is the highest RTO observed at a write return or
  receipt. A higher value during a blocked write may go unobserved.
- `app_limited` describes the kernel's last delivery rate sample.
  `busy_us`, `rwnd_limited_us` and `sndbuf_limited_us` measure increases
  in TCP busy time, time limited by the peer's receive window and time
  limited by the sender's socket buffer since payload setup.
- `drain_busy_us` measures the part of TCP busy time **after** the final
  write. Idle ADB return time contributes nothing. Compare
  `queued_notsent_bytes` and `queued_unacked_segs` at enqueue with
  `final_notsent_bytes` and `final_unacked_segs` at receipt. A delayed
  final ACK can still be outstanding when the phone confirms its byte count.

A fast local result with a slow Safari download points to additional work in
the guest stack, browser, Internet route or service. A slow local result also
includes the PC, local network and phone's Android socket path. Wi-Fi on
both ends can use the same airtime twice. Compare runs on the same band,
with similar competing traffic. This test does not measure AirPlay playback.

## Limits and privacy

The command takes no target argument. It requires one private unicast IPv4
address on `wlan0`. A local UDP route lookup selects the PC source without
sending a datagram. Each endpoint must fall within the other's connected
prefix, with an active broadcast-capable PC interface. Android checks that
the route selects `wlan0`, the expected source and no gateway.

By default the PC binds one ephemeral TCP port on the selected private
address, accepts one connection within eight seconds and closes the listener.
Only the expected phone address can receive data.

With `--phone-listen`, the phone's shell starts a single-use foreground
Toybox `nc` listener bound to the selected `wlan0` IPv4 address and a random
high port. The explicit port keeps `nc` from detaching. It runs no command.
The phone rechecks its address, route and bound socket before the PC makes
one connection attempt. Both endpoints check the expected peer address and
independent, random 128-bit markers supplied through ADB before payload
transfer. The markers are single-use and the test traffic is unencrypted.
The PC allows eight seconds for setup. The shell stops its own listener on
failed setup or control disconnect, then reaps it. During transfer `nc`
has an eight-second idle limit and a 205-second limit after marker input EOF.

Both modes enforce a 200-second transfer deadline, enough for about 179
seconds at 3 Mbps. There is no firewall, routing, radio or guest configuration
change. No payload, address list or capture is saved. Client isolation, a VPN
or a firewall can prevent the test.

## Validation

From `tools/oneios-tool`, run

```sh
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
cargo test --locked --offline -p oneios-phone wifi::lan::
cargo fmt --all --check
```

Twelve Linux host tests cover address and prefix checks, direct route
enforcement, receiver reports, short and long setup intervals, a full
loopback transfer, rejection of an unexpected peer or marker, deadlines for
missing or stalled clients, short kernel structures and TCP counter deltas.
On Linux with
`bash`, `mksh`, `ip` and `ncat` on the path, also run the loopback shell tests.

```sh
cargo test --locked --offline -p oneios-phone wifi::lan:: -- --include-ignored
cargo test --locked --offline -p oneios-phone wifi::lan:: -- --include-ignored --test-threads=1
```

All 16 tests passed in serial and parallel runs. The shell tests use Ncat in
place of Toybox and loopback in place of the phone. They verify exact 64 MiB
downloads in both listener modes and immediate port release if control closes
before the PC connects. The Ncat fixture waits for its bind event on a
private pipe before checking the route and listener. This avoids racing a
fast local control message against Ncat startup in parallel tests.

On Boot 42 the PC listener timed out with a host firewall active. The
first phone-listener run passed the byte-count and time checks but reported
a shell error. On the host, mksh R59 reproduced that error when the exit of
`nc` interrupted a final timed read with `SIGCHLD`. Waiting directly for
`nc` after authorizing the transfer fixes this while retaining the child's
exit status check.

After that shell fix, the Boot 42 pre-update baseline with the S24 Ultra
idle and its screen locked was `LAN PC to wlan0 64 MiB in 4.13 s (129.99 Mbps)`
using `--phone-listen`. The last radio sample showed 5220 MHz. This is one
local TCP download. It does not establish a Safari or AirPlay rate. The
explicit failure guard for a mismatched route was host-tested separately.

## Boot 43 on the S24 Ultra

In `out/session-logs/2026-12-14/boot43/`, the earlier `lan-lit.log` run
overlapped a browser upload (11.14 Mbps). Afterward `lan-post.log`
recorded 16.35 Mbps over 32.84 seconds. Both used the old timing window.

With the updated command, `lan-clock.log` lines 1–3 recorded a 70 ms setup
and 64 MiB received in 37.02 seconds (14.50 Mbps). The PC finished writing
after 34.120 seconds, with 1,986,512 bytes still unsent and 195 segments
unacknowledged. The longest write took 4.221 seconds. The receipt arrived
2.963 seconds after enqueue, with both remaining counts at zero.

The socket recorded 1,755 retransmissions, zero reordering events, 17
timeouts and 11.324 seconds in timeout recovery. The highest sampled RTO
was 6.334 seconds. Final smoothed RTT was 17.956 ms and minimum RTT was
4.340 ms. Neither the peer window nor the sender buffer accrued limited
time. The final delivery rate sample was application-limited. This
establishes substantial TCP recovery during the local transfer. These
sender counters alone cannot locate the loss. The later `drain_busy_us`
field was validated on loopback only.
