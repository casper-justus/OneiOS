# Native display pacing and AOD boosts on the S24 Ultra

## Boot 38 baseline, 2026-12-14

These are pre-change observations from `out/session-logs/2026-12-14/boot38/`
on the SM-S928B running native iKernel. The change belongs to
[PR 275](https://github.com/akshaynexus/OneiOS/pull/275).

* `unlocked.txt` measured 2,884 submissions in 27.98 s (103.07 FPS).
  The lowest window ended at 325902.800 with 48 presents requested and
  48 sent in 1.29 s. The nearby backboardd sample at 325902.509 recorded
  53.6 ms of GPU work over 1.1 s and a maximum delivery delay of 1 ms.
  `second.txt` measured 3,423 in 29.10 s (117.63 FPS). Neither drag
  logged a drop, release wait or present warning over 50 ms.
* In `while-building.log` five present warnings at 325964.866–325965.442
  followed the lock key. The 325965.652 dump showed a render pipeline
  creation (command 525) awaiting its reply. Four more warnings at
  326039.111–326039.339 coincided with poster activity. At 326039.499
  backboardd had used 670 ms of GPU time in one second and scanout
  delivered all 39 requested presents. These windows warrant looking
  upstream of KMS. They do not establish the cause of any individual stall.
* `diag-wallpaper.txt` reported 119.2 controller FPS and 1,201 flips
  in the ten-second window ending at 326225.538. Neither figure proves
  every wallpaper operation used the GPU or every frame met its deadline.
* `active-procs.txt` and `locked-procs.txt` counted 2,959 and 3,251
  session threads. At 326683.950 a wake key preceded a 496-thread
  clamp readback at 326684.016 by 66 ms. The old watchdog did its
  entire thread walk before checking and applying the GPU floor.
  The interval includes scheduling and other work.

## Repeated holds after lock

The panel entered AOD at 326383.780. From 326555 to 326682 the log shows
27 hold releases, two single-frame minute updates (326604.401 and
326664.421) and no power key. Bursts 13 and 27 applied 501 and 500 thread
clamps. The old bridge treated AOD as active for all contacts. A touch or
pen report could therefore start a 1,200 ms hold and a new thread walk
even when iOS stayed dim. The log cannot distinguish finger from pen.
Unchanged floor targets already skip duplicate writes. At 326517.286,
before these bursts, host CPU was already 204% of 800 and xnuhost 4%.
The bursts account for only part of the idle work.

The native bridge now preserves all three IDPW modes. AOD keeps scanout
live. While either the brightness socket or IDPW reports AOD, contacts
still reach iOS but cannot start or extend a hold. Delivered power keys,
accepted double taps and actual animation retain their paths. A transition
to On also covers an iOS-accepted wake without a hardware key. If the key
already armed the watchdog, On renews the hold without a second
`touch_wake` write (99 ms apart at 325967.942 and 325968.041).
The watchdog now checks thermal limits and updates or restores the GPU
floor before changing CPU clamps. Hold policy, thermal thresholds,
presentation waits and render quality are unchanged.

## Validation

From `runtime/`, with `VIRGL` pointing to the main checkout's
`external/virglrenderer`, run the following checks.

```sh
cargo test --locked -p xnuhost --lib
cargo check --locked -p xnuhost --target aarch64-linux-android --bin xnuhost
cargo fmt --all --check
```

The xnuhost suite passed 625 tests with 3 ignored. The Android target
check and formatting passed. The host tests cover both orders of the panel and brightness notifications,
the simulated PMIC key down/up pair with IDPW on either side of the key
callback, double tap, live AOD animation, guest wake, restoration and GPU
floor ordering. Strict Clippy on all xnuhost targets still reports existing
findings, including the display hook and mock scheduler type signatures.

Phone validation pending. Stage the updated `bin/xnuhost` in the native
runtime. This change needs no new GPU host, guest files or settings.
Repeat `oneios-tool phone ikernel bench --seconds 30 --save drag.log`,
then `oneios-tool phone inject power` and compare at least two minute
ticks after `panel power aod`. Check that non-waking contacts no longer
produce repeated `ui uclamp: burst` and `gpu boost: hold released` lines.
Check key and tap wake for `panel power on`, resumed flips and the return
to the original floor at idle. Compare `thermal: 30 s`, requested versus
sent frames, release waits and all late-present warnings across runs.
