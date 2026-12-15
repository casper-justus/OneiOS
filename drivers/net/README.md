# Network: en0 (Wi-Fi) and awdl0 (AirDrop / AWDL)

`oneios_wifi_proto.h`: the station and AWDL messages between the guest's Wi-Fi/AWDL driver and xnuhost's Wi-Fi bridge
(station: scan, join, leave, state, networks, results; AWDL: `OW_AWDL_CAPS`, `OW_AWDL_ENABLE`, `OW_AWDL_CHANNEL`,
`OW_AWDL_TX`, `OW_AWDL_STATE`, `OW_AWDL_RX`). They travel on the virtio-net queues as Ethernet frames of type `0x88b5`
to and from the address `02:4f:57:49:46:49`; neither end lets such a frame out (to the radio, or to iOS's network
stack). Shared by both ends, so it is here and not beside either.

`awdl/`: portable C11 AWDL protocol engine (`BSD-2-Clause-Patent`, ported from `brunostjohn/ios-on-switch-lmao`): sync,
election, channel schedule, A-MSDU/LLC data framing, Bonjour D2D service discovery, radio clock/backpressure, and
Apple80211 facade + event ring, plus standalone host tests (`awdl/test/run_tests.sh`, compiled with ASan + UBSan).

The driver is not built by `oneios-tool kernel drivers` (`drivers/sources.txt`): `en0` subclasses the kernel
collection's own `IOEthernetController` and `IOEthernetInterface`, so both `en0` and `awdl0` (including `awdl/*.c`) are
built into the hosted kernel's Wi-Fi archive `kernel/patches/oneios-hosted/net` (`OneiOSWifi.cpp`, `OneiOSAwdl.cpp`,
`OneiOSAwdlNeighbor.c`, its README), with UniXNU-droidvm's transport `package/DroidVMVirtioNet.c` (f9121cd). The host's
side: `runtime/bridges/wifi` (station + `awdl.rs` Wonder 1.5 bridge) and `runtime/bridges/devices/virtio_net.rs` at
`/arm-io/net` (`droidvm,net`; the transport reads its interrupt from the node's `droidvm,intid`). The design and what
was tested: `docs/hardware.md` sections 3 and 4a.

## Native iKernel

Native `en0` uses Linux sockets. In `runtime/ikernel/src/bsd_net.rs`, scoped IPv6 multicast and
link-local socket addresses use the same interface mapping as `IPV6_PKTINFO` and group membership.
An unmapped outgoing scope returns `EADDRNOTAVAIL`. An unknown incoming scope is reported as zero.
This supports Bonjour on existing interfaces. Native xnuhost links the shared C AWDL core
through `runtime/xnuhost/src/ikernel_host/awdl_core.c`. Its Rust worker connects the `awdl0`
TAP and Apple80211 requests to Wonder. See [native AWDL](../../docs/hardware.md#native-ikernel-awdl).

On a legal channel 44 or 149 station, native wildcard-only discovery with no peers or
queued data splits the four visiting slots of a search pass between its two cycles.
The sweep still visits every phase on each legal social channel. A peer, service request
or explicit activation restores the full schedule. The native worker applies due changes
before tuning and requests the time remaining in the slot. The [Boot 39 handoff](../../docs/port-handoff/boot39-awdl.md)
records the host tests and outstanding radio checks.
