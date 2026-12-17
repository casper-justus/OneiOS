# Native iOS runtime: Rust ikernel

## Goal and licensing decision

The target is a Rust implementation of ikernel as the primary iOS runtime.
It replaces the hosted Apple XNU execution core; it does not replace working
OneiOS drivers or the One UI recovery path. During migration, the existing
hosted build remains unchanged. It is removed only after the replacement is
phone-validated with the required hardware features and safe return.

The original [Rust port baseline](https://github.com/tiann/iDroid/tree/23408440acd7d2b1155d2ba399cb14f0999a1724)
predates the [current guest build pin](https://github.com/tiann/iDroid/tree/3bf37771725bf09e4e95c1e4a2e5e5575ac6e889).
The GPL-3.0 submodule and the Rust guest builder both use `3bf37771`.
The upstream C++ runtime provides a comparison target. A Rust
translation or other derivative of that implementation belongs in a
separately licensed GPL project and runs as an independent executable.
The MIT OneiOS tree contains its own driver code, supervision, and the bridge
protocol; it does not link iDroid or the derivative into an MIT executable.
A submodule or a process boundary alone does not settle distribution terms.
Before distributing a combined build, verify the licensing arrangement and
provide the applicable corresponding source, notices, and build materials.

The reference checkout is explicit: `git submodule update --init --checkout -- external/ikernel-oneios`.
Ordinary hosted builds do not need it. This change does not build, install,
boot, or ship the submodule, or change the default runtime.

## Timer and message costs

The native kqueue timer thread tracks armed deadlines in a bitmap under
the existing event lock. It skips unrelated knotes, walks full words in
slot order and retains disabled timers so they accumulate missed ticks.
One-shot expiry, deletion and child reset clear membership. Mach message
bodies of 1–24 bytes now use space inside the same 128-byte arena class,
avoiding a second allocation and free. The layout is private to a fresh
iKernel session. Neither change requires an image rebuild.

The framebuffer swap resolver can encounter a release flag of `0x1`.
The IPC object and port-type lookups reject impossible name encodings
before locking the shared arena. Valid port names still take the normal
rights and dead-name checks.

Mach and kqueue timer helpers publish their next wake under the timer lock. A rearm at the same or a later deadline avoids a redundant futex wake. Earlier deadlines still wake the worker, and already-expired waits go directly to expiry processing.

Run the isolated deadline selection comparison on the host with
`cargo test --release --locked --manifest-path runtime/ikernel/Cargo.toml timer_scan_bench -- --ignored --nocapture`.
The median of seven 50,000-iteration batches on x86-64 with four future
timers in 256 occupied slots went from 174.8 to 10.3 ns per scan.
With all 256 timers armed it went from 339.8 to 194.1 ns. This excludes
registration, thread wakeups and delivery. The workload is synthetic.

## Code ownership after cutover

| Component | Owner |
|---|---|
| iOS process loading, Darwin ABI, Mach services, VM and threads | The separate Rust ikernel |
| Device-specific Android HAL and hardware access | Existing Rust code in `runtime/bridges/` and the hardware-facing pieces extracted from `xnuhost` |
| Session supervision, thermal guards and recovery to One UI | OneiOS, preserving `oneos/interface.md` |
| GPU command processing and display | Reuse Metal/Turnip and OneiOS's hardware path where compatible; verify ownership and synchronization before enabling direct scanout |

The driver service must not depend on a running XNU, guest vCPUs, or hosted
guest memory. Start with small, typed control messages and explicit resource
ownership. Keep privileged handles in the hardware service. Pass only
necessary bounded data or explicitly authorized buffer handles, not an arbitrary
syscall, device ioctl, or address-space proxy. Keep large buffers off the
control channel and preserve their lifetime through fence completion.

## Native iPhone storage reporting

The native Data volume is backed by the host filesystem at the guest's
`/private/var`, not the sparse `disks/disk0s1` used for the APFS disk facade.
The iKernel registry's Data volume (`disk0s1s2`) and guest filesystem
statistics use that same host capacity. One UI files, iOS files, and free space
share the backing filesystem; this is not an iOS-only storage quota.
System, Preboot and snapshot sizes are not rewritten by the Data sizing rule.
If the host capacity cannot be read, the runtime leaves the registry's
existing size hints alone rather than writing zero.

## First deliverable and cutover gates

1. Pin the upstream source and record this boundary. This commit is that
   step; there is no native launch command yet.
2. Give the Rust runtime a supervised, fail-closed startup with a versioned
   bridge handshake, then boot the latest supported iOS image (**iOS 27.2.1
   `24B156`**) to `launchd` on the designated S24 Ultra. No capability or
   existing security policy is silently disabled to make a boot succeed. Use
   OneiOS's Rust CLI (`oneios-tool build ikernel`) for build and staging.
3. Reuse bridges individually. Prove readiness, guest failure cleanup, uncapped
   on-demand memory (all available RAM with zero reserved RAM pool in `ikernel`
   mode), and the existing return to One UI before adding the next hardware
   capability. Validate permission and resource boundaries before giving the
   native backend access to real devices.
4. Compare hosted and Rust runs on the same hardware, image, resolution,
   refresh rate, workload, charging state, and matched temperatures. Count
   confirmed KMS flips, input response, app open and close timings, case and
   SoC temperatures, and resource pressure. Use the supplied 120 FPS and
   Wi-Fi targets as acceptance goals, not promises. Prove safe return both
   normally and after a runtime failure. Remove the hosted execution core
   only after the native runtime meets the cutover criteria; retain the
   hardware support code. Do not flip an existing device profile untested.

## Existing phone baseline

These are confirmed KMS presentations in the S24 Ultra app-cycle workload.
The percentile columns are the worst reported windows, not global percentiles.

| Run | KMS FPS | Worst-window p95 / p99 | Case / SoC peak |
|---|---:|---:|---:|
| ab-perf7-1 | 31.99 | 100.7 / 183.1 ms | 48.6 / 95.3 °C |
| ab-perf7-2 | 32.09 | 117.4 / 199.8 ms | 50.1 / 97.0 °C |
| ab-perf9-1 | 32.90 | 117.4 / 199.7 ms | 47.2 / 94.6 °C |

The `versions:` lines identify OneiOS 0.1.83 and **iOS 27.2.1 (24B156)** in all
three logs. Because `24B156` is the latest supported iOS build and the target
for the `ikernel` boot and A/B test, re-run a matched hosted/native pair on the
same `24B156` image under identical starting temperatures, charging state, and
workload before comparing results. The draft #274 public A/B (25.29 and 29.60
FPS) used different starting temperatures and is not a matched baseline. No
staged image or default profile changes follow from these historical numbers.

## Graphics first and the motion bridge

After a confined launchd boot, prioritize backboardd and SpringBoard with
GPU-accelerated composition, touch and display presentation. Compare the
existing Metal capabilities on Adreno 750 and target sustained confirmed
presentations at native 1440×3120 and 120 Hz. Record intervals against the
8.33 ms refresh period, missed refreshes, and the p95 and p99 frame times
during sustained motion. A compositor flush or panel mode alone cannot
establish graphical parity. Bring up other hardware services after this path.

The Qualcomm motion adapter owns the SSC source and drains one latest
sample per channel over a private stream. The GPL engine has a matching
snapshot client. Each frame preserves the physical units and the clock
domain. The host sensor worker stays independent of protocol I/O, and
hosted XNU continues to use its virtio input adapter.

## `xnuhost --mode ikernel`: supervisor, driver bridge, and zero-copy scanout

`xnuhost --mode ikernel` (`engine=ikernel` in `xnuhost.conf`, implemented in `runtime/xnuhost/src/ikernel_host/` and
`runtime/xnuhost/src/display.rs`, detailed in [booter.md](booter.md) 2.10) is the MIT host-side supervisor and hardware
driver bridge for the separate GPL `ikernel` and `ikernel-gpuhost` executables. Hosted XNU (`engine=xnu`) remains the
shipping default until phone validation passes.

### First switch and loader check

In [issue #299](https://github.com/akshaynexus/OneiOS/issues/299) the SM-S938B
passed the 0.1.84 image checks and started the GPU host. The first exec failed
on the missing `System/Cryptexes/OS/System/Library/Caches/com.apple.dyld`
directory under the native root. The launcher exited 134, the supervisor returned
4 and One UI recovered. The raw hosted volumes alone could pass preflight.

The [first switch](building.md#first-ikernel-switch-on-iphone182-24b156) now builds
the missing default root and its sibling disk in private staging. The loader's
`--check-root` follows guest paths for launchd, dyld and the shared cache. It checks
the arm64 Mach-O headers, cache mappings, and the presence and UUID of each
declared subcache without mapping the cache or starting launchd. A failed check
leaves any existing root intact. A successful install publishes the root last.

**Host validation only.** A Linux replay extracted the original 24B156 volumes,
checked the resulting root, rejected a missing `.01` subcache and accepted it
again after restoration. An upgrade replay installed all five bundled service files,
kept AirPlay preferences, the stock job backup and service overrides byte-identical,
and skipped reinstallation on the next check. The test substituted the disk signature for the
Android-only guest formatter. No S25 Ultra boot was performed. On the phone,
verify `iKernel root prepared` followed by a new `Preflight passed`, launchd
survival, first scanout and a successful return to One UI. The next switch
must reuse the root without extracting the image again.

### Full resources and bounded realtime

- **Full hardware resources (owner decision 2026-12-12):** before spawning any thread or child, `xnuhost` widens its
  CPU affinity mask to every online CPU from `/sys/devices/system/cpu/online` (respecting the session cgroup's cpuset;
  `xnuhost` never leaves its cgroup). There is no guest RAM block, no `mlock`, no prefault, no `memory.max` cap of
  OneiOS's, and no OneiOS CPU or GPU frequency ceiling. iOS processes allocate Linux RAM on demand just as a OneOS
  Android GSI does; the switch retains `ram-session-reserve` for the return path. Logged at start as
  `ikernel: cpus=N ram=all gpu=uncapped cpufreq=uncapped memory.max=none lock=off return-reserve=RMiB realtime=on|off`.
- **Bounded realtime (`ikernel_host/realtime.rs`):** threads that iOS itself marks realtime may enter `SCHED_FIFO`
  priorities `1..=40` under `RLIMIT_RTPRIO=40`, `RLIMIT_RTTIME` (200 ms soft / 1 s hard), and `RLIMIT_NICE=-8`, with
  `CAP_SYS_NICE` dropped before `exec`. Linux kernel RT throttling (`/proc/sys/kernel/sched_rt_runtime_us`) is read and
  never disabled or written; if the kernel has throttling off, the RT band is withheld. `xnuhost`'s main return-guard
  thread runs at `SCHED_FIFO` 50 (`SCHED_RESET_ON_FORK`) when the band is granted so stop signals preempt guest
  realtime work. `ikernel-realtime=0` disables the RT band cleanly.

### Process supervision and teardown (`run.rs`, `supervisor.rs`, `childlog.rs`)

- `xnuhost` becomes a child subreaper (`PR_SET_CHILD_SUBREAPER`), blocks `SIGTERM`/`SIGINT`/`SIGHUP`/`SIGQUIT`/`SIGCHLD`
  on a `signalfd`, and opens the DRM panel (`display::init`).
- Before starting `ikernel-gpuhost`, `xnuhost` starts its device readers, watches the scratch directory with `inotify`
  for `battery.sock` and `torch.sock`, and binds/listens on `@oneios-scanout`.
- `ikernel-gpuhost` is launched first (`--scanout @oneios-scanout --mode WxH @oneios-ikernel-gpu`); `xnuhost` waits on
  its log pipe for `gpu-host: listening on @oneios-ikernel-gpu` and checks the child is still running before spawning
  `ikernel`. An early exit, broken pipe, or 15-second deadline fails setup and runs session cleanup. Each
  child gets `PR_SET_PDEATHSIG(SIGKILL)` and a dedicated log reader thread (`childlog.rs`) that forwards output to
  `xnuhost.log` and connects host links on demand as `ikernel` announces them (no retry timer loops).
- During memory stalls, the Android GPU host can reclaim unused bionic pages even when shader compilation
  has finished. See [GPU host reclaim and import ownership](booter.md) for the thresholds.
  On 2026-12-15, [#314](https://github.com/akshaynexus/OneiOS/issues/314),
  [#316](https://github.com/akshaynexus/OneiOS/issues/316) and [#317](https://github.com/akshaynexus/OneiOS/issues/317)
  all showed jetsam followed by GPU host signal 9. The logs identify neither the sender nor a unique allocation site.
  The S24 Ultra ran the updated iKernel and GPU host for 248 seconds on 24B156 with native cellular on,
  logged `memory pressure: PSI reclaim armed` and 26,662 swaps, then returned to One UI in place on request.
  This run did not reach jetsam or exercise the pressure purge. The disconnect race is covered by
  `disconnected_surface_import_is_reclaimed_after_device_reply` in the GPU host suite.
- If the OS cannot start a worker for a new GPU client, gpu-host closes just that client socket and keeps accepting
  other clients. It logs the first failure in a streak. Existing render and display connections are not closed by
  this path. This handles thread-creation failure, not a driver allocation failure or a kernel OOM kill.
- On a stop signal (graceful `SIGTERM` to `launchd` for `return-graceful-ms`, or immediate on a second signal) or
  `launchd` exit, `xnuhost` stops all bridges and the scanout receiver, kills and reaps every descendant from `/proc`,
  and closes DRM (`DROP_MASTER`).

### Hardware adapters (`bridge.rs`, `panel.rs`, `touch.rs`, `sensors.rs`, `devices.rs`, `unixlink.rs`)

- **Panel fallback and power:** connects to `ikernel: panel link on ADDR`. `IDFB` RGBA frames are converted to B,G,R,X
  across a persistent worker strip pool (`strips.rs`, never single-threaded per frame) into `display::scanout_write`.
  `IDPW` drives `onebridges::brightness` (backlight and touch IC power, restored on exit).
- **Touch and side keys:** reads `/dev/input/event*` in one `poll` loop without `EVIOCGRAB` (side keys keep reaching
  One UI's return readers). Multitouch protocol B (`IDTM` + `IDTC`, resynced via `EVIOCGMTSLOTS` after `SYN_DROPPED`)
  and volume/power buttons (`IDKY`, no autorepeat; power key wakes the touch IC).
- **Motion sensors:** `onebridges::sensors` (SSC over QRTR), forwarding accelerometer, gyro, and magnetometer samples
  (`IDTM` + `IDSN`) only at the intervals iOS requests with `IDSR`. Orientation (`IDSN` sensor 5, UIDeviceOrientation
  1..6) is computed from gravity as iDroid does (60-degree hysteresis) and sent on change whenever iOS asks for it, even
  with DeviceMotion off, so rotation is immediate; DeviceMotion (`IDDM`) comes from a 6-DOF Mahony fusion of the
  accelerometer and gyroscope.
- **Battery and torch:** `inotify` on the scratch folder + shared `flock` on `PATH.lock` before `connect()`. Battery
  feeds `onebridges::battery` readings as `IDBT` immediately on connect and on change. Torch handles `IDTR` via
  `bin/oneios-camera`, answers `IDTS`, and turns the LED off on close.
- **Audio and volume.** The native `iDroidAudio.driver` advertises packed 48 kHz stereo S16LE for the speaker's
  virtual and physical formats. Each nonempty `WriteMix` sends four bytes per frame (left, right) unchanged to
  `/dev/idroid-audio`. The driver rejects a mismatched frame or packet stride.
  The 4,800-frame zero timestamp period describes the clock. Callback lengths can vary. Restarting speaker I/O
  gives CoreAudio a new clock seed. The driver retries an interrupted write once and never waits for queue space.
  Hostlink sends each TCP client the 16-byte `IDAU` header before the first available PCM block, even when the
  connection and PCM arrive together. It drops whole records if they end mid-frame, exceed 64 KiB or arrive
  with more than 200 ms of output pending. The stream has no per-block headers or timestamps.
  `xnuhost` forwards stereo samples unchanged at `IDVL` unity, scales lower volumes and duplicates mono
  for `bin/oneios-audio`.
  Boots 35 and 36 logged `ikernel: audio link: 48000 Hz, 2 channels, 16 bits` before these fixes. Boot 36's
  shared mixer reported 37 underruns, 2,848 frames dropped and `slips +14794/-815`. Host tests verified
  opposite-channel ramps byte for byte through the generated driver code and, separately, through real sockets
  on connect and reconnect. Playback quality remains unverified on the phone.
  Rebuild with `oneios-tool build ikernel rust guest --guest-parts audio`. While iOS is stopped, stage the
  rebuilt iKernel and install the driver with
  `oneios-tool phone ikernel sync-v54 --audio-driver out/ikernel/guest/Library/Audio/Plug-Ins/HAL/iDroidAudio.driver`.

### Lock-screen frame info on 24B156

Boot 23 recorded a backboardd assertion in `IOMFBFlipBook::swap_frame` at 305908.915
(`frame_info_enabled ()`). SpringBoard lost its remote render context at 305909.041.
The common PC `0x187eefa30` is libc abort. The shim had returned zero tags to selector 74.

The native shim enumerates `Presentation_time` on selector 74. Selector 72 registers a
type 3 callback and selector 73 selects its mask. Successful host or CPU front-buffer
updates report the swap ID and Mach time at handoff. This timestamp estimates presentation
and does not measure panel scanout. A pending local notification suppresses further sends
until the listener catches up. Type 5 VSync remains independent.

Host coverage uses `cd runtime/ikernel && cargo test -- --test-threads=1`. Not booted.
On the phone, check for backboardd setting notification port type 3 and calling selector
73 with type 3, then lock and unlock repeatedly. Verify the same backboardd and SpringBoard
processes survive, with renewed framebuffer swaps and no flipbook assertion.

### Native session clocks

The guest uses a shared ARM counter origin, distinct system and calendar
Mach clocks, and local TimeSync conversion services. See the
[clock handoff](port-handoff/boot42-clock.md) and
[stopped-root validation](port-handoff/clockcheck.md).

### Chrono startup on native 24B156 iPhones

S24 Ultra Boots 24, 25, 27 and 30 trapped in `chronod` during display discovery.
On Boot 30, ChronoKit's SwiftUI setup reached `UIScreen`, `CADisplay displays` and
QuartzCore's `query_displays` at 316761.945. The first Vulkan frame followed at
316763.452. QuartzCore gives the render server five seconds to answer. The
[stock launchd job](userland.md#chrono-startup-on-v54) already had `RunAtLoad` off.

With a GPU present, ikernel lets the first stock ChronoCore `chronod` child wait
up to 18 seconds after resume and before dyld entry. BackBoard's first
`SwapEnd` that starts its swap worker wakes the child through a process-shared
futex. Worker startup indicates that BackBoard has begun submitting swaps. The
wait does not require physical scanout. Earlier worker startup skips the wait,
and a timeout or interruption lets the child continue. Later launches skip it
even if the display never started. The worker signals once outside the frame loop.
Boot 34 exhausted the old three-second limit at 319500.086. Chrono aborted at
319509.350 and BackBoard first swapped at 319513.102, about 16 seconds after
Chrono launch. The longer ceiling covers this cold start while the existing
ready event releases the child immediately on a faster boot.

Host validation passed 243 tests with `cd runtime/ikernel && cargo test -- --test-threads=1`.
S24 Ultra Boot 31 ran the Android ARM64 build with the Mach handoff changes.
The log recorded `chronod startup: bounded fallback` at 317155.524 and the first
Vulkan frame at 317160.373. An earlier worker wake would log
`chronod startup: BackBoard swaps ready`. There was no display discovery abort.
GPU client snapshots at 317170.949 and 317222.625 showed unchanged host PIDs for
chronod, SpringBoard and backboardd across two power-key cycles. All five repaired
ClockPoster identifiers persisted. The panel returned from AOD to ON in 8 ms
and 2 ms respectively, so these cycles do not establish sustained AOD.
PassbookWidgetsExtension-iPhone still ended twice by host signal 9.

### Call services and BackBoard startup

On S24 Ultra Boot 36 (24B156), the first BackBoard process exited with host signal 6
at 322362.431. Its replacement started at 322372.469. At 322373.611, `callservicesd`
PID 67 aborted in QuartzCore's `query_displays`. CopresenceCore's
`CPSystemStateObserver` created a `CPDisplayCloneStateObserver` that asked for
`+[CADisplay mainDisplay]`. The swap worker released Chrono at 322373.971 and
Vulkan queued its first frame at 322373.978. The cause of BackBoard's exit is
separate from the client startup race.

On GPU-backed 24B156 iPhones, the first stock `callservicesd` child waits before
dyld entry for the same BackBoard worker as Chrono. Its independent 12-second
limit covers the observed 11.54 seconds from BackBoard exit to worker startup.
Each child wakes as soon as the worker starts. An earlier swap, an interruption
or a timeout lets the child proceed. Neither daemon waits on relaunch.
Launchd, BackBoard, CommCenter and its mobile helper start independently.

Host-tested with `cd runtime/ikernel && cargo test -- --test-threads=1` (252 passed)
and built with `oneios-tool build ikernel rust`. Not booted. Update only
`bin/ikernel`. On an early launch check for `callservicesd startup: BackBoard swaps ready`
alongside the Chrono wake, then verify the same call services process survives
first scanout. A timeout or interruption logs `callservicesd startup: bounded fallback`.
A launch after worker startup skips the wait and logs neither line.

### Always-On Display on existing V54 and V68 registries

On runtime updates, iKernel fills missing OLED, burn-in mitigation and always-on-time
properties on the existing `/product` node and missing `aot-mode` (13) and
`aot-linger-time-ms` (0) on `/product/iopm`. These match the fresh registry defaults
for iPhone18,2 and iPhone19,4. The repair is in memory and preserves explicit values,
including zero. It leaves SpringBoard preferences, host OLED detection, brightness
limits and thermal protection unchanged.

When QuartzCore requests normal panel power during active AOD, the iKernel bridge resolves
the effective mode before notifying the panel and brightness drivers. Both receive dimmed AOD
directly, avoiding an intervening 120 Hz request from the IOMFB handler.
IOMFB selector 12 accepts one scalar and rejects other scalar counts before changing panel
state. Host tests also cover waking directly from off into armed AOD, then waking normally
after a full power-off clears AOD.

Boot 23 reported a guest request for 1 Hz at 305908.671 and returned to 120 Hz at 305908.673, before
the lock crash. All seven `AOTEnable` entries in the pre-return log were followed by
`IOMFB.set_parameter(AOT) -> display power ON` within 3 ms. These transitions also
occurred at startup. The panel link's refresh field describes the guest's requested
cadence. The physical refresh, toggle persistence, and original registry properties remain unverified.

Boot 31 reproduced the same cancellation on both locks. In `proof.log`, iKernel
received `AOTEnable` at 317178.680 and 317202.912, then reported
`IOMFB.set_parameter(AOT) -> display power ON` at 317178.681 and 317202.914.
The two inputs shared a flag. In 24B156 QuartzCore, `IOMFBFlipBook` sets the service
property on entry or resume and clears it on exit or suspend. Selector 68 parameter
20 controls power saving separately. iKernel now keeps the service request active
across power-saving changes until the property clears or the display powers off.
Clients using only parameter 20 can still enter and leave AOD. The display constructor
sets and clears the property during initialization, so a short startup transition
remains expected.

Host validation passed 243 iKernel tests with the command above, including the
Boot 31 sequence and exact power frames through wake. From `runtime/`,
`cargo test -p onebridges --lib brightness:: -- --test-threads=1` passed 15 tests
and `cargo test -p xnuhost --lib ikernel_host:: -- --test-threads=1` passed 218.
On S24 Ultra Boot 32, the 1 Hz request remained active from 318062.265 to 318087.714,
when a power-key wake restored the 120 Hz request. GPU scanout recorded three frames in
22.29 seconds and KGSL returned to 231 MHz. Physical panel refresh remains unmeasured.
Boot 33 held the dimmed request for 84.736 seconds (318484.187 to 318568.923) until
power-key wake restored 120 Hz. Samsung reported a 1–120 Hz allowed range,
`vrr` of `120 1` and `alpm` of zero. The request alone cannot establish physical 1 Hz.
Verify that Always On Display in Settings > Display & Brightness retains both choices
after reopening, then lock with each choice. With AOD enabled and eligible, check for
sustained `panel power aod (dimmed), refresh 1 Hz` and the OLED dim cap until wake.
On wake, check for `AOTEnable -> display power ON` and the normal 120 Hz request.
Compare the panel driver's refresh and accepted flips when validating its physical rate.
With AOD disabled, check for panel off. Confirm lock and wake preserve both processes.

### Zero-copy DMA-BUF KMS scanout (`scanout_link.rs`, `display.rs`)

After Reims acknowledges a context close and drops its surface holds, the GPU host makes the
context slots and resource IDs available to other clients before clearing the detached pages.
Blocks only return to the shared allocator after clearing, and failed closes still quarantine
their resources. The host regression pauses page reclamation and opens another GPU client with
the released slots and IDs. The change has not been measured against app-open frame times on a
phone. [iDroid context reclamation fix](https://github.com/tiann/iDroid/pull/1188)

The GPU host's frames bypass the CPU completely via the protocol in
[runtime/ikernel-gpuhost/PROTOCOL.md](../runtime/ikernel-gpuhost/PROTOCOL.md):

- `xnuhost` listens on `@oneios-scanout` (`AF_UNIX`, `SOCK_SEQPACKET`, 64-byte little-endian packets, at most one fd
  via `SCM_RIGHTS`), accepting one GPU host connection at a time and refusing a second concurrent connection.
- On `HELLO` (`OSHL`), `xnuhost` replies `READY` (`OSRD`) with `SHOWING` and the panel's `refresh_mhz`.
- On `BUFFER` (`OSBF`) with a gralloc dma-buf fd, `display::import_dma_buf` calls `DRM_IOCTL_PRIME_FD_TO_HANDLE` and
  `DRM_IOCTL_MODE_ADDFB2` (passing `DRM_MODE_FB_MODIFIERS` when non-linear, with `ABGR8888 -> XBGR8888` fallback),
  logs the modifier, and caches the framebuffer by 64-bit buffer id. Unimportable buffers are logged once and answered
  with immediate `RELEASED` for their frames.
- On `FRAME` (`OSFR`) with an optional acquire `sync_file` fd, `display::flip_dma_buf` submits a non-blocking atomic
  KMS commit with plane `IN_FENCE_FD` (on both primary and Qualcomm dual-SSPP split planes when active) and CRTC/
  connector out-fence (`output_fence`, `RETIRE_FENCE`, or `OUT_FENCE_PTR`). The acquire fence is closed after the
  commit; the display engine waits on it, never the CPU.
- As soon as a replacing commit is accepted, `xnuhost` sends `RELEASED` (`OSRL`) for the previous on-screen frame
  carrying the replacing commit's out-fence. On `EBUSY`, a newer `FRAME` skips the pending one (mailbox) and releases
  the skipped frame immediately with its own acquire fence; the receiver polls the last out-fence to retry without
  sleeping.
- On `FORGET` (`OSFG`), disconnect, or session stop, `xnuhost` sends `READY` without `SHOWING` (on stop), releases held
  frames, restores the dumb framebuffer on the CRTC, and destroys imported framebuffers (`RMFB` + `GEM_CLOSE` + closing
  dma-buf fds) once off screen.

## Earlier standalone `runtime/native/` crates

`runtime/native/bridge` (`ONRT` wire v1), `runtime/native/memory`, and `runtime/native/display` remain in the tree as
the earlier standalone protocol/policy crates written before `xnuhost --mode ikernel` was wired directly into `xnuhost`.

## Validation status

- `xnuhost --mode ikernel` host tests (`cargo test -p xnuhost --lib ikernel`, 53 tests; `scanout`, 10 tests; `config`,
  57 tests): codecs, settings/command line, CPU affinity, realtime limits/throttling, child supervision/subreaper/teardown,
  strip pool, panel link, touch/keys, motion sensors, unixlink inotify+flock, battery/torch/audio/volume/haptics/camera/KGSL
  boost adapters, and zero-copy scanout link (`HELLO`/`READY`, `BUFFER`/`FRAME`/`RELEASED`, `FORGET`, mailbox on `EBUSY`,
  Qualcomm `input_fence` / `XB24` import, protocol errors, reconnect, `socketpair` + `SCM_RIGHTS`).
- `ikernel-gpuhost` (48 tests: 44 lib + 4 bin), `ikernel` (host unit suite), `oneios-fwprep` (78 tests), and
  `oneios-phone` (106 tests) all pass; `cargo fmt --all --check` passes on `runtime/` and `tools/oneios-tool/`.
- **Phone-verified on Galaxy S24 Ultra (`SM-S928B`, Adreno 750) — Boots #12-#14 (2026-12-13, iOS 27.2.1 `24B156`, `iPhone18,2` / `V54AP`):**
  - `xnuhost --mode ikernel` boots `launchd`, `backboardd`, `SpringBoard`, and user apps (`Camera`, `MapKit`, `WebKit`,
    widgets, posters) end-to-end on Turnip Vulkan (`reims-vgpu` + `metal2vulkan` + `DisplayLinks.inc`) with zero-copy
    KMS scanout (`input_fence` acquire fences + opaque `XB24` primary FB, fixing the top-of-screen flashing artifact),
    `0 ms` p50/mean GPU completion delivery latency, `0` dropped frames, `0` CPU `IDFB` fallbacks, ~3.7 ms GPU frame time,
    ~30.3% of 1 core total session CPU, and 31-34 C case temperature.
  - Native audio (`iDroidAudio.driver` over AAudio MMAP exclusive, `IDVL` volume), Taptic haptics (`haptic.sock` ->
    CS40L26A LRA `/dev/input/event5`), touch, motion sensors, and safe return to One UI (`Enforcing` restored) verified live.
  - Remaining work before cutover: Wi-Fi / Cellular / DNS takeover uplink (`dev.idroid.dns` in `launchd.plist`), universal
    Android camera provider (`V54` `AVCaptureSession.plist` path in `ISP.mediacapture`), Bluetooth / AirDrop / S Pen /
    thermal bridge parity, and lifting the 53-59 FPS release-fence/3-buffer ceiling to 120 FPS.
- **Boot #22 on Galaxy S24 Ultra (`SM-S928B`, 2026-12-14, iOS 27.2.1 `24B156`, app versionCode 302)** used the
  [integrated native runtime](https://github.com/akshaynexus/OneiOS/commit/8f6154f2) with a temporary
  `ikernel-realtime=0` override. The first content frame arrived 11 seconds after xnuhost started. The
  `cycle` command held the session for 20 seconds and restored One UI in place with SELinux enforcing
  70 seconds after return was requested. Phone status then reported `session: none`. The override was removed.
  - KMS set 1440×3120 at 120 Hz. The first Vulkan frame arrived through DMA-BUF scanout with acquire and
    release fences. The startup sample delivered 65 frames in 1.02 seconds with zero drops and zero waits
    for release. This run did not measure sustained animation FPS, app launch latency, or input latency.
  - The runtime reported eight CPUs, uncapped CPU and GPU policy, and on-demand RAM with no session
    memory cap, no locking, and a 1792 MiB return reserve. The device lacked a cgroup swap control.
    Takeover set system swappiness to zero and restored 130 on return. The 30-second host sample recorded
    zero swap-out, 26.4 °C case and 44.4 °C SoC. CPU7 averaged 1318 of 3398 MHz at 20% utilization over
    that startup sample.
  - Camera controls and lenses, lock-screen clock, and Safari playback were outside this boot test.
    The codec bridge advertised H.264 and HEVC encode and an empty decode list.
  - The same candidate passed 205 ikernel, 194 xnuhost native bridge, and 15 brightness host tests.
    Android runtime packaging passed 15 dynamic ELF and 12 static binary checks.
  - A longer hands-on run displayed the Apple logo after the first-frame marker. Scanout completed 91 flips
    with zero drops or busy commits. The last GPU snapshot showed drained BackBoard and SpringBoard queues.
    CommCenter repeatedly dereferenced a null PDP helper before its first QMUX call. The link between that
    crash and the screen stall remains unverified. One UI returned in place with SELinux enforcing.
- **Boot #23 on the same S24 Ultra** changed only the iKernel executable, with the
  [AppleIPAppender startup fix](https://github.com/akshaynexus/OneiOS/commit/9e268b6b). The PDP helper
  opened its user client and the modem bridge logged a guest connection after `PowerOnModem`. The first
  87 seconds from xnuhost startup contained zero CommCenter faults. Scanout continued past the previous
  91-flip stall. The complete capture contains two consecutive 10-second windows with 1,201 flips
  each and no recorded drops. During the first, a periodic reading showed 70.2 °C SoC, 44.3 °C case,
  and 415% host CPU across eight cores. Other parts of the session reached 97.7 °C SoC and 46.3 °C
  case, and several present calls exceeded 50 ms without a KMS drop in the same samples. The updated
  executable passed 206 iKernel host tests and built
  for Android ARM64. The owner confirmed the iOS screen, the Lock Screen clock, and telemetry in the
  OneiOS app. Hands-on testing also showed display flashes, a lock-button crash in SpringBoard and
  backboardd, a cellular error, and a rear-camera regression.
- The app and release entry points still default to hosted XNU (`engine=xnu`).

Boot 23 exercised the native Bluetooth controller with BLE advertisements, speaker PCM, haptic
effects, gyroscope readings and both landscape orientations. Native Wi-Fi association and DHCP
were also recorded in Boot 21. The Boot 23 S Pen reader and digitizer registered, with no sample
in the capture. Bluetooth audio, pen pressure/hover on the updated build, and iPhone AirDrop
transfers remain unverified. Native AWDL has host-tested Apple80211 control, an IO80211 AirLink
event ring and a separate IPv6 link-local packet path over Wonder. See [native AWDL](hardware.md#native-ikernel-awdl).

iKernel translates terminal settings through Linux's `termios2` ioctls so Darwin applications
can retain separate input and output baud rates across supported libc versions.

The native VideoToolbox bridge accepts packed BGRA compositor frames for 8-bit streaming encode.
It converts the visible area to video-range NV12 on the existing parallel workers and locks the
surface only when the worker needs pixels. A host H.264 round trip verifies the NV12 input and
guest reply. AirPlay mirroring still needs a compatible receiver test.

### iDroid backports

The [December 14 review](port-handoff/idroid-60c27551.md) covers 215 upstream commits
through `73f15079`, including the earlier baseline-to-pin range. Selected Rust changes
cover Mach thread identity, IOKit registration, CoreVideo row alignment and
[socket and semaphore lifetimes](port-handoff/safari-boot47.md).

Boot 48 on SM-S928B reached the first 1440×3120 Vulkan flip with a release fence
and reported a 256-byte CoreVideo default. It included the semaphore fix.
The later event-right and workqueue identity changes have host coverage only.
See the [rear preview failure](userland.md#v54-rear-camera-on-boot-48) and
[Wi-Fi and peer discovery notes](airdrop.md).

The native runtime carries selected changes from
[the upstream comparison through 72f59f75](https://github.com/tiann/iDroid/compare/3bf37771725bf09e4e95c1e4a2e5e5575ac6e889...72f59f7502cefc6462147c0cd76b5abd9d09c43e).
These include the wallpaper asset policy (#1048), negative DNS answers (#1051), linear lossless
surfaces (#1050), Metal threadgroup limits (#1132), frame thread selection (#1176), early GPU
context release (#1188), padded texture synchronization (#1194), ten-bit YCbCr surface rendering
(#1310), recording event listeners (#1326), and the socket unit and static host-info portions of
#1362. The newer changes passed
host tests or Android builds and still need on-phone validation. iDroid's Android
SurfaceFlinger pacing does not apply to the native KMS display path.

## Maintainer handoff

The memory and display crates under `runtime/native/` are standalone. The
memory crate computes cgroup limits, checks the no-swap policy,
and requests return when recovery headroom is lost. The display crate
distinguishes confirmed presentation from ignored completion events and
only retires a buffer after confirmed replacement. Live cgroup and DRM
integration remain open.

The `runtime/ikernel`, `runtime/ikernel-gpuhost`, `runtime/xnuhost` (`--mode
ikernel`), `tools/oneios-tool/crates/oneios-fwprep`, and `app/` (`oneios`
branch) implementations are host-tested, cross-compiled for
`aarch64-linux-android` at upstream iDroid `3bf37771`, and phone-booted to
SpringBoard on **iOS 27.2.1 (`24B156`, `iPhone18,2`)** on the S24 Ultra
(`SM-S928B`).

## Current workstream status (2026-12-13)

The 1:1 Rust port lives in `runtime/ikernel`, `runtime/ikernel-gpuhost`, and
`tools/oneios-tool/crates/oneios-fwprep` (GPL-3.0-or-later, synced to
`tiann/iDroid` `3bf37771` via submodule `external/ikernel-oneios`). MIT
`xnuhost` (`runtime/xnuhost/src/ikernel_host/`) owns the supervisor, uncapped
CPU/GPU/RAM resource handoff, bounded realtime policy, hardware adapters, and
zero-copy `@oneios-scanout` KMS receiver. The C++ reference remains available
via `oneios-tool build ikernel ref` for differential tests.

| Workstream | Current state | Next phone gate |
|---|---|---|
| `runtime/ikernel` | All 32 modules ported 1:1 from `3bf37771` plus native `IO80211Interface` Wi-Fi (`bsd_if`/`bsd_net`/`iokit`), iOS 27 Bluetooth Skywalk (`com.apple.uart.sk.bluetooth` + `os_channel` `510..=514`, `bt.rs`), `IOMobileFramebufferShim` type-5 120 Hz VSync (`iokit.rs`), `WakeBatch` coalescing (`ipc.rs`), and `uclamp` readback (`proc.rs`); 117/117 tests; phone-booted through Boot #17 on `iPhone18,2` (`24B156`) | Verify `backboardd` 24B156 VSync registration path, host-side `uclamp` (avoiding `EPERM`), and Bluetooth post-`0x1001` init |
| `runtime/ikernel-gpuhost` | Full 1:1 port of `gpu/host` + 6-buffer `@oneios-scanout` zero-copy DMA-BUF/UBWC sender + 15 patches (`mesa`, `metal2vulkan`, `reims-vgpu` `0003`-`0006` for KMS `120000 mHz` refresh, lock-free producer wakeup, compositor priority, and Mercury poster CB pacing) + non-Adreno Turnip fallback (`#279`); 55/55 tests; phone-verified Boot #17 (`reims: screen refresh=120000 mHz source=kms-ready`, `0 ms` p50 delivery, `0` drops, `0` EBUSY) | Sustained 110-120 FPS once `backboardd` VSync pacing activates |
| `xnuhost` bridge & switch | Supervisor, all 8 CPUs, 100% on-demand RAM, `session::guest_frame(true)` ready signaling (fixes 600 s watcher timeout), `prev(sde_output_fence)` 1-VBlank KMS release + dual-plane UBWC `TEST_ONLY` + lock/unlock blank retire guard, takeover Wi-Fi active nl80211 scan-first join (`0.92 s` on Boot #17, `TABLE_IKERNEL=208`, `tcp_tuned=yes`) + Cellular `rmnet_data*` failover, Bluetooth HAL 1.1 server + WCN785x diag-ACL filter, persistent Camera helper + Qualcomm sysfs `led:switch_N` torch (`#248`), S Pen, thermal/ALS, audio, CS40L26A haptics, KGSL 903 MHz boost, and 120 FPS rollback switches (`options.rs`/`run.rs`); 91/91 `ikernel` + 18/18 `scanout` tests; phone-verified Boot #17 | Wi-Fi throughput bench (300-400 Mbps) + live Camera & S Pen user validation |
| `oneios-fwprep` & `oneios-tool` | `oneios-fwprep` V54 camera/registry/data/cache/Wi-Fi/BT parity (81/81 tests); `oneios-phone` `ikernel update`, `sync-v54`, `diag`, `bench` (107/107 tests); `build_ikernel_gpu` (`DisplayLinks.inc` + `reims-vgpu` `0003`-`0006` patches, 101/101 tests) and `build_ikernel_guest` (dynamic V54 `ISP.mediacapture` + `iDroidAudio.driver`) | Package & release lane verification |
| Phone acceptance | Boot #17 live on **iOS 27.2.1 (`24B156`, `iPhone18,2`)** on S24 Ultra (`SM-S928B`): `guest ready: first frame` written, Wi-Fi connected in `0.92 s` (`KERALAVISON_TP`, `192.168.1.103/24`), `reims` `120000 mHz`, `29.3-30.4 C` case / `37.1-45.9 C` SoC, zero drops/EBUSY | Break `backboardd` guest 60 Hz pacing -> 110-120 FPS, finish BT post-`0x1001` init, matched hosted vs `ikernel` A/B |

The first phone milestone is a supervised `launchd` and SpringBoard boot on
**iOS 27.2.1 (`24B156`)**. Keep hosted XNU available through phone validation
and obtain the owner's approval before cutover.

## What ikernel uses on the S24 Ultra

This assessment follows the pinned iDroid `3bf37771` implementation and the
OneiOS takeover contract. iDroid's upstream tested firmware differs from our
target iPhone18,2 **iOS 27.2.1 (`24B156`)** image on SM-S928B (Adreno 750).
The comparisons below describe implementation paths.

| Resource | What the C++ reference does | What OneiOS must port or retain |
|---|---|---|
| CPU | `loader.cpp`, `proc.cpp` and `threads.cpp` run firmware code in Linux processes and threads. `trap.cpp` and `entry.S` dispatch Darwin calls. | Use Linux scheduling with all eight cores available in the session. Finish process creation, thread state, TLS, signal delivery, workqueues and call dispatch. Reuse OneiOS thermal and recovery policy. Measure CPU busy time, run-queue wait, clocks and syscall time at the same temperatures. |
| Memory | `vm.cpp`, `memobj.cpp` and `shm.cpp` use host mappings, shared file-backed pages and a memfd arena. The 8 GiB arena is virtual and commits pages on access. The 96 GiB guest ceiling is an address-space boundary. | Use native faults and shared cache pages, port guest VM semantics, and size the cgroup from current memory and ancestor limits. Keep the configured One UI reserve and zero-swap policy. Account for the GPU service and shared buffers, prefault and lock wired pages, and add jetsam before relying on memory pressure in a live session. |
| GPU | The iOS Metal bundle sends requests through `kernel/gpu.cpp` and `gpu_link.h` to a separate `gpu-host`. metal2vulkan runs Vulkan on the Android GPU. | Reuse the shipping Metal capabilities and evaluate the existing Vulkan backend on Adreno 750. Use the reference's GPU service as the initial comparison path. Treat per-process Turnip/KGSL as a follow-on design requiring driver, accounting and isolation validation. Measure GPU submissions, fence timing and memory use. |
| Display | `kernel/display_link.h` hands AHardwareBuffers to an Android layer with acquire and release fences. | Preserve the OneiOS DRM takeover. Export, import and test the actual IOSurface's format, pitch, modifier and fences. Retire buffers only after a confirmed replacement or disable. Keep the existing safe copy path available while measuring confirmed KMS flips and copy bytes. |
| Wi-Fi and other hardware | `bsd_net.cpp` uses Android sockets. `bsd_if.cpp` exposes `en0` from Android network data. The Android app supplies panel and device services via `hostlink.cpp`. | Port Darwin sockets, interface addresses, routing, DNS and poll semantics. Keep the existing Wi-Fi bridge for wifid control and AWDL. Reuse OneiOS hardware bridges and add the IOKit service contracts for the guest daemons. Validate every service against the existing phone baseline. |

OneOS starts its Android GSI in a private mount namespace, pivots to the
guest root, and execs the guest zygote on the running Samsung kernel.
The GSI gets Linux process scheduling and Linux memory directly. It uses
the vendor graphics driver through Android's existing hardware stack.
The GSI launch path has no guest RAM image or vCPUs.

In the recorded hosted session the phone reported 11,084 MiB of Linux
MemTotal. Xnuhost held 5,120 MiB after deducting the configured 2,048 MiB
recovery reserve and hosted runtime allowances. The native design removes
the hosted vCPU and guest-physical mapping overhead. It uses all eight
cores subject to existing thermal controls. Native iOS processes use Linux
mappings as the GSI does. The native session sets its no-swap policy through
the child cgroup and lets Linux allocate and reclaim pages normally.
Maximum mode permits the largest usable budget after measured host needs
and return headroom, without preallocating RAM or setting a protected
minimum. Live cgroup and guest VM integration remain open.

Retiring hosted XNU requires equivalent guest behavior as well as faster call
and memory paths. Boot the latest supported **iOS 27.2.1 (`24B156`)** image to
launchd and SpringBoard, compare daemon and app lifecycle behavior, validate
the hardware services and display, and verify return to One UI after both a
normal stop and an engine failure.
The final matched run measures sustained native-resolution KMS presentations,
touch-to-frame latency, app launch and close timing, swap, CPU and GPU time,
Wi-Fi throughput and thermal behavior before requesting a default change.

### Boot 35 display startup verification

On the S24 Ultra the first Chrono child logged `chronod startup: BackBoard swaps ready`
at 319894.127. No Chrono abort followed during the first lock and wake. The AOD
request lasted 38.998 seconds and the active display controller then measured 119.8 FPS.
The two locked samples had an unchanged frame retirement timestamp and zero new
frames. Physical self-refresh remains unmeasured.

### Native clock and child notifications (2026-12-15)

The 24 MHz guest clock scales 19.2 MHz counters by 5/4 and 38.4 MHz
counters by 5/8 with shifts and adds. The quotient remains rounded down
even across the high end of the 64-bit counter. Other counter frequencies
retain the general conversion. The host test compares both fast paths
with wide arithmetic at small values and near overflow.

On signal delivery and sigsuspend, the child-reap flags are read before
attempting a destructive exchange. A thread only claims a pending request
when the exchange succeeds. This avoids writing shared cache lines on the
common empty path. Child exit notification and waitpid semantics are unchanged.

### Region lookups and Mach message storage (2026-12-15)

Memory objects and mach_vm_region now share a single reader for
/proc/self/maps. For a complete chunk, it checks the final mapping and
skips addresses below the query by binary search. Split records use
the original line assembly. Each lookup reads current mappings, including
changes of protection. The region call skips PROT_NONE reservations and
retains the logical copy-on-write permissions. On the Linux host, a
standalone optimized comparison near the end of 4,096 alternating
protection regions measured median 579 µs before and 285 µs after for
the memory-object lookup (nine pairs of 50 lookups). This is a synthetic
host measurement.

The 128-byte message block still fits up to 24 body bytes. A message
without descriptors and 25–128 body bytes now uses one 256-byte block.
One descriptor plus up to 64 body bytes (60 for a 16-byte wire descriptor)
also fits that block. This removes one or two trips through the shared
allocator on both send and retirement. For 25–48 bytes without descriptors
the single allocation uses 64 more bytes while queued. Out-of-line data
keeps its own allocation. Tests cover both successful receives and
too-small receive buffers across these boundaries.

The native framebuffer worker wakes on the transition from an empty
queue to pending work. It releases superseded surfaces outside the lock
and keeps retire signals until the selected swap finishes or times out.
The framebuffer report counts coalesced swaps per window, excluding
power-off flushes. Queue time measures dispatch to dequeue for the
selected swap. Present time measures the synchronous GPU host call.
