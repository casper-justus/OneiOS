// SPDX-License-Identifier: GPL-3.0-or-later
//! Firmware ownership for the already-running Android radio. A native
//! CommCenter must use its operating transport, never download iPhone
//! firmware to a Qualcomm modem booted by the host.
use super::*;
use sha2::{Digest, Sha256};

const CACHE_ID: [u8; 16] = 0x78b55cff20f43a3981afb6530b7e9789u128.to_be_bytes();
const POLICY: u64 = 0x1cdf873b0;
const POLICY_LEN: usize = 88;
const POLICY_HASH: [u8; 32] = [
    0xc4, 0x5f, 0x39, 0x4f, 0xe1, 0x0a, 0x96, 0x6d, 0x40, 0xf0, 0xd2, 0x13, 0x60, 0xb3, 0x07, 0xe7, 0x6b, 0x9f, 0x1f,
    0x8a, 0x09, 0xdc, 0xc9, 0x75, 0x4c, 0x90, 0x0b, 0xb9, 0x8e, 0xda, 0x9a, 0x8f,
];
const BOOT_FROM_GUEST: u64 = 0x1ee1b7942;
const INITIALIZED: u64 = 0x1ee1b79f8;

fn is_commcenter(path: &CStr) -> bool {
    let p = path.to_bytes();
    let p = p
        .strip_prefix(b"/private/preboot/Cryptexes/OS")
        .or_else(|| p.strip_prefix(b"/System/Cryptexes/OS"))
        .unwrap_or(p);
    p == b"/System/Library/Frameworks/CoreTelephony.framework/Support/CommCenter"
}

fn supported(cache: [u8; 16], ro: &[vm::Range], wr: &[WrMap]) -> bool {
    cache == CACHE_ID
        && ro.iter().any(|r| r.lo <= POLICY && r.hi >= POLICY + POLICY_LEN as u64)
        && wr.iter().any(|m| {
            m.init_prot == 3
                && m.addr <= BOOT_FROM_GUEST
                && m.addr.checked_add(m.size).is_some_and(|end| end >= INITIALIZED + 8)
        })
}

// The static capability is read with acquire semantics in 24B156. Publish
// its already-zero value only in pristine, private data before guest entry.
// No executable, persistent cache or carrier state is changed.
fn use_host_firmware(value: u8, guard: &mut u64, ready: impl FnOnce() -> bool) -> bool {
    if value != 0 || *guard != 0 || !ready() {
        return false;
    }
    *guard = 1;
    true
}

pub(crate) fn prepare(path: &CStr) {
    if !is_commcenter(path) || !crate::iokit::has_native_modem_manifest() || !crate::baseband::is_available() {
        return;
    }
    // SAFETY: exec has remapped all writable cache segments MAP_PRIVATE.
    // This child is still in loader setup. No guest thread has entered dyld.
    let mapped = unsafe {
        *g_cache_ready.get()
            && supported(
                (*g_cache.get()).uuid,
                &(&*g_ro_ranges.get())[..*g_nro_ranges.get()],
                &(&*g_wr_maps.get())[..*g_nwr_maps.get()],
            )
    };
    // SAFETY: supported() verifies the complete policy and both data ranges.
    if !mapped
        || unsafe { Sha256::digest(core::slice::from_raw_parts(POLICY as *const u8, POLICY_LEN))[..] != POLICY_HASH }
    {
        logf!("ikernel: baseband: unrecognized CommCenter radio policy, retaining guest startup");
        return;
    }
    // SAFETY: the two disjoint locations are in the validated private RW
    // mapping. INITIALIZED is eight-byte aligned. The bridge only uses
    // native memory, and the guest has not executed any initializer.
    let selected = unsafe {
        use_host_firmware(
            *(BOOT_FROM_GUEST as *const u8),
            &mut *(INITIALIZED as *mut u64),
            crate::baseband::prepare_managed_radio,
        )
    };
    if selected {
        logf!("ikernel: baseband: CommCenter using Android-managed firmware (live QMI)");
    } else {
        logf!("ikernel: baseband: host firmware not confirmed, retaining guest startup");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restrict_to_the_stock_service_and_exact_mapping() {
        assert!(is_commcenter(c"/System/Library/Frameworks/CoreTelephony.framework/Support/CommCenter"));
        assert!(is_commcenter(
            c"/System/Cryptexes/OS/System/Library/Frameworks/CoreTelephony.framework/Support/CommCenter"
        ));
        assert!(!is_commcenter(c"/usr/bin/CommCenter"));
        assert!(!is_commcenter(c"/System/Library/Frameworks/CoreTelephony.framework/Support/CommCenterMobileHelper"));
        let mut ro = [vm::Range { lo: POLICY, hi: POLICY + POLICY_LEN as u64 }];
        let mut wr =
            [WrMap { addr: BOOT_FROM_GUEST, size: INITIALIZED + 8 - BOOT_FROM_GUEST, init_prot: 3, ..WrMap::ZERO }];
        assert!(supported(CACHE_ID, &ro, &wr));
        assert!(!supported([0; 16], &ro, &wr));
        wr[0].init_prot = 1;
        assert!(!supported(CACHE_ID, &ro, &wr));
        wr[0].init_prot = 3;
        wr[0].size -= 1;
        assert!(!supported(CACHE_ID, &ro, &wr));
        wr[0].size = u64::MAX;
        assert!(!supported(CACHE_ID, &ro, &wr));
        wr[0].size = 4096;
        ro[0].hi -= 1;
        assert!(!supported(CACHE_ID, &ro, &wr));
    }

    #[test]
    fn never_replace_a_decision_or_publish_an_unverified_radio() {
        let mut guard = 0;
        assert!(!use_host_firmware(1, &mut guard, || panic!()));
        assert!(!use_host_firmware(0, &mut guard, || false));
        assert_eq!(guard, 0);
        assert!(use_host_firmware(0, &mut guard, || true));
        assert_eq!(guard, 1);
        assert!(!use_host_firmware(0, &mut guard, || panic!()));
        guard = 1 << 8;
        assert!(!use_host_firmware(0, &mut guard, || panic!()));
    }
}
