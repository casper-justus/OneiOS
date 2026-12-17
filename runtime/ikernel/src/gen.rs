// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/gen/*.inc: the tables tools/gen_trap_names.py and tools/gen_mig_names.py made from XNU's sources, generated
//! here by build.rs from the same .inc files (namespace idroid::gen).

use core::ffi::CStr;

/// A trap's name and argument count (null name: no such call).
pub struct TrapName {
    pub name: Option<&'static CStr>,
    pub nargs: u8,
}

/// A MIG routine's id, name and subsystem.
pub struct MigName {
    pub id: u32,
    pub name: &'static CStr,
    pub subsystem: &'static CStr,
}

include!(concat!(env!("OUT_DIR"), "/trap_names.rs"));
include!(concat!(env!("OUT_DIR"), "/mig_names.rs"));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_match_the_inc_files() {
        assert_eq!(kBsd.len(), 558);
        assert_eq!(kMach.len(), 101);
        assert!(kBsd[0].name.is_none());
        assert_eq!(kBsd[1].name, Some(c"exit"));
        assert_eq!(kBsd[1].nargs, 1);
        assert_eq!(kBsd[B_coalition_policy_get as usize].name, Some(c"coalition_policy_get"));
        assert_eq!(kMach[M__kernelrpc_mach_vm_allocate_trap as usize].name, Some(c"_kernelrpc_mach_vm_allocate_trap"));
        assert_eq!(kMach[M_iokit_user_client_trap as usize].nargs, 8);
        assert_eq!(kMigNames[0].id, 65);
        assert_eq!(kMigNames[0].subsystem, c"notify");
        assert_eq!(MIG_mach_eventlink_disassociate, 716203);
        assert!(kMigNames.iter().any(|m| m.id == MIG_host_info && m.name == c"host_info"));
    }
}
