# Safari during AirPlay, Boots 45 and 47

## Evidence

Boot 45's private `tv-end/ioslog.txt` records Safari asking WebKit to terminate its
unresponsive GPU process at 11:13:42.943 UTC (line 13561333). Three web processes
observed the exit. One became unresponsive again at 11:14:12.640 (line 13639408).
The Boot 47 `camera-native` capture did not show that WebKit exit. The logs contain
57 and 44 libdispatch `EVFILT_SOCK` delete errors respectively across the guest.
Those errors describe a missing registration at deletion. They do not identify
what a socket reported before deletion or what blocked the GPU process. The
captures show no `unknown worker` fatal error. No guest URLs or media data are
needed to reproduce the kernel issues below.

## Socket events

Adapted [tiann/iDroid #1350, 21b3c049](https://github.com/tiann/iDroid/commit/21b3c049ec4dbfe36d23a17a5cd62badad89d46e)
from upstream `kernel/kevent.cpp` to [kevent.rs](../../runtime/ikernel/src/kevent.rs).
The Rust implementation already takes the queue lock on dup and close. It does
not need the C++ lock-elision bitmap.

Four loopback TCP tests failed before the change. A peer FIN with unread bytes
reported a full disconnect. A reset omitted both closed halves and the socket
state. Two watches never started, one on an accepted descriptor and one on an
alias connected through a duplicate. The queue now distinguishes peer FIN from
full close, delivers requested levels only on changes or a new subscription,
and stops requesting the persistent Linux half-close event after delivery.
It leaves pending socket errors to the application. A connect starts the watches
on all waiting aliases. A later dup inherits the pending connection state.

From `runtime/ikernel`, run `cargo test --locked --offline kevent::tests::sock_`.
The tests confirm reading the entire response after FIN, writing back, receiving
the final disconnect, mask changes without replay, alias lifetime, and a reset
with `ECONNRESET` still available to the guest. All 341 enabled host tests passed
with four ignored, along with formatting and the Android arm64 check.

## Semaphore lifetime

Boot 47's later `latest-camera.log` contains nine breakpoints at the same
libdispatch semaphore assertion, eight in Camera's capture daemon and one
in MobileSafari (lines 15778–15791). Each has trap register `x16 = -38`
(`semaphore_timedwait_trap`) and return register `x0 = 37` (`KERN_TERMINATED`).
The local 24B156 cache resolves Safari's stack to the dispatch worker,
`_dispatch_semaphore_wait_slow` and `_dispatch_sema4_wait.cold.3`. Separate
media playback failures on lines 14526 and 17196 are CoreMedia timeouts
creating a sample-buffer audio renderer. The associated WebKit calls returned
nil in `late-native/ioslog.txt` on lines 14099915 and 14257414.

Adapted [tiann/iDroid #1584, 0a9ac172](https://github.com/tiann/iDroid/commit/0a9ac1728093f2bf2a3702acdec129d6523fa307)
from `kernel/ipc.cpp` to [ipc.rs](../../runtime/ikernel/src/ipc.rs). A wait now
keeps the port slot and generation it entered on. It checks an already issued
broadcast or signal before reporting destruction or an interrupted wait.
Unsignalled waiters on a destroyed semaphore still receive `KERN_TERMINATED`.
Reusing a slot or guest name cannot consume a different semaphore's signal.

All three new tests failed before the change. In the two-waiter case, one
signal followed by destruction returned 37 to both threads. Now one succeeds
and one returns 37. Broadcast wakes both. The tests also exercise interruption,
timeout, name deallocation and simultaneous slot and name reuse. Run
`cargo test --locked --offline ipc::tests::semaphore_` in `runtime/ikernel`.
The full suite passed in parallel and serially with 346 enabled tests, four
ignored. Formatting and the Android arm64 check passed. The phone trace does
not record signal order, so verify whether the dispatch assertion recurs
during Safari use and Camera startup, separately from renderer timeouts.

## Device verification

Host tested only. Rebuild `bin/ikernel` with `oneios-tool build ikernel rust`.
The next authorized comparison should exercise a link, a subsequent tap and
back navigation with local playback and during a separately approved AirPlay
session. Compare input delivery, page progress and WebKit process exits in the
same interval. Do not infer a fix for the Boot 45 GPU hang from a TCP test.
These changes leave clocks, media policy and the AirPlay connection untouched.
