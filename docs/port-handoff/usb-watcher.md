# USB watcher on the Galaxy S24 Ultra

## What Boot 36 showed on 2026-12-14

The saved switch and USB logs start with `sec_charging,adb`, controller `a600000.dwc3` bound and
`configured`. At 11:06:40 the watcher found the controller **already unbound**. It recorded 36 failed
ordinary writes and four failed writes after re-arming, including two after the cable came back.
At 11:20:13 the return still found an empty binding with `adbd running` and `ffs.ready 1`.
The gadget included `ffs.mtp`, `ss_acm.0`, `ffs.adb` and `ss_mon.mtp`. By 11:21:05, after One UI
started and before the final USB re-arm, it was configured with the same adbd PID.

Repeating the same composite configuration did not recover adb. Readiness of adbd alone
did not establish that the composite could bind. A missing MTP endpoint
is a hypothesis. The logs establish neither the original unbind cause nor the kernel error.

## Recovery and rollback

The first re-arm still uses the saved session configuration. A rejected bind now records a recognized
errno name when available, otherwise `unknown`. A concurrent successful bind cancels the pending reset.
If the manual bind after the first re-arm and the next normal bind both fail, the second re-arm may
request `adb` alone. This uses the existing two attempts per debounced connection, 3 s sampling and
21 s repair spacing. A healthy gadget needs no configuration change.

The fallback requires running takeover on `SM-S928*`, stopped zygote, debugging and repairs enabled,
a live cable, unchanged controller originally bound, matching saved and live `sec_charging,adb`,
configfs and FunctionFS ready, an empty UDC and `not attached`. The watcher checks the four named
Samsung links in order, rejects an extra `f5` link and excludes native mux sessions. It edits no
links, IDs, persistent properties or saved baseline. The normal [One UI return](../../oneos/interface.md#6a-usb-and-adb-during-a-session)
restores the original configuration before zygote and re-arms USB after the framework starts.
To roll back, stage the previous switch script between sessions. The existing `usb-repair.off` disables
all USB repairs, including return recovery.

## Host checks and phone proof

On Linux, tracing the same configured, cable-in stand-in with `strace -f -e trace=process` under
both Bash as sh and mksh R59 gave 136 child processes before and 62 after. Subtracting a 16-tick run
from a 26-tick run excludes startup and covers ten steady checks including one full sample.
Shell reads removed 23 `head` and 23 `tr` calls. Reusing that sample removed four `getprop` calls.
Boot 35's `phone procs` showed 22.8% of a core for all recovery watchers together. The trace cannot
attribute that load to USB or establish a temperature change.

All 71 USB checks passed with each shell. Run them as an unprivileged user from the repository root.

```sh
bash <<'SH'
ROOT=$PWD
HERE=$ROOT/tools/oneios-tool/tests/phone
W=$(mktemp -d)
. "$HERE/lib.sh"
. "$HERE/usb.sh"
usb_checks
test "$FAILED" -eq 0
SH
```

Host-tested only, **not booted**. The stand-in rejects the composite and accepts adb alone.
Whether Samsung init honors that request is unverified. Stage the updated
[`oneios_switch.sh`](../../runtime/scripts/oneios_switch.sh) with its matching return script before the
next takeover. Check `oneios-tool phone log --file usb` for an uninterrupted configured connection or,
on recurrence, `using adb alone for takeover`, `then adb; 2 of 2`, a bound controller and `configured`.
Confirm that `oneios-tool phone status` works over USB and after replug. Check
`oneios-tool phone log --file return` for the restored `sec_charging,adb`, final re-arm and
`One UI restored in place`. Compare `thermal:` and `phone procs` under the same workload.
