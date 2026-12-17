# OneiOS Companion App (`org.oneios.ControlCenter`)

Native Swift 6 / SwiftUI system companion application for iOS 26/27 hosted under OneiOS on Galaxy S24/S25/S26 Ultra (`arm64e`, installed at `/Applications/OneiOS.app`).

The Linux iKernel guest build uses the companion in `LinuxUIKit/main.m`. Its Island preview follows
the sliders immediately and writes geometry to SpringBoard at most every 125 ms during a drag,
then saves the final value on release. The preview uses a 480 pt reference screen and respects
Expand for Live Activities in both Punch Dot and Off. The UIKit app signals the
[SpringBoard tweak](../ultra-island/README.md) over a local datagram socket and via Darwin notification.
The updated pair is host-tested only. Use the OneOS Android app to send a diagnostic bundle or
share opted-in session history.

Both guest app builds use the mint numeral mark on a dark background. The Linux build renders
opaque 120 and 180 px icons in `build_ikernel_guest.rs`. The Xcode asset catalog holds the
1024 px rendering of the same mark and lets iOS derive its appearance variants.

## Features

- **Liquid Glass UI**: Uses native Apple iOS 26/27 Liquid Glass APIs (`GlassEffectContainer`, `.glassEffect(...)`, `.glassEffectID(...)`) guarded by `#if compiler(>=6.2)` and `#available(iOS 26.0, *)`, with an adaptive `.ultraThinMaterial` fallback so the project compiles on both Xcode 26/27 SDKs and older SDKs.
- **Overview Dashboard**:
  - Live FPS ring, inline sparkline, and VRR (`1-120 Hz`) readout.
  - SoC, Case, and Battery temperature cards with color-coded thermal state (`Nominal`, `Fair`, `Serious`, `Critical`).
  - Per-cluster CPU utilization and clocks (`Little cpu0-1`, `Mid cpu2-4`, `Big cpu5-6`, `Prime cpu7`), GPU clock (MHz) and busy %, RAM usage, and swap-out rate (`0 KiB/s`).
  - Hardware bridge status pills: Wi-Fi, Bluetooth, Camera, Audio, GNSS/GPS, Cellular, Brightness/ALS, Haptics, and DT2W/AOD.
  - Subsystem Tools & Reporting card:
    - Opt-in **Import Saved Wi-Fi Networks** button with confirmation alert (iOS boots cleanly unassociated by default; sends `{"action":"import_wifi"}` over `/private/var/run/oneios/control.sock` with atomic fallback to `/private/var/run/oneios/import_wifi.request`).
    - **Send Attested Tracker Report** sheet launcher.
  - Return to Android (One UI) action card with confirmation alert, communicating over `/private/var/run/oneios/control.sock` with atomic fallback to `/private/var/run/oneios/return.request`.
- **Unified iOS + Android Tracker Report & Attestation (`ReportSheetView.swift` & `TrackerReportService.swift`)**:
  - Accessible from both Overview and Logs & Debug.
  - Wire parity with Android OneOS `OneiosTrackerReport.kt` (`https://hackios.appaiproxy.com`): `POST /api/reports/challenge`, host attestation exchange via `control.sock` (`{"action":"attest",...}`) or `/private/var/run/oneios/attest.request` -> `/private/var/run/oneios/attest.response.json`, `POST /api/reports` with exact JSON keys and field length clipping (`2000` / `120`), and `GET /api/reports/{id}` status tracking with up to 12 persisted Report IDs in `UserDefaults`.
  - Interactive What Works / What's Broken subsystem chips (13 subsystems) auto-populated from live `TelemetryStore.snapshot.bridges`, live FPS/temperature/clock/swap/engine summary card, optional notes, and a **Copy Report JSON** standalone fallback.
- **Thermals & Charts (Swift Charts)**:
  - Rolling 120-sample `LineMark` / `AreaMark` charts for Temperature History (with `43 C`, `46 C`, and `49 C` `RuleMark` thresholds), Frame Rate vs KGSL GPU Clock, and CPU Cluster & Memory/Swap.
  - Pause/Resume sampling, Copy Snapshot to clipboard, and `ShareLink` export.
- **Dynamic Island & Display (Samsung Ultra)**:
  - Live interactive punch-hole alignment preview directly above the geometry sliders, with a Live Activity expansion toggle.
  - Mode selector (`Punch Dot`, `Off`, `Standard`), Top Offset (`-11.0 pt` to `-4.3 pt` from an 11 pt reference), Compact Scale (`0.30x` to `1.00x`), and Samsung Ultra default reset. Moving the pill up extends its height enough to keep the lens covered.
  - Persists to `/private/var/mobile/Library/Preferences/com.oneios.island.plist` and posts Darwin notification `org.oneios.island.changed` for live SpringBoard reload.
  - Status readouts for 120 Hz VRR (LTPO), Always-On Display (AOD), and Double-Tap to Wake (DT2W).
- **Logs & Debug**:
  - Live tail merging `/private/var/run/oneios/telemetry.json` (`recentLogs`) and `/private/var/run/oneios/recent.log`.
  - Search bar, category filter chips (`All`, `Thermal`, `Display`, `Wi-Fi`, `BT`, `Camera`, `Cellular`, `GPS`), auto-scroll toggle, copy-to-clipboard, and quick **Report** sheet button.
