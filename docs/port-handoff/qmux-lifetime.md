# Native QMUX lifetime on the S24 Ultra

## Boot 37 on 24B156, December 14, 2026

The [PCI transport fix](https://github.com/akshaynexus/OneiOS/commit/22dd3c7f)
let CommCenter exchange guest frames. In the local
`out/session-logs/2026-12-14/boot37/before-return.log`, lines 130–133
show one guest connection and one online request. Line 297 records
`guest QMUX iface 4 tx 256 rx 320` before the first reset request.

Lines 310–324 show how PCI closes amplified the retries. After
`ResetModem unsupported`, CommCenter closed interfaces 5 and 4. The host
reported link 0 at 324828.847. Reopening both triggered another private
NAS exchange, link 1 and 12 platform callbacks at 324828.881. The
[power-on path](https://github.com/akshaynexus/OneiOS/commit/111ff45b)
shared the guest's QMUX1 pipe. Closing it discarded the
[startup observation](https://github.com/akshaynexus/OneiOS/commit/7a08ffd5)
and closing the last pipe removed every NAS watcher.

The same capture contains 1,694 QMUX1 opens, 1,693 successful private
NAS exchanges and 399 link drops. After the final drop at 324871.721,
QMUX1 kept reopening while QMUX2 remained open. Reset requests continued
through 324933.798. The first reset and the later retries still need
separate investigation.

## Host change in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

Both directions of the OBB1 power request go to the native worker through
`try_set_native_power`. Queue rejection returns `-EAGAIN` without changing
the reported power preference. The [worker](https://github.com/akshaynexus/OneiOS/commit/88397026)
owns [private NAS discovery](../../runtime/bridges/baseband/README.md) for
the powered session and releases the temporary QMI client after startup.
A guest close still releases that channel's clients. A later open starts
with a clean channel and does not repeat the private NAS exchange.

Explicit off releases the watcher independently of PCI ownership. The last
guest disconnect and server shutdown still stop the whole backend. Real
NAS loss can still take the link down. Only a fresh physical response can
establish [host-managed firmware](../cellular.md#host-managed-modem-startup).

## Validation and next phone check

From `runtime`, these checks passed with `VIRGL` pointing to the pinned
virglrenderer checkout. The baseband filter ran 14 bridge and 12 host tests.

```sh
cargo test --locked --offline -p xnuhost -p onebridges --lib baseband -- --test-threads=1
cargo check --locked --offline --target aarch64-linux-android -p xnuhost
cargo fmt --all --check
```

The old code reported link-down after both PCI closes and accepted a
power-off request after worker shutdown. The OBB1 regressions reproduced
both failures. They now check for a live link while both channels are
closed, reuse of DMS client 1 after reopen and rejection by a stopped worker.

Host-tested only. Stage the rebuilt `bin/xnuhost` containing both the
bridge and host changes, alongside `bin/ikernel` for the independent
[PCI error callback fix](baseband-transport.md). During one uninterrupted online period, expect
one `native QMUX1 startup NAS serving` and bidirectional `guest QMUX`
traffic. A PCI close alone should no longer produce `host state: link 0`
or another `platform startup callbacks=12 late=0`. Count reset requests
separately and verify a clean return to One UI. Registration, calls and
data service remain unverified.
