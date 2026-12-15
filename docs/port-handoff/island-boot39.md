# S24 Ultra Dynamic Island settings after boot 39

## Failure on the phone

SM-S928B, native iKernel V54, iPhone18,2, 24B156. The evidence is in the local
`out/session-logs/2026-12-14/boot39/` directory. The iOS timestamps below are from the same log.

- The boot 38 and 39 host logs show injection. Boot 39's `island-check.txt` matches the boot 24
  layout binaries (`e839a4f8…` tweak and `ce52aa2a…` app) and records SpringBoard owning the
  datagram socket. The saved plist held `mode=off`, offset −10.9 pt, scale 1 and `hideActive=0`.
- In `ios-fail/early.txt` both 480 × 1040 pt Jindo windows appear at 13:39:34.500 and
  13:39:34.568. The main-queue installer ran at 13:39:37.263. Its initial read had
  `views=0 plist=ok` and the install had `curtain=1 notify=0 socket=1`.
- In `ios-fail/island-events.tsv` all 32 subsequent socket reloads had `views=0 plist=ok`.
  This includes both Off selections at 13:43:47 and 13:45:20. The app saved the changes and
  SpringBoard read them. The old code only enrolled covers inside a future controller layout
  and only looked up the primary at its end. Reloading an empty weak table could never recover it.

## Changes in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

- **SpringBoard.** The 24B156 window creation paths install capture shims. The main shim adds
  the aperture controller as a child. Discover that child at install and on window visibility.
  Refresh the two real sensor covers and optional primary on layout, stack updates and reload.
  The before-CA preferences path calls `_handleCurtainUpdatesFromPreferences:` independently of
  controller layout. It follows the container update and SpringBoard's visible-content decision.
  The tweak checks the same indicator and element descriptions. A privacy indicator always retains
  stock presentation. A replaced primary regains its original geometry and opacity.
- **Companion.** Mode changes show the idle preview. The UIKit stock preset preserves the prior
  compact layout. Its footer waits for the matching save acknowledgement before claiming an apply.
  Both companions retain unrecognized layout keys. Swift now sends the same socket wakeup as UIKit
  and writes its preferences suite only on a failed file save. No plist migration is required.

## Linux validation

