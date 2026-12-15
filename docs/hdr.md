# Native HDR presentation

**Host-tested only, not booted.** `engine=ikernel` keeps the existing SDR path by default.
Boot 22 on SM-S928 showed `HELLO 1440x3120 fourcc AB24` and `fourcc XB24 modifier 0x0000000000000000`
on import. Boot 23 also used XB24. Neither log establishes HDR output on the Galaxy S24 Ultra.

## What qualifies

Set `ikernel-hdr=1` in the session's `xnuhost.conf` for an opt-in test. All gates must pass.

1. The selected DRM connector must expose a checksummed EDID with digital depth of at least 10 bits
   or HDMI 30-bit deep color, CTA BT.2020 RGB and YCC, static metadata type 1, and PQ or HLG.
   The atomic connector must offer `Colorspace=BT2020_RGB`, `max bpc` supporting 10 and an initially
   empty `HDR_OUTPUT_METADATA`. A connector already set to BT.2020 RGB is left alone. Every active
   plane must offer AB30 and the target must have a completion fence.
2. The direct window allocates a disposable gralloc RGB10A2 buffer. xnuhost imports it and checks
   the active planes with KMS `TEST_ONLY` for SDR and each candidate transfer. It removes this
   framebuffer without scanning it out. A failed check, timeout, missing renderer callback or
   missing Vulkan format leaves the ordinary SDR swapchain available.
3. The renderer needs the patched `libreims_vgpu.so` and an Android Vulkan surface offering
   `A2B10G10R10_UNORM_PACK32` with `SRGB_NONLINEAR`. This is a raw UNORM attachment on a private
   ANativeWindow. Android's compositor never sees it. KMS handles color signaling per frame.
   [Android Vulkan swapchain implementation](https://android.googlesource.com/platform/frameworks/native/+/refs/heads/main/vulkan/libvulkan/swapchain.cpp)
4. The **final compositor swap** must be a non-planar, zero-offset `l10r` or `RGhA` RGB surface
   with explicit BT.2020 primaries and PQ or HLG transfer. iKernel snapshots the two bulk attachment
   bytes (59 and 60) under the selector 27 / trap 9 lock when holding the swap. This path interprets
   them as CICP pairs 9/16 or 9/18. Whether stock backboardd supplies these pairs on its final
   surface is **unverified**. A Main10 source, YCbCr matrix, XR surface, untagged FP16 or ordinary
   8-bit framebuffer cannot select HDR.
5. The fourth `kPresent` scalar and Android `RgfxPresentSurface.flags` carry 2 for PQ or 4 for HLG.
   SDR uses the existing three scalars. Reims keeps the tag on the exact texture hold it samples,
   restricted to RGB10A2Unorm, BGR10A2Unorm or RGBA16Float. Color-stage processing, a host cursor or
   overlay suppresses the tag. The callback scopes it to the synchronous Vulkan present on the render
   thread. The [scanout protocol](../runtime/ikernel-gpuhost/PROTOCOL.md) associates it with the
   AB30 frame and acquire fence through mailbox replacement and busy retries.

## Panel transitions and limits

A transfer change commits the frame, BT.2020 RGB, 10 bpc limit and the Linux HDR metadata blob
together. Unspecified mastering and content light fields remain zero. The first SDR frame or black
lock/teardown frame restores the previous connector values. xnuhost retries restoration before giving
up DRM master if color remains active. Steady-state flips stay nonblocking. No CPU pixel conversion,
backlight override, thermal change, Android HDR advertisement or guest XR capability change is involved.
See the [Linux DRM connector documentation](https://docs.kernel.org/gpu/drm-kms.html#standard-connector-properties).

An internal DSI panel with only vendor SDE/DSPP controls or no usable EDID stays on SDR. A standard
connector property or a successful atomic commit alone cannot establish actual link precision or
panel luminance. Samsung-specific color pipelines remain unverified. There is no new tone mapping,
mixed SDR/HDR composition, generation of missing guest signals, dynamic HDR metadata or Dolby Vision.
The AImageReader fallback and the hosted XNU display are unchanged. A rejected live HDR commit
releases the frame with its fence and withdraws that transfer for the connection. Subsequent frames
with that unsupported tag are dropped. Return to SDR content or restart with `ikernel-hdr=0` to roll back.

## Build and verification

Build the native pieces together with `oneios-tool build ikernel rust gpuhost gpu --gpu-parts lib`.
Use the normal [native runtime staging procedure](building.md) with the updated `xnuhost`,
`ikernel`, `ikernel-gpuhost` and `libreims_vgpu.so`. No Apple image or kernel rebuild is needed.

Host checks cover attachment filtering, socket negotiation and fence ownership, KMS array construction
for split planes and both fence placements, invalid EDID, mailbox replacement, failed flips and SDR
restoration. The Android ARM64 native binaries and GPU library built and xnuhost passed Android cargo check.

For phone validation compare SDR, known PQ and HLG clips, and SDR again, including lock, wake and
return to One UI. Check `frame:`, `touch:` and `thermal:` against the SDR baseline.

- `display: KMS HDR connector=... AB30 transfer mask=...` and `AB30 KMS TEST_ONLY transfer mask=...`
  must cover the target (0x2 PQ, 0x4 HLG, 0x6 both). Zero means no support at that step.
- Check `fourcc AB30` on actual imports followed by `KMS color committed fb=... transfer=BT2020 PQ`
  or `BT2020 HLG` at the corresponding content boundary and `transfer=SDR restored` on exit.
- Confirm connector readback and reference-pattern color and luminance on the panel. A 10-bit
  buffer without the transition and physical verification remains unproven.
