# Native Wi-Fi auto-join

## Evidence before the fix

The S24 Ultra's saved 2026-12-14 boot 35 return log shows an idle, iOS-controlled radio, eight
successful scans and no join request. Boot 36 shows four successful scans before a join, then
`wifi control: join done` without an address and a DHCP lease about 15 seconds later. The logs
do not establish what triggered the join or which scan results CoreWiFi accepted. Address
acquisition happens after association and is separate from scan filtering.

## Scan age

[CoreWiFi's filter](../hardware.md) subtracts the record's TIMESTAMP at offset `0x8d0` from
Darwin continuous time in nanoseconds. Linux `CLOCK_MONOTONIC_RAW` has a different epoch.
In the failing host socket test a record implied roughly 304,131 seconds of uptime while
the guest was just over one second old. Such a timestamp is in the guest's future.

- [xnuhost](../../runtime/xnuhost/src/ikernel_host/net_uplink.rs) adds the time since the radio
  dump to the reported age on each GET_SCAN page. Reusing a scan within eight seconds advances
  its generation without restarting its clock or modifying the stored ages. If nl80211 omits
  the age, the dump is the first known observation. Wire ages saturate at `u32::MAX - 1` to
  reserve `u32::MAX` for unknown.
- [iKernel](../../runtime/ikernel/src/wifi.rs) timestamps each received page using
  [guest absolute time](../../runtime/ikernel/src/commpage.rs) at 24 MHz, scaled by 125/3 to
  nanoseconds. The continuous offset is zero. Subtracting the wire age gives a fixed TIMESTAMP,
  floored at zero if the observation predates the guest epoch. AGE at `0x84` retains the full
  millisecond age plus only the time since receipt, saturating at the field limit. For an older
  host's unknown age, receipt is the first observation. CURRENT_NETWORK reports a live link
  with age zero.

The control socket format is unchanged. iOS still decides whether to join. The bridge starts
unassociated, imports no Android network and leaves disconnect, forget and Wi-Fi power decisions
to iOS.

## Validation

The scan timestamp may legitimately be zero if the cached observation
predates guest startup. The socket regression now subtracts its 125 ms
fixture age from both guest-clock bounds, saturating each at boot. A
standalone run starting after just 59 ms exposed the old test's assumption.
The production clock and the scan age are unchanged.

Both socket regressions failed before the fix. The guest test brackets SCAN_RESULT and
CURRENT_NETWORK with guest clock reads. The host test requires age to advance through the
reuse completion delay with one radio scan. Fixed-time tests cover paging, repeated reads,
missing ages, saturation and delayed guest readers.

From the repository root, these checks passed on Linux.

```sh
(cd runtime/ikernel && cargo test --locked)
(cd runtime && cargo test --locked -p xnuhost --lib)
(cd runtime/ikernel && cargo check --locked --target aarch64-linux-android)
(cd runtime && cargo check --locked -p xnuhost --target aarch64-linux-android)
```

**Not booted with this fix.** Stage matching rebuilt `ikernel` and `xnuhost` on the S24 Ultra
with a retained iOS data store and a known network in range with Auto-Join enabled. On a fresh
session, leave Settings and Control Center untouched. Look for `wifi control: scan done`, then
`wifi control: join:`, `wifi control: join done` and a DHCP lease. Where available, verify
`AUTO-JOIN: Scan Results` and `Found matching network` in wifid's log. Repeat after a return
to One UI. Check that disabling Auto-Join, disconnecting, forgetting the network or powering
Wi-Fi off is respected according to iOS policy. Keep network identifiers out of reports.