- **Tracker Reports**:
  - Review the destination and shared fields before sending a report. AirDrop, Dynamic Island and Touch/S Pen start as Untested for manual verification.
  - Sends notes, selected settings and a live snapshot. In OneOS, diagnostic bundles and opt-in performance history have separate sharing controls.
- **Standalone Fallback**:
  - When `/private/var/run/oneios/telemetry.json` is absent, automatically falls back to live Mach `host_statistics64` (CPU and RAM), `ProcessInfo.processInfo.thermalState`, `UIDevice.current.batteryLevel`, and `CADisplayLink` measured FPS.

## Project Layout

```
userland/OneiOSApp/
├── OneiOS.xcodeproj/
│   ├── project.pbxproj
│   └── xcshareddata/xcschemes/OneiOS.xcscheme
└── OneiOS/
    ├── Info.plist
    ├── entitlements.plist
    ├── Assets.xcassets/
    ├── App/
    │   ├── OneiOSApp.swift
    │   └── ContentView.swift
    ├── Models/
    │   ├── TelemetryModel.swift
    │   ├── IslandSettings.swift
    │   └── ControlProtocol.swift
    ├── Services/
    │   ├── LocalDeviceSampler.swift
    │   ├── TelemetryStore.swift
    │   └── TrackerReportService.swift
    ├── Theme/
    │   └── LiquidGlassKit.swift
    └── Views/
        ├── OverviewView.swift
        ├── ThermalsChartsView.swift
        ├── DynamicIslandView.swift
        ├── LogsDebugView.swift
        └── ReportSheetView.swift
```

## Building on macOS (Xcode 26 / 27)

```sh
cd userland/OneiOSApp
xcodebuild \
  -project OneiOS.xcodeproj \
  -scheme OneiOS \
  -configuration Release \
  -sdk iphoneos \
  -destination 'generic/platform=iOS' \
  ARCHS=arm64e \
  CODE_SIGNING_ALLOWED=NO \
  CODE_SIGNING_REQUIRED=NO \
  CODE_SIGN_IDENTITY="" \
  CONFIGURATION_BUILD_DIR="$PWD/build/Release-iphoneos" \
  clean build
```

Sign ad-hoc with the system-app entitlements before staging into `/Applications/OneiOS.app`:

```sh
# Using ldid (recommended for OneiOS system apps)
ldid -SOneiOS/entitlements.plist build/Release-iphoneos/OneiOS.app/OneiOS

# Or using Apple codesign on macOS
codesign --force --sign - \
  --entitlements OneiOS/entitlements.plist \
  --identifier org.oneios.ControlCenter \
  build/Release-iphoneos/OneiOS.app
```

## Shared IPC & Preference Paths

| Path | Direction | Purpose |
|---|---|---|
| `/private/var/run/oneios/telemetry.json` | Host -> App | Version 1 JSON telemetry snapshot written atomically by `control_link.rs`. |
| `/private/var/run/oneios/recent.log` | Host -> App | Recent UTF-8 host/guest diagnostic log tail. |
| `/private/var/run/oneios/control.sock` | App -> Host | `AF_UNIX` `SOCK_STREAM` newline-delimited JSON control socket (`return_to_android`, `attest`, `import_wifi`). |
| `/private/var/run/oneios/return.request` | App -> Host | Atomic plain-text fallback trigger watched by the One UI return watcher. |
| `/private/var/run/oneios/attest.request` | App -> Host | Atomic JSON fallback request for `oneios-tool` tracker challenge PoW attestation. |
| `/private/var/run/oneios/attest.response.json` | Host -> App | JSON attestation response (`{ metrics, attestation, fingerprint }`) paired with `attest.request`. |
| `/private/var/run/oneios/import_wifi.request` | App -> Host | Atomic JSON fallback trigger for opt-in saved Wi-Fi network import. |
| `/private/var/mobile/Library/Preferences/com.oneios.island.plist` | App -> SpringBoard | XML plist storing Dynamic Island mode and geometry; triggers `notify_post("org.oneios.island.changed")`. |

## Liquid Glass & SDK Compatibility

- `IPHONEOS_DEPLOYMENT_TARGET` is `26.0` (builds cleanly on Xcode 26 and Xcode 27 / iOS 27.1+ SDKs).
- `Info.plist` intentionally omits `UIDesignRequiresCompatibility` so automatic system-wide Liquid Glass is enabled on iOS 26/27+.

## Validation Status

- Host-tested on Linux (`swiftc 6.4.3`, `-swift-version 6`): all 14 Swift files pass syntax parsing; 143 host unit/structural assertions pass covering `OneiOSTrackerReport` (`parseChallenge`, `jsonBody` parity with `OneiosTrackerReport.kt`, UTF-16 surrogate-safe length clipping, `parseSubmitResponse`, `parseReportStatus`, `UserDefaults` 12-ID history, subsystem auto-population), `OneiOSControlClient` (`return_to_android`, `import_wifi`, and `attest` over real `AF_UNIX` `SOCK_STREAM` sockets plus atomic file fallbacks and standalone mode), `project.pbxproj` integrity, `Info.plist` (`UIDesignRequiresCompatibility` absent), `entitlements.plist`, and zero raw emojis.
- macOS Xcode 26/27 `xcodebuild` compile and on-device S24 Ultra phone boot: not yet run on this Linux host.
