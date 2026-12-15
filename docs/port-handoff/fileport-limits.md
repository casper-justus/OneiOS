# Fileport tests under low Linux descriptor limits

The [fileport keeper](../../runtime/ikernel/src/bsd_misc.rs) reserves its
client socket at descriptor 2,000 or above. Its private table needs room
for 4,096 retained file descriptions, three standard streams and one
socket. A soft `RLIMIT_NOFILE` of 1,024 made `F_DUPFD_CLOEXEC` fail with
`EINVAL`. At 4,096 the keeper started, but `SCM_RIGHTS` ran out of slots
before the table filled. A failed full-table test could leave the keeper
full for the lifetime test. Both failures reproduced with eight test threads.

[PR #315](https://github.com/akshaynexus/OneiOS/pull/315) added a regression
for production startup returning `EINVAL` at a soft limit of 1,024 or lower.
That test and the two live keeper tests each run in their own child process.
The parent requires successful exit and a completion marker after the last
assertion. It runs these three children one at a time because simultaneous
output pipes can exhaust the parent's descriptors at a hard limit of 16.

The [launcher](../../runtime/ikernel/test-host.sh) prints the inherited limits
and passes them to Cargo unchanged. Only the two live keeper children raise
their own soft limit if needed, up to 4,100 or their inherited hard limit,
whichever is lower.

Where the hard limit permits, the tests use the production 4,096-slot keeper.
For a lower hard limit the isolated fixture uses every slot left after the
four reserved descriptors. It places the client at or above 2,000 where
possible, otherwise at the highest available number. It exercises the same
descriptor transfers, table exhaustion, rejection, slot reuse, stale reply
cleanup and fork lifetime checks. The fixture requires at least 16 descriptors.
The Android runtime retains its original limits and socket placement.

## Reproduction on Linux

Run from `runtime/ikernel`. Each `prlimit` applies to a single command.

```sh
cargo test --locked --offline fileport -- --test-threads=8
prlimit --nofile=1024: -- cargo test --locked --offline fileport -- --test-threads=8
prlimit --nofile=1024:1024 -- cargo test --locked --offline fileport -- --test-threads=8
prlimit --nofile=4096:4096 -- cargo test --locked --offline fileport -- --test-threads=8
```

All eight fileport tests passed at 15 soft/hard combinations, including
20 repeat runs at a hard limit of 16 and both sides of the 4,100 boundary.
The launcher passed the full eight-thread suite at 1,024 soft and at hard
limits of 1,024, 4,096 and 8,192. Android arm64 compilation and formatting
passed. Host-tested only.
For device failures check for `fileport keeper unavailable` and see the
[Boot 41 ownership notes](boot41-ports.md). A constrained developer shell
does not establish a descriptor failure on the phone.
