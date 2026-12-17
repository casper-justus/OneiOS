# Native VideoToolbox streaming for AirPlay

## Evidence and scope

The S24 Ultra capture `out/session-logs/2026-12-14/boot36/after-return.log`
lines 796–797 shows HEVC 96×96 and the helper warm-up. Line 1235 shows
`kern.hv_vmm_present -> 0 (/usr/libexec/airplayd)`. The capture has no
mirror-sized encode session. It cannot establish which properties AirPlay
will request or why mirroring did not start.

[Batch 12](https://github.com/akshaynexus/OneiOS/commit/0cc96d48) added
streaming controls to the shared MediaCodec helper. Native iKernel already
had an OCDC v1 transport for them. It advertised only the hardware boolean,
acknowledged property sets without storing them, opened the helper at
`esta`, and requested sync only for tiles.

## Changes in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

- **Configuration.** The guest implements the encoder property dictionary
  and readback from [hosted edit 13](https://github.com/akshaynexus/OneiOS/blob/778b3a5a/kernel/patches/oneios-hosted/codec/OneiOSCodecProps.h)
  and its [24B156 message handling](https://github.com/akshaynexus/OneiOS/blob/b7b7d65e/tools/oneios-tool/crates/oneios-kernel/src/staged/codec_props.rs).
  `esup` lists the controls. `eset` reads `,key` and `,val`, `emul` reads
  `,pro`, and `ecop` returns the stored value or hosted default.
  `esta` still sends `Epba`. The first frame opens the helper with the actual
  surface depth and the properties received by then. A refused open is
  remembered until the next start.
- **Rates.** Constant bitrate takes precedence over average bitrate.
  The tightest positive byte/time pair in `DataRateLimits` caps either.
  Expected fps rounds to at most 240. The smaller positive keyframe
  interval in frames or seconds wins, using 30 fps when unset. Disabling
  temporal compression requests all-intra. Only a changed positive
  bitrate goes to a running session, ordered before its next frame.
  Mode, fps and GOP apply at open. MediaCodec retains its own bounds,
  whole-second interval rounding and vendor fallback. Profile, entropy,
  speed, power and real-time properties are hints. Frame reordering
  reads false. HEIC tiles keep the all-intra still settings. Both Main10
  and the helper's 10-to-8-bit fallback take packed P010 input.
- **Sync and delivery.** The pinned Reims [wire names](https://github.com/steelbrain/reims-vgpu/blob/3c238910546502c46dae06ccaaacdd9289b8034b/crates/reims-vgpu-video/src/paravirt/names.rs)
  and [encoder](https://github.com/steelbrain/reims-vgpu/blob/3c238910546502c46dae06ccaaacdd9289b8034b/crates/reims-vgpu-video/src/paravirt/encoder.rs)
  identify `efrm`'s `,fpr` dictionary and `EncoderForceKeyframe` boolean.
  The first feed, an explicit request and recovery after delivery failure
  request sync. Output sync metadata still follows the coded packet.
  A refused format description returns its error with no sample.
  Encoder backend errors use `-12912`. An outstanding drain waits for EOS
  or reports failure. The helper protocol cannot confirm that a vendor
  honored a sync or bitrate request.
- **Scope.** No changes to discovery, VMM reporting, authentication,
  protected content, decoding, or the parallel surface conversion path.

## Validation on 2026-12-14

Host-tested only, **not booted**. In the shared worktree these commands
passed. The renderer path points to the enclosing checkout.

```sh
(cd runtime/ikernel && cargo test --locked)
(cd runtime/ikernel && cargo check --locked --target aarch64-linux-android)
export VIRGL="$(realpath ../../external/virglrenderer)"
(cd runtime && cargo test --locked -p xnuhost --lib ikernel_host::codec_link)
(cd runtime && cargo test --locked -p oneencoder)
(cd runtime && cargo check --locked --target aarch64-linux-android -p xnuhost -p oneencoder)
```

The 259 iKernel tests include the synthetic AVC stream, property parsing,
format refusal, recovery, failed drain and a P010 HEVC tile. All 11 host
link tests and 60 shared encoder tests passed. Library Clippy passed with
warnings. Including xnuhost tests in Clippy hits an unrelated redundant
comparison in `ikernel_host/touch.rs` at line 910.

## Phone proof still needed

Stage the rebuilt native runtime with matching `bin/ikernel`,
`bin/xnuhost` and `bin/oneios-encoder`. No guest image change is required.
Start Screen Mirroring to a real receiver with unprotected content, move
through several screens, stop, reconnect, and verify the return to One UI.
Collect the host and guest logs for the same session.

- Look for `codec: session N open: encode` at the negotiated dimensions
  and `requested ... bps=... fps=... gop=...`. Zero rates or `None`
  mean helper defaults.
- Compare `closed: encode ... fed ..., coded ..., sync requests ..., bitrate changes ...`
  with `ikernel: codec: encode session N closed: delivered ..., IDR ..., failed ...`.
  Coded packets can include parameter sets. Delivered counts guest-acknowledged
  samples. IDR counts acknowledged H.264 type 5 or HEVC type 19/20 pictures.
  Expect sustained delivery, at least one IDR, and zero failures.
- Verify moving video and recovery on the receiver. A warm-up, an open
  session, or a sync request alone cannot prove playback.
