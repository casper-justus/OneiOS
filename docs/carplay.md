# Experimental Wireless CarPlay in `ikernel` Mode

> **Status: Experimental — host-tested only, not booted with a CarPlay receiver yet.**

This document describes optional, opt-in Wireless CarPlay support for `xnuhost --mode ikernel`, ported from upstream [`tiann/iDroid#1370`](https://github.com/tiann/iDroid/pull/1370) (author `starfire-lzd`, GPL-3.0-or-later) and adapted to OneiOS's Rust `ikernel` + `xnuhost` architecture.

When `ikernel-carplay` is left at its default (`0`), none of the CarPlay display, HID digitizer, accessory route, or hardware AVC bridge hooks run, and S24 Ultra default display, touch, camera, Wi-Fi, and Bluetooth behavior is unchanged.

## Credits

- Upstream architecture, HID digitizer parser, BGRA -> `420f` scaler, `AppleM2ScalerCSCDriver` fence protocol, `IDR1`/`IDR2` accessory route directives, Darwin `TCP_INFO` translation, and `vt_bridge` VideoToolbox ABI: `tiann/iDroid#1370` by `starfire-lzd` (GPL-3.0-or-later).
- Host-side Rust `poll(2)`/`eventfd` session + LAN relay and `oneencoder` (`oneios-encoder` NDK MediaCodec) integration: OneiOS (`runtime/xnuhost/src/ikernel_host/carplay_link.rs`, MIT).

## Architecture

Wireless CarPlay splits cleanly across the existing `ikernel` / `xnuhost` boundary without adding a separate Java service or extra native binaries:

| Layer | File | Responsibility |
| --- | --- | --- |
| Guest (`ikernel`, GPL-3.0-or-later) | [`runtime/ikernel/src/carplay.rs`](../runtime/ikernel/src/carplay.rs) | Opt-in gate (`ONEIOS_IKERNEL_CARPLAY=1`), negotiated external display surface descriptor, parallel BGRA -> `420f` (NV12) row-strip scaler, USB HID 1.11 Touchscreen/Finger descriptor parser + coalescing report queue + external contact tracker, iAP2 SDP channel parser, `IDR1`/`IDR2` accessory route matching, Darwin `TCP_INFO` (`0x200`) translation, `<scratch>/carplay.sock` (`OCPL`) client, and `<scratch>/avc.sock` (`OAVC`) + Annex-B -> AVCC VideoToolbox converter (`VtBridgeFrame`). |
| Host (`xnuhost`, MIT) | [`runtime/xnuhost/src/ikernel_host/carplay_link.rs`](../runtime/xnuhost/src/ikernel_host/carplay_link.rs) | Event-driven `poll(2)` + `eventfd` server (zero `sleep`/polling loops, zero realtime threads, same-UID `SO_PEERCRED` verified) serving `<scratch>/carplay.sock` (iAP2 session state + `wlan0`-scoped LAN TCP/UDP relay) and `<scratch>/avc.sock` (`SOCK_SEQPACKET` + `SCM_RIGHTS` memfd bridged directly to OneiOS's existing `oneencoder` / `oneios-encoder` NDK MediaCodec H.264 encoder). |

### Reuse of Existing OneiOS Native Hardware Bridges

- **Wi-Fi LAN (`wlan0`)**: Reuses `runtime/xnuhost/src/ikernel_host/net_uplink.rs` (`en0` <-> `wlan0` infrastructure Wi-Fi with Bonjour/mDNS multicast routing in table `208`). CarPlay TCP/UDP sockets are scoped to `wlan0` (`IP_UNICAST_IF` / `IPV6_UNICAST_IF`) only for the explicitly confirmed receiver endpoint.
- **Bluetooth HCI**: Reuses `runtime/xnuhost/src/ikernel_host/bt_link.rs` + `runtime/ikernel/src/bt.rs` (native Android HIDL/AIDL Bluetooth HAL over `<scratch>/bt.sock`) for pairing and Wireless iAP2 (`00000000-deca-fade-deca-deafdecacafe`) discovery.
- **Hardware H.264 Encoding**: Reuses OneiOS's existing `oneencoder` crate (`oneios-encoder` dynamic helper linking Android `libmediandk`) configured in CBR streaming mode (`i-frame-interval = 2s`, `prepend-sps-pps-to-idr-frames = 1`, `clamp(w * h * fps / 8, 2 Mbps, 40 Mbps)`).

## Enabling Experimental CarPlay

CarPlay is disabled by default (`ikernel-carplay=0`). Once coordinator integration from `out/agents/boot22-carplay-handoff.md` is applied, opt in per session via `xnuhost.conf` (outside `image/`):

```sh
oneios-tool phone conf set ikernel-carplay 1
# Optional: set the 36-byte display UUID matched by IOHIDResource for external-touchscreen
oneios-tool phone conf set ikernel-carplay-display-uuid <UUID>
```

Or via environment variables when invoking `ikernel` directly in host tests:

```sh
ONEIOS_IKERNEL_CARPLAY=1 \
ONEIOS_CARPLAY_DISPLAY_UUID=12345678-90ab-cdef-1234-567890abcdef \
ONEIOS_CARPLAY_SOCKET=<scratch>/carplay.sock \
ONEIOS_AVC_SOCKET=<scratch>/avc.sock
```

To disable again and restore default behavior:

```sh
oneios-tool phone conf unset ikernel-carplay
```

## Receiver Setup (Existing LAN / WinPlay)

1. Connect both the host phone (via iOS Settings -> Wi-Fi in `ikernel` mode) and the wireless CarPlay receiver (for example WinPlay 1.3.2 on Windows in **Existing LAN** mode, or a wireless CarPlay head unit) to the same reachable Wi-Fi LAN.
2. Pair the receiver with the phone over Bluetooth so the receiver can discover iOS's Wireless iAP2 RFCOMM service (`00000000-deca-fade-deca-deafdecacafe`).
3. Ensure Siri is enabled in iOS Settings (required by iOS CarPlay compositor activation, as observed in `tiann/iDroid#1370`).
4. Ensure on-demand CarPlay launchd jobs (`carkitd`, `caraccessoryd`, `accessoryd`, `rapportd`) are retained by `oneios-fwprep`.
5. In WinPlay, select **Existing LAN**, enter the current Wi-Fi SSID and shared passphrase, and initiate pairing/connection.

### Teardown & Safe Return to One UI

- `CarPlayServer::stop()` and `Drop` wake both `poll(2)` loops via `eventfd`, join both worker threads, drop any active `oneencoder` session, close all relayed TCP/UDP sockets, and unlink `<scratch>/carplay.sock` and `<scratch>/avc.sock`.
- No side keys are grabbed, no realtime threads are created, and `/sys/power` is never touched.

## Known Limitations

- **Experimental — host-tested only, not booted with a CarPlay receiver yet.** Phone-side end-to-end validation against WinPlay or a physical automotive head unit has not been run yet.
- **Audio and microphone**: CarPlay audio output, voice/microphone capture, and navigation prompt ducking are not wired into the CarPlay session bridge yet (phone-local audio uses the existing `oneios-audio` bridge).
- **Multi-touch and sustained 60 fps**: The HID digitizer parser and report queue support up to 2 contacts, but sustained 60 fps throughput, end-to-end latency, multi-finger gestures, and reconnection stability remain unverified on hardware.
- **24B156 shared-cache screen encoder hook**: Enabling the guest `0x7f10` hardware AVC path in `backboardd`/`airplayd` requires the matching `vt_bridge` entry hook (otherwise `ikernel` returns nonzero and iOS falls back to software VideoToolbox).
- **Upgraded guest data volumes**: As documented in `tiann/iDroid#1370`, stale root-owned SQLite `-shm` files under Keychain or Bluetooth databases can cause `EACCES` and iAP2 timeouts until cleaned offline while the guest is stopped.
- **Physical head-unit AP handover**: Dual-STA local-only CarPlay hotspot handover (when the head unit hosts its own no-Internet AP while cellular stays default) is not implemented in `net_uplink.rs` yet; initial bring-up targets an existing shared LAN.
