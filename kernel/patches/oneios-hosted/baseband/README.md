# Experimental cellular guest services

Adapted from [ASoftware asoft-hosted](https://github.com/alpersamur3/asoft-hosted/tree/f3af69576aff59c8b54058586c95236e7c290244/kernel/hosted-patches/baseband), with MIT notices beside the source. This is built through the hosted kernel's regular `oneios-tool` archive plan. Registration is late, only for a kernel boot with the native cellular flag and host channel 9; channel 7 remains keystore. The user clients require Apple's baseband access entitlement. Firmware download interfaces are never published. Guest logs omit raw arguments, registry property values, and packet contents.

The device uses the 24A446 IOKit interface. Verify the build, entitlement and the absence of conflicting baseband classes before enabling it on a new iOS image. No new patch to Apple's signing, entitlement checks, or activation is required.

The [SM-S948B experiment](../../../../docs/cellular.md#opt-in-native-radio-on-the-galaxy-s26-ultra) uses this same guest driver and protocol policy. OneiOS passes the boot argument only after session and matching-kernel checks and successful worker startup; this does not establish working service on a carrier.
