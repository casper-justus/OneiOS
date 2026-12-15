# S24 Ultra rear camera on native iKernel, Boot 38

## Phone evidence from 2026-12-14

Boot 38 on SM-S928B, iPhone18,2 V54, 24B156 ran the Boot 29 provider
(`995cbde34e90f89fdda21b90ebd5281150ace6ed851b62d9523f09059002bab2`).
The live profile contained wide, ultrawide, telephoto, front and three
rear groups with matching 4000x3000 stream geometry. In
`out/session-logs/2026-12-14/boot38/camera.log` the HAL enumerated wide
0, front 1, ultrawide 2 and physical teles 6 and 7 on parent 0.
At 326063.563 the only request was mode 7. Role 2 streamed at
326064.057. There was no rear start or rear HAL rejection. The later
`wallpaper.log` shows the same request.

The slot 3 H13 dotFix refusal at 325872.203 preceded the front request by
191 seconds. Boot 21 in `out/session-logs/ikernel-boot21-user/xnuhost.log`
had the same refusal, nine rear streams and a 1920x1080 still. Boot 27
also requested only the front. The refusal alone cannot distinguish
a failed rear start from a successful one.

## Rear group initialization

The 24B156 CMCapture code and the installed provider expose a failure
before the guest opens the camera socket. The phone logs do not record
a guest return code, so confirmation on the phone is pending.

1. After `setActiveStreams:`, `BWFigVideoCaptureSynchronizedStreamsGroup`
   initialization checks every member for `CameraViewMatrix`. The NV12
   provider has no per-sensor pose matrices. This takes the
   `_getViewAndPoseMatrices` path, which reads the group's `Extrinsics`.
2. `BWFigCaptureSynchronizedStreamsGroup copyProperty:error:` checks the
   supported properties before calling the provider. The old list lacked
   `Extrinsics`, so this returns -12787. The matrix reader accepts success
   or -12782. Other errors abort group creation before zoom setup.
3. The provider now lists `Extrinsics` as a read-only collection and
   returns an empty dictionary. The bridge has no measured transforms
   between ports. The reader can handle absent pairs without fabricating
   calibration data. The front stream needs no rear group.

The [upstream ultrawide change](https://github.com/tiann/iDroid/pull/722)
after pin `3bf37771725b` assigns physical ports and uses the back presets
when the ultrawide has none. It uses mode 6 for logical wide at minimum
zoom. OneiOS already supplies distinct Fig ports, preset fallback, and
a mode 5 socket with role selection for the S24's physical lenses. Keep
that transport, the V54 groups and the existing focus, exposure, zoom,
flash and torch commands. [Upstream NV12 packing](https://github.com/tiann/iDroid/pull/1019)
runs after Camera2 opens. The parallel Rust packer needs no change here.

## V54 lens geometry

Separately from the [group initialization fix](https://github.com/akshaynexus/OneiOS/commit/e28b0775f7fa1cd607fc65e2bdc69d5fc6ac44ab),
the installed profile gave Fig millimetre fractions for `PixelSize`.
[CameraLink](https://github.com/tiann/iDroid/blob/4f79795334eaa7c6323c096ebaf842e37a57a26e/app/src/dev/idroid/panel/CameraLink.java)
converts sensor width to micrometres before dividing by pixel count.
The S24 defaults now use nominal effective pitches of 2.4, 1.4, 1.12
and 1.12 micrometres for wide, ultrawide, 3x and front. The wide estimate
uses the binned 4080-column readout. At the shared 4000x3000 dimensions,
each projected 35 mm equivalent is within 1 mm of the corresponding
Boot 38 HAL value (22, 14, 61 and 25 mm). These estimates do not supply
relative lens poses. An explicit inventory keeps its own values.

The host regenerated identical V54 output from the stock profile and
the live Boot 38 profile. A second pass was byte-identical. Only four
`PixelSize` entries changed in the decoded plist. Expected SHA-256 for
this input is `ddf32d371d6a852c7b27fcc97e487fbb43e47600232e74a78fb0d415449cf434`.

## Validation and staging for [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

Host-tested only. The provider regression checks the property list, copy
and set branches in the generated source. The C helper tests exercise
lens selection and control replay. Host tests cannot run CMCapture.

```sh
cargo test --manifest-path tools/oneios-tool/Cargo.toml -p oneios-tool --bin oneios-tool build_ikernel_guest::
cargo test --manifest-path tools/oneios-tool/Cargo.toml -p oneios-fwprep -p oneios-phone --lib
cargo test --manifest-path runtime/Cargo.toml -p onecamera
cargo test --manifest-path runtime/Cargo.toml -p xnuhost --lib ikernel_host::camera_link::
cargo build --manifest-path tools/oneios-tool/Cargo.toml -p oneios-tool
T=tools/oneios-tool/target/debug/oneios-tool
P=out/boot39-camera/guest/System/Library/MediaCapture/ISP.mediacapture
"$T" build ikernel guest --guest-parts camera --out out/boot39-camera
"$T" ios codesign --verify "$P"
```

All 11 guest, 99 fwprep, 140 phone-tool, 67 camera and 22 camera-link tests passed. Signed arm64e
provider CDHash `56612a545bb30ddedbe84eb69ae93dd1a31a8a06`.
With iOS stopped, use `"$T" phone ikernel sync-v54 --camera-provider "$P"`.
No camera HAL, kernel or image rebuild is needed. Keep the old provider
and matching tool for rollback via the same command.

Confirm `camera: mode 5 -> starting role 1`, `hal: opening cam 0`,
`role 1 streaming` and a visible live preview. Switch front and back,
then exercise roles 3, 4 and 5. Check near and far focus, exposure,
flash, torch off and a saved full-size photo in Photos. Compare the
actual image with the HAL still event. A socket open alone is insufficient.
