# Boot 39 native socket throughput

[PR 275](https://github.com/akshaynexus/OneiOS/pull/275) · 2026-12-14 · S24 Ultra · **Boot 40 tested on device**

Safari reportedly downloaded at about 80 Mbps on Fast.com while Linux reached 400–500 Mbps on the same
network. The phone snapshots were taken after the burst. They cannot identify what limited the active
transfer. The tests below isolate socket translation and TCP behavior on Linux.

## What the existing captures show

- `wifi-late.log` line 42 reports `ps_off=yes tcp_tuned=yes rtpm=pinned`. Lines 391–406 cover association
  and the DHCP lease. Seven AWDL schedule starts report zero of 16 slots away from infrastructure Wi-Fi.
  Two ambient samples showed −42 dBm and 650/780 Mbps transmit/receive link rates. These rates describe
  the radio link. No sample establishes sustained payload rate or rules out transient stalls.
- `wifi-tcp-now.txt` lines 7, 8 and 12 and `wifi-tcp-next.txt` lines 7, 8 and 11 show three connections with
  about 25 MiB received each, unchanged between snapshots. MSS was 1,428 bytes, receive buffer limits
  ranged from 4 to 16 MiB, and smoothed RTTs were 167, 185 and 642 ms with large variation. The first
  snapshot already shows over a second since the last receive. Neither connection ownership nor transfer
  duration follows from these counters. Linux `rcv_space` measures receive space for autotuning and cannot
  stand in for the advertised window.
- The older iOS failure logs include `TCP_CONNECTION_INFO` errors. [73817066](https://github.com/akshaynexus/OneiOS/commit/73817066)
  already translates that public option. The private `TCP_INFO` option can additionally request an interface.
  WebKit.Networking's existing IPv4 UDP/443 `connectx` handling favors TCP. No evidence ties the UDP cost
  below to this Safari transfer.

## Changes

- **TCP receive.** Connected `recvmsg` calls skip initialization of unused address and control buffers.
  Linux still receives directly into validated guest vectors. A 32 MiB request on the test host locked
  `SO_RCVBUF` to 8 MiB because the host's explicit request limit was 4 MiB. TCP could autotune to 32 MiB.
  For requests above 16 MiB, iKernel now preserves autotuning if Linux would clip the request and the
  doubled result would fall below the TCP ceiling. This covers both send and receive. Unknown limits
  keep the previous behavior. The reported phone limits would not trigger this case.
- **Interface metadata.** Repeated source-address and packet-interface queries reuse exact Wi-Fi or cellular
  matches for at most 4 ms. Network change notifications clear the samples. Binds, route selection and
  policy checks still consult live state. Destination-only ancillary data skips the interface lookup.
- **UDP receive.** Darwin `recvmsg_x` previously fell through dispatch. One guest call now drains queued
  Internet datagrams, blocking only for the first if requested. Each Linux `recvmsg` writes directly to
  its own vectors and returns translated control data and length. A truncated packet ends the batch so
  the next datagram stays queued. A single Linux `recvmmsg` can consume that next datagram.

## Host comparison

The [Rust tests](../../runtime/ikernel/src/bsd_net/throughput.rs) run on Linux x86-64. All traffic goes to
IPv4 loopback in disposable network namespaces. The TCP test sends 25 MiB per connection with 16 KiB reads.
It compares direct Linux `recvmsg` to `net_call(B_recvmsg_nocancel)` after a Darwin `SO_RCVBUF` request.
Timing starts after connect and covers the first sender start through the last completed receive. The
same netem queue carries data and ACKs. The configured delay applies in each direction and queuing can
increase RTT further.

Before the changes, one stream with 85 ms added each way reached 88.2 Mbps direct and 88.1 Mbps through
the translator with a 256 KiB request. A short flow can reach this range on either path. The host runs
exclude the guest trap, scheduling on the phone, TLS, WebKit, Wi-Fi and the remote service.

Two completed runs after the changes gave the following ranges of aggregate Mbps. Every 400 Mbit/s
netem queue reported zero drops. Individual results vary with scheduling, congestion control and
queueing. No throughput threshold is asserted.

| Added delay each way | TCP connections | Linux default | Darwin 256 KiB | Darwin 32 MiB |
|---|---:|---:|---:|---:|
| 10 ms | 1 | 258.0–261.6 | 258.0–261.5 | 258.1–261.6 |
| 10 ms | 3 | 312.7–328.6 | 309.9–314.0 | 310.2–313.7 |
| 85 ms | 1 | 84.7–84.8 | 84.4–84.9 | 84.3–84.9 |
| 85 ms | 3 | 139.6–140.0 | 136.2–140.1 | 136.2–164.6 |

For one connection with 85 ms added each way, the 32 MiB request now allowed `rb` to reach 33,554,432
bytes. The buffer growth confirms the fix even when rates are similar. On unshaped loopback every
case exceeded 4 Gbps, with much more timing noise from the short runs.

The metadata fixture renames the namespace's loopback link to exercise normal Wi-Fi lookup and assigns
a documentation address for source classification. An 8,192-query burst took 18.26 µs per interface
lookup before the change and 0.04–0.11 µs afterwards. Sending and receiving 8,192 1,200-byte UDP
datagrams with `IP_PKTINFO` took 29.28 µs per datagram through the old translator and 1.21 µs direct.
Three runs after the change took 0.99–1.22 µs through the translator and 1.04–1.17 µs direct. Batches of
eight took 0.91–1.29 µs per datagram with Darwin `recvmsg_x` and 0.90–1.22 µs with Linux `recvmmsg`.

## Reproduction

Run from the checkout with the offline Cargo dependencies available. The network commands run only
inside new user and network namespaces. No physical interface or host-wide setting is changed.

```sh
cd runtime/ikernel
cargo fmt --all --check
cargo test --locked --offline
cargo check --locked --offline --target aarch64-linux-android
unshare --user --map-root-user --net -- sh -ec '
  ip link set lo up
  cargo test --release --locked --offline bsd_net::throughput::tcp_loopback -- --ignored --nocapture
'
unshare --user --map-root-user --net -- sh -ec '
  ip link set lo mtu 1480 up
  tc qdisc add dev lo root netem delay 85ms rate 400mbit limit 20000
  cargo test --release --locked --offline bsd_net::throughput::tcp_loopback -- --ignored --nocapture
  tc -s qdisc show dev lo
'
unshare --user --map-root-user --net -- sh -ec '
  ip link set lo name wlan0
  ip link set wlan0 up
  ip address add 192.0.2.2/32 dev wlan0
  cargo test --release --locked --offline bsd_net::throughput::tcp_interface_lookup -- --ignored --nocapture
  cargo test --release --locked --offline bsd_net::throughput::udp_loopback -- --ignored --nocapture
'
```

Repeat the second namespace command with `10ms` in place of `85ms`. The normal suite passed 284 tests.
The three ignored comparisons are opt-in. The Android arm64 check passed. From the repository root,
`CARGO_NET_OFFLINE=true oneios-tool build ikernel rust --out out/boot39-throughput` built the static
Android arm64 `bin/ikernel`. Only that binary changes for this work. Rollback uses the previous runtime's
matching binary.

## Boot 40 on the S24 Ultra

The owner reported **490 Mbps** on Fast.com in Safari with the
[socket changes](https://github.com/akshaynexus/OneiOS/commit/77763292),
[LAN connection fixes](https://github.com/akshaynexus/OneiOS/commit/73817066) and
[AWDL scheduling changes](https://github.com/akshaynexus/OneiOS/commit/3dfb2b51)
installed together. The guest joined a 5 GHz network and obtained a DHCP lease before any
injected input. Both test receivers were visible through the guest Bonjour service.

Separate 64 MiB TCP loopback runs on that phone measured 3.71 and 4.92 Gbps through
the updated iKernel with 16 and 64 KiB reads respectively. These exercise the socket
translation path and exclude Wi-Fi, TLS, the browser and the internet.
The Wi-Fi byte counter reset between snapshots, so the CLI rejected that interval.
There is no independent byte-rate measurement of the Safari run or controlled
attribution to one change. Two guest leave requests followed completed joins,
roughly one minute apart. Sustained connectivity needs separate verification.

## Follow-up measurements

Compare the same Safari workload before and after under similar radio and thermal conditions. During
the transfer, correlate elapsed time and received-byte deltas with receive queue depth, buffer growth,
drops, RTT, retransmissions, Wi-Fi counters, WebKit CPU and thermal backoff. Check whether all three
flows actually overlap. A growing receive queue while WebKit is busy points to an application drain
problem. An empty queue with high RTT warrants checking delivery and loss upstream. A paired native
and guest loopback benchmark can isolate guest-trap overhead on the phone. Neither test alone proves
an improvement in Safari.
