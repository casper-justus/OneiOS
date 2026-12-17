# Guest helpers

Source inventory for iDroid commit `2340844`. Paths below are relative to that checkout. Counts are physical lines (`wc -l`). Each build script invokes Clang through `xcrun` with the iPhoneOS SDK and ad hoc signs its output.

## Audio

`guest/audio/idroid_audio.c` (639 lines) implements a CoreAudio server plug-in for the speaker and actuator. `Info.plist` (38 lines, same directory) describes the bundle. `scripts/build-audio.sh` links CoreAudio, CoreFoundation and libobjc for arm64e, targeting iOS 27. `scripts/install-audio.sh` installs the binary and plist in `/Library/Audio/Plug-Ins/HAL/iDroidAudio.driver`.

The plug-in writes a 16-byte IDAU format header and interleaved 48 kHz stereo 16-bit PCM to `/dev/idroid-audio`. The host reads the stream over loopback TCP on the panel port plus one (default 27043). Volume changes use IDVL records on `/dev/idroid-volume`. The actuator uses `/dev/idroid-haptic`. The audio and volume endpoints are specified in `kernel/hostlink.h`.

## Camera

`guest/camera/provider.m` (771 lines) implements the capture device and stream. `preview-layer.m` (91 lines) handles preview buffers. The directory's `README.md` (18 lines) describes Camera2 setup. `scripts/build-camera.sh` links both sources into an arm64e dynamic library targeting iOS 16 with Foundation, CoreFoundation, CoreMedia, CoreVideo, Accelerate and VideoToolbox. The APK packages the library and firmware preparation installs it at `/System/Library/MediaCapture/ISP.mediacapture`, alongside the corresponding D27 capture profile setup.

The provider reads NV12 frames from `/dev/idroid-camera-stream` (rear) or `/dev/idroid-camera-front-stream`. Android Camera2 supplies preview and still buffers over a local socket. Torch control uses `/dev/idroid-torch`. The host socket exchanges IDTS status and IDTR requests as defined in `kernel/hostlink.h`.

## Clipboard

`guest/clipboard/main.m` (99 lines) reads or writes text on the general UIPasteboard while Clip is active. `Info.plist` (36 lines) describes the app. `scripts/build-installer.sh` links Foundation and UIKit for arm64 targeting iOS 15, producing `build/guest-installer/clip/Payload/Clip.app`. Android's `GuestClipboard.java` stages it on request for installation as a user app in a guest bundle container. The container path is assigned at install time.

Clip creates two owner-only FIFOs in its data container under `Library/Caches`. Android writes requests to `idroid-clip-in` and reads replies from `idroid-clip-out`. Each message fits in 4096 bytes including its nine-byte header.

## DNS

`guest/dns/idroid-dns.c` (410 lines) serves Network.framework over the Mach service `com.apple.dnssd.service` and mDNSResponder over UDP at `127.0.0.1:53`. It publishes en0's DNS service through SystemConfiguration. Both paths submit hostnames via `sysctlbyname("net.idroid.resolve4", ...)` and receive packed IPv4 addresses from Android's resolver.

`scripts/build-dns.sh` links CoreFoundation and SystemConfiguration for arm64e targeting iOS 27, then signs with `guest/dns/idroid-dns.entitlements` (18 lines) for publication to configd. `scripts/install-dns.sh` installs the daemon at `/usr/libexec/idroid-dns`.

## Installer

`guest/installer/idroid-installd.m` (505 lines) consumes unpacked app bundles, creates guest bundle and data containers, and requests LaunchServices registration. Its headers are `adhoc_sign.h` (627 lines), `install_registration.h` (31) and `install_transaction.h` (128). `scripts/build-installer.sh` links Foundation for arm64e targeting iOS 27 and signs with `guest/installer/entitlements.plist` (17 lines). `scripts/install-installer.sh` stages it at `/usr/libexec/idroid-installd`.

Android stages each entry under `/private/var/mobile/Media/iDroidInbox` with a temporary suffix, renames it when complete and writes to the inbox's `.wake` FIFO. Tracked jobs use `/private/var/idroid/install-jobs`. The daemon also writes `/private/var/idroid/home-ready` after SpringBoard startup and reads host requests from `/dev/idroid-quick-actions`.

## To do for OneiOS

- Build the five helpers from unchanged guest sources through `oneios-tool`, preserving their architectures, signing inputs, bundle layouts and install destinations.
- Audio needs xnuhost adapters for PCM playback, media volume and actuator output.
- Camera needs front and rear Camera2 stream adapters, torch status and control, and matching guest capture profile and IOKit services.
- Clipboard needs a host client for the guest app's two container FIFOs and foreground app activation.
- DNS needs a guest sysctl adapter for Android IPv4 resolution and working guest loopback UDP.
- Installer needs shared inbox, wake FIFO, job state and Home Screen readiness access, plus the quick-actions device adapter.
