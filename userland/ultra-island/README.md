# Ultra Dynamic Island for iKernel

The SpringBoard dylib aligns the idle Island with the Samsung Ultra front camera. The constructor requires
the SpringBoard bundle identifier and a supported `ONEIOS_ULTRA_MODEL` (`SM-S928*`, `SM-S938*` or
`SM-S948*`). The 480 × 1040 pt portrait profile models a 23 pt lens at y=6.7 pt. The 440 pt and
360 pt tiers scale the lens. S26 Ultra uses the same family profile pending a phone measurement.

## SpringBoard layout

On [S24 Ultra boot 39](../../docs/port-handoff/island-boot39.md), both 24B156 aperture windows existed
before the main-queue hook installed. All 32 settings reloads found zero views. Startup now checks the
connected scenes for `SBSystemApertureWindow` and the capture shim's `SBSystemApertureViewController`
child. A window visibility notification handles later windows. Settings changes repeat discovery only
if there are no tracked controllers.

The controller owns `_magiciansCurtainView` and `_highLevelMagiciansCurtainView`. They can live in
different windows. The primary container can be absent or replaced. Type-checked lookups in
`ultra_island_targets.h` resolve each independently. The tweak applies the settings after host layout
and after `_handleCurtainUpdatesFromPreferences:`, which also runs during SpringBoard preference
updates that do not resize the window. It tracks stock frame, bounds and center assignments.
A former primary returns to stock when it becomes a secondary.

SpringBoard owns each view's alpha. Off uses a transparent mask on each idle cover and primary so
SpringBoard can read back the opacity it requested. Repeated updates reuse the mask. Leaving Off,
showing a privacy indicator or expanding an activity removes only the tweak's own mask. A preexisting
UIKit or Core Animation mask takes precedence. In that case the view may remain visible and the tweak
withholds the Off acknowledgement. The tweak leaves windows, indicator portals and gestures alone.

The stack's element descriptions determine whether an activity is visible. The indicator container
description takes priority and keeps stock presentation even with `hideActive`. Before the first stack
update, a current or outgoing element keeps stock presentation. A dismissed element still retained
by SpringBoard cannot keep the Island expanded after an idle update.

## Preferences

Both OneiOS.app implementations atomically replace
`/private/var/mobile/Library/Preferences/com.oneios.island.plist`, send a nonblocking datagram to
`.oneios-island.sock` in the same directory and post `org.oneios.island.changed`. The datagram carries
only a wakeup. SpringBoard coalesces duplicate notifications by file metadata and applies the plist on
its main queue. The UIKit companion distinguishes sending settings from SpringBoard acknowledging the
matching `updatedAtMs` through `org.oneios.island.applied` after applying them to attached views.

The preview updates immediately during a drag. The app shares intermediate values at most once per
125 ms and saves the final value on release. Changing mode returns the preview to idle. Standard
preserves the user's compact settings. Reset to S24 Ultra Default restores the compact preset.

| Key | Default | Effect |
|---|---|---|
| `mode` | `punch_dot` | Compact when idle. `off` hides the idle pill. `standard` restores stock geometry and opacity. |
| `topOffsetPt` | `-5.5` | Offset from the 11 pt reference top. The slider spans −11.0 to −4.3 pt, giving 0 to 6.7 pt of travel on the 480 pt tier. |
| `compactScale` | `0.50` | Scale stock dimensions by 0.30–1.0. Height is at least 24 pt and grows as needed to cover the lens. |
| `hideActive` | `false` | Inverse of Expand for Live Activities. When set, `punch_dot` keeps activities compact and `off` hides them. Privacy indicators keep stock layout. |

## Host checks

Run these commands from the checkout root on Linux with Clang, the GNU Objective-C runtime and
headers, and Swift 6. If Clang already finds the Objective-C headers, omit `-idirafter`.

```sh
D=out/boot41-island
U=userland/ultra-island
M=userland/OneiOSApp/OneiOS/Models
mkdir -p "$D"
cc -std=c11 -Wall -Wextra -Werror -fsanitize=address,undefined \
  "$U/ultra_island_geometry.c" "$U/test_ultra_island.c" -lm -o "$D/test-geometry"
"$D/test-geometry"
clang -Wall -Wextra -Werror -idirafter "$(gcc -print-file-name=include)" \
  "$U/test_island_targets.m" "$U/ultra_island_geometry.c" -lobjc -lm -o "$D/test-targets"
"$D/test-targets"
swiftc -swift-version 6 "$M/TelemetryModel.swift" "$M/IslandSettings.swift" \
  "$U/test_island_settings.swift" -o "$D/test-settings"
"$D/test-settings"
```

The [handoff](../../docs/port-handoff/island-boot39.md) records the local compiler include path,
guest build, signed artifacts and phone checks. Boot 40 found two attached views on S24 Ultra.
The Off mask fix is **host-tested, not booted**.

## Idle container and the frame-rate assertion loop

On the 24B156 S24 Ultra in Punch Dot, the compact sensor covers can
already draw the idle shape. When a compact cover is attached and the
stack reports idle, the tweak leaves the primary's bounds and center
at their SpringBoard values and masks its empty contents. Otherwise
the existing activity, privacy, Standard and detached-cover policies
apply. An external mask always wins.

On 2026-12-15 the installed mask build still had SpringBoard repeatedly
validating aperture preferences and acquiring and cancelling unrestricted
frame-rate assertions. Changing only the tweak reduced post-drag
SpringBoard CPU from 175.9% to 1.9%. The native log recorded a
106.5 × 31.2 pt compact cover at y=6.7, scale 0.85 and offset −4.3.
It showed two acquisition/cancellation pairs for the inactive content
update. The mode was Punch Dot throughout. The host fixture covers
fallbacks. Live Activity expansion, privacy indicators, Off, Standard
and visual placement still need separate device checks.
