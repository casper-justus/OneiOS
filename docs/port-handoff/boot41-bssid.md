# S24 Ultra Wi-Fi association after boot 41

## Phone evidence

The saved native iKernel logs for SM-S928B, 24B156 under `out/session-logs/2026-12-14/`
show successful WPA2 associations on both boots. The station was on 5220 MHz in
`boot40/live.log` and 2422 MHz in `boot41/live.log` on the same network. The different
bands matter when comparing Safari speed tests. These logs alone do not establish
which access point the guest asked for.

The native worker had a BSSID in its join request and used it when looking up scan
information elements. The bridge sent the network name and security settings to
Android, then called `select()` without conveying the access point. The supplicant
could choose a different radio serving the same name.

## Changes in [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)

- **Association.** For a native request with a matching scan entry, `join_selected`
  can set one unicast BSSID on the transient supplicant network immediately before
  selection. An explicit recent AP takes precedence regardless of band. On a wildcard join
  to a protected personal network, the worker prefers the strongest fresh 5 GHz radio
  at −65 dBm or better with the same parsed security parameters as the strongest result.
  A fresh 6 GHz result keeps automatic selection. The same applies to unknown networks,
  weak 5 GHz, open or enterprise security and invalid addresses. Hosted `join` is unchanged.
- **Roaming.** The worker calls `release_bssid` on a successful association before DHCP.
  Cancellation, selection errors and leave also clear a pending pin before removing
  the network. The Binder callback thread only updates state and emits events.
- **Fallback.** A supplicant lacking the method keeps automatic selection. If the
  selected AP is unavailable after six seconds and authentication has not started, the worker can call
  `try_unpin_and_reselect` once. It clears the pin and selects the same configured
  network with the original security settings. No credential is copied for a retry.
  Authentication, rejection and completion callbacks stop this fallback. If clearing
  the pin fails, the bridge reports the failure and avoids another selection.

The [frozen v2 network interface](https://android.googlesource.com/platform/hardware/interfaces/+/refs/heads/main/wifi/supplicant/aidl/aidl_api/android.hardware.wifi.supplicant/2/android/hardware/wifi/supplicant/ISupplicantStaNetwork.aidl)
has the [version hash](https://android.googlesource.com/platform/hardware/interfaces/+/refs/heads/main/wifi/supplicant/aidl/aidl_api/android.hardware.wifi.supplicant/2/.hash)
recorded for the S24 Ultra. Both v2 and [v3](https://android.googlesource.com/platform/hardware/interfaces/+/refs/heads/main/wifi/supplicant/aidl/aidl_api/android.hardware.wifi.supplicant/3/android/hardware/wifi/supplicant/ISupplicantStaNetwork.aidl)
use transaction 53 for `setBssid(in byte[] bssid)` and have no separate hint method.
Android's [StaNetwork implementation](https://android.googlesource.com/platform/external/wpa_supplicant_8/+/refs/heads/main/wpa_supplicant/aidl/vendor/sta_network.cpp)
requires six bytes and treats all zeros as unrestricted.

## Verification

```sh
cd runtime
cargo fmt --all --check
cargo test --offline --locked -p onebridges --lib wifi::
cargo clippy --offline --locked -p onebridges --lib --tests -- -D warnings
```

Host checks passed with 56 Wi-Fi tests and one ignored benchmark. The eight supplicant
tests cover the Binder parcel, release, fallback, error handling, callbacks and security
plans. They exercise the transaction logic with a test sender.

## Boot 42 validation

On the S24 Ultra, iKernel chose 5220 MHz at −32 dBm on an automatic join. The switch
log recorded `guest access point selected for association`, `completed: joined`,
`access point selection released`, then an acknowledged lease. The first station sample
reported 5220 MHz with 520/866 Mbps receive/transmit PHY rates. The next reported
866/866. Both household receivers appeared in a live guest AirPlay browse. This tests
association and release. A physical roam and the timeout fallback still need phone tests.
PHY rates describe the radio link and are separate from Safari throughput.

Run `oneios-tool phone wifi throughput` on the active session and check the actual
frequency after joining. Keep network names and access point addresses private.
Restoring the previous runtime rolls back the policy. No guest image or saved
Wi-Fi setting changes.
