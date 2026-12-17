// SPDX-License-Identifier: GPL-3.0-or-later

//! Port of iDroid's `kernel/display_link.h`: the display link to iDroid's Android app. The GPU's host process draws
//! each presented frame into an AHardwareBuffer (a Vulkan swapchain image) and sends the buffer's handle; the app
//! gives it to SurfaceFlinger as its panel layer's buffer and says when it is off the screen.
//!
//! A SOCK_SEQPACKET unix socket, one message a packet, 32-bit little-endian words.
//!
//! Host to app:
//! - a buffer: 'IDBF', id low, id high, width, height. The next packet is the buffer's handle, as
//!   AHardwareBuffer_sendHandleToUnixSocket writes it. Sent once a buffer, before its first frame.
//! - a frame: 'IDFR', id low, id high, sequence, flags. Bit 0: the packet carries an acquire fence. Bit 1: this host
//!   accepts release fences and retains frames until they are released even if the app's layer goes away.
//!
//! App to host:
//! - released: 'IDRL', sequence, flags. Bit 0: exactly one release fence is attached.
//! - showing: 'IDSH', 1 or 0, supports release fences (1 or 0), then the protocol version.
//!
//! OneiOS has no app: its frames go to xnuhost over the scanout link (`scanout.rs`, PROTOCOL.md). This link stays
//! for iDroid's app (`--display RELAY`).

pub const LINK_NAME: &str = "idroid-display";

pub const BUFFER: u32 = 0x4642_4449; // 'IDBF'
pub const FRAME: u32 = 0x5246_4449; // 'IDFR'
pub const RELEASED: u32 = 0x4c52_4449; // 'IDRL'
pub const SHOWING: u32 = 0x4853_4449; // 'IDSH'

pub const ACQUIRE_FENCE: u32 = 1 << 0;
pub const RELEASE_FENCES: u32 = 1 << 1;
pub const RELEASE_FENCE: u32 = 1 << 0;

pub const VERSION: u32 = 1;

/// `struct DisplayPacket`: magic, then a, b, c, d as the message's kind says, in its order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Packet {
    pub magic: u32,
    pub a: u32,
    pub b: u32,
    pub c: u32,
    pub d: u32,
}

pub const PACKET_SIZE: usize = 20;

impl Packet {
    pub fn encode(&self) -> [u8; PACKET_SIZE] {
        let mut out = [0u8; PACKET_SIZE];
        for (i, w) in [self.magic, self.a, self.b, self.c, self.d].iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn decode(b: &[u8]) -> Option<Packet> {
        if b.len() != PACKET_SIZE {
            return None;
        }
        let w = |i: usize| u32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap());
        Some(Packet { magic: w(0), a: w(1), b: w(2), c: w(3), d: w(4) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magics_spell_their_names() {
        assert_eq!(&BUFFER.to_le_bytes(), b"IDBF");
        assert_eq!(&FRAME.to_le_bytes(), b"IDFR");
        assert_eq!(&RELEASED.to_le_bytes(), b"IDRL");
        assert_eq!(&SHOWING.to_le_bytes(), b"IDSH");
    }

    #[test]
    fn packet_round_trips() {
        let p = Packet { magic: FRAME, a: 1, b: 2, c: 3, d: ACQUIRE_FENCE | RELEASE_FENCES };
        assert_eq!(Packet::decode(&p.encode()), Some(p));
        assert_eq!(Packet::decode(&[0; 19]), None);
    }
}
