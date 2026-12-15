# Add eSIM acceptance on native V54

On the S24 Ultra with 24B156, the CLI can confirm guest modem traffic.
It cannot confirm that Settings offers **Add eSIM**. There is no isolated
iOS provisioning endpoint in the [native bridge](../cellular.md#native-ikernel-euicc-boundary-takeover).
Keep Android's profiles, eUICC and provisioning client outside iKernel.

## Reading the result

Rebuild the host CLI only. Run `phone sim esim` beside One UI for host
inventory or during an already open Takeover for guest transport evidence.

```sh
cargo build --locked --offline --manifest-path tools/oneios-tool/Cargo.toml -p oneios-tool
tools/oneios-tool/target/debug/oneios-tool phone sim esim
```

Automation should read the final `esim-check:` line. A successful command
means the report ran. Missing fields or a missing line cannot pass acceptance.

| Field | Evidence |
| --- | --- |
| `host_slots` | `absent` requires explicit ABSENT for every expected slot. Other results are `ready`, `locked`, `error` and `unknown`. A partial dual-SIM reading cannot establish absence. |
| `host_subscriptions` | `active` or `none` requires both One UI subscription lists. Stored records alone leave active service unverified. |
| `host_euicc_feature` | `advertised` or `undeclared` comes from Android's telephony eUICC feature declaration. This does not test hardware responsiveness or ownership. |
| `host_euicc_manager` | `enabled` or `disabled` describes Android's manager. Conflicting observations give `unknown`. All four host fields are `unknown` during Takeover. |
| `guest_qmux` | `bidirectional` requires a native QRTR/QMUX session, the private NAS exchange, live QMI selection, a channel open and separate TX, RX and guest delivery on that interface. Direction totals are shared between interfaces. `unverified` means incomplete evidence, `interrupted` indicates a reset request, link loss, power down or shutdown. `unknown` includes an absent or mismatched Takeover PID header in the last 256 filtered records. |
| `ios_endpoint` | `unavailable` reflects the implementation. No device-specific provisioning backend binds an independent eUICC to iOS. |
| `settings_add_esim` | `unverified` means there is no direct observation of the enabled Settings action. No SIM and Add eSIM are separate UI decisions. |
| `add_esim` | `blocked` until both an independently owned, usable endpoint and the actual Settings action are verified. |

## Stock 24B156 checks

The stock cellular `com.apple.CommCenter.plist` owns
`com.apple.CellularPlanDaemon.xpc` and requires the baseband DeviceTree node.
The noncellular job excludes that node. The [native launchd policy](../../tools/oneios-tool/crates/oneios-fwprep/src/launchd.rs)
restores missing CommCenter jobs from the stock cache when native cellular is
enabled. No missing standalone plan daemon was identified. The boot log does
not independently verify XPC replies.

In the local 24B156 cache, `PSUICellularController setUpAddPlanGroup:`
(`0x2ab247e8c`) checks dual SIM capability, activation-code flow support and
`PSSimStatusCache isESIMUnavailable` (`0x2ab1f31d4`). On dynamic SIM
configurations, the latter checks the configured eUICC slot through
`isEuiccActiveWithError:`. The separate `shouldShowNoSIMsOrActivatePlansUI`
(`0x2ab249ffc`) considers the embedded-only configuration, plans and
subscriptions in use. These selectors identify inputs, not their runtime
values. A stock model capability, an empty slot or a healthy transport cannot
establish an independent eUICC.

## Host verification on 2026-12-14

`cargo test --locked --offline --manifest-path tools/oneios-tool/Cargo.toml -p oneios-phone --lib`
passed 150 tests. The rebuilt CLI also ran against local log extracts with
a stand-in adb and the PID from each saved header. No phone boot or SIM
operation was performed for this change.

- In `out/session-logs/2026-12-14/boot38/pre-sim.txt`, lines 1–2 show
  two absent slots, zero active subscriptions and six stored embedded records.
  The [inventory correction](https://github.com/akshaynexus/OneiOS/commit/e3cc07a866329667e5243df5e31224b95b2f5dc7)
  supersedes the advice in that older capture.
- In `boot38/while-building.log`, lines 132, 136 and 258–260 show NAS
  registration 2 (searching), live QMI selection and both opens. Replay
  through line 260 returned `unverified`. Lines 267 and 275–276 show
  interface 4 TX, RX and delivery. Lines 1846–1847 show RX and delivery
  at 512. Full replay returned `bidirectional` with no ResetModem recorded.
- Replaying `boot36/after-return.log` through line 306 and
  `boot37/before-return.log` through line 314 returned `interrupted`.
  All four replays kept `ios_endpoint=unavailable settings_add_esim=unverified add_esim=blocked`.
