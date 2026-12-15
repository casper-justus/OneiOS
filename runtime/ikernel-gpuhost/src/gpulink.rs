// SPDX-License-Identifier: GPL-3.0-or-later

//! Port of iDroid's `kernel/gpu_link.h`: the link between ikernel and the GPU's host process (`--gpu SOCKET`): a
//! guest process's calls on reims-vgpu's accelerator client, carried as they are to the process that holds the
//! device and does the accelerator kext's part for it (the control ring, the region's blocks, the queues' wakes).
//!
//! A SOCK_SEQPACKET unix socket, one request and one reply a packet, little-endian. A guest process holds as many
//! connections as it has calls in flight: its first opens its client (`OPEN`), the others join it (`ATTACH`). The
//! client lives until one of its connections ends, which is the process's close of it, or its death.

pub const MAGIC: u32 = 0x4b4c_4749; // "IGLK"
pub const SCALARS: usize = 16;
pub const STRUCT_MAX: usize = 64 * 1024;

/// The device, before any client: the reply's bytes are a device record (kernel/gpu.cpp).
pub const HELLO: u32 = 1;
/// A new client. The reply carries its number and key, and the region's file as SCM_RIGHTS.
pub const OPEN: u32 = 2;
/// This connection is `client`'s too, where `key` is its key.
pub const ATTACH: u32 = 3;
/// A call of the client's: `selector`, the scalars in, the struct in after the request.
pub const METHOD: u32 = 4;
/// A new shared event port: out[0] its name, which no other port has. Of no client.
pub const EVENT_PORT: u32 = 5;
/// The port's Export, a call of the client's: in[0] the port's name, then the context, the event's id and the
/// listen queue's, as the kext's selector 10 takes them; out[0] the device's status.
pub const EVENT_EXPORT: u32 = 6;
/// The port's Import, a call of the client's: in as Export's (the kext's selector 11); out[0] the device's status,
/// out[1] the event's value.
pub const EVENT_IMPORT: u32 = 7;
/// No process holds the port in[0] names. Of no client.
pub const EVENT_UNNAME: u32 = 8;
/// Returns once the event of port in[0] is at least in[1], or after in[2] milliseconds (kIOReturnTimeout): out[0]
/// its value.
pub const EVENT_WAIT: u32 = 9;
/// Sets the event of port in[0] to in[1].
pub const EVENT_SIGNAL: u32 = 10;
/// Shows the surface in[0] names on the display, from the GPU's own picture of it, with no copy. out[0] is 1 where
/// the picture is in the display's own buffer as the call returns. in[1], where nonzero, is the compositor's SwapEnd
/// (CLOCK_MONOTONIC ns) and in[2] the panel's refresh period in ns.
pub const PRESENT: u32 = 11;
/// The surface RAM: out[0] its size in bytes, the file as SCM_RIGHTS. kIOReturnUnsupported where the device uses no
/// surface in place. Of no client.
pub const SURFACE_RAM: u32 = 12;
/// A CPU's lock of the surface in[0], in[1] nonzero for one that only reads. Of no client.
pub const SURFACE_LOCK: u32 = 13;
/// The surface in[0] is gone from every process: returns once no block names its pages. Of no client.
pub const SURFACE_GONE: u32 = 14;

/// `struct Request`: 48 bytes of header, then 16 scalars.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub magic: u32,
    pub op: u32,
    pub client: u64,
    pub key: u64,
    pub selector: u32,
    pub scalars_in: u32,
    /// how many the caller asks for
    pub scalars_out: u32,
    /// the bytes after this
    pub struct_in_size: u32,
    pub struct_out_max: u64,
    pub input: [u64; SCALARS],
}

pub const REQUEST_SIZE: usize = 48 + 8 * SCALARS;

/// `struct Reply`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reply {
    /// an IOReturn
    pub result: i32,
    pub scalars_out: u32,
    /// the bytes after this
    pub struct_out_size: u32,
    pub reserved: u32,
    pub client: u64,
    pub key: u64,
    /// A block of the region the client now holds, to map at its window's base + the offset; a size of 0 is none.
    pub map_offset: u64,
    pub map_size: u64,
    pub out: [u64; SCALARS],
}

pub const REPLY_SIZE: usize = 48 + 8 * SCALARS;

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

