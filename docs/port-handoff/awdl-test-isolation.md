# Native AWDL and baseband test isolation

The `SIOCGIFCONF` short-buffer test compares several encodings of the
same synthetic interfaces. During a parallel run, another test could bind
or close a mock baseband socket. The encoder then inserted or removed the
36-byte `pdp_ip0` link record ahead of `awdl0`, moving every subsequent
record boundary. The failures concerned the test fixture. They do not
establish an AirDrop failure on a phone.

[PR #315](https://github.com/akshaynexus/OneiOS/pull/315) isolated the
`SIOCGIFCONF` fixture. The routing tests now use the same explicit probe.
Both live interface-list syscalls still query the real socket. Tests cover
absent, unaddressed and addressed cellular links in both list formats.
An assigned cellular address still skips the socket check. Baseband tests
that change the process socket now share the existing baseband lock and
clear the override on exit. The IP appender test also uses that lock
while it holds a process-wide client.

## Verification

Run from `runtime/ikernel`.

```sh
cargo test --locked --offline --bin ikernel -- --test-threads=8 baseband::tests:: bsd_fs::tests:: bsd_if::tests::
cargo test --locked --offline --workspace --no-fail-fast -- --test-threads=8
cargo check --locked --offline --target aarch64-linux-android
```

On December 15, 2026, the mixed group failed 8 of 64 runs before the fix.
All 256 runs passed afterward, with 39 tests per run. After integration
with #315, all 64 mixed runs passed with 40 tests per run. Twelve full
eight-thread unit runs passed with 359 tests each and four ignored.
All six integration tests passed.
The Android arm64 check passed. No phone boot was performed.
