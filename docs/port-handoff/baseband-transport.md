# Native PCI transport on 24B156

## What stopped after open

In [Boot 36](../cellular.md#host-managed-modem-startup) on the S24 Ultra,
the Android startup client released its NAS client at 322361.809. CommCenter
opened QMUX1 at 322364.676 and requested ResetModem at 322372.836. The
capture contains no guest QMUX TX. It does not log individual channel starts.

The 24B156 cache explains a failure between open and the first read.
`libPCITransport` maps QMUX1 and QMUX2 to interfaces 4 and 5, both
bidirectional. After `IOABPClass::open_nl` installs an interest callback,
opens the type-0 client and calls selector 0, `pci::transport::th::init`
starts each direction through `bh::open`. `abpKernel::startChannelAsync`
maps PCI 1 and 2 to ABP 0 and 1. The caller waits for both
`bh::cmdCompletion` callbacks before running `notify` and posting the
configured asynchronous reads.

The native bridge sent ID 57. On this build, the dispatch queue and run
loop both reach IOKit's `IODispatchCalloutFromCFMessage`, which returns
immediately unless the Mach ID is **53**. Async completions use type **150**
inside that message. A successfully enqueued ID 57 cannot satisfy the wait.
[The dispatcher fix](https://github.com/akshaynexus/OneiOS/commit/22dd3c7fc7a8868f788810f766ea2b560bca03e9)
reached bidirectional traffic in Boot 37.

## Boot 37 and the first reset

The S24 Ultra capture `out/session-logs/2026-12-14/boot37/before-return.log`
records 1,697 unsupported ResetModem requests. Lines 253–297 show a PCI
control match at 324827.847, both QMUX opens, then 256 TX and 320 RX by
324828.140. The counts cover both interfaces together. Lines 309–314 show
a bootstage read of 3 and the first reset at 324828.840, both closes at
324828.844–846 and link down at 324828.847. The
[host close feedback](https://github.com/akshaynexus/OneiOS/commit/883970265aefb47419729c4a3a37d9d08a866b1d)
followed the first reset.

The guest had a separate source of PCI errors. It sent control message
`0xe3ff8100` with kind 0 and the stage and link as arguments on NAS
transitions and to late control listeners. In the 24B156 cache,
`IOABPControlClass` passes the kind as `abpErrorType`. The ABP wrapper
selects variant 1 and `pci::event::Listener::notify` routes kind 0 to
the PCI error callback with `kABPCompletionUnaligned`. The log records
the control match but cannot establish whether that callback triggered
the first reset. It also lacks per-transaction and pending-read details.

OBB1 state now updates the `bootstage` property and link, preserving the
power-acknowledged platform sequence. Registration and NAS state changes
no longer generate PCI errors. Control subscriptions remain live. OBB1
does not carry hardware ABP error records.

## Interface contract

| Selector | IOABP request | Completion after the refcon and IOReturn |
| --- | --- | --- |
| 0, 1 | Synchronous open with one zero scalar, close without scalars | None |
| 2, 3 | Write, read. Synchronous requests use two zero scalars and a structure. Async requests use a buffer address and length. | One 64-bit byte count for async I/O |
| 6, 7 | Async abort, start with one ABP direction scalar | No extra arguments |

The async scalar method uses MIG 2866 and three reference words
`[reserved, callback, refcon]`. A simple message has the callback and
refcon at offsets 40 and 48, a 32-bit result at 96, then arguments at
100 with no padding. Command and single-count messages are 100 and 108
bytes. The receiver derives arity from message length.

OBB1 queues one open for both directions and has no per-direction host
acknowledgement. The bridge checks the open owner and running proxy before
completing start. Selector 6 on ABP 0 cancels pending reads. The host has
no implementation for image transfer (4), register reads (5), time sync
(8), memory mapping (9 and 10) or time events (11 and 12). These methods
return unsupported without issuing a callback.

An open channel rejects a read with a wake port but no callback reference.
A short synchronous output returns `kIOReturnNoSpace`. Both leave the
queued response for the next valid read. A posted asynchronous read still
reports overrun with the number of bytes copied. Cancellation reports
`kIOReturnAborted` and zero bytes before the abort command completes.
Oversized queue entries use IOKit's `kIOReturnMessageTooLarge` (`0xe00002e1`).

## Recheck

Use the matching local cache and index with
`oneios-tool sym find IOABPClass abpKernel 3pci9transport IODispatchCalloutFromCFMessage`. The unslid
24B156 entry points for `sym dis` are `2c7d33a60` (open), `2c7d34328`
(start), `2c7f8ef8c` (transport init), `2c7f83818` (direction conversion)
and `18f0f9fdc` (IOKit dispatcher).
For the control path, check `2c7d31830` (event block), `2c7d32b4c`
(error string lookup), `2c7f83c28` (ABP wrapper) and `2c7f8d838` (listener).

The changes after Boot 37 are host-tested only. In `runtime/ikernel`,
`cargo test --locked --offline -- --test-threads=1` passed 266 tests, including
early and late control listeners, explicit error delivery, read retry,
overrun and cancellation through Mach copyout, and a socket echo.
`cargo fmt --all --check` and
`cargo check --locked --offline --target aarch64-linux-android` passed.

Stage the rebuilt `ikernel` with the matching native runtime. After
`client #… opens qmux1`, require `guest QMUX iface 4 tx` and nonzero RX
on the host, plus `rx iface=4` in ikernel. Check whether the first
`platform ResetModem unsupported` still occurs while the link is up.
Count subsequent requests and check for repeated interface closes and
`host state: link 0, stage 0` separately.
Startup NAS alone cannot establish guest traffic or carrier service.
