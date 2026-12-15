# G6 battery and torch

## Battery

Ported iDroid's shared battery reading, two-second first-report wait, full-charge estimate, IOKit interest message, notifier lifetime, and fork cleanup. Compile-time checks cover the 36-byte report and 84-byte packed interest body.

The IOKit owner still needs to wire `current` into the registry property overlay and `add_interest` into registration. Keep the property names and conversions from iDroid's `read_battery`. The IPC owner still needs to implement the notifier helpers called by this module.

## Torch

Ported the shared status and command generations, host status and disconnect handling, controller ownership and release, and `/dev/idroid-torch`. Read-only and write-only opens use packet-mode pipes. Read-write opens use a credential-checked sequenced-packet socket. Readable descriptors are seeded with the current status, then use an eventfd to wake for updates. Fork cleanup retains writable descriptor identities for the guest's inherited-write and descriptor-transfer checks. Compile-time checks cover the packed 12-byte request and 16-byte status.

The BSD owners still need to connect the torch path, inherited-write checks, and descriptor-transfer checks. Process lifecycle needs the battery and torch fork hooks and the torch exit and reaping hooks. The hostlink owner still needs to connect the battery reports and torch status, command, and disconnect calls. Both modules depend on the shared `signals::create_host_thread` implementation.

## Validation

```sh
cd runtime/ikernel
cargo fmt --all
cargo fmt --all --check
cargo check --target aarch64-linux-android
```

All three commands passed in a temporary snapshot of the shared crate. The snapshot let crate-wide formatting run while preserving concurrent worktree edits. Earlier Android checks had failures in shared modules that were resolved in the final snapshot.

A temporary Linux harness using the real shared arena, locks and device descriptors passed battery reading and charge estimation, interest message contents, all three torch open modes, status delivery and disconnect, release on close, and inherited descriptor tracking after fork. The harness used native pthread creation and an IPC double to inspect the notification. No phone boot was performed.
