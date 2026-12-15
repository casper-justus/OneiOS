// SPDX-License-Identifier: MIT
//! The opt-in Android IRadio client for an exclusive ikernel session. The client reads the same
//! SIM, operator, registration, signal and data-call state as hosted `cell-iradio=1` and owns its
//! callback registration through return. The existing network uplink independently uses active
//! rmnet interfaces for pdp_ip0.

use std::process::{Command, Stdio};
use std::time::Duration;

use onecell::client::RadioClient;
use onecell::iradio::RadioSlot;
use onecell::Snapshot;
use xh_core::{loge, logi};

fn select_slot(override_slot: Option<&str>, sim_states: &str) -> RadioSlot {
    if let Some(slot) = override_slot.and_then(|s| s.parse::<u8>().ok()).and_then(RadioSlot::from_number) {
        return slot;
    }
    let props = format!("[gsm.sim.state]: [{}]\n", sim_states.trim());
    match Snapshot::parse_session(&props, "").data_slot() {
        Some(1) => RadioSlot::Slot2,
        _ => RadioSlot::Slot1,
    }
}

pub struct CellLink {
    client: Option<RadioClient>,
}

impl CellLink {
    pub fn start() -> Option<Self> {
        // Registering callbacks would replace One UI's own. Stay off unless both Android processes are gone.
        let exclusive = cfg!(target_os = "android")
            && ["system_server", "com.android.phone"].into_iter().all(|name| {
                Command::new("pidof")
                    .arg(name)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.code() == Some(1))
            });
        if !exclusive {
            logi!("ikernel: cell: IRadio requires exclusive Android Takeover with system_server and com.android.phone stopped");
            return None;
        }

        let sim_states = Command::new("getprop")
            .arg("gsm.sim.state")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .unwrap_or_default();
        let override_slot = std::env::var("ONEIOS_CELL_SLOT").ok();
        let slot = select_slot(override_slot.as_deref(), &sim_states);
        match RadioClient::open(None, slot) {
            Ok(client) => {
                let state = client.refresh_all(Duration::from_millis(500));
                logi!("ikernel: {}", state.summary_line());
                Some(Self { client: Some(client) })
            }
            Err(err) => {
                loge!("ikernel: cell: IRadio slot {}: {}", slot.number(), err);
                None
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(client) = self.client.take() {
            client.close();
            drop(client);
            logi!("ikernel: cell: IRadio callbacks detached");
        }
    }
}

impl Drop for CellLink {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_selection_uses_explicit_override_then_ready_subscription() {
        assert_eq!(select_slot(None, "ABSENT,READY\n"), RadioSlot::Slot2);
        assert_eq!(select_slot(None, "PIN_REQUIRED,READY"), RadioSlot::Slot2);
        assert_eq!(select_slot(Some("1"), "ABSENT,READY"), RadioSlot::Slot1);
        assert_eq!(select_slot(Some("3"), "ABSENT,PIN_REQUIRED"), RadioSlot::Slot2);
        assert_eq!(select_slot(None, "ABSENT,ABSENT"), RadioSlot::Slot1);
    }
}