impl Request {
    /// The request at the start of `b`, which holds at least `REQUEST_SIZE` bytes.
    pub fn decode(b: &[u8]) -> Option<Request> {
        if b.len() < REQUEST_SIZE {
            return None;
        }
        let mut input = [0u64; SCALARS];
        for (i, v) in input.iter_mut().enumerate() {
            *v = u64_at(b, 48 + 8 * i);
        }
        Some(Request {
            magic: u32_at(b, 0),
            op: u32_at(b, 4),
            client: u64_at(b, 8),
            key: u64_at(b, 16),
            selector: u32_at(b, 24),
            scalars_in: u32_at(b, 28),
            scalars_out: u32_at(b, 32),
            struct_in_size: u32_at(b, 36),
            struct_out_max: u64_at(b, 40),
            input,
        })
    }

    pub fn encode(&self) -> [u8; REQUEST_SIZE] {
        let mut b = [0u8; REQUEST_SIZE];
        b[0..4].copy_from_slice(&self.magic.to_le_bytes());
        b[4..8].copy_from_slice(&self.op.to_le_bytes());
        b[8..16].copy_from_slice(&self.client.to_le_bytes());
        b[16..24].copy_from_slice(&self.key.to_le_bytes());
        b[24..28].copy_from_slice(&self.selector.to_le_bytes());
        b[28..32].copy_from_slice(&self.scalars_in.to_le_bytes());
        b[32..36].copy_from_slice(&self.scalars_out.to_le_bytes());
        b[36..40].copy_from_slice(&self.struct_in_size.to_le_bytes());
        b[40..48].copy_from_slice(&self.struct_out_max.to_le_bytes());
        for (i, v) in self.input.iter().enumerate() {
            b[48 + 8 * i..56 + 8 * i].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
}

impl Reply {
    pub fn encode(&self) -> [u8; REPLY_SIZE] {
        let mut b = [0u8; REPLY_SIZE];
        b[0..4].copy_from_slice(&self.result.to_le_bytes());
        b[4..8].copy_from_slice(&self.scalars_out.to_le_bytes());
        b[8..12].copy_from_slice(&self.struct_out_size.to_le_bytes());
        b[12..16].copy_from_slice(&self.reserved.to_le_bytes());
        b[16..24].copy_from_slice(&self.client.to_le_bytes());
        b[24..32].copy_from_slice(&self.key.to_le_bytes());
        b[32..40].copy_from_slice(&self.map_offset.to_le_bytes());
        b[40..48].copy_from_slice(&self.map_size.to_le_bytes());
        for (i, v) in self.out.iter().enumerate() {
            b[48 + 8 * i..56 + 8 * i].copy_from_slice(&v.to_le_bytes());
        }
        b
    }

    pub fn decode(b: &[u8]) -> Option<Reply> {
        if b.len() < REPLY_SIZE {
            return None;
        }
        let mut out = [0u64; SCALARS];
        for (i, v) in out.iter_mut().enumerate() {
            *v = u64_at(b, 48 + 8 * i);
        }
        Some(Reply {
            result: u32_at(b, 0) as i32,
            scalars_out: u32_at(b, 4),
            struct_out_size: u32_at(b, 8),
            reserved: u32_at(b, 12),
            client: u64_at(b, 16),
            key: u64_at(b, 24),
            map_offset: u64_at(b, 32),
            map_size: u64_at(b, 40),
            out,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_the_c_structs() {
        // struct Request: 4+4+8+8+4+4+4+4+8 + 16*8; struct Reply: 4+4+4+4+8+8+8+8 + 16*8.
        assert_eq!(REQUEST_SIZE, 176);
        assert_eq!(REPLY_SIZE, 176);
    }

    #[test]
    fn request_round_trips() {
        let mut r = Request {
            magic: MAGIC,
            op: METHOD,
            client: 7,
            key: 0xdead_beef_0123_4567,
            selector: 0x105,
            scalars_in: 1,
            scalars_out: 1,
            struct_in_size: 64,
            struct_out_max: 128,
            ..Default::default()
        };
        r.input[0] = 0;
        r.input[15] = u64::MAX;
        let b = r.encode();
        assert_eq!(&b[0..4], b"IGLK");
        assert_eq!(Request::decode(&b), Some(r));
        assert_eq!(Request::decode(&b[..100]), None);
    }

    #[test]
    fn reply_round_trips() {
        let mut r = Reply { result: 0xE00002C2u32 as i32, scalars_out: 2, map_offset: 0x4000, ..Default::default() };
        r.out[1] = 3;
        assert_eq!(Reply::decode(&r.encode()), Some(r));
    }
}
