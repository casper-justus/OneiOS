# Native media route selection on 24B156

The Galaxy S24 Ultra traces from 2026-12-14 show repeated failed lookups by
`mediaremoted` for `com.apple.intelligentroutingd.xpc.media`. The V54 stock
launchd cache lists one provider, `com.apple.intelligentroutingd`. The prepared
cache saved before Boot 46 omitted this job and its disabled plist contained a
true override. The provider is distinct from the [pairing service](airplay-services.md),
[network clock](boot42-clock.md) and [media file worker](boot45-playback.md).

## Trace evidence

Count launchd's failed lookup records for that exact name and requester once.
An XPC connection may produce several other log messages for the same failure.
These local captures overlap earlier snapshots, so use one file per boot.
All times are UTC.

| Session | Captured result |
| --- | --- |
| Boot 45, `tv-end/ioslog.txt` | 89 failures across the session, including three at 11:08:13 during the route change and one at 11:08:42. |
| Boot 46, `music-local/ioslog.txt` | 190 failures. The first 152 occurred at 11:38:56–57 during startup. By 11:39:14 there were 184. Six more occurred while local YouTube Music playback worked. |

The files are private under `out/session-logs/2026-12-14/`. In the Boot 45
capture the three simultaneous failures are at lines 3500761, 3504759 and
3504769. Boot 46 lines 41410–77976 cover the first burst. These observations
establish needless retries and a missing listener. Whether this contributed
to the [remote track stall](boot45-playback.md) remains unverified.

## Correction and installation

[Rust fwprep](../../tools/oneios-tool/crates/oneios-fwprep/src/launchd.rs)
in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275) keeps the stock
routing job on demand for iPhone. It retains the original mobile user and group,
transaction and pressured-exit behavior, and service declaration. No eager
launch trigger is added. The Watch and macOS policies are unchanged.

For existing native roots, rebuild the host CLI and [back up and sync the stopped
root](../building.md#update-a-stopped-native-v54-root).

```sh
cargo build --locked --offline --manifest-path tools/oneios-tool/Cargo.toml -p oneios-tool
T=tools/oneios-tool/target/debug/oneios-tool
"$T" phone ikernel backup --out out/private/before-media-routing
"$T" phone ikernel sync-v54
```

The sync reads the existing cellular setting. Replacing runtime binaries alone
cannot restore the job. When the job is absent, migration uses the stock
`System/Library/xpc/launchd.plist.orig` and removes the old true disable flag
only when restoring it. A later explicit disable survives subsequent syncs.
If both job and backup are missing, prepare a new root from the matching stock
source. No replacement listener or user identity is synthesized.

Offline `fwprep job -root DIR` upgrades copies stamped v14 through v18 to
v19. It also applies the offline defaults for cellular services. Use the
native phone sync above for a configured takeover. To roll back the launchd
policy, restore the saved cache and disabled plist together with their
corresponding prune stamp if the offline tool changed it.

## Validation

The regression failed on the previous pruning rule. After the change,
`cargo test --locked --offline -p oneios-fwprep --lib` in `tools/oneios-tool`
passed 102 tests. Coverage includes fresh preparation, Watch exclusion, v17 and
v18 migration, both cellular settings, retained custom entries and a subsequent
explicit disable. Formatting and the host and Android ARM64 fwprep builds passed.
Clippy reported existing warnings in other modules.

On local copies of the original V54 cache and the Boot 46 backup, the host
tool produced exactly one listener. The normalized migrated cache differed
only by the restored job, which matched its stock definition. Repeating the
offline operation left the cache, backup and disabled plist byte-identical.

**Phone-tested on Boot 47.** At 11:59:18 launchd spawned the stock job on
a Mach request. The [native trace](native-pull-log.md) showed accepted
peer connections, zero failed lookups for the media listener and no job
exits through the local track switch. See [playback results](boot45-playback.md).
No pairing, trust, DRM or authentication checks have changed.
