# Native GPU host reconnects during return

## Failure

Four native sessions on runtimes 0.1.86 through 0.1.88 reached first frame,
then logged overlapping Vulkan pipeline failures and host allocation errors.
After the scanout peer closed, iKernel reported 51, 565, 27 and 22 refused
client connections respectively. The largest burst lasted 1.29 seconds.
The supervisor reported GPU host signal 9 and exit 4. Two later sessions
ended on the volume chord with exit 0 and no such burst.

The client pool tried to open a new socket on every miss. Display, shared
event and IOSurface calls could also retry the same listener independently.
The extra work came after GPU loss. [Worker startup](https://github.com/akshaynexus/OneiOS/pull/303)
and [render compilation under pressure](https://github.com/akshaynexus/OneiOS/pull/304)
are separate fixes. This change cannot prevent a compiler allocation failure.

## Change

After the initial GPU handshake, [iKernel](../../runtime/ikernel/src/gpu.rs)
shares one retry deadline across the session's forked guest processes.
`ECONNREFUSED` on a fresh socket starts a 100 ms interval. Calls needing
a new socket during that interval return their normal unavailable result
immediately. The next caller after expiry can retry. Its reservation expires
even if that process exits. A successful connection or a different error
clears the reservation. Pooled sockets bypass the check, and healthy new
connections stay parallel without clock reads.

## Validation

Host-tested on Linux. The native suite passed 355 unit tests and six root
checks with four ignored. Tests use a real abstract Unix sequenced-packet
socket for refusal and recovery, and a controlled clock for concurrent
refusals, a stalled retry, and a process-local descriptor limit. The shell
inherited `SCHED_IDLE`, so the scheduler tests ran under `SCHED_OTHER`.
Serial execution isolates the network tests' shared state.

```sh
(cd runtime/ikernel && cargo fmt --all --check && chrt --other 0 cargo test --locked --offline --workspace --no-fail-fast -- --test-threads=1)
tools/oneios-tool/target/release/oneios-tool build ikernel rust --out out/gpu-reconnect-checks/android
```

Android ARM64 built, not booted. Stage the updated `bin/ikernel` with the
matching native runtime. Verify `guest ready: first frame`, ongoing
`scanout:` flips and volume-chord return with `exit 0`. If the GPU host
exits again, compare `the GPU's host at` lines containing `errno 111`
after peer closure. Expect roughly one retry per 100 ms at most, followed
by the existing `returning to One UI` and `exit 4` path. A clean session
alone does not exercise listener loss.
