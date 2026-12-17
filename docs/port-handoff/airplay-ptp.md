# AirPlay sender clock on native iKernel

S24 Ultra, 24B156, [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
The [pairing service change](airplay-services.md) let the phone reach a later failure.
Boot 41 repeatedly stopped at sender clock startup, including after successful pair verification.

## Phone evidence before the change

The local evidence is under `out/session-logs/2026-12-14/boot41/`. Times below are from the
guest logs. Each row is one activation by `airplayd`, running as mobile. The later log includes
the earlier attempts, so count events within an activation only.

| Log | Receiver | PTP selected | Pair verification success | Clock failure |
| --- | --- | --- | --- | --- |
| `ht-try1/ioslog.txt` | Home theater | 13:53:11.783 | No success line in this attempt | 13:53:22.148 |
| `tv-try1/ioslog.txt` | TV | 13:54:56.341 | 13:55:03.517 | 13:55:12.521 |
| `tv-try1/ioslog.txt` | TV | 13:55:24.147 | 13:55:24.512 | 13:55:33.518 |

Both TV attempts logged `pair-verify CU-AP success`. In each row the sender reported
`Receiver supports PTP: yes, NTP forced: no`. Nine lookups logged
`IOTimeSyncClockManager matchedCount 0`. Each `TimeSyncAddgPTPServicesSync(1000)` returned
false and `CM8021ASClockEnsureTimeSyncServices` reported failure counts 0 through 8.
The PTP clock failed after about nine seconds of waiting.

The 24B156 AirPlaySupport initializer for `APSTimeSyncNetworkClock` calls `setupClock`,
which asks CoreMedia for `CM8021ASClockCreate`. When the required clock service is absent,
the initializer returns nil. The nil check at `ptpClock_start:1888` produces
`-6728 kNoMemoryErr`, propagated through `ptpClock_StartForClient:1817` and
`apsession_ensureSenderNetworkClockStarted:7783`. This error alone provides no evidence of
RAM pressure. A running time sync daemon cannot supply the missing kernel clock.

## Stock sender preference

AirPlaySender's `endpoint_ensureSharedContextCreated` and
`endpointAggregate_copyActivationOptionsToStorage` both read `forceAirPlay2NTP` through
`APSSettingsGetInt64`. AirPlaySupport's `APSSettingsCopyValueEx` uses
`CFPreferencesCopyAppValue` in the lowercase `com.apple.airplay` domain for this key.
The sender maps a nonzero integer to `PreferredNetworkClockType = NetworkClockType_NTP`.
It can use the existing NTP sender when a receiver also advertises PTP.

For the native iPhone guest, the first-run default is integer `1` in
`/private/var/mobile/Library/Preferences/com.apple.airplay.plist`. For an existing root,
stop iOS and run `oneios-tool phone ikernel sync-v54` with the updated host tool.
The merge preserves explicit values and unrelated preferences. An explicit integer `0`
keeps the stock automatic clock choice. No pairing, trust or receiver settings change.

## Boot 42 activation and separate playback failure

The phone completed pair verification, started its network clock and logged
`Activation succeeded over Infra` in 1,855 ms. The owner confirmed a connection.
The later buffered playback request in `mediaplaybackd` independently waited through
nine missing manager lookups before falling back. Playback stalled. The
[local clock implementation and validation](boot42-clock.md) cover the guest kernel
boundary. A peer clock, successful media start, audible playback and normal return
to the speaker remain separate checks. Receivers requiring 802.1AS need a real
network discipline service. The local Mach clocks provide no peer lock.