The [host tests](../../userland/ultra-island/README.md#host-checks) passed. On this Arch host GNU
libobjc was installed without its native development headers. Clang used
`-idirafter "$(x86_64-w64-mingw32-gcc -print-file-name=include)"` for the GNU runtime declarations
and linked the native `libobjc`. The replay in `out/boot40-island/replay.m` used the original
`setCurtainFrame` callback outside controller layout with fixture views. It enrolled zero views.
The new discovery code found both covers without a primary or later layout. The fixture also covers
replaced and unrelated views, dismissed elements, Live Activities, privacy priority and Standard.
These are host objects exercising the production selectors and policy, without UIKit rendering.

All six geometry tests passed with ASan and UBSan. The extracted UIKit preview matched the C
layout for 57,936 mode, activity, offset and scale combinations. The Swift fixture initially failed
with `missingIslandWakeup` on the old store. It passed with real local datagrams, atomic preview
and final saves, legacy offsets, custom scale and preserved extra keys. Swift 6 parsed the app
sources. No Xcode build was run.

```sh
T=tools/oneios-tool/target/debug/oneios-tool
D=out/boot40-island
$T build ikernel guest --src out/ikernel-cache/src/3bf37771725b \
  --guest-parts ultra-island,oneios-app --out "$D"
TWEAK="$D/guest/usr/local/lib/liboneios-ultra-island.dylib"
APP="$D/guest/Applications/OneiOS.app/OneiOS"
$T ios codesign --verify "$TWEAK"
$T ios codesign --verify "$APP"
$T ios macho-check --tbd out/ios27-tbd "$TWEAK" "$APP"
sha256sum "$TWEAK" "$APP"
```

Both signed arm64e binaries passed. A second check against stubs freshly generated with
`ios tbds --cache ../dsc-24B156` for the linked libraries plus UIKitCore and UIFoundation
resolved all 83 tweak imports and 164 app imports. The build log, checks and `sha256` file stay
under `out/boot40-island/`.

## Boot 40 on S24 Ultra

The [discovery and companion changes](https://github.com/akshaynexus/OneiOS/commit/471505b4)
reached the phone. In `out/session-logs/2026-12-14/boot40/ui2/ioslog.txt` the initial Off reload
had `hideActive=0 views=2 plist=ok` and installation had `curtain=1 notify=0 socket=1 stack=1 covers=1`.
After the charging element disappeared at 13:40:41.73, the log recorded 81,054 more lines for the same
`System Aperture inactive content update` alpha property through 13:41:54.76. These count backlight
assertion messages, including acquisitions and cancellations. Boot 39's `native-fresh/ioslog.txt`
had two such lines in total. In boot 40's `live.log` the swap count advanced from 82 to 98 over 56.85 s.

In 24B156 the transition check reads back the view's alpha to compare it with the requested value.
Ending a backlight assertion triggers another preferences check. The Off setter forced the value
back to zero each time, so a nonzero target could never settle. The new tweak leaves both alpha
setters alone. Off installs a transparent mask once per eligible view. Existing UIKit and layer
masks take precedence, so an already masked view can stay visible without an Off acknowledgement.

## Off mode host replay

The old setter in `out/boot41-island/replay-old.m` read back zero after all 128 requests for alpha 1.
With the new helper the same 128 checks required one alpha transition and one mask assignment per
cover and primary. The Objective-C fixture passed normally and with ASan and UBSan. It also checked
fractional opacity, masks owned by other code, activity expansion, privacy priority and Standard.
All six geometry tests and the Swift settings and socket checks passed. The fixtures do not render UIKit.

```sh
T=tools/oneios-tool/target/debug/oneios-tool
D=out/boot41-island
$T build ikernel guest --src out/ikernel-cache/src/3bf37771725b \
  --guest-parts ultra-island --out "$D"
TWEAK="$D/guest/usr/local/lib/liboneios-ultra-island.dylib"
$T ios codesign --verify "$TWEAK"
$T ios macho-check --tbd out/ios27-tbd "$TWEAK"
$T ios macho-check --tbd out/boot40-island/check-24B156 "$TWEAK"
sha256sum "$TWEAK"
```

The signed arm64e dylib passed both checks with all 83 imports resolved. Its SHA-256 was
`6a7529d7b0935ae40e7d005996328714053a7bb092c10ded2f29e6e80aef534d`.

## Next phone validation

**Mask fix not booted.** With iOS stopped, use the existing V54 sync with
`--ultra-island "$TWEAK"`. Preserve the boot 40 app, live settings and other modifications.
Keep `out/boot40-island/guest/usr/local/lib/liboneios-ultra-island.dylib` for rollback.
No runtime or image rebuild is required.

1. Check the guest log for `oneios-island: SpringBoard aperture installed` with `curtain=1`,
   `stack=1` and `covers=1`. On changing mode, expect `preferences reloaded (socket)` or
   `(notify)` with `plist=ok` and attached views, normally two covers and optionally a primary.
2. Dismiss the charging element in Off. Verify touch and transitions stay responsive and the same
   inactive alpha assertion does not keep repeating after dismissal.
3. Confirm Off leaves only the physical camera hole when idle. In Punch Dot drag both sliders
   and compare the `oneios-island: compact` size and top with the real pill. Confirm Standard
   restores the stock position and opacity, then switching back retains the compact settings.
4. Check Music or a timer expands, accepts touches and collapses on dismissal. Check the camera
   and microphone privacy indicators in all modes, including with expansion disabled. Restore
   the owner's original settings and confirm persistence after reopening the app.
