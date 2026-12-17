# Native rear camera on SM-S928B, Boot 39

## Phone evidence

Boot 39 ran the [group Extrinsics fix](https://github.com/akshaynexus/OneiOS/commit/e28b0775f7fa1cd607fc65e2bdc69d5fc6ac44ab)
and [V54 pixel pitches](https://github.com/akshaynexus/OneiOS/commit/92ca226acd3fd78ccd5fdbfc7c8daf8b5ae4a293).
Under `out/session-logs/2026-12-14/boot39/`, `sync.log` lines 19–20
confirm the 24B156 profile (`ddf32d37…`) and ISP.mediacapture (`ac2b37be…`).
In `wallpaper-island.log` lines 1766–1780, only mode 7 reached the host.
Role 2 opened camera 1 and streamed at 1920x1080. No rear request
reached the HAL.

The earlier `ios-fail/early.txt` lacks the failure. In `ios-fail/later.jsonl`
and its `signals.tsv` extract, 150 attempts between 13:45:32 and 13:45:41
failed with -12787. Each followed the same sequence on one thread.

1. The Back stream failed to copy `SynchronizedStreamsSecondaryStreamConfiguration`.
2. `BWFigVideoCaptureStream.m:543` aborted stream initialization.
3. `BWFigVideoCaptureDevice.m:2728` and `:1584` propagated the error.
4. FigCaptureSession failed to commit the Camera graph.

The 300 device assertions represent two reports per attempt.

## Provider fix for [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

In the local 24B156 CMCapture cache, `BWFigVideoCaptureStream` checks
whether `activePortTypes.count > 1`. It then calls `getProperty:error:`
at unslid 0x1b0613d38 on the individual stream. An error branches to the
line 543 assertion. Success leads to an integer read of
`PrimaryToSecondaryFrameRateRatio`. The legacy Slave symbols and the
Secondary symbols point to the same two strings in CMCaptureCore.
The group's existing `SecondaryStreamConfigurationByPortType` lives in
`PrimaryStreamConfiguration` and cannot satisfy this stream lookup.

Neither the [pinned iDroid provider](https://github.com/tiann/iDroid/blob/3bf37771725bf09e4e95c1e4a2e5e5575ac6e889/guest/camera/provider.m)
nor the [later multi-port provider](https://github.com/tiann/iDroid/blob/4f79795334eaa7c6323c096ebaf842e37a57a26e/guest/camera/provider.m)
publishes that property. The generated OneiOS provider now advertises
a read/write collection on rear streams. The default dictionary follows
`_slaveConfigurationForStream:` with a 1:1 ratio, no frame skipping,
no secondary output and no secondary history buffer. This reflects
the shared cadence and single selected lens on the NV12 transport.
`setMasterStream:allStreams:` can also write the dictionary directly.
The provider stores a copy with a positive numeric ratio under the
stream lock. Clearing it restores the default. Front camera, group
selection, HAL and V54 geometry stay unchanged.

## Host verification and next phone boot

Host-tested only. The builder regression checks the generated property
list, read, write and reset branches. Linux cannot exercise CMCapture.
All 12 guest-builder, 67 onecamera and 22 camera-link tests passed.

```sh
(cd tools/oneios-tool && cargo fmt --all --check)
cargo test --manifest-path tools/oneios-tool/Cargo.toml -p oneios-tool --bin oneios-tool build_ikernel_guest::
cargo test --manifest-path runtime/Cargo.toml -p onecamera
cargo test --manifest-path runtime/Cargo.toml -p xnuhost --lib ikernel_host::camera_link::
cargo build --manifest-path tools/oneios-tool/Cargo.toml -p oneios-tool
T=tools/oneios-tool/target/debug/oneios-tool
P=out/boot40-camera/guest/System/Library/MediaCapture/ISP.mediacapture
"$T" build ikernel guest --guest-parts camera --out out/boot40-camera
"$T" ios codesign --verify "$P"
"$T" ios codesign --display "$P"
sha256sum "$P"
```

The signed arm64e provider verified with CDHash
`2eb989960f4b71e38013bf18274281b0762cb520` and SHA-256
`f9d362e8a632579890a285176b9136c461b4fc79d5a3c66fcd29619ebb716534`.

With iOS stopped, use `"$T" phone ikernel sync-v54 --camera-provider "$P"`.
Keep the Boot 39 provider at the same relative path under
`out/boot39-camera/` for rollback with the same command. No image or HAL
rebuild is required for this change.

Check that the decoded guest log loses the Back copy error and repeated
-12787 graph commits. Confirm `camera: mode 5 -> starting role 1`,
`hal: opening cam 0`, `role 1 streaming` and visible rear preview.
Switch front and back, exercise ultrawide and both tele roles, and
verify a saved still in Photos. Further graph or capture failures after
the stream lookup require separate checks.

Boot 47 used the provider installed on Boot 40. The previous secondary
stream lookup no longer blocked graph construction. Eight attempts ended
with a missing input to a still image sink. The helper opened the front
stream, while rear startup failed before any rear request reached the HAL.
