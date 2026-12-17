// SPDX-License-Identifier: MIT
//! `xnuhost --mode ikernel` (engine=ikernel): iOS's processes run as Linux processes under ikernel (a separate GPL
//! executable, `runtime/ikernel`), and xnuhost is its driver bridge and session supervisor. xnuhost owns the phone's
//! hardware with OneiOS's drivers and serves ikernel the host side of its links (wire.rs): the panel (DRM takeover),
//! touch and the side keys, the motion sensors, the battery, the torch, the speaker and the GPU host's frames. No XNU,
//! no vCPUs, no virtio, no guest RAM block. docs/booter.md "ikernel mode", docs/native-runtime.md.

mod awdl_link;
mod awdl_tap;
pub mod baseband_link;
pub mod bridge;
pub mod brightness_link;
pub mod bt_link;
pub mod camera_link;
pub mod carplay_link;
mod cell_link;
pub mod childlog;
pub mod codec_link;
pub mod control_link;
pub mod devices;
pub mod gnss_link;
pub mod haptic;
pub mod kgsl_boost;
pub mod net_uplink;
pub mod options;
pub mod panel;
pub mod pen_link;
pub mod realtime;
pub mod run;
mod sapd;
pub mod scanout_link;
pub mod sensors;
pub mod strips;
pub mod supervisor;
pub mod thermal_link;
pub mod touch;
pub mod unixlink;
mod usb_mux;
pub mod wire;

/// session.rs's entry for engine=ikernel: the whole session, its exit code.
pub fn session_main(config: &crate::config::Config) -> i32 {
    run::main(config)
}
