# Spotlight index creation and FileIndexer startup on Boots 41 and 43

S24 Ultra, native iKernel, 24B156, [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
Boot 43 no longer showed the protected-create and drop-index loops from Boot 41.
It exposed a separate FileProvider volume check. The revision metadata change
below has passed host tests and an Android cross-check. Phone validation is pending.

## Evidence

In `out/session-logs/2026-12-14/boot41/yt-crash-native/ioslog.txt`, the first logged
`fd_create_protected:209` failure for `indexState` was at guest time 13:39:28.865029.
The entry had a parent descriptor and Darwin errno 78 (`ENOSYS`). The log contains
36 such failures. Some incomplete-index checks already precede that first failure.

The `NSFileProtectionCompleteUntilFirstUserAuthentication` index alone logged 22,034
`Not fully created` results. From 13:40:12 the Photos search worker repeatedly tried
to drop the index. Of 22,010 attempts, 22,009 logged `CSIndexErrorDomain Code=-1000`.
The separate `yt-crash.log` port dump counted 44,741 fileports and 13,819 ordinary
receive ports. This activity creates sustained IPC traffic. One dump cannot attribute
the live ports to a specific client or show a receive-port leak.

## Native change

On 24B156, MetadataUtilities takes `fd_create_protected` through `si_openat_protected`
and `fd_setDir`. It calls `pthread_fchdir_np(parent_fd)` before the relative
`open_dprotected_np`, then restores the previous thread directory or clears it with
`pthread_fchdir_np(-1)`. The generated syscall table named Darwin 348 and 349, but
both reached the missing-call fallback. The first failure prevented the open.

The native BSD dispatcher now handles `__pthread_chdir` and `__pthread_fchdir`.
Only relative lookups without an explicit base use the calling thread's directory.
The host process keeps its working directory. The guest path model records directory
identity without retaining a descriptor. If a directory moves, lookup can return
`ENOENT` instead of following the moved directory as XNU's vnode reference would.
Failed changes leave the previous directory in place. Clearing an absent override
returns `EBADF`, matching XNU's `_fchdir` branch for descriptor -1.

The existing protected-open handler still performs a real filesystem open with
the caller's flags and mode. The native backend does not implement Apple Data
Protection class encryption. This patch adds no new protection-class handling,
changes no lock state and leaves the guest index, creation markers and library intact.

## Verification

From `runtime/ikernel`, both directory calls reproduced errno 78 before the change.

```sh
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
cargo test --offline --locked path::tests:: -- --test-threads=1
cargo test --offline --locked -- --test-threads=1
cargo test --offline --locked
cargo check --offline --locked --target aarch64-linux-android
cargo fmt --all --check
```

All 10 original path tests passed. The serial suite passed 294 tests with 3 ignored. The
parallel run exposed an Ultra Island fixture replacing the shared guest root.
After isolating it in a child process, the expanded parallel suite passed 297
tests with 3 ignored. Regressions
exercise a real relative `indexState` create/write, an exclusive-create failure,
thread isolation, restoration, explicit bases, invalid guest memory and rejection
of foreign, non-directory and replaced targets.

Build with `oneios-tool build ikernel rust`. Stage the updated native executable in the
[installed runtime](../building.md) with iOS stopped, keeping the previous runtime for
rollback. Use the same guest data. Check a fresh `oneios-tool phone pull-log DIR` for
successful index creation or opening, completion of the Photos search job and cessation
of the three repeating errors above. If the index is still incomplete, trace the first
remaining stock recovery error before drawing conclusions about existing metadata.

## Boot 43 event subscription

In `out/session-logs/2026-12-14/boot43/warm/ioslog.txt`, four initial
`Not fully created` messages appeared across four classes. There were no
`fd_create_protected:209` or `CSIndexErrorDomain Code=-1000` entries.
This shorter log alone cannot establish that every index recovered.

At 10:03:25.588867 UTC, FileIndexer failed to subscribe to events on its
local-storage root with POSIX 19 (`ENODEV`). At 10:03:25.590662 it stopped
at `FileIndexerDaemon.swift:638`. The warm log has nine such pairs and
`post-web.log` has ten instances of the same fatal error.

The stock 24B156 subscription runs through `FPFSChangeMonitor` activation and
`FPFSVolume setupForPath:error:`. Its `fstatfs_ext` query already returned
a local writable Data mount. The next query requests `ATTR_CMN_DEVID` and
`ATTR_VOL_CAPABILITIES` in a 40-byte buffer. The interface mask `0x90000`
requires cloning and exclusive rename. The format mask `0x180000` requires
document IDs and write generation counts. The host regression passed the
first checks and returned zero for the required format bits before this change.

## Native Data revisions

Only the writable iPhone Data volume advertises these two format capabilities,
after the runtime can read or create its versioned counter. The private
`user.idroid.oneios.*` extended attributes store the volume counter, document
number and generation checkpoint. They survive runtime replacement. The guest
cannot set, read or remove these reserved names through the xattr calls.
An unfamiliar record fails validation and remains intact. Rolling back to an
older runtime leaves the records in place and needs no metadata cleanup.

- With `FSOPT_ATTR_CMN_EXTENDED`, `ATTR_CMN_DOCUMENT_ID` returns zero for
  untracked objects. Setting `UF_TRACKED` allocates a number. Existing tracked
  files acquire theirs on first request. Clearing the flag releases the
  number. Ordinary moves retain the number. Saving an untracked temporary
  regular file over a tracked one preserves the destination number when
  both files have only one link. An independently tracked source retains its
  own number. A tracked clone receives its own number on first request.
- `ATTR_CMN_GEN_COUNT` starts at one on first observation. Successful
  nonempty writes and truncations increment an in-memory count. The runtime
  shares counts between guest processes and checkpoints the count, size and
  modification time on attribute reads. Writes do no xattr I/O. A writable
  Data descriptor can need one `fstat` to bind it to an inode.

The write cache covers 4,096 descriptor slots per process and 4,096 tagged
inode slots per session. For collisions, out-of-range files, mapped writes
and edits made outside the session, a change in size or modification time
advances the checkpoint once. Multiple changes can coalesce and an external
edit preserving both fields can go undetected. This does not implement the
full APFS revision history or change native `/dev/fsevents` delivery.

All 15 focused path tests passed. The full native suite passed 320 tests
with four ignored both serially and in parallel. The Android target compiled
with `cargo check`. Cases include the two stock volume requests, an existing
tracked file, replacement, exclusive-rename rejection, a clone, flag changes,
write counts through duplicate descriptors, truncation, reopening, tracking
through `setattrlist` followed by a bulk directory read, and preserving an
unfamiliar private record.

On the next phone boot, use the same guest Data and check that FileIndexer
finishes root setup, stays running and no longer emits either subscription
error or Swift fatal. Confirm separately that later edits reach the index.
