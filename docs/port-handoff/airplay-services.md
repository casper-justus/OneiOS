# Native AirPlay pairing services on 24B156

S24 Ultra, 2026-12-14, [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
The [hosted baseline](airplay-main.md) records successful TV playback. Native Boot 39
discovered receivers, then both connection attempts reported “Unable to Connect”.
On Boot 40, the native iOS trace showed rapportd starting the
`com.apple.PairingManager` listener and accepting a peer connection.
This establishes listener availability. Receiver pairing needs separate proof.

## Evidence and scope

In `out/session-logs/2026-12-14/boot39/`, `services.txt` lines 3–4 show two AirPlay
and one RAOP advertisement. In `airplay-failed.log`, line 770 shows `airplayd`
running. Lines 905–974 show four short AirPlay traffic registrations and clears.
The only HEVC encode session opened at 96×96 for warm-up (437–438).
`ios-fail/live-cli.log` reports an empty or missing iOS log. These lines do not
identify a failed lookup, authentication error or receiver response.

The 24B156 shared cache shows a concrete dependency. AirPlaySender's
`_apsession_ensurePaired` calls `_apsession_createPairingClient`, which can select
`_APPairingClientCoreUtilsCreate`. Verification and setup include paths through
`savePairedPeer:` to `CUPairingManager`'s `savePairedPeer:options:completion:`.
The CoreUtils worker calls `_ensureXPCStarted`. Its default Mach service argument
is `com.apple.PairingManager`. An identity lookup can also use this manager.
The hosted 2026-12-12 capture `ios-perf3/ioslog.txt` shows `rapportd` listening
on that name at line 2881 and `mediaremoted` starting CoreUtils monitoring and
connecting at 102259–102261. That capture establishes service use, without
identifying which pairing branch either receiver selected on Boot 39.

Comparing the V54 stock launchd cache with a prepared v17 copy gave these results.

| Path | Stock owner and listener | Native v17 |
| --- | --- | --- |
| AirPlay discovery and streaming | `airplayd` publishes `com.apple.airplay.discoverybroker`, `com.apple.airplay.endpoint.xpc` and `com.apple.coremedia.endpointstream.xpc` | Retained |
| AV routing | `audiomxd` publishes `com.apple.coremedia.routingcontext.xpc` and `com.apple.coremedia.routingsessionmanager.xpc` | Retained |
| MediaRemote | `mediaremoted` publishes `com.apple.airplay.receiver.mediaremote.agent.services` | Retained |
| PIN and secure pairing | `sharingd` publishes `com.apple.sharing.pinpairing` and `securepairingd` publishes `com.apple.securepairingd` | Retained |
| Network clock | `clocksyncd` publishes `com.apple.timesync.ptp.manager` and `com.apple.timesync.manager` | Retained |
| CoreUtils pairing | `rapportd` alone publishes `com.apple.PairingManager` and also publishes `com.apple.rapport.RPPairing` | Pruned and disabled |

The sender has separate network clock startup and PTP peer update routines.
Listener presence alone cannot establish clock lock or successful audio delivery.

## Change and validation

[fwprep v18](../../tools/oneios-tool/crates/oneios-fwprep/src/launchd.rs) keeps
the stock iPhone `rapportd` job on demand. It strips `LaunchEvents`, `RunAtLoad`
and `KeepAlive`, retaining the stock user, listeners and restrictions. Watch stays
unchanged. No change to `homed`, `identityservicesd`, `cloudpaird`, trust or prompts.

For existing V54 roots, rebuild the host CLI and run
`oneios-tool phone ikernel sync-v54` with iOS stopped. Either cellular setting works.
The offline `fwprep job -root DIR` path also migrates v14–v17 caches in place.
Only a missing job restored from `System/Library/xpc/launchd.plist.orig` clears the
old true disable flag. When both the job and its backup are missing, prepare a
fresh root. A runtime-only copy cannot restore the listener. To roll back,
restore the previous cache and disabled plist together with their original prune stamp.

In `tools/oneios-tool`, `cargo test --locked --offline -p oneios-fwprep` passed
including fresh preparation, Watch exclusion, migration, both cellular settings
and a later explicit disable. On separate local stock and v17 V54 copies, the
rebuilt host `fwprep job` produced one PairingManager listener and no eager
triggers. The stock backup remained identical. Repeating the command left
the cache and disabled plist byte-identical.

For phone proof, confirm the PairingManager listener and client connection in the
iOS log, check for repeated service exits or discovery work, pair normally with
each receiver, and verify audible output and moving video as applicable.
Stop, reconnect and return to One UI. Keep [encoder delivery](airplay-codec.md)
and [Bonjour discovery](airplay-browse.md) results separate from pairing.
