# Native Mach fileports after Boot 41

Galaxy S24 Ultra, iOS 27.2.1 (24B156), [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
Boot 41 on 2026-12-14 reproduced the failure while YouTube Music was playing.
The replacement runtime has passed host tests and an Android target check. It has
not yet been booted on the phone.

## Phone evidence

The private Boot 41 `yt-crash.log` lines 3830–3981 contain five
`ipc: out of ports` failures between 334684.459 and 334684.910. All five
snapshots have `ports kind 3 kobj 12: 44741`. Those are fileports, accounting
for 68% of the 65,535 usable slots. Only five ports had neither a receiver nor
send rights. Five status 134 exits followed, including backboardd, and the UI
restarted. The corresponding `yt-crash-native/ioslog.txt` contains three
`xpc_fd_create failed: Too many open files` messages. The logs do not establish
which workload created each fileport.

## Ownership changes

- [Mach rights](../../runtime/ikernel/src/ipc.rs) previously treated a fileport
  like a fixed task port. Deallocating the last send right kept the name and the
  port alive. A fileport now follows its send rights through copies, moves,
  queued descriptors, failed delivery and task exit. The last release returns
  the port to the existing free queue. The table size is unchanged.
- [File descriptions](../../runtime/ikernel/src/bsd_misc.rs) formerly lived in
  the creating process as high-numbered duplicates. A 4,096-entry ring overwrote
  live PID and descriptor pairs without closing their old duplicates. A single
  host thread in the first ikernel process now owns a private descriptor table
  created with `close_range(CLOSE_RANGE_UNSHARE)` before the first guest fork.
  An inherited high-numbered Unix socket transfers open descriptions using
  `SCM_RIGHTS`. The keeper uses the Mach port ID and generation. An occupied
  table returns `ENFILE` after reclaiming abandoned entries. Failed installs
  release their name. Each reply includes a request serial so a dead client's
  reply cannot supply a descriptor to the next client.
- [Socket readiness](../../runtime/ikernel/src/kevent.rs) and
  [NECP](../../runtime/ikernel/src/bsd_net.rs) retain local metadata by
  generation while the fileport lives. The creator's watcher retires it when
  another task drops the final right. A reused task slot has a different
  task-port generation. No receiver closes a foreign descriptor number.
  Keeper sends and local cleanup run outside the global IPC lock.

## Validation

Run from `runtime/ikernel`.

```sh
cargo fmt --all --check
cargo test --locked --offline fileport -- --test-threads=1
cargo test --locked --offline
cargo test --locked --offline -- --test-threads=1
cargo check --locked --offline --target aarch64-linux-android
```

Both original lifetime regressions failed before the fix. All seven fileport
tests passed afterward, including 65,536 allocations, Mach message delivery
and discard, a real fork with a pipe surviving creator exit, descriptor
reclamation, a full table, stale replies, socket readiness and NECP aliases.
After isolation of the separate guest-root fixture, both serial and parallel
runs passed 297 tests with three opt-in throughput tests ignored.

Build with `oneios-tool build ikernel rust` from the repository root and stage
`out/ikernel/bin/ikernel` with the runtime. No firmware or guest image change
is required. Verify that guest logging continues after launch and that
there is no `fileport keeper unavailable` or host syscall rejection. Exercise
media playback past the previous failure, about 21 minutes after Wi-Fi joined,
and check for recurring descriptor failures, port exhaustion, backboardd exits
or SpringBoard restarts. Keep the prior native runtime for rollback.
