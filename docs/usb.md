# Native USB mux alongside adb

**Experimental, host-tested only.** No phone boot, USB enumeration, Trust prompt, pairing or app install
has been verified for this change. Hosted XNU and the default native session keep their ordinary USB path.

## Enable and roll back

Stage the matching native runtime, including `xnuhost`, `ikernel`, `oneios_switch.sh` and `oneios_return.sh`.
Before a native takeover, create the empty root-owned file `/data/local/tmp/oneios/usb-mux.on` on the phone.
Remove it before the next switch to roll back. No iOS image change is needed. The switch must find USB
debugging enabled, adbd running, FunctionFS ready, configfs in use and USB repairs enabled. A pre-existing
OneiOS function, a missing adb link, an accessory function or changed IDs prevent attachment.

The switch saves the original VID/PID in read-only `control/base/usb`. In the private session mount namespace,
xnuhost mounts FunctionFS under `/data/session/usb-mux/ffs` and adds `functions/ffs.oneios` to
`configs/b.1/oneios_mux` on Android's existing `g1`. It retains the adb function and serial number.
The device re-enumerates as `05ac:12a8` with a bulk `ff/fe/02` interface. Expect a temporary USB disconnect.
Desktop adb permissions or drivers may need to recognize the changed IDs. Keep a separate return path available
for initial validation. No Android Auto or Android Open Accessory negotiation is involved.

On exit xnuhost removes the link, restores the original IDs and rebinds the controller. If killed, the private
mount dies with the session. The return script uses the saved IDs and named link to clean up before the
existing adb recovery. No persistent USB property is changed by the mux.

## What crosses the connection

The device implements the [usbmuxd v2 wire format](https://github.com/libimobiledevice/usbmuxd/blob/master/src/device.c)
and [bulk interface](https://github.com/libimobiledevice/usbmuxd/blob/master/src/usb.h). It accepts up to 16
concurrent streams. Control events and network sockets use blocking poll, with a separate FunctionFS bulk reader.
Disable or disconnect drops all streams. A blocked local write resets the affected stream.

Native boot 20 recorded `com.apple.mobile.lockdown` and its `MyUnixSocket` setup. The stock 24B156
launchd cache also declares IPv4 and IPv6 listeners on 62078. The bridge never uses the privileged local
lockdown socket. The native socket adapter publishes launchd's 62078 and lockdownd's own listeners in a
private session directory. The host checks the live descriptor and inode, connects only over loopback,
and waits up to five seconds for lockdownd's accept of that port pair before sending SYN-ACK or forwarding
any payload. Missing and stale registrations get a reset. The guest reports `AppleUSBDeviceMux.IsActive`
only after v2 setup and clears it on disconnect.

The bridge passes bytes unchanged. It leaves peer checks, Trust, pairing records, TLS and service authorization
to iOS. Stock lockdownd can still reject a loopback peer. USB notification delivery, serial versus guest UDID
matching and service handoff require testing. A mux handshake proves none of those.

## Validation

Run from the checkout root:

```sh
cargo test --manifest-path runtime/Cargo.toml -p xnuhost --lib usb_mux
cargo test --manifest-path runtime/ikernel/Cargo.toml usb_mux
```

Host tests cover descriptors, gadget ownership, rollback, malformed packets, real loopback data in both
directions, zero receive credit, stale listeners and the accept confirmation. The stand-in phone's
`tools/oneios-tool/tests/phone/usb.sh` also checks interrupted-session cleanup with the adb link intact.

On a test phone, verify that adb reconnects and stays usable through unplug/replug, including after return.
Look for `usb-mux: linked composite adb + mux`, `usb-mux: v2 setup received` and
`usb-mux: lockdownd accepted TCP 62078` in xnuhost.log. Check desktop discovery with `idevice_id -l`,
confirm that declining Trust denies access, then test normal user-approved pairing with `idevicepair validate`.
Require a real service exchange before claiming paired operation. Check `usb-mux: Android gadget restored`
or the return log's `usb-mux: Android gadget IDs and links restored`, the original IDs and a working adb session.
