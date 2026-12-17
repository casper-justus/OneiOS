# Native IPv4 DNS

## Evidence

In the S24 Ultra Boot 36 capture from 2026-12-14
(`out/session-logs/2026-12-14/boot36/after-return.log`), line 42 reports
`primary=none` with `dns=[1.1.1.1,8.8.8.8]`. Line 1307 records a Wi-Fi join without an address.
Line 1385 records the DHCP lease about 15 seconds later. The log does not show individual DNS
queries or establish why a particular request failed.

## Resolver selection

[The iKernel resolver](../../runtime/ikernel/src/bsd_net.rs) serves `net.idroid.resolve4`,
including [native SAPD](../../tools/sapd/README.md#native-takeover-dns). Previously it appended
two public servers even after loading a valid file. An empty file could also expose stale settings
from another session.

- A nonblank `IDROID_RESOLV_CONF` selects exactly that file, even if it is missing. Otherwise
  an existing `--scratch` directory's `resolv.conf` takes precedence. Each lookup reads the file
  again. [xnuhost](../../runtime/xnuhost/src/ikernel_host/net_uplink.rs) should replace it atomically
  on link changes and publish a file with no nameservers while offline.
- An unreadable or empty selected file returns zero addresses for DNS queries. The next lookup can
  use a new lease. An explicit public address works like any other configured address.
- Without either selection, Android's `dnsproxyd` owns the lookup, including negative replies.
  Only if its socket cannot be opened or connected does iKernel consult `<root>/../resolv.conf`
  and then `/etc/resolv.conf`, taking the first usable list.
- Direct DNS tries up to four distinct unicast servers from one file, in order, with a 1.2 second
  receive deadline per server. Timeouts, truncated answers and transient errors can advance to
  the next listed server. NXDOMAIN and NOERROR with no A records end the lookup. Exhaustion
  returns zero addresses. iKernel never adds an external resolver.

## Verification

From `runtime/ikernel`, `cargo fmt --all --check`, `cargo test --locked --offline -- --test-threads=1`
(263 passed) and `cargo check --locked --offline --target aarch64-linux-android` passed.
Tests include replacing the selected configuration, Android negatives, ordered retries and an
oversized datagram from a loopback UDP server.

Host-tested only, not booted. Stage the rebuilt `ikernel` and matching `xnuhost` together.
On a Wi-Fi-only takeover, check for `primary=none` with `dns=[]` before association, then
`wifi control: DHCP lease`. Compare the scratch file with the active link's DNS list and confirm
a lookup works after the lease. With the updated SAPD kit, check `/private/var/tmp/oneios-sapd.log`
for `sapd: signer ready`. The lease and signer messages alone cannot verify which servers were
queried. Use a controlled network to confirm that timeouts reach only the selected servers.
