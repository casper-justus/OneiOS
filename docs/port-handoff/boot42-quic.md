# WebKit socket registration and DNS on Boots 42–45

S24 Ultra, native iKernel, 24B156, [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
Boot 43 demonstrated HTTP/3 data on the phone. Boot 44 reached HTTP/1
setup without the socket registration errors. Boot 45 ran the DNS retry
change, completed two Mobile Safari speed tests and played music locally.

## Boot 42 failure

In `out/session-logs/2026-12-14/boot42/loading/ap.log`, 31 QUIC initializations
were followed by 31 idle-state `Network is unreachable` failures and 31 path
destructions. The 93 matching `connectx` lines include three reports per failure.
Lines 3972–3984 show the first sequence. WebKit initialized QUIC at guest time
13:46:13.055646, failed to set `SO_NECP_CLIENTUUID` at .055848, saw the IPv4
path as satisfied, then failed `connectx` at .056413 and destroyed the path at
.056845. A subsequent flow connected at .070144 on line 4002.

The [original Rust bridge](https://github.com/akshaynexus/OneiOS/commit/9338df5d)
and both local iKernel references (`2340844` and `3bf3777`) rejected WebKit
Networking's IPv4 UDP/443 `connectx` before Linux could attempt a connection.
The reference's `docs/architecture.md` explains why. Without socket flow
registration, QUIC could repeatedly attempt path migration. The bridge could
create an NECP flow ID, but could neither attach a socket to it nor return its
assigned endpoints to Network.framework.

The [Boot 40 transfer](boot39-throughput.md) and Boot 42 used the same
fallback. These captures cannot attribute the reported 490 versus 30 Mbps to
QUIC or associate the individual attempts with Fast.com. The later WebKit
`-1003` at line 11768 is covered in [DNS failure handling](boot42-dns.md).

## UDP changes tested in Boot 43

- **Registration.** [The native socket bridge](../../runtime/ikernel/src/bsd_net.rs)
  implements Darwin `SO_NECP_CLIENTUUID` for IPv4 UDP. An owned `ADD_FLOW`
  registration must exist, or the caller must own a client with no registrations
  for the legacy direct-client form. Linux `SO_COOKIE` identifies the socket
  through local duplicates and fileports. Closing the last alias releases the
  socket attachment. Reusing a descriptor number cannot inherit the old flow.
- **Assignment.** The 24B156 `necp_client_register_socket_inner`,
  `necp_client_assign_from_socket` and `necp_client_fillout_flow_tlvs` paths
  distinguish registration from assignment. After a successful UDP connect,
  the bridge uses `getsockname` and `getpeername` to construct the nested
  flow result with its ID, flags, interface and two 28-byte Darwin endpoints.
  Changed tuples wake the NECP monitor. Losing Wi-Fi or changing the source
  address clears viability for the previous assignment. Packet send and
  receive loops perform no new route or registration lookups.
- **Fallback.** WebKit can attempt IPv4 UDP/443 only with a live local monitor,
  registered socket and eligible Wi-Fi path. Interface constraints, including
  a cellular binding or a Wi-Fi prohibition, still apply. The connected source
  must match the current Wi-Fi address before `connectx` writes any initial
  vectors. Unverified requests keep the existing `ENETUNREACH` fallback.

## Boot 43 phone evidence

In `out/session-logs/2026-12-14/boot43/browser/ioslog.txt`, WebKit Networking
PID 247 initialized QUIC at 10:04:11.326155Z on line 243234. Lines 243605
and 243609 show the connection, line 243880 records path validation and
line 244591 reports an HTTP/3 200 response with 27,808 body bytes. Across
this capture the process recorded 10 QUIC initializations, 6 validated
paths and 31 HTTP/3 transaction summaries with 168,936 total inbound body
bytes. There were no `Network is unreachable` or `quic_conn_handle_error_inner`
records for that process. Its last migration evaluation was at 10:04:18.313280Z.
This establishes a working HTTP/3 exchange on en0. Handoff between networks
remains untested.

During the later Safari transfer the connection start lines included
`quic` even when a different transport carried the request. From 10:06
through the end of this capture PID 247 recorded 207 HTTP/1, 2 HTTP/2 and
4 HTTP/3 transaction summaries. All nine responses over 100 KiB used HTTP/1
and accounted for 83,640,320 body bytes. Lines 335589–335670, 348286 and
359291–359404 contain those summaries. The first large GET began around
10:06:30.701Z, received its first response bytes 14 ms later and ended after
16.255 seconds with 17,514,496 bytes. The complete 25 MiB response on line
348286 took 13.530 seconds.

The first six resolver durations in that window ranged from 1.300 to 1.811
seconds. Two subsequent lookups returned `NoSuchRecord` after 2.418 and
2.420 seconds on lines 335520 and 335541. These timings alone cannot
identify an upstream timeout or explain sustained TCP throughput.

## TCP endpoint follow-up

The same window contains 31 primary `SO_NECP_CLIENTUUID` failures plus
31 repeated reports, and 209 `Connection has no local endpoint` errors.
For example, line 321549 shows the socket option failure, lines 321557–321614
show socket setup and HTTP/1 readiness, and line 321646 reports the missing
endpoint immediately before the transaction summary. Boot 43's registration
code rejected every TCP socket. The logs do not establish how much the
missing metadata affected the browser.

The follow-up supports IPv4 TCP under the same client, socket and ownership
checks as UDP. Connected streams can register before or after the handshake.
After a nonblocking `connectx`, the guest can query `SO_ERROR`, `IP_OUT_IF` or
its NECP result. Assignment requires an actual connected peer, a matching
socket cookie and verified Wi-Fi or loopback addresses. A pending connect
or a zero socket error alone supplies no endpoint. NECP never consumes the
guest's socket error. The send and receive paths are unchanged. IPv6 socket
UUIDs remain unsupported.

## Boot 44 navigation and TCP

In `out/session-logs/2026-12-14/boot44/initial/ioslog.txt`, Safari PID 204
started a main-frame navigation at 10:26:13.750005Z on line 223259.
WebKit Networking PID 210 served the main resource from its HTTP cache on
lines 224356–224373. Safari committed the navigation on line 225106 and
finished loading at 10:26:14.336401Z on line 225224. The timing matches
the Fast.com input. The log conceals the URL, so it cannot independently
confirm the destination. No large download followed in this capture.

Across this log there are no `SO_NECP_CLIENTUUID` failures. Two WebKit
connections completed socket, TLS and HTTP/1 setup on lines 222017–222169.
The two remaining WebKit missing-local-endpoint errors occur during earlier
resource cancellations on lines 223682–223695 and 223866–223878. Both
transaction summaries have status zero and empty bodies. HTTP/3 continued
to work with nine status 200 responses. Boot 45 below covers completed
TCP downloads and cancellation.

## DNS loss recovery

Lines 228699, 228709 and 228723 record `NoSuchRecord` after 2.430, 2.422
and 2.423 seconds for three different hostnames. Nine further requests
for the last hostname took 5–13 ms and returned the same error. WebKit
reported `-1003` through line 230067 at 10:26:17.429892Z. The durations
fit two 1.2-second upstream deadlines. The capture contains no upstream
packets to distinguish loss from a slow resolver or a negative response.

An offline loopback test dropped the first query and supplied a matching
NXDOMAIN from an unrelated port. The original resolver rejected the wrong
source but waited 1.21 seconds and switched to the second server. With
the fix the original peer answered in 0.30 seconds. On silence, iKernel
retransmits once at 300 ms on the same connected UDP socket, using the
same source port, transaction ID and question. Both sends share a single
monotonic 1.2-second deadline. A valid NXDOMAIN or NODATA reply remains
final. Only the selected resolver list is used, in order, with no parallel
queries. The [SERVFAIL handling](boot42-dns.md) on exhaustion is unchanged.

## Boot 45 phone evidence

Use the single private `boot45/yt-logs/ioslog.txt` capture under
`out/session-logs/2026-12-14/`. Earlier exports overlap it. The WebKit
Networking process is PID 206. Times are UTC on December 14, 2026.

| Safari activity | HTTP/1 responses over 100 KiB | Bytes in those responses | Speed displayed |
| --- | ---: | ---: | ---: |
| 10:41–10:42 | 36 | 763,756,530 | 440 Mbps |
| 10:44–10:45 | 28 | 597,278,664 | 440 Mbps |

The 64 large HTTP/1 GETs alone delivered 1,361,035,194 body bytes, all
with status 200 (lines 206536–385994). The [radio measurements](boot43-awdl.md)
record the two display readings and a separate local transfer. The trace
conceals URLs. These are WebKit totals during the test windows and cannot
be attributed to individual servers or used to compute a browser score.

Across the capture, 69 of 80 `resolver:receive_dns` events in this process
reported less than 300 ms. The longest took 1.245 seconds (line 203449).
There were no `NoSuchRecord`, `-1003` or `SO_NECP_CLIENTUUID` errors in that
process. The capture does not show which upstream packets needed a retry.
All 67 `Connection has no local endpoint` messages followed cancellation
on the same connection within 18 log lines. The next transaction summaries
on those connections recorded 66 HTTP/1 status 200 responses and one empty
HTTP/2 cancellation with status zero. This leaves an endpoint lifetime
question during teardown. No such message accompanied the failed
connections below.

### YouTube Music in Safari, 10:50–10:52

| Protocol | Transaction summaries | Nonempty status 200 responses | Inbound body bytes |
| --- | ---: | ---: | ---: |
| HTTP/1 | 3 | 3 | 1,164,943 |
| HTTP/2 | 17 | 17 | 252,750 |
| HTTP/3 | 62 | 27 | 2,704,395 |

WebKit initialized 21 QUIC connections (lines 3181786–3258496). Seven
reached ready on seven distinct anonymized IPv4 destinations. The other
14 failed in the idle state with `Network is unreachable`. Count a single
`quic_conn_handle_error_inner` per root connection. The 42 `connectx`
lines for those errors include three reports per attempt.

For each failed connection, compare the two child flows under its root
connection using the IPv4 tags in the same capture. All 14 used the same
destination tag across six hostname tags. Each TCP fallback used that
destination and returned `Connection refused` 1–12 ms after its own
`flow:start_connect`. All 16 additional TCP refusals without a QUIC
attempt also used that destination. No connection to it reached ready.

The shared destination and rapid refusals are consistent with several
names resolving to a local or filtered address. The trace has neither the
address nor the upstream DNS packets to establish that. The UDP path can
reject a loopback target before connect, a missing or ineligible NECP
registration, or a connected source outside the selected Wi-Fi route.
TCP to that IPv4 endpoint takes the normal Linux stream path. These logs
cannot distinguish the UDP rejection cases or identify who refused TCP.
Keep the configured resolvers, Wi-Fi path validation and TCP fallback.
The local playback run did not test a receiver.

## Reproduction and limits

From the worktree root on Linux, the shared iKernel suite passed in parallel
and serial runs with 323 passed and 4 ignored. The opt-in WebKit test below
also passed. It uses only loopback inside a fresh user and network namespace.
The documentation address belongs to that namespace for the duration of the
test. The fixture requires unprivileged user namespaces, `unshare` and `ip`.

```sh
cd runtime/ikernel
cargo fmt --all --check
cargo test --locked --offline dns_lost_request -- --test-threads=1
cargo test --locked --offline
cargo test --locked --offline -- --test-threads=1
cargo check --locked --offline --target aarch64-linux-android
unshare --user --map-root-user --net -- sh -ec '
  ip link set lo name wlan0
  ip link set wlan0 up
  ip addr add 192.0.2.1/32 dev wlan0
  cargo test --locked --offline necp_webkit_quic -- --ignored --test-threads=1
'
```

The isolated peer received one byte from the registered Wi-Fi flow. It
received nothing before registration, under conflicting interface rules or
after removal. Other tests cover short result buffers, wildcard updates,
foreign clients, descriptor reuse, duplicate and fileport lifetimes, and loss
of the selected source address. The TCP fixture runs on ordinary loopback
and again in the isolated namespace. It covers synchronous and nonblocking
connections, direct result copies, registration after connect, descriptor
replacement and a refused connection that preserves `ECONNREFUSED`.
The DNS tests also check complete silence and both forms of valid negative
reply, including that the secondary peer receives no packet on a negative.

After Boot 45 the eight ordinary NECP tests, ten DNS tests and isolated
WebKit fixture passed again. Roaming and TCP fallback after losing Wi-Fi
remain hardware checks. The host fixtures do not measure phone throughput.
