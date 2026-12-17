# Metal wallpaper and shared IOSurface views

## Galaxy S24 Ultra, Boot 38, 2026-12-14

The pre-fix captures in `out/session-logs/2026-12-14/boot38/` cover the wallpaper picker and unlock.
In `metal-wallpaper.log`, lines 389–402 show six XB24 imports. At 326149.155 the framebuffer
reported BGRA and 25,825 successful GPU presents out of 25,825 attempts. The final dump lists
four MercuryPosterEx clients (6, 15, 25 and 27), 35 blocks in place and 109 downloads.

Both captures include the same nine MercuryPosterExtension fault records at PC `0x2484380cc`
between 326135.861 and 326149.343. These are guest faults. The logs do not identify the
views used for each poster or establish why the live wallpaper changed color.

## Reims changes in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

[Overlay 0014](../../runtime/ikernel-gpuhost/patches/reims-vgpu/0014-retain-iosurface-writers-across-image-moves.patch)
applies to the native Reims surface cache.

- **Write tracking.** A deferred IOSurface can move onto its pages and later move to a private
  GPU image when a reader needs another usage. The original writer still named the intermediate
  cache entry after that second move. Reims now redirects every inherited reference on each move,
  so writes through the original texture mark the current image dirty for the next CPU lock.
- **Color views.** A read-only RGBA request could replace a BGRA writer's storage descriptor
  with a plain RGBA descriptor. This could prevent the copy and send the reader to a separate
  buffer. Reims now widens the image using the existing format and storage requirements, carries
  forward the formats and usages of promoted views, and gives each reader its requested view.
  The existing GPU copy preserves the bytes and guest resource indices. Queue priorities, poster
  pacing, Metal capabilities and scanout formats are unchanged.

## Validation

Host-tested only, **not booted**. Two regression cases failed on the pinned stack before the
fix. The tests cover a write and download after two moves, BGRA/RGBA views in both directions,
a render target with a read-only view and the requirements carried through a promotion.
The isolated Reims surface suite passed 383 tests. Four measurement tests were ignored.
Reims tests that install a process-wide logger or check global counters need separate processes.

Run the focused tests from a scratch copy of the patched `reims-vgpu` source with its patched
`metal2vulkan` sibling using the pinned Rust nightly.

```sh
cargo test --offline --no-default-features --features testkit -p reims-vgpu --lib -- \
  a_surface_writer_ a_promotion_keeps_the_views_needed_for_a_later_move_in_place
```

For the next A/B boot, build `oneios-tool build ikernel gpu --gpu-parts lib` from the repository
root. Stage the matching `gpu/lib/libreims_vgpu.so` and `gpu/bin/reims-vgpu-compile` in the
native runtime under `lib/` and `bin/`. Keep the previous pair for rollback. No guest bundle or
image change is required for this overlay.

Repeat the same wallpaper edit, cancel, apply, lock and unlock. Verify visually that the preview
stays selected, updates do not flash black and the blue wallpaper stays blue. Compare
`guest fault` lines for MercuryPosterExtension, `gpu-host: surfaces:`, `framebuffer:` failed
presents, `the scanout:` dropped frames, and `frame:`, `touch:` and `thermal:` across boots.
Successful presents alone cannot establish correct poster content.
