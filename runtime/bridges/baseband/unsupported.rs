// SPDX-License-Identifier: MIT
//! Host-side cellular is not available on this platform.

pub struct Backend;
impl Backend {
    pub fn start(_simulated: bool, _send: super::Callback) -> std::io::Result<Self> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    pub fn start_for_native_guest(simulated: bool, send: super::Callback) -> std::io::Result<Self> {
        Self::start(simulated, send)
    }
    pub fn push(&self, _kind: u16, _bytes: &[u8]) {}
    pub fn try_set_native_power(&self, _on: bool) -> bool {
        false
    }
    pub fn try_push(&self, _kind: u16, _bytes: &[u8]) -> bool {
        false
    }
    pub fn registration(&self) -> Option<u8> {
        None
    }
    pub fn current(&self, _generation: u64) -> bool {
        false
    }
    pub fn reset(&self) {}
    pub fn close(&self) {}
}
