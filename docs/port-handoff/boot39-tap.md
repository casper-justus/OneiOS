# Native double-tap wake on the Galaxy S24 Ultra

[PR 275](https://github.com/akshaynexus/OneiOS/pull/275) covers the native
iKernel runtime. This change is host-tested only.

## Boot 39 baseline, 2026-12-14

In `out/session-logs/2026-12-14/boot39/aod-live.log`, the SM-S928 opened
`sec_touchscreen` on event7 with both axes at 0..4095 and advertised
`KEY_WAKEUP` at 328121.687. At 329667.386 the brightness bridge entered
AOD with the touch IC awake. IDPW followed at 329667.387 with 1 Hz.
The GPU hold expired at 329669.964. Neither this log nor `wifi-late.log`
records a forwarded firmware wake gesture. The logs do not record raw
finger coordinates or establish which contacts the controller reported.

The side button did reach iOS. In `wifi-late.log` a linked power down at
329453.455 was followed by panel On at 329453.622. In `aod-live.log` the
same sequence took 182 ms at 329688.246. Both resumed at 120 Hz.

## Changes

* **Wake input.** [75bf48f7](https://github.com/akshaynexus/OneiOS/commit/75bf48f7fcc88481ddd041bd906380c94eb5e858)
  stopped incidental AOD contacts from renewing the GPU hold. It left
  recognition to the firmware key or iOS. With the controller awake in AOD,
  the reader can receive normal touch slots instead of a low-power wake key.
  The native SM-S928 reader now also recognizes two nearby single-finger taps
  on the selected `sec_touchscreen` advertising `KEY_WAKEUP`. Each tap lasts
  15–220 ms with 30–350 ms between the first lift and second press.
  It rejects drags, simultaneous fingers, slot replacements, dropped reports
  and failed writes. These thresholds still need physical testing.
* **Power and delivery.** Either power channel can announce AOD first.
  Explicit Off excludes raw recognition. All touch frames still go to iOS.
  After the second lift the reader checks for AOD again, then sends one
  Consumer/Power down and up pair over the existing panel link. The firmware
  key still works from Off or AOD. Successful wake requests share 800 ms of
  debounce. A failed send cannot consume debounce or request a boost.
  Only iOS changes display power. Idle contacts keep the GPU floor unchanged,
  and the physical side keys remain shared with One UI. The existing
  `touch-wake-gesture=0` or `ONEIOS_TOUCH_WAKE_GESTURE=0` disables both paths.
* **Host tests.** The [scanout test fix](https://github.com/akshaynexus/OneiOS/commit/8ed58f1deb9b042d9f4557dab5922c7b1fbcde9f)
  waits for the fake backend to confirm framebuffer destruction after the
  release packet. The receiver sends that packet before retiring the buffer.
  The touch suite now checks the exact minimum distance for zero-distance
  pen hover, removing a redundant comparison flagged by Clippy.

## Validation

From `runtime/`, set `VIRGL` to the main checkout's `external/virglrenderer`.

```sh
cargo test --locked -p xnuhost --lib
cargo clippy --locked -p xnuhost --lib --tests --no-deps --message-format=short
cargo check --locked -p xnuhost --target aarch64-linux-android --bin xnuhost
CARGO_TARGET_DIR=target/android-static cargo build --locked --release --target aarch64-linux-android \
  --config 'target.aarch64-linux-android.rustflags=["-C","target-feature=+crt-static"]' -p xnuhost --bin xnuhost
cargo fmt --all --check
```

628 host tests passed and 3 were ignored. The Android check, static release
link and formatting passed. Clippy completed with existing warnings, including
two complex type signatures in the GPU boost code.

**Not booted.** For this input fix stage the updated native runtime's
`bin/xnuhost` with `oneios-tool phone stage runtime-asis DIR`. No guest or
image changes are required for the reader. After `panel power aod (dimmed)`
and `gpu boost: hold released`, try one tap, a drag and then a double tap.
Look for one `native touchscreen wake gesture (AOD double tap)` or
`(KEY_WAKEUP)` with `linked=true`, followed by iOS `panel power on, refresh
120 Hz` and resumed flips. A linked write alone does not prove wake.
Check that ordinary AOD contacts cause no new `ui uclamp: burst`, double
tapping while active does not lock, and firmware wake from full Off, the
side key and return to One UI still work. Compare `thermal: 30 s` and the
restored GPU floor after idle.
