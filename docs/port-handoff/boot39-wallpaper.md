# Boot 39 wallpaper preview and media wake

Galaxy S24 Ultra, 2026-12-14, [PR 275](https://github.com/akshaynexus/OneiOS/pull/275).
Boot 39 ran with the [image writer retry](https://github.com/akshaynexus/OneiOS/commit/0dafc86e8c94c237378e8fc9a20c5a41994be334)
and [IOSurface writer tracking](https://github.com/akshaynexus/OneiOS/commit/8475974e40d371c4af6341de9742409758bf58b5).
The [Reims 0015 change](../../runtime/ikernel-gpuhost/patches/reims-vgpu/0015-ios-accept-copyable-linear-texture-rows.patch)
is host-tested, **not booted**.

## What the captures show

Local logs are under `out/session-logs/2026-12-14/boot39/`. The host captures overlap.

- **Control Center.** The ten visible 50 ms present warnings in `wallpaper-island.log`
  fall between 328222.344 and 328229.137. The host logs the first ten and every 256th
  timeout. Silence later cannot exclude more timeouts.
- **Add Wallpaper.** In the likely preview window (328380–328500), `island-diag.log`
  records heavy thermal pressure at 328447.437. Around 328458.5, PosterBoard and
  BackBoard both report a 27 ms p99 delay from GPU completion to delivery, an upper bound.
  At 328459.678 the panel received all 12 requested frames in 1.12 seconds with zero
  drops and zero waits for release. BackBoard recorded 111.1 ms of GPU work over 1.2 seconds.
  That sample shows few new presents reaching scanout.
- **CoreAnimation.** The full `ios-fail/signals.tsv` contains 1,245 BackBoard errors
  (`nil linear texture from buffer`, PID 38, 13:43:29–13:45:46) and one from another process.
  The earlier `ios-fail/early.txt` has 224 more BackBoard records. Multiple errors can
  share a frame. These timestamps use a separate clock from the host counters.
- **Media wake.** In `blur-playback.log` the VP9 session closes at 328981.195 with
  1,541 pictures and zero drops. In `blur-diag.log`, after the power key at 328983.329,
  scanout reports 121 of 121 presents with zero drops and zero waits in 1.01 seconds
  at 329005.348. BackBoard and MediaRemoteUI report 121 and 120 completions in the
  following samples. These counters cannot establish what the frames contained or link
  the black/blur alternation to the picker errors.

## Why a legal image could disappear

Both Reims buffer texture selectors called `rgfxAtLinearAlignment` before serializing
the request. They returned nil if either the offset or row pitch missed the Vulkan
device's preferred alignment. A 66 × 66 one-byte image needs 65 rows at a pitch of
96 bytes plus 66 bytes, or 6,306 bytes. It fits in the recorded 16 KiB buffer even
though the pitch misses the 64-byte alignment for this format.

The new iOS fallback accepts a 16-byte aligned offset and pitch for an uncompressed
2D color image with one level, sample and slice. It checks the row width and the
end of the final texel against the buffer length with wide arithmetic. The guest
keeps the original offset, pitch and image span. The host already passes these
layouts to Metal2Vulkan's `Buffer::new_texture`, which uses the buffer in place when
possible and otherwise copies texels on the GPU. Alignment queries, direct placement,
Metal capabilities, scheduling and release waits are unchanged.

## Host checks

- Replayed the 1,470 recorded layouts using representative color formats. The logs omit
  pixel format, so bytes per texel were inferred from the final row. Every offset and
  pitch was a multiple of 16. None met both alignment checks at Turnip's ordinary linear
  pitch alignment of 64 texels. All passed the fallback at their actual lengths and
  at the last texel, and all failed with the last byte removed.
- Applied 0015 to a scratch copy of the pinned source through 0014 and compiled
  `RgfxBuffer.mm` for arm64e with the bundle's SDK flags. The portable cases below
  also cover short rows, misalignment, overflow, arrays and compressed formats.
- The GPU host workspace passed 71 tests. Metal2Vulkan passed 16 buffer texture tests
  on Mesa lavapipe without the optional Khronos validation layer. A separate scratch
  test blitted two distinct patterns in both directions for 23 × 23 RG8, 66 × 66 R8,
  288 × 64 R8 at offset 64, 194 × 237 BGRA8 and 204 × 204 RGBA16Float. Every readback
  matched and writeback preserved padding. The first used direct placement on lavapipe,
  the other four exercised GPU copy commands. This tests correctness on the CPU Vulkan
  driver and provides no Adreno timing measurement.

Run the portable regression and the two suites from the repository root with the patched sources.

```sh
scratch=$(mktemp -d "$PWD/out/linear-test.XXXXXX")
export CARGO_TARGET_DIR="$scratch/target"
rvg=out/ikernel-cache/gpu/src/reims-vgpu
clang++ -std=c++17 -Wall -Wextra -Werror -I "$rvg/guest/bundle/src" \
  -I "$rvg/guest/bundle/tests" -I "$rvg/crates/reims-vgpu-graphics/include" \
  -x c++ - -o "$scratch/layout" <<'EOF'
#include <cassert>
#define CHECK assert
#include "rgfx_linear_layout_tests.hpp"
int main() { rgfxTestLinearLayouts(); }
EOF
"$scratch/layout"
(cd runtime/ikernel-gpuhost && cargo fmt --all --check && cargo test --locked --offline --workspace)
(cd out/ikernel-cache/gpu/src/metal2vulkan &&
  VK_DRIVER_FILES=/usr/share/vulkan/icd.d/lvp_icd.json METAL2VULKAN_TEST_UNVALIDATED=1 \
  RUSTFLAGS='--cfg m2v_cpu_icd' RUSTC_WRAPPER='' cargo +nightly-2026-11-03 test \
  --locked --offline -p metal2vulkan-runtime --lib -- tests::over:: tests::over_causes:: \
  tests::copy_over:: --test-threads=1)
```

## Phone verification

Run `oneios-tool build ikernel gpu --gpu-parts bundle` and stage the signed
`out/ikernel/guest/System/Library/Extensions/reims-graphics.bundle/` under
`lib/guest/reims-graphics.bundle/` in the matching runtime, including `Info.plist` and
`wire-version-3`. Use `oneios-tool phone stage runtime-asis DIR`. Keep the previous
bundle for rollback. This change requires no Android library or image rebuild.

Repeat Add Wallpaper, edit, cancel and apply. Check whether the preview keeps the selected
poster and whether the repeated CoreAnimation errors disappear without new host texture
refusals. Separately lock and wake during playback and check the blur and artwork visually.
Compare `delivery`, `the scanout:`, `framebuffer:`, `frame:`, `touch:`, `thermal:` and
MercuryPosterExtension guest faults over the same actions. Record any remaining preview
reset or flashing independently of successful presents.
