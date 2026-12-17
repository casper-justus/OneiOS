# Boot 42 WebKit shared-memory ownership

S24 Ultra, native iKernel, 24B156, [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
The failure was observed on the phone. The change is host-tested and has not been booted.

## Evidence and scope

During Safari playback after AirPlay activation, the saved
`out/session-logs/2026-12-14/boot42/loading/ap.log` recorded 376 WebKit
`VirtualMemory` failures between guest times 13:45:52.692 and 13:47:15.367.
All returned `(os/kern) invalid argument (4)`. Of these, 299 came from
`SharedMemoryHandle::takeOwnershipOfMemory` and 77 from `setOwnershipOfMemory`.
The log does not establish a connection between these errors and the quality
of playback or the AirPlay session.

On 24B156, WebCore's `SharedMemory::allocate` calls `mach_vm_allocate` with
`VM_FLAGS_ANYWHERE | VM_FLAGS_PURGABLE` (3). Its `createSendRight` uses
`mach_make_memory_entry_64` with `MAP_MEM_VM_SHARE | MAP_MEM_USE_DATA_ADDR`
and read or read/write protection (0x500041 or 0x500043). Both ownership
methods call `mach_memory_entry_ownership` with zero ledger flags and a task
or process identity. The kernel receives MIG 4902, one port descriptor and
two inline integers after the NDR record.

The native allocator lost the purgeable flag. A later extraction from that
anonymous range got no eligible ledger object, so the existing MIG check
returned 4 even for a complete shared object. The host regression reproduced
that result using the stock allocation and sharing flags before the change.

## Runtime change

The local mapping cache now tracks a purgeable allocation until it is shared,
overwritten, unmapped or invalidated. A full share preserves its protection
and validates the allocation generation after copying. Copy requests, partial
views and ordinary anonymous pages cannot acquire a whole-object charge this
way. If the bounded cache loses provenance the runtime refuses the transfer.

The MIG handler verifies the live task or identity token and retains the
existing entitlement checks for transfers to another task, the network tag
and special ledger flags. A successful transfer updates the single backing
object's guest PID, ledger tag and flags under the object lock. The existing
object size records the charged extent once across views. The host still
controls page residency. This change implements neither physical footprint
counters nor a page reclamation policy.

## Verification

From `runtime/ikernel`, run

```sh
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
cargo test --locked --offline ownership -- --test-threads=1
cargo test --locked --offline
cargo test --locked --offline -- --test-threads=1
cargo check --locked --offline --target aarch64-linux-android
cargo fmt --all --check
```

The combined tree passed 299 tests with 3 ignored in both full runs, plus the
Android target and formatting checks. Tests use synthetic bytes and a real
shared entry. They verify the wire request, receiving task's charge, retained
tag and contents, refusal of an unauthorized transfer, stale identity, closed
entry, partial range, overwritten range, copy and excessive write permission.

Build with `oneios-tool build ikernel rust`. With iOS stopped, stage the
updated executable in the [installed native runtime](../building.md) and
keep the previous runtime for rollback. Repeat Safari playback on the same
route. In a fresh `oneios-tool phone pull-log DIR`, compare the two
`SharedMemoryHandle` failure counts over the same interval. Verify real
playback and route stability separately. No guest data migration is needed.
