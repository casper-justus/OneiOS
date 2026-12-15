# Native guest clock consistency

[PR 275](https://github.com/akshaynexus/OneiOS/pull/275) adds
[clockcheck](../../runtime/ikernel/tests/clockcheck.c) to the existing
[guest tests build](../../tools/oneios-tool/crates/oneios-tool/src/build_ikernel_guest.rs).
The pinned `timebase` test covers absolute time, continuous time and a
kevent timer. This test also calls the stock Mach clock services, reads
the boot session and checks the local IOKit clocks from a single iOS process.
It starts no network protocol and requests no external clock reference.

## Build and verify

From the checkout with the iOS SDK and 24B156 link stubs installed, run

```sh
(cd tools/oneios-tool && cargo fmt --all --check)
(cd tools/oneios-tool && cargo test --locked --offline -p oneios-tool --bin oneios-tool build_ikernel_guest::tests)
(cd tools/oneios-tool && cargo test --locked --offline -p oneios-phone --lib -- clockcheck::tests run_script_quotes_and_cleans_up stage_files_needs_an_ikernel_and_checks_names)
(cd runtime/ikernel && cargo test --locked --offline -- clock time_sync:: sysctl_reads_the_shared_commpage_epoch_and_session_id --test-threads=1)
(cd tools/oneios-tool && cargo build --locked --offline -p oneios-tool --bin oneios-tool)
T=tools/oneios-tool/target/debug/oneios-tool
O=out/boot43-clockcheck
"$T" build ikernel guest --guest-parts tests --out "$O"
"$T" ios codesign --verify "$O/guest/usr/local/bin/clockcheck"
"$T" ios macho-check "$O/guest/usr/local/bin/clockcheck"
```

The arm64e iOS 27.0 executable has the signing identifier `clockcheck`
and no entitlements. The builder rejects a duplicate name upstream.
On SDK 26.5 the pinned `bootfixes` test also needs declarations for
`pipe2`, `dup3` and Darwin 27's `O_CLOFORK`. A generated header supplies
them to that test alone. The calls still link against iOS 27 libSystem.

## Run on the phone

With One UI active, iOS stopped, the test phone selected and the matching
native iKernel installed alongside a prepared `ikernel-root`, run

```sh
"$T" phone ikernel clockcheck --from "$O"
```

The [phone command](../../tools/oneios-tool/crates/oneios-phone/src/ikernel/clockcheck.rs)
selects just `guest/usr/local/bin/clockcheck`, checks its signing identifier
and verifies the copy by SHA-256. It runs the installed
`runtime/bin/ikernel` with the test under the root's `/private/var/tmp`,
panel port zero and a 30-second timeout. It removes the temporary copies.
This path does not require the standalone `ikernel/root` or a guest overlay.

For an existing **standalone** `ikernel/root` with `bin/fwprep` installed,
the usual stage and run commands also work. Use a fresh staging directory
to avoid staging the other test programs. The standalone runner copies all
already staged guest files into its root and runs the registry and data
preparation steps.

```sh
D="$O/standalone"
"$T" build ikernel rust --out "$D"
mkdir -p "$D/guest/usr/local/bin"
cp -p "$O/guest/usr/local/bin/clockcheck" "$D/guest/usr/local/bin/"
"$T" phone ikernel stage "$D"
"$T" phone ikernel run --timeout 30 /usr/local/bin/clockcheck
```

## Read the result

A pass starts with `clockcheck ok tb=125/3` and ends with
`uuid_stable=1 local_clocks=2`. The four intermediate fields are durations.
The executable prints no wall times, session UUID or clock identifiers.

- `wait_us` measures one blocking 10 ms `mach_wait_until` using the 24 MHz
  counter. Both clocks must advance. Early wakeup fails.
- `system_span_ns` gives the wider of two `mach_absolute_time` brackets
  around `SYSTEM_CLOCK`. The system read must lie inside each bracket after
  truncating fractional nanoseconds.
- `wall_span_us` gives the wider `gettimeofday` bracket. The corresponding
  `CALENDAR_CLOCK` read must fall inside it at microsecond precision.
- `boot_gap_us` gives the larger distance of calendar time minus
  `kern.boottime` outside the measured Mach sampling window. It must be
  below 100 ms, the fresh-session bound in the
  [commpage tests](../../runtime/ikernel/src/commpage.rs). A wall-clock
  correction can move that difference independently of the Mach counter.

The boot time and a valid, nonzero, NUL-terminated `kern.bootsessionuuid`
must stay stable across the wait. The test reads the base clock ID and Mach
domain from the [local TimeSync manager](../../runtime/ikernel/src/iokit/time_sync.rs)
using client type 42. It matches both services by `ClockIdentifier`, checks
each registry ID and timebase, then converts three adjacent ticks through
scalar selectors 0 and 1. The three values cover every fractional phase at
125/3 ns per tick. Each result must round-trip to its exact original tick.

A failed check exits 1 with `clockcheck fail check=<name> code=<number>`.
The code is the Mach or system error for failed calls, the selector for a
scalar count mismatch, or zero for a failed comparison.

## Validation

On Linux, 13 guest builder tests, four phone command tests and 11 selected
iKernel clock, TimeSync and sysctl tests passed. All 67 generated programs
passed signature and import checks with SDK 26.5 and iOS 27 stubs, including
`clockcheck` (39 imports), `bootfixes` (82) and `timebase` (10).
The build skipped four Metal shader tests that require macOS Xcode or
`IOS_METALLIB=FILE`.

On the S24 Ultra with One UI active, the previous native iKernel failed
the distinct clock port check with `clockcheck fail check=clock_ports code=0`.
Three runs against the updated iKernel and the same inactive takeover root
passed. Each returned `tb=125/3`, `uuid_stable=1` and `local_clocks=2`.
The session UUID check compares two reads **within** each run.

| Run | Wait (µs) | System bracket (ns) | Calendar bracket (µs) | Boot gap (µs) |
| --- | ---: | ---: | ---: | ---: |
| 1 | 10,091 | 3,583 | 2 | 0 |
| 2 | 10,094 | 3,542 | 2 | 0 |
| 3 | 10,089 | 2,875 | 2 | 0 |

The evidence is line 1 of each `clockcheck-prior.log`, `clockcheck-1.log`,
`clockcheck-2.log` and `clockcheck-3.log` in the local
`out/session-logs/2026-12-14/boot43/` directory. This directly exercises
the guest executable without a full iOS boot. The standalone root path
was host-tested only. External synchronization and receiver compatibility
remain outside this test.
