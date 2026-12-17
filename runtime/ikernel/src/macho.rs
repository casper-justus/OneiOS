// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/macho.h (header only, fully ported). Mach-O 64-bit headers and load commands, read as XNU's mach_loader.c
//! reads them: a file's header states how many commands and how many bytes of them follow, but nothing
//! is read past that table or past the file, and a command's cmdsize includes its own
//! header.

pub const kMagic64: u32 = 0xFEEDFACF; // MH_MAGIC_64
pub const kCpuTypeArm64: u32 = 0x0100000C; // CPU_TYPE_ARM64

// sizeof(mach_header_64) and sizeof(load_command).
pub const kHeaderSize: u32 = 32;
pub const kCommandHeaderSize: u32 = 8;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Header {
    pub magic: u32,
    pub cputype: u32,
    pub cpusubtype: u32,
    pub filetype: u32,
    pub ncmds: u32,
    pub sizeofcmds: u32,
    pub flags: u32,
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// The fields of a 64-bit Mach-O header (the first kHeaderSize bytes of b).
pub fn parse_header(b: &[u8]) -> Header {
    Header {
        magic: u32_at(b, 0),
        cputype: u32_at(b, 4),
        cpusubtype: u32_at(b, 8),
        filetype: u32_at(b, 12),
        ncmds: u32_at(b, 16),
        sizeofcmds: u32_at(b, 20),
        flags: u32_at(b, 24),
    }
}

/// Whether the command table of sizeofcmds bytes after the header lies inside a file of
/// file_size bytes (XNU: "ensure header + sizeofcmds falls within the file").
pub fn commands_in_file(sizeofcmds: u32, file_size: u64) -> bool {
    file_size >= kHeaderSize as u64 && sizeofcmds as u64 <= file_size - kHeaderSize as u64
}

/// The load command at off in the table (`cmds` holds at least sizeofcmds bytes): its cmd, and its cmdsize as the
/// result; 0 when it does not lie wholly inside the table, as XNU refuses one whose cmdsize is shorter
/// than a command header or runs past the end.
pub fn command_at(cmds: &[u8], sizeofcmds: u32, off: u32, cmd: &mut u32) -> u32 {
    if off > sizeofcmds || sizeofcmds - off < kCommandHeaderSize {
        return 0;
    }
    let c = u32_at(cmds, off as usize);
    let size = u32_at(cmds, off as usize + 4);
    if size < kCommandHeaderSize || size > sizeofcmds - off {
        return 0;
    }
    *cmd = c;
    size
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_commands() {
        let mut b = [0u8; 32];
        b[..4].copy_from_slice(&kMagic64.to_le_bytes());
        b[4..8].copy_from_slice(&kCpuTypeArm64.to_le_bytes());
        b[16..20].copy_from_slice(&2u32.to_le_bytes());
        b[20..24].copy_from_slice(&24u32.to_le_bytes());
        let h = parse_header(&b);
        assert_eq!((h.magic, h.cputype, h.ncmds, h.sizeofcmds), (kMagic64, kCpuTypeArm64, 2, 24));
        assert!(commands_in_file(24, 56));
        assert!(!commands_in_file(25, 56));
        assert!(!commands_in_file(0, 31));
        let mut cmds = [0u8; 24];
        cmds[..4].copy_from_slice(&0x19u32.to_le_bytes());
        cmds[4..8].copy_from_slice(&16u32.to_le_bytes());
        cmds[16..20].copy_from_slice(&0x2u32.to_le_bytes());
        cmds[20..24].copy_from_slice(&8u32.to_le_bytes());
        let mut cmd = 0;
        assert_eq!(command_at(&cmds, 24, 0, &mut cmd), 16);
        assert_eq!(cmd, 0x19);
        assert_eq!(command_at(&cmds, 24, 16, &mut cmd), 8);
        assert_eq!(cmd, 2);
        assert_eq!(command_at(&cmds, 24, 20, &mut cmd), 0);
        assert_eq!(command_at(&cmds, 24, 25, &mut cmd), 0);
        cmds[4..8].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(command_at(&cmds, 24, 0, &mut cmd), 0);
    }
}
