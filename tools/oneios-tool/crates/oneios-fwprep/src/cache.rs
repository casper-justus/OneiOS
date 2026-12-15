// SPDX-License-Identifier: GPL-3.0-or-later

//! Dyld shared cache preparation and code patching from iDroid's cache.go.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use memmap2::MmapMut;

use crate::flags::FlagSet;
use crate::util::{
    chmod, copy_file, errorf, exists, hex, mkdir_all, num_cpu, path_err, read_file, remove, stat, write_file_atomic,
    Error, Result,
};

const PAGE_ATTR_NO_REBASE: u16 = 0xffff;
const MRS_TPIDRRO_MASK: u32 = 0xffff_ffe0;
const MRS_TPIDRRO: u32 = 0xd53b_d060;
const MOV_FROM_X18: u32 = 0xaa12_03e0;

#[derive(Clone, Debug)]
pub(crate) struct CodePatch {
    pub(crate) addr: u64,
    pub(crate) expect: &'static [u32],
    pub(crate) words: &'static [u32],
}

const fn branch(from: u64, to: u64) -> u32 {
    0x1400_0000 | (((to.wrapping_sub(from)) >> 2) as u32 & 0x03ff_ffff)
}

// Code patches, by unslid address (a patch already made is left; expect, where given, is
// what must be there otherwise). New ones go here; `fwprep cache -patch-only` adds them to
// a prepared cache.
const CODE_PATCHES: &[CodePatch] = &[
    // QuartzCore: no Metal device exists, so the window server composites in software.
    // CA::WindowServer::AccelServer::renderer() becomes a jump to Server::sw_renderer().
    CodePatch { addr: 0x184301bb4, expect: &[0xd503_237f], words: &[branch(0x184301bb4, 0x1846713d8)] },
    // CAMetalContextCreate() waits 30 s for an IOAcceleratorES service: return NULL at once.
    CodePatch { addr: 0x1846ba540, expect: &[], words: &[0xd280_0000, 0xd65f_03c0] },
];

// The same two patches for the QuartzCore of watchOS 27.2 (24S118, Watch7,1). The words this
// list replaces are kept beside the cache (RESTORE_FILE), and ikernel puts them back at load
// where the GPU's host runs.
const WATCH_CODE_PATCHES: &[CodePatch] = &[
    CodePatch { addr: 0x183aca964, expect: &[0xd503_237f], words: &[branch(0x183aca964, 0x183db7730)] },
    CodePatch { addr: 0x183e08b14, expect: &[], words: &[0xd280_0000, 0xd65f_03c0] },
    // NanoTimeKit: empty face gallery when no Metal device exists.
    CodePatch { addr: 0x1c3c03cfc, expect: &[0xd503_237f], words: &[0xd65f_03c0] },
];

// macOS 27.2.1 (26B131, MacBookAir10,1): libsystem_malloc xzone KERN_NO_SPACE fallback.
// Required with and without a GPU and never restored.
pub(crate) const MAC_CODE_PATCHES: &[CodePatch] =
    &[CodePatch { addr: 0x181e8c00c, expect: &[0x3955_6108], words: &[0x5280_0008] }];

// iOS 27.2.1 (24B156, iPhone18,2 / V54AP): shares QuartzCore's AccelServer::renderer and
// CAMetalContextCreate addresses with iPhone14,7 (24B156) — restored in memory by ikernel's
// restore_metal_compositor() when --gpu runs — plus OneiOS's hosted SCALE_FIXUPS_3X
// -[CADisplayMode preferredScale] @3x fixup (subcache .01 mapped at 0x180400000, offsets
// 0x3f9d744 and 0x3f9d758), which stays active with and without a GPU.
pub const IPHONE18_2_24B156_CACHE_UUID: &str = "78b55cff20f43a3981afb6530b7e9789";
pub(crate) const IPHONE18_2_24B156_CODE_PATCHES: &[CodePatch] = &[
    // QuartzCore CPU fallback when --gpu is absent (undone in memory by restore_metal_compositor()).
    CodePatch { addr: 0x184301bb4, expect: &[0xd503_237f], words: &[branch(0x184301bb4, 0x1846713d8)] },
    CodePatch { addr: 0x1846ba540, expect: &[0xd503_237f, 0xa9be_4ff4], words: &[0xd280_0000, 0xd65f_03c0] },
    // -[CADisplayMode preferredScale] @3x fixup: mov w9, #2 -> mov w9, #3
    CodePatch { addr: 0x1_8439_d744, expect: &[0x5280_0049], words: &[0x5280_0069] },
    // mov w8, #1; cinc x8, x8, hi -> mov w8, #3; nop
    CodePatch { addr: 0x1_8439_d758, expect: &[0x5280_0028, 0x9a88_9508], words: &[0x5280_0068, INSN_NOP] },
];

const WATCH_CACHE_UUID: &str = "5d2c3c24243038ad87c8de1e45cab89c";
pub(crate) const MAC_CACHE_UUID: &str = "c208f2eb29b03d9eba5645fd90e37b16";

fn patches_by_cache(id: &str) -> Option<&'static [CodePatch]> {
    match id {
        WATCH_CACHE_UUID => Some(WATCH_CODE_PATCHES),
        MAC_CACHE_UUID => Some(MAC_CODE_PATCHES),
        IPHONE18_2_24B156_CACHE_UUID => Some(IPHONE18_2_24B156_CODE_PATCHES),
        _ => None,
    }
}

fn restore_for_gpu_by_cache(id: &str) -> bool {
    id == WATCH_CACHE_UUID
}

pub const RESTORE_FILE: &str = "idroid-restore";
pub const APPS_RESTORE_FILE: &str = "idroid-restore-apps";
const WINDOW_SERVER_PATCHES: usize = 2;

fn u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}

fn u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn u64_le(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

fn put_u32_le(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64_le(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[derive(Clone, Copy, Debug, Default)]
struct Mapping {
    addr: u64,
    size: u64,
    foff: u64,
    sfoff: u64,
    sfsize: u64,
    initp: u32,
}

impl Mapping {
    // in_file says whether a mapping's contents and slide info are in the cache file b.
    fn in_file(&self, b: &[u8]) -> bool {
        let len = b.len() as u64;
        self.foff <= len
            && self.size <= len - self.foff
            && (self.sfsize == 0 || (self.sfoff <= len && self.sfsize <= len - self.sfoff))
    }
}

// mapping_table is a cache's mapping table: count entries of entry_size bytes at off.
fn mapping_table(b: &[u8], off_pos: usize, count_pos: usize, entry_size: usize) -> Result<(u32, u32)> {
    if b.len() < count_pos + 4 {
        return Err(errorf!("cache header is too short"));
    }
    let off = u32_le(b, off_pos);
    let count = u32_le(b, count_pos);
    if u64::from(off) + u64::from(count) * (entry_size as u64) > b.len() as u64 {
        return Err(errorf!("mapping table out of range: {count} entries at {off:#x} in {} bytes", b.len()));
    }
    Ok((off, count))
}

fn slide_mappings(b: &[u8]) -> Result<Vec<Mapping>> {
    let (off, count) = mapping_table(b, 0x138, 0x13c, 56)?;
    if off == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let p = (off as usize) + (i as usize) * 56;
        let m = Mapping {
            addr: u64_le(b, p),
            size: u64_le(b, p + 8),
            foff: u64_le(b, p + 16),
            sfoff: u64_le(b, p + 24),
            sfsize: u64_le(b, p + 32),
            initp: u32_le(b, p + 52),
        };
        if !m.in_file(b) {
            return Err(errorf!("cache mapping {i} (at {:#x}) is out of range", m.addr));
        }
        out.push(m);
    }
    Ok(out)
}

fn plain_mappings(b: &[u8]) -> Result<Vec<Mapping>> {
    let (off, count) = mapping_table(b, 0x10, 0x14, 32)?;
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let p = (off as usize) + (i as usize) * 32;
        let m = Mapping {
            addr: u64_le(b, p),
            size: u64_le(b, p + 8),
            foff: u64_le(b, p + 16),
            sfoff: 0,
            sfsize: 0,
            initp: u32_le(b, p + 28),
        };
        if !m.in_file(b) {
            return Err(errorf!("cache mapping {i} (at {:#x}) is out of range", m.addr));
        }
        out.push(m);
    }
    Ok(out)
}

fn apply_slide_v5(b: &mut [u8], m: Mapping) -> Result<usize> {
    let len = b.len() as u64;
    if m.sfoff > len {
        return Err(errorf!("slide info out of range (mapping at {:#x})", m.addr));
    }
    let s_off = m.sfoff as usize;
    let s_len = b.len() - s_off;
    if s_len < 24 {
        return Err(errorf!("short slide info (mapping at {:#x})", m.addr));
    }
    let version = u32_le(b, s_off);
    let page_size = u32_le(b, s_off + 4);
    let count = u32_le(b, s_off + 8);
    if version != 5 {
        return Err(errorf!("slide info v{version} not handled (mapping at {:#x})", m.addr));
    }
    if u64::from(count) * 2 + 24 > s_len as u64 {
        return Err(errorf!("slide info page table out of range (mapping at {:#x})", m.addr));
    }
    let value_add = u64_le(b, s_off + 16);
    let mut fixed = 0usize;
    for page in 0..count {
        let start = u16_le(b, s_off + 24 + (page as usize) * 2);
        if start == PAGE_ATTR_NO_REBASE {
            continue;
        }
        let Some(mut loc) =
            m.foff.checked_add(u64::from(page) * u64::from(page_size)).and_then(|v| v.checked_add(u64::from(start)))
        else {
            return Err(errorf!("rebase chain out of range (mapping at {:#x})", m.addr));
        };
        loop {
            if loc > len || len - loc < 8 {
                return Err(errorf!("rebase chain out of range (mapping at {:#x})", m.addr));
            }
            let raw = u64_le(b, loc as usize);
            let offset = raw & ((1u64 << 34) - 1);
            let next = (raw >> 52) & 0x7ff;
            let value = if raw >> 63 != 0 {
                value_add.wrapping_add(offset)
            } else {
                value_add.wrapping_add(offset) | (((raw >> 34) & 0xff) << 56)
            };
            put_u64_le(b, loc as usize, value);
            fixed += 1;
            if next == 0 {
                break;
            }
            loc = loc.saturating_add(next * 8);
        }
    }
    Ok(fixed)
}

fn rewrite_tpidrro(b: &mut [u8], m: Mapping) -> usize {
    let mut n = 0;
    let mut off = m.foff as usize;
    let end = (m.foff + m.size) as usize;
    while off + 4 <= end {
        let w = u32_le(b, off);
        if w & MRS_TPIDRRO_MASK == MRS_TPIDRRO {
            put_u32_le(b, off, MOV_FROM_X18 | (w & 0x1f));
            n += 1;
        }
        off += 4;
    }
    n
}

const MACH_MAGIC_64: u32 = 0xfeed_facf;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const LC_SEGMENT_64: u32 = 0x19;
const LC_ID_DYLIB: u32 = 0x0d;
const SECT_INSTR_PURE: u32 = 0x8000_0000;
const SECT_INSTR_SOME: u32 = 0x0000_0400;
const INSN_NOP: u32 = 0xd503_201f;
const INSN_RET: u32 = 0xd65f_03c0;
const INSN_RETAA: u32 = 0xd65f_0bff;
const INSN_RETAB: u32 = 0xd65f_0fff;
const INSN_BR: u32 = 0xd61f_0000; // BLR: | 1<<21
const AUTH_BRANCH_MASK: u32 = 0xffdf_f800;
const AUTH_BRANCH_REG: u32 = 0xd71f_0800; // BRAA/BRAB/BLRAA/BLRAB Xn, Xm
const AUTH_BRANCH_ZERO: u32 = 0xd61f_0800; // BRAAZ/BRABZ/BLRAAZ/BLRABZ Xn (Rm = 31)
const PAC_AUT_MASK: u32 = 0xffff_e000;
const PAC_AUT: u32 = 0xdac1_0000; // PACIA..AUTDB Xd, Xn
const PAC_AUT_ZERO: u32 = 0xdac1_2000; // PACIZA..AUTDZB Xd (Rn = 31)
const XPACD_MASK: u32 = 0xffff_ffe0;
const XPACD: u32 = 0xdac1_47e0; // XPACD Xd
const XPACI: u32 = 0xdac1_43e0; // XPACI Xd
const STUB_LOAD: u32 = 0xf940_0230; // LDR X16, [X17]
const STUB_BRANCH: u32 = 0xd71f_0a11; // BRAA X16, X17
const LDRAA_MASK: u32 = 0xff20_0400;
const LDRAA: u32 = 0xf820_0400; // LDRAA/LDRAB Xt, [Xn, #imm]{!}
const LDR_UNSIGNED_OFF: u32 = 0xf940_0000; // LDR Xt, [Xn, #imm12*8]
const LDUR_UNSCALED: u32 = 0xf840_0000; // LDUR Xt, [Xn, #imm9]
const LDR_PRE_INDEX: u32 = 0xf840_0c00; // LDR Xt, [Xn, #imm9]!
const LDAPR_MASK: u32 = 0x3fff_fc00;
const LDAPR: u32 = 0x38bf_c000; // LDAPR{B,H} Wt/Xt, [Xn] (size in bits 31:30)
const LDAR: u32 = 0x08df_fc00; // LDAR{B,H} Wt/Xt, [Xn]

// plain_ldapr is LDAPR's LDAR, or 0 where w is no LDAPR.
fn plain_ldapr(w: u32) -> u32 {
    if w & LDAPR_MASK != LDAPR {
        return 0;
    }
    LDAR | (w & 0xc000_03ff)
}

// plain_pauth is w's plain form, or 0 where w is none of the rewritten ones.
fn plain_pauth(w: u32) -> u32 {
    if w == INSN_RETAA || w == INSN_RETAB {
        return INSN_RET;
    }
    if w & AUTH_BRANCH_MASK == AUTH_BRANCH_REG || (w & AUTH_BRANCH_MASK == AUTH_BRANCH_ZERO && w & 0x1f == 0x1f) {
        return INSN_BR | (w & (1 << 21)) | (w & (0x1f << 5));
    }
    if w & PAC_AUT_MASK == PAC_AUT
        || (w & PAC_AUT_MASK == PAC_AUT_ZERO && (w >> 5) & 0x1f == 0x1f)
        || w & XPACD_MASK == XPACD
    {
        return INSN_NOP;
    }
    if w & LDRAA_MASK == LDRAA {
        let rn = (w >> 5) & 0x1f;
        let rt = w & 0x1f;
        let off = (((w >> 12) & 0x1ff) as i32 - ((w >> 13) & 0x200) as i32) * 8;
        if w & (1 << 11) != 0 {
            if rn == rt || !(-256..=255).contains(&off) {
                return 0;
            }
            return LDR_PRE_INDEX | (((off as u32) & 0x1ff) << 12) | (rn << 5) | rt;
        }
        if off >= 0 {
            return LDR_UNSIGNED_OFF | (((off / 8) as u32) << 10) | (rn << 5) | rt;
        }
        if off >= -256 {
            return LDUR_UNSCALED | (((off as u32) & 0x1ff) << 12) | (rn << 5) | rt;
        }
    }
    0
}

// Images whose code checks itself: corecrypto's FIPS self-test hashes its own __TEXT.
fn is_code_keep(name: &str) -> bool {
    name == "/usr/lib/system/libcorecrypto.dylib"
}

fn rewrite_stubs(b: &mut [u8], m: Mapping) -> usize {
    let mut n = 0;
    let mut off = m.foff as usize;
    let end = (m.foff + m.size) as usize;
    while off + 8 <= end {
        if u32_le(b, off) == STUB_LOAD && u32_le(b, off + 4) == STUB_BRANCH {
            put_u32_le(b, off + 4, plain_pauth(STUB_BRANCH));
            n += 1;
        }
        off += 4;
    }
    n
}

fn install_name(b: &[u8], cmds: &[[u64; 3]]) -> String {
    for &[lc, cmd, size] in cmds {
        if cmd != u64::from(LC_ID_DYLIB) || size < 24 {
            continue;
        }
        let at = u64::from(u32_le(b, (lc + 8) as usize));
        if at >= size {
            return String::new();
        }
        let mut name = &b[(lc + at) as usize..(lc + size) as usize];
        if let Some(i) = name.iter().position(|&c| c == 0) {
            name = &name[..i];
        }
        return String::from_utf8_lossy(name).into_owned();
    }
    String::new()
}

fn rewrite_code(b: &mut [u8], m: Mapping, o: Options) -> usize {
    let mut n = 0;
    let mut images = 0usize;
    let end = m.foff + m.size;
    let mut h = m.foff;
    while h + 32 <= end {
        if u32_le(b, h as usize) != MACH_MAGIC_64 || u32_le(b, (h + 4) as usize) != CPU_TYPE_ARM64 {
            h += 0x1000;
            continue;
        }
        images += 1;
        let ncmds = u32_le(b, (h + 16) as usize);
        let cmds_end = h + 32 + u64::from(u32_le(b, (h + 20) as usize));
        if cmds_end > end {
            h += 0x1000;
            continue;
        }
        let mut cmds = Vec::new();
        let mut lc = h + 32;
        for _ in 0..ncmds {
            if lc + 8 > cmds_end {
                break;
            }
            let cmd = u32_le(b, lc as usize);
            let size = u64::from(u32_le(b, (lc + 4) as usize));
            if size < 8 || lc + size > cmds_end {
                break;
            }
            cmds.push([lc, u64::from(cmd), size]);
            lc += size;
        }
        if is_code_keep(&install_name(b, &cmds)) {
            h += 0x1000;
            continue;
        }
        for &[lc, cmd, size] in &cmds {
            if cmd != u64::from(LC_SEGMENT_64) || size < 72 {
                continue;
            }
            let mut nsects = u64::from(u32_le(b, (lc + 64) as usize));
            let mut s = lc + 72;
            while s + 80 <= lc + size && nsects > 0 {
                let addr = u64_le(b, (s + 32) as usize);
                let ssize = u64_le(b, (s + 40) as usize);
                let flags = u32_le(b, (s + 64) as usize);
                if flags & (SECT_INSTR_PURE | SECT_INSTR_SOME) != 0
                    && addr >= m.addr
                    && addr.checked_add(ssize).is_some_and(|e| e <= m.addr + m.size)
                {
                    let from = (m.foff + addr - m.addr) as usize;
                    let sect_end = from + ssize as usize;
                    let mut off = from;
                    while off + 4 <= sect_end {
                        let w = u32_le(b, off);
                        let mut p = plain_pauth(w);
                        if p == 0 && o.no_pauth && w & XPACD_MASK == XPACI {
                            p = INSN_NOP;
                        }
                        if p == 0 && o.ldar {
                            p = plain_ldapr(w);
                        }
                        if p != 0 {
                            put_u32_le(b, off, p);
                            n += 1;
                        }
                        off += 4;
                    }
                }
                s += 80;
                nsects -= 1;
            }
        }
        h += 0x1000;
    }
    if images == 0 && o.no_pauth {
        n += rewrite_stubs(b, m);
    }
    n
}

struct Replaced {
    uuid: String,
    words: HashMap<u64, u32>,
}

struct PatchContext {
    patches: &'static [CodePatch],
    replaced: Mutex<Replaced>,
}

impl PatchContext {
    fn select_code_patches(dir: &Path) -> Self {
        let mut patches = CODE_PATCHES;
        let mut uuid = String::new();
        if let Ok(f) = fs::File::open(dir.join("dyld_shared_cache_arm64e")) {
            let mut raw = [0u8; 16];
            if f.read_exact_at(&mut raw, 0x58).is_ok() {
                let id = hex(&raw);
                if let Some(p) = patches_by_cache(&id) {
                    patches = p;
                    if restore_for_gpu_by_cache(&id) {
                        uuid = id;
                    }
                }
            }
        }
        Self { patches, replaced: Mutex::new(Replaced { uuid, words: HashMap::new() }) }
    }

    fn default_patches() -> Self {
        Self { patches: CODE_PATCHES, replaced: Mutex::new(Replaced { uuid: String::new(), words: HashMap::new() }) }
    }

    fn apply_code_patches(&self, b: &mut [u8]) -> Result<usize> {
        let maps = plain_mappings(b)?;
        let mut todo: Vec<(&CodePatch, usize)> = Vec::new();
        let mut done = 0usize;
        for p in self.patches {
            for m in &maps {
                if p.addr < m.addr || p.addr >= m.addr + m.size {
                    continue;
                }
                let off = (m.foff + p.addr - m.addr) as usize;
                let need = p.words.len().max(p.expect.len()) * 4;
                if b.len() - off < need {
                    return Err(errorf!("patch at {:#x} is out of range", p.addr));
                }
                let same = p.words.iter().enumerate().all(|(i, &w)| u32_le(b, off + i * 4) == w);
                if !same {
                    for (i, &w) in p.expect.iter().enumerate() {
                        let have = u32_le(b, off + i * 4);
                        if have != w {
                            return Err(errorf!("patch at {:#x}: found {have:#x}, not {w:#x}", p.addr));
                        }
                    }
                    todo.push((p, off));
                }
                done += 1;
                break;
            }
        }
        let mut replaced = self.replaced.lock().unwrap();
        for (p, off) in todo {
            for (i, &w) in p.words.iter().enumerate() {
                if !replaced.uuid.is_empty() {
                    let orig = u32_le(b, off + i * 4);
                    replaced.words.insert(p.addr + (i as u64) * 4, orig);
                }
                put_u32_le(b, off + i * 4, w);
            }
        }
        Ok(done)
    }

    fn save_replaced(&self, dir: &Path) -> Result<()> {
        let replaced = self.replaced.lock().unwrap();
        if replaced.uuid.is_empty() || replaced.words.is_empty() {
            return Ok(());
        }
        let path = dir.join(RESTORE_FILE);
        let mut words = replaced.words.clone();
        if let Ok(b) = read_file(&path) {
            let text = String::from_utf8_lossy(&b);
            let mut lines = text.split('\n');
            if lines.next() == Some(format!("uuid {}", replaced.uuid).as_str()) {
                for l in lines {
                    if let Some((a, w)) = parse_restore_line(l) {
                        words.insert(a, w);
                    }
                }
            }
        }
        let mut addrs: Vec<u64> = words.keys().copied().collect();
        addrs.sort_unstable();
        let mut out = format!("uuid {}\n", replaced.uuid);
        for a in addrs {
            out.push_str(&format!("{a:x} {:08x}\n", words[&a]));
        }
        write_file_atomic(path, out.as_bytes())
    }

    fn save_restore_files(&self, dir: &Path) -> Result<()> {
        self.save_replaced(dir)?;
        save_apps_restore(dir)
    }
}

fn parse_restore_line(line: &str) -> Option<(u64, u32)> {
    let mut parts = line.split_whitespace();
    let a = u64::from_str_radix(parts.next()?, 16).ok()?;
    let w = u32::from_str_radix(parts.next()?, 16).ok()?;
    Some((a, w))
}

// save_apps_restore writes dir's APPS_RESTORE_FILE from its RESTORE_FILE, where there is one for
// a cache with a list of its own.
fn save_apps_restore(dir: &Path) -> Result<()> {
    let Ok(b) = read_file(dir.join(RESTORE_FILE)) else {
        return Ok(());
    };
    let text = String::from_utf8_lossy(&b);
    let trimmed = text.trim_end_matches('\n');
    let mut lines = trimmed.split('\n');
    let Some(first) = lines.next() else {
        return Ok(());
    };
    let Some(id) = first.strip_prefix("uuid ") else {
        return Ok(());
    };
    let Some(patches) = patches_by_cache(id) else {
        return Ok(());
    };
    if !restore_for_gpu_by_cache(id) || patches.len() < WINDOW_SERVER_PATCHES {
        return Ok(());
    }
    let mut server = HashSet::new();
    for p in &patches[..WINDOW_SERVER_PATCHES] {
        for i in 0..p.words.len() {
            server.insert(p.addr + (i as u64) * 4);
        }
    }
    let mut out = format!("{first}\n");
    for l in lines {
        if let Some((a, _)) = parse_restore_line(l) {
            if !server.contains(&a) {
                out.push_str(l);
                out.push('\n');
            }
        }
    }
    let path = dir.join(APPS_RESTORE_FILE);
    if let Ok(old) = read_file(&path) {
        if old == out.as_bytes() {
            return Ok(());
        }
    }
    write_file_atomic(path, out.as_bytes())
}

/// Options are the host-dependent parts of the preparation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// LDAPR to LDAR: for a host without RCpc.
    pub ldar: bool,
    /// XPACI to NOP, the stubs' BRAA to BR: for a host without PAuth.
    pub no_pauth: bool,
}

const AT_HWCAP: u64 = 16;
const HWCAP_LRCPC: u64 = 1 << 15;
const HWCAP_PACA: u64 = 1 << 30;

/// HostOptions are the options for the machine fwprep runs on.
pub fn host_options() -> Options {
    let linux = cfg!(any(target_os = "linux", target_os = "android"));
    Options {
        ldar: cfg!(all(target_os = "linux", target_arch = "aarch64")) && !host_hw_cap(HWCAP_LRCPC),
        no_pauth: linux && cfg!(target_arch = "aarch64") && !host_hw_cap(HWCAP_PACA),
    }
}

// host_hw_cap reports whether AT_HWCAP has bit; true where the auxiliary vector cannot be read.
fn host_hw_cap(bit: u64) -> bool {
    let Ok(aux) = fs::read("/proc/self/auxv") else {
        return true;
    };
    let mut i = 0;
    while i + 16 <= aux.len() {
        if u64_le(&aux, i) == AT_HWCAP {
            return u64_le(&aux, i + 8) & bit != 0;
        }
        i += 16;
    }
    true
}

pub(crate) fn is_cache_file_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("dyld_shared_cache_arm64e") else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let Some(rest) = rest.strip_prefix('.') else {
        return false;
    };
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return false;
    }
    let tail = &rest[digits_len..];
    if tail.is_empty() {
        return true;
    }
    let Some(suffix) = tail.strip_prefix(".dyld") else {
        return false;
    };
    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_lowercase())
}

fn glob_cache_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(path_err("open", dir)(e)),
    };
    let mut all = Vec::new();
    for entry in rd {
        let entry = entry.map_err(path_err("readdirent", dir))?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("dyld_shared_cache_arm64e") {
            all.push(entry.path());
        }
    }
    all.sort();
    Ok(all)
}

/// An install can leave these out before unpacking. The standalone cache command
/// also accepts a directory that already contains them.
pub(crate) fn discard_cache_file(name: &str) -> bool {
    if !name.starts_with("dyld_shared_cache_arm64e") {
        return false;
    }
    matches!(Path::new(name).extension().and_then(|e| e.to_str()), Some("atlas" | "symbols" | "map"))
}

/// prepare_cache prepares the cache files in dir in place and deletes what the device has no
/// use for (the symbols, the atlas).
pub fn prepare_cache<F>(dir: &Path, o: Options, progress: F) -> Result<()>
where
    F: FnMut(usize, usize) + Send,
{
    let ctx = PatchContext::select_code_patches(dir);
    let all = glob_cache_files(dir)?;
    let mut files = Vec::new();
    for p in all {
        let base = p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
        if discard_cache_file(&base) {
            remove(&p)?;
        } else {
            files.push(p);
        }
    }
    let total = files.len();
    let workers = num_cpu().max(1).min(total.max(1));
    let cursor = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let state: Mutex<(Option<Error>, F)> = Mutex::new((None, progress));

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let idx = cursor.fetch_add(1, Ordering::Relaxed);
                if idx >= files.len() {
                    break;
                }
                let p = &files[idx];
                let res = prepare_cache_file_with(p, o, Some(&ctx));
                let mut guard = state.lock().unwrap();
                if let Err(err) = res {
                    if guard.0.is_none() {
                        let base = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        guard.0 = Some(err.wrap(base));
                    }
                }
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                (guard.1)(n, total);
            });
        }
    });

    let failure = state.into_inner().unwrap().0;
    if let Some(err) = failure {
        return Err(err);
    }
    ctx.save_restore_files(dir)
}

/// The standalone cache command knows the UUID before any worker starts. During
/// install a subcache may be unpacked before the main file, so leave the small
/// UUID-dependent patch list for `patch_cache` once all files are present.
pub fn prepare_cache_file(path: &Path, o: Options, patch: bool) -> Result<()> {
    let ctx = patch.then(PatchContext::default_patches);
    prepare_cache_file_with(path, o, ctx.as_ref())
}

fn prepare_cache_file_with(path: &Path, o: Options, ctx: Option<&PatchContext>) -> Result<()> {
    map_file(path, |b| {
        if !b.starts_with(b"dyld_v1") {
            return Ok(());
        }
        let slide = slide_mappings(b)?;
        for m in slide {
            if m.sfsize == 0 {
                continue;
            }
            apply_slide_v5(b, m)?;
        }
        let plain = plain_mappings(b)?;
        for m in plain {
            if m.initp & 4 != 0 {
                rewrite_tpidrro(b, m);
                rewrite_code(b, m, o);
            }
        }
        if let Some(ctx) = ctx {
            ctx.apply_code_patches(b)?;
        }
        Ok(())
    })
}

// map_file gives fn the file, mapped shared and writable: what fn changes is the file's.
// Sealed read-only cache files are made temporarily owner-writable and restored once unmapped.
fn map_file(path: &Path, f: impl FnOnce(&mut [u8]) -> Result<()>) -> Result<()> {
    struct RestoreMode<'a> {
        path: &'a Path,
        mode: Option<u32>,
    }
    impl Drop for RestoreMode<'_> {
        fn drop(&mut self) {
            if let Some(mode) = self.mode {
                let _ = chmod(self.path, mode);
            }
        }
    }

    let mut restore = RestoreMode { path, mode: None };
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            if let Ok(st) = stat(path) {
                let perm = st.permissions().mode() & 0o777;
                if perm & 0o200 == 0 && chmod(path, perm | 0o200).is_ok() {
                    restore.mode = Some(perm);
                    OpenOptions::new().read(true).write(true).open(path).map_err(path_err("open", path))?
                } else {
                    return Err(path_err("open", path)(err));
                }
            } else {
                return Err(path_err("open", path)(err));
            }
        }
        Err(err) => return Err(path_err("open", path)(err)),
    };
    let info = file.metadata().map_err(path_err("stat", path))?;
    if info.len() < 0x200 {
        return Ok(());
    }
    // SAFETY: exclusive in-process writable mapping over a valid open file descriptor.
    let mut mmap = unsafe { MmapMut::map_mut(&file) }.map_err(path_err("mmap", path))?;
    let res = f(&mut mmap);
    drop(mmap);
    drop(file);
    drop(restore);
    res
}

/// patch_cache makes the code patches alone, in a prepared cache: for a patch added since.
pub fn patch_cache(dir: &Path) -> Result<()> {
    let ctx = PatchContext::select_code_patches(dir);
    let all = glob_cache_files(dir)?;
    for p in all {
        let base = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !is_cache_file_name(&base) {
            continue;
        }
        map_file(&p, |b| {
            if !b.starts_with(b"dyld_v1") {
                return Ok(());
            }
            ctx.apply_code_patches(b)?;
            Ok(())
        })
        .map_err(|err| err.wrap(base))?;
    }
    ctx.save_restore_files(dir)
}

const WATCH_CACHE_PATCH_VERSION: &str = "2\n"; // 1: the empty face gallery; 2: appsRestoreFile

pub fn refresh_watch_cache_patches(root: &Path) -> Result<()> {
    if !crate::launchd::is_watch(root) {
        return Ok(());
    }
    let dir = root.join("System/Library/Caches/com.apple.dyld");
    if !exists(dir.join("dyld_shared_cache_arm64e")) {
        return Ok(()); // no cache yet: an install prepares it with this list
    }
    let stamp = root.join("System/Library/Caches/idroid/cache-patches.version");
    if let Ok(b) = read_file(&stamp) {
        if b == WATCH_CACHE_PATCH_VERSION.as_bytes() {
            return Ok(());
        }
    }
    patch_cache(&dir)?;
    if let Some(parent) = stamp.parent() {
        mkdir_all(parent, 0o755)?;
    }
    write_file_atomic(stamp, WATCH_CACHE_PATCH_VERSION.as_bytes())
}

// mac-1: libmalloc fallback; mac-2: .resolve/33, umask perms, 8-bit FB, LaunchAgents prune
const MAC_CACHE_PATCH_VERSION: &str = "mac-2\n";

pub fn refresh_mac_cache_patches(root: &Path) -> Result<()> {
    if !crate::launchd::is_mac(root) {
        return Ok(());
    }
    let mut dir = None;
    for rel in ["System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld", "System/Library/dyld"] {
        let cand = root.join(rel);
        if exists(cand.join("dyld_shared_cache_arm64e")) {
            dir = Some(cand);
            break;
        }
    }
    let Some(dir) = dir else {
        return Ok(());
    };
    let stamp = root.join("System/Library/Caches/idroid/cache-patches.version");
    if let Ok(b) = read_file(&stamp) {
        if b == MAC_CACHE_PATCH_VERSION.as_bytes() {
            return Ok(());
        }
    }
    patch_cache(&dir)?;
    crate::macos::repair_macos_data(root)?;
    if let Some(parent) = stamp.parent() {
        mkdir_all(parent, 0o755)?;
    }
    write_file_atomic(stamp, MAC_CACHE_PATCH_VERSION.as_bytes())
}

/// clone_cache puts the firmware's cache files from src into dir, as clones where the file
/// system has them (APFS), for prepare_cache to prepare.
pub fn clone_cache(src: &Path, dir: &Path) -> Result<()> {
    let all = glob_cache_files(src)?;
    if all.is_empty() {
        return Err(errorf!("no dyld_shared_cache_arm64e* in {}", src.display()));
    }
    mkdir_all(dir, 0o755)?;
    for p in all {
        let Some(base) = p.file_name() else {
            continue;
        };
        let base_str = base.to_string_lossy();
        if !is_cache_file_name(&base_str) {
            continue;
        }
        let to = dir.join(base);
        let _ = remove(&to);
        if cfg!(target_os = "macos")
            && Command::new("cp").arg("-c").arg(&p).arg(&to).status().is_ok_and(|s| s.success())
        {
            continue;
        }
        copy_file(&p, &to)?;
    }
    Ok(())
}

pub fn cache_cmd(args: &[String]) -> Result<()> {
    let mut fl = FlagSet::new("cache");
    fl.string("from", "", "the firmware's cache directory, copied into DIR first (DIR is otherwise prepared in place)");
    fl.bool("patch-only", false, "only the code patches, in a prepared DIR");
    let mut o = host_options();
    fl.bool("ldar", o.ldar, "rewrite LDAPR to LDAR, for a device without RCpc (the default on such a device)");
    fl.bool(
        "nopauth",
        o.no_pauth,
        "rewrite XPACI and the stubs' BRAA, for a device without PAuth (the default on such a device)",
    );
    fl.parse(args)?;
    let from = fl.get_str("from");
    let patch_only = fl.get_bool("patch-only");
    o.ldar = fl.get_bool("ldar");
    o.no_pauth = fl.get_bool("nopauth");
    if fl.narg() != 1 || (!from.is_empty() && patch_only) {
        return Err(Error::Usage);
    }
    let dir_arg = fl.arg(0);
    let dir = Path::new(&dir_arg);
    if patch_only {
        return patch_cache(dir);
    }
    if !from.is_empty() {
        clone_cache(Path::new(&from), dir)?;
    }
    prepare_cache(dir, o, |done, total| println!("progress {done} {total}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testutil::TempDir;
    use crate::util::write_file;

    // Encodings from the assembler (clang -arch arm64e).
    const PAUTH_CASES: &[(&str, u32, u32)] = &[
        ("retab", 0xd65f_0fff, 0xd65f_03c0),
        ("retaa", 0xd65f_0bff, 0xd65f_03c0),
        ("braa x9, x13 -> br x9", 0xd71f_092d, 0xd61f_0120),
        ("blrab x1, x2 -> blr x1", 0xd73f_0c22, 0xd63f_0020),
        ("braaz x3 -> br x3", 0xd61f_087f, 0xd61f_0060),
        ("blrabz x4 -> blr x4", 0xd63f_0c9f, 0xd63f_0080),
        ("pacia x9, x13", 0xdac1_01a9, INSN_NOP),
        ("autdb x1, x2", 0xdac1_1c41, INSN_NOP),
        ("paciza x5", 0xdac1_23e5, INSN_NOP),
        ("autdzb x6", 0xdac1_3fe6, INSN_NOP),
        ("ldraa x0, [x1, #8] -> ldr", 0xf820_1420, 0xf940_0420),
        ("ldrab x2, [sp, #4088] -> ldr", 0xf8bf_f7e2, 0xf947_ffe2),
        ("ldraa x0, [x1, #-8] -> ldur", 0xf87f_f420, 0xf85f_8020),
        ("ldrab x0, [sp, #-256] -> ldur", 0xf8fe_07e0, 0xf850_03e0),
        ("ldraa x0, [x1, #-264]: no LDR takes it", 0xf87d_f420, 0),
        ("ldraa x0, [x1, #-4096]: no LDR takes it", 0xf860_0420, 0),
        ("ldraa x0, [x1, #8]! -> ldr pre-index", 0xf820_1c20, 0xf840_8c20),
        ("ldraa x0, [x1, #-256]! -> ldr pre-index", 0xf87e_0c20, 0xf850_0c20),
        ("ldraa x0, [x1, #248]! -> ldr pre-index", 0xf821_fc20, 0xf84f_8c20),
        ("ldraa x0, [x1, #256]!: no LDR takes it", 0xf822_0c20, 0),
        ("xpacd x17", 0xdac1_47f1, INSN_NOP),
        ("xpaci x0: left (Options.NoPauth)", 0xdac1_43e0, 0),
        ("pacga x0, x1, x2: left", 0x9ac2_3020, 0),
        ("fjcvtzs w0, d1: left", 0x1e7e_0020, 0),
        ("pacibsp: a hint, left", 0xd503_237f, 0),
        ("ret", 0xd65f_03c0, 0),
    ];

    #[test]
    fn test_plain_pauth() {
        for &(name, input, want) in PAUTH_CASES {
            let got = plain_pauth(input);
            assert_eq!(got, want, "{name}: {input:#010x} -> {got:#010x}, want {want:#010x}");
        }
    }

    // One image in an executable mapping, named `name` (LC_ID_DYLIB): a retab and a pacia in its
    // __text, data that looks like a pacia in its __const.
    fn pauth_image(name: &str) -> (Vec<u8>, Mapping) {
        const BASE: u64 = 0x1_8000_0000;
        const FOFF: usize = 0x4000;
        let mut b = vec![0u8; FOFF + 0x3000];
        const SEG_SIZE: usize = 72 + 2 * 80;
        const ID_SIZE: usize = 24 + 64;
        let h = FOFF;
        put_u32_le(&mut b, h, MACH_MAGIC_64);
        put_u32_le(&mut b, h + 4, CPU_TYPE_ARM64);
        put_u32_le(&mut b, h + 16, 2); // ncmds
        put_u32_le(&mut b, h + 20, (SEG_SIZE + ID_SIZE) as u32);
        let lc = h + 32;
        put_u32_le(&mut b, lc, LC_SEGMENT_64);
        put_u32_le(&mut b, lc + 4, SEG_SIZE as u32);
        b[lc + 8..lc + 8 + 6].copy_from_slice(b"__TEXT");
        put_u32_le(&mut b, lc + 64, 2); // nsects
        let mut sect = |s: usize, sname: &[u8], addr: u64, size: u64, flags: u32| {
            b[s..s + sname.len()].copy_from_slice(sname);
            b[s + 16..s + 16 + 6].copy_from_slice(b"__TEXT");
            put_u64_le(&mut b, s + 32, addr);
            put_u64_le(&mut b, s + 40, size);
            put_u32_le(&mut b, s + 64, flags);
        };
        sect(lc + 72, b"__text", BASE + 0x1000, 8, SECT_INSTR_PURE | SECT_INSTR_SOME);
        sect(lc + 152, b"__const", BASE + 0x2000, 4, 0);
        let id = lc + SEG_SIZE;
        put_u32_le(&mut b, id, LC_ID_DYLIB);
        put_u32_le(&mut b, id + 4, ID_SIZE as u32);
        put_u32_le(&mut b, id + 8, 24);
        b[id + 24..id + 24 + name.len()].copy_from_slice(name.as_bytes());
        put_u32_le(&mut b, FOFF + 0x1000, 0xd65f_0fff); // retab
        put_u32_le(&mut b, FOFF + 0x1004, 0xdac1_01a9); // pacia
        put_u32_le(&mut b, FOFF + 0x2000, 0xdac1_01a9); // data that looks like pacia
        (b, Mapping { addr: BASE, size: 0x3000, foff: FOFF as u64, sfoff: 0, sfsize: 0, initp: 5 })
    }

    fn words(b: &[u8], offs: &[usize]) -> Vec<u32> {
        offs.iter().map(|&o| u32_le(b, o)).collect()
    }

    #[test]
    fn test_rewrite_pauth_sections() {
        let (mut b, m) = pauth_image("/usr/lib/libobjc.A.dylib");
        assert_eq!(rewrite_code(&mut b, m, Options::default()), 2);
        let foff = m.foff as usize;
        assert_eq!(words(&b, &[foff + 0x1000, foff + 0x1004, foff + 0x2000]), vec![INSN_RET, INSN_NOP, 0xdac1_01a9]);
        assert_eq!(rewrite_code(&mut b, m, Options::default()), 0);
    }

    #[test]
    fn test_rewrite_stubs() {
        const FOFF: usize = 0x4000;
        let mut b = vec![0u8; FOFF + 0x1000];
        let initial = [
            0xb02c_f191,
            0x9139_a231,
            STUB_LOAD,
            STUB_BRANCH, // adrp x17; add x17; ldr x16, [x17]; braa x16, x17
            STUB_BRANCH, // the branch's bits alone: data
            0xdac1_43f1,
            0xd65f_0fff, // xpaci, retab: not a stub's
            STUB_LOAD,
            0xd61f_0200, // rewritten already
        ];
        for (i, &w) in initial.iter().enumerate() {
            put_u32_le(&mut b, FOFF + 0x800 + i * 4, w);
        }
        let m = Mapping { addr: 0x1_8813_4000, size: 0x1000, foff: FOFF as u64, sfoff: 0, sfsize: 0, initp: 5 };
        let stubs = vec![
            0xb02c_f191,
            0x9139_a231,
            STUB_LOAD,
            0xd61f_0200,
            STUB_BRANCH,
            0xdac1_43f1,
            0xd65f_0fff,
            STUB_LOAD,
            0xd61f_0200,
        ];
        let mut unchanged = stubs.clone();
        unchanged[3] = STUB_BRANCH;
        let read9 = |b: &[u8]| (0..9).map(|i| u32_le(b, FOFF + 0x800 + i * 4)).collect::<Vec<_>>();

        assert_eq!(rewrite_code(&mut b, m, Options::default()), 0);
        assert_eq!(read9(&b), unchanged);
        assert_eq!(rewrite_code(&mut b, m, Options { ldar: true, no_pauth: false }), 0);
        assert_eq!(read9(&b), unchanged);
        assert_eq!(rewrite_code(&mut b, m, Options { ldar: false, no_pauth: true }), 1);
        assert_eq!(read9(&b), stubs);
        assert_eq!(rewrite_code(&mut b, m, Options { ldar: false, no_pauth: true }), 0);
        assert_eq!(read9(&b), stubs);
    }

    #[test]
    fn test_rewrite_code_xpaci() {
        for o in [Options::default(), Options { ldar: false, no_pauth: true }] {
            let (mut b, m) = pauth_image("/usr/lib/libobjc.A.dylib");
            let foff = m.foff as usize;
            put_u32_le(&mut b, foff + 0x1000, 0xdac1_43f1); // xpaci x17
            put_u32_le(&mut b, foff + 0x1004, 0xd503_20ff); // xpaclri
            rewrite_code(&mut b, m, o);
            let want = if o.no_pauth { vec![INSN_NOP, 0xd503_20ff] } else { vec![0xdac1_43f1, 0xd503_20ff] };
            assert_eq!(words(&b, &[foff + 0x1000, foff + 0x1004]), want);
        }
    }

    #[test]
    fn test_rewrite_stubs_not_in_images() {
        let (mut b, m) = pauth_image("/usr/lib/libobjc.A.dylib");
        let foff = m.foff as usize;
        put_u32_le(&mut b, foff + 0x2000, STUB_LOAD);
        put_u32_le(&mut b, foff + 0x2004, STUB_BRANCH);
        assert_eq!(rewrite_code(&mut b, m, Options { ldar: false, no_pauth: true }), 2);
        assert_eq!(words(&b, &[foff + 0x2000, foff + 0x2004]), vec![STUB_LOAD, STUB_BRANCH]);
    }

    #[test]
    fn test_plain_ldapr() {
        let cases = [
            ("ldapr x0, [x1]", 0xf8bf_c020u32, 0xc8df_fc20u32),
            ("ldapr w5, [x6]", 0xb8bf_c0c5, 0x88df_fcc5),
            ("ldaprb w2, [x3]", 0x38bf_c062, 0x08df_fc62),
            ("ldaprh w4, [sp]", 0x78bf_c3e4, 0x48df_ffe4),
            ("ldapr xzr, [x7]", 0xf8bf_c0ff, 0xc8df_fcff),
            ("ldar x0, [x1]: left", 0xc8df_fc20, 0),
            ("retab: not this one's", 0xd65f_0fff, 0),
        ];
        for (name, input, want) in cases {
            assert_eq!(plain_ldapr(input), want, "{name}");
        }
    }

    #[test]
    fn test_rewrite_code_ldar() {
        for o in [Options::default(), Options { ldar: true, no_pauth: false }] {
            let (mut b, m) = pauth_image("/usr/lib/libobjc.A.dylib");
            let foff = m.foff as usize;
            put_u32_le(&mut b, foff + 0x1004, 0xf8bf_c020); // ldapr x0, [x1]
            rewrite_code(&mut b, m, o);
            let want = if o.ldar { 0xc8df_fc20 } else { 0xf8bf_c020 };
            assert_eq!(u32_le(&b, foff + 0x1004), want);
        }
    }

    #[test]
    fn test_rewrite_pauth_keeps_corecrypto() {
        let (mut b, m) = pauth_image("/usr/lib/system/libcorecrypto.dylib");
        assert_eq!(rewrite_code(&mut b, m, Options { ldar: true, no_pauth: false }), 0);
    }

    #[test]
    fn test_malformed_cache_header() {
        let build = |mutate: fn(&mut [u8])| {
            let mut b = vec![0u8; 0x200];
            b[..15].copy_from_slice(b"dyld_v1  arm64e");
            mutate(&mut b);
            b
        };
        let cases: &[(&str, fn(&mut [u8]))] = &[
            ("slide mapping table", |b| {
                put_u32_le(b, 0x138, 0x10000);
                put_u32_le(b, 0x13c, 1);
            }),
            ("plain mapping table", |b| {
                put_u32_le(b, 0x10, 0x10000);
                put_u32_le(b, 0x14, 1);
            }),
            ("mapping out of the file", |b| {
                put_u32_le(b, 0x10, 0x40);
                put_u32_le(b, 0x14, 1);
                put_u64_le(b, 0x40 + 8, 0x1000);
                put_u64_le(b, 0x40 + 16, 0x1000);
            }),
            ("slide info out of the file", |b| {
                put_u32_le(b, 0x138, 0x40);
                put_u32_le(b, 0x13c, 1);
                put_u64_le(b, 0x40 + 24, 0x2000);
                put_u64_le(b, 0x40 + 32, 0x100);
            }),
            ("rebase chain out of the file", |b| {
                put_u32_le(b, 0x138, 0x80);
                put_u32_le(b, 0x13c, 1);
                put_u64_le(b, 0x80 + 8, 0x100);
                put_u64_le(b, 0x80 + 24, 0x180);
                put_u64_le(b, 0x80 + 32, 0x40);
                put_u32_le(b, 0x180, 5);
                put_u32_le(b, 0x180 + 4, 0x1000);
                put_u32_le(b, 0x180 + 8, 1);
                b[0x180 + 24..0x180 + 26].copy_from_slice(&0x01f8u16.to_le_bytes());
                put_u64_le(b, 0x1f8, 1u64 << 52);
            }),
        ];
        for &(name, mutate) in cases {
            let dir = TempDir::new();
            let path = dir.join("dyld_shared_cache_arm64e");
            write_file(&path, &build(mutate), 0o644).unwrap();
            assert!(prepare_cache_file(&path, Options::default(), true).is_err(), "{name}: malformed cache accepted");
        }
    }

    fn patch_cache_file(second_size: usize) -> Vec<u8> {
        let mut b = vec![0u8; 0x2000 + second_size];
        b[..15].copy_from_slice(b"dyld_v1  arm64e");
        let tbl = 0x40usize;
        put_u32_le(&mut b, 0x10, tbl as u32);
        put_u32_le(&mut b, 0x14, 2);
        let maps = [(0x10000u64, 0x1000u64, 0x1000u64), (0x20000u64, second_size as u64, 0x2000u64)];
        for (i, (addr, size, foff)) in maps.into_iter().enumerate() {
            let p = tbl + i * 32;
            put_u64_le(&mut b, p, addr);
            put_u64_le(&mut b, p + 8, size);
            put_u64_le(&mut b, p + 16, foff);
        }
        put_u32_le(&mut b, 0x1040, 0x1111_1111);
        put_u32_le(&mut b, 0x2040, 0x2222_2222);
        if second_size >= 0x48 {
            put_u32_le(&mut b, 0x2044, 0x3333_3333);
        }
        b
    }

    #[test]
    fn test_apply_code_patches() {
        static TEST_PATCHES: &[CodePatch] = &[
            CodePatch { addr: 0x10040, expect: &[0x1111_1111], words: &[0xaaaa_aaaa] },
            CodePatch { addr: 0x20040, expect: &[0x2222_2222, 0x3333_3333], words: &[0xbbbb_bbbb, 0xcccc_cccc] },
        ];
        let ctx_with = |uuid: &str| PatchContext {
            patches: TEST_PATCHES,
            replaced: Mutex::new(Replaced { uuid: uuid.to_string(), words: HashMap::new() }),
        };

        let ctx = ctx_with("");
        let mut b = patch_cache_file(0x48);
        assert_eq!(ctx.apply_code_patches(&mut b).unwrap(), 2);
        assert_eq!(words(&b, &[0x1040, 0x2040, 0x2044]), vec![0xaaaa_aaaa, 0xbbbb_bbbb, 0xcccc_cccc]);
        assert_eq!(ctx.apply_code_patches(&mut b).unwrap(), 2);

        // A patch that does not fit in the file: earlier patches stay untouched and nothing recorded.
        let ctx = ctx_with(WATCH_CACHE_UUID);
        let mut b = patch_cache_file(0x44);
        assert!(ctx.apply_code_patches(&mut b).is_err());
        assert_eq!(u32_le(&b, 0x1040), 0x1111_1111);
        assert_eq!(ctx.replaced.lock().unwrap().words.len(), 0);

        // A patch whose expect is not there: nothing is made.
        let ctx = ctx_with("");
        let mut b = patch_cache_file(0x48);
        put_u32_le(&mut b, 0x2044, 0x4444_4444);
        assert!(ctx.apply_code_patches(&mut b).is_err());
        assert_eq!(u32_le(&b, 0x1040), 0x1111_1111);

        // What a cache with a list of its own replaced, for ikernel to put back for a GPU.
        let ctx = ctx_with(WATCH_CACHE_UUID);
        let mut b = patch_cache_file(0x48);
        ctx.apply_code_patches(&mut b).unwrap();
        let want = HashMap::from([(0x10040u64, 0x1111_1111u32), (0x20040, 0x2222_2222), (0x20044, 0x3333_3333)]);
        assert_eq!(ctx.replaced.lock().unwrap().words, want);
    }

    fn decode_hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn test_mac_code_patches_applied_and_not_restored() {
        let dir_guard = TempDir::new();
        let dir = dir_guard.path();
        let uuid_bytes = decode_hex(MAC_CACHE_UUID);
        let mut b = vec![0u8; 0x2000];
        b[..15].copy_from_slice(b"dyld_v1  arm64e");
        b[0x58..0x58 + uuid_bytes.len()].copy_from_slice(&uuid_bytes);
        const TBL: usize = 0x100;
        put_u32_le(&mut b, 0x10, TBL as u32);
        put_u32_le(&mut b, 0x14, 1);
        const MAP_ADDR: u64 = 0x1_81e8_c000;
        const MAP_OFF: u64 = 0x1000;
        put_u64_le(&mut b, TBL, MAP_ADDR);
        put_u64_le(&mut b, TBL + 8, 0x1000);
        put_u64_le(&mut b, TBL + 16, MAP_OFF);
        let patch_off = (MAP_OFF + (MAC_CODE_PATCHES[0].addr - MAP_ADDR)) as usize;
        put_u32_le(&mut b, patch_off, MAC_CODE_PATCHES[0].expect[0]);

        let cache_path = dir.join("dyld_shared_cache_arm64e");
        write_file(&cache_path, &b, 0o555).unwrap();
        chmod(&cache_path, 0o555).unwrap();

        // Patch a sealed (0555) cache twice: word is patched, mode stays 0555, no restore files.
        for pass in 1..=2 {
            patch_cache(dir).unwrap_or_else(|e| panic!("pass {pass}: patch_cache: {e}"));
        }
        let got_bytes = read_file(&cache_path).unwrap();
        assert_eq!(u32_le(&got_bytes, patch_off), MAC_CODE_PATCHES[0].words[0]);
        assert_eq!(stat(&cache_path).unwrap().permissions().mode() & 0o777, 0o555);
        for rf in [RESTORE_FILE, APPS_RESTORE_FILE] {
            assert!(!dir.join(rf).exists(), "macOS cache unexpectedly wrote {rf}");
        }

        // Defense in depth: even if a stray idroid-restore exists with macUUID, save_apps_restore
        // must neither panic nor write idroid-restore-apps.
        write_file(dir.join(RESTORE_FILE), format!("uuid {MAC_CACHE_UUID}\n181e8c00c 39556108\n").as_bytes(), 0o644)
            .unwrap();
        save_apps_restore(dir).unwrap();
        assert!(!dir.join(APPS_RESTORE_FILE).exists(), "save_apps_restore wrote apps restore file for macOS cache");
    }

    // launchd_test.go's cache tests (they test cache.go's functions).

    #[test]
    fn test_watch_cache_patches_are_refreshed_once() {
        let _umask_lock = crate::util::testutil::lock_umask();
        let mk = |product: &str, cache: bool| -> TempDir {
            let root = TempDir::new();
            let cs = root.join("System/Library/CoreServices");
            mkdir_all(&cs, 0o755).unwrap();
            let b =
                crate::plistx::marshal_xml(&crate::plistx::dict([("ProductName", crate::plistx::s(product))])).unwrap();
            write_file(cs.join("SystemVersion.plist"), &b, 0o644).unwrap();
            if cache {
                let dir = root.join("System/Library/Caches/com.apple.dyld");
                mkdir_all(&dir, 0o755).unwrap();
                // Not a cache's header: patch_cache leaves such a file alone.
                write_file(dir.join("dyld_shared_cache_arm64e"), &[0u8; 4096], 0o644).unwrap();
            }
            root
        };
        let stamp = |root: &Path| -> String {
            std::fs::read(root.join("System/Library/Caches/idroid/cache-patches.version"))
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default()
        };
        for (product, cache, want) in
            [("iPhone OS", true, ""), ("Watch OS", false, ""), ("Watch OS", true, WATCH_CACHE_PATCH_VERSION)]
        {
            let root = mk(product, cache);
            for _ in 0..2 {
                refresh_watch_cache_patches(root.path()).unwrap_or_else(|e| panic!("{product} cache={cache}: {e}"));
            }
            assert_eq!(stamp(root.path()), want, "{product} cache={cache}");
        }

        // macOS roots refresh cache patches under System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld.
        for has_cache in [false, true] {
            let root = mk("macOS", false);
            if has_cache {
                let dir = root.join("System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld");
                mkdir_all(&dir, 0o755).unwrap();
                write_file(dir.join("dyld_shared_cache_arm64e"), &[0u8; 4096], 0o555).unwrap();
            }
            for _ in 0..2 {
                refresh_mac_cache_patches(root.path()).unwrap_or_else(|e| panic!("macOS cache={has_cache}: {e}"));
            }
            let want = if has_cache { MAC_CACHE_PATCH_VERSION } else { "" };
            assert_eq!(stamp(root.path()), want, "macOS cache={has_cache}");
        }
    }

    fn ctx_of(uuid: &str, words: &[(u64, u32)]) -> PatchContext {
        PatchContext {
            patches: CODE_PATCHES,
            replaced: Mutex::new(Replaced { uuid: uuid.to_string(), words: words.iter().copied().collect() }),
        }
    }

    fn read_text(path: &Path) -> String {
        std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
    }

    #[test]
    fn test_replaced_words_are_kept_beside_the_cache() {
        let dir_guard = TempDir::new();
        let dir = dir_guard.path();
        let read = || read_text(&dir.join(RESTORE_FILE));

        ctx_of("", &[(0x1000, 1)]).save_replaced(dir).unwrap();
        assert_eq!(read(), "", "a cache without a list of its own");
        ctx_of("aa", &[(0x2000, 0x22), (0x1000, 0x11)]).save_replaced(dir).unwrap();
        assert_eq!(read(), "uuid aa\n1000 00000011\n2000 00000022\n");
        // A later run that patches one more place, and finds 0x1000 already patched by itself.
        ctx_of("aa", &[(0x3000, 0x33)]).save_replaced(dir).unwrap();
        assert_eq!(read(), "uuid aa\n1000 00000011\n2000 00000022\n3000 00000033\n");
        // The same address again: the file's word is the firmware's and stays.
        ctx_of("aa", &[(0x1000, 0x99)]).save_replaced(dir).unwrap();
        assert_eq!(read(), "uuid aa\n1000 00000011\n2000 00000022\n3000 00000033\n", "the kept word was replaced");
        // Another cache in the same place: its words alone.
        ctx_of("bb", &[(0x1000, 0x44)]).save_replaced(dir).unwrap();
        assert_eq!(read(), "uuid bb\n1000 00000044\n");
    }

    #[test]
    fn test_the_apps_restore_file_leaves_out_the_window_server() {
        let dir_guard = TempDir::new();
        let dir = dir_guard.path();
        let read = || read_text(&dir.join(APPS_RESTORE_FILE));
        save_apps_restore(dir).unwrap();
        assert_eq!(read(), "", "without the first file");
        const UUID: &str = "uuid 5d2c3c24243038ad87c8de1e45cab89c\n";
        let all = format!("{UUID}183aca964 00000001\n183e08b14 00000002\n183e08b18 00000003\n1c3c03cfc 00000004\n");
        write_file(dir.join(RESTORE_FILE), all.as_bytes(), 0o644).unwrap();
        save_apps_restore(dir).unwrap();
        assert_eq!(read(), format!("{UUID}1c3c03cfc 00000004\n"));
        let other = TempDir::new();
        write_file(other.join(RESTORE_FILE), b"uuid aa\n1000 00000011\n", 0o644).unwrap();
        save_apps_restore(other.path()).unwrap();
        assert!(!other.join(APPS_RESTORE_FILE).exists(), "a cache without a list of its own got the second file");
    }

    #[test]
    fn test_both_restore_files_are_written_together() {
        const UUID: &str = "5d2c3c24243038ad87c8de1e45cab89c";
        assert!(patches_by_cache(UUID).is_some(), "no patches listed for {UUID}");
        let dir_guard = TempDir::new();
        let dir = dir_guard.path();
        ctx_of(UUID, &[(0x1_83ac_a964, 1), (0x1_c3c0_3cfc, 4)]).save_restore_files(dir).unwrap();
        assert_eq!(
            read_text(&dir.join(RESTORE_FILE)),
            format!("uuid {UUID}\n183aca964 00000001\n1c3c03cfc 00000004\n")
        );
        assert_eq!(read_text(&dir.join(APPS_RESTORE_FILE)), format!("uuid {UUID}\n1c3c03cfc 00000004\n"));
    }

    #[test]
    fn test_iphone18_2_24b156_preferred_scale_3x_patch_is_idempotent() {
        let dir_guard = TempDir::new();
        let dir = dir_guard.path();
        // Minimal main cache header with the 24B156 iPhone18,2 UUID at offset 0x58.
        let mut main = vec![0u8; 0x200];
        main[..15].copy_from_slice(b"dyld_v1  arm64e");
        let uuid_bytes: Vec<u8> =
            (0..16).map(|i| u8::from_str_radix(&IPHONE18_2_24B156_CACHE_UUID[i * 2..i * 2 + 2], 16).unwrap()).collect();
        main[0x58..0x68].copy_from_slice(&uuid_bytes);
        write_file(dir.join("dyld_shared_cache_arm64e"), &main, 0o644).unwrap();

        // Subcache .01 with one mapping covering 0x18439d000..0x18439e000 at file offset 0x1000.
        let mut sub = vec![0u8; 0x2000];
        sub[..15].copy_from_slice(b"dyld_v1  arm64e");
        put_u32_le(&mut sub, 0x10, 0x238);
        put_u32_le(&mut sub, 0x14, 1);
        put_u64_le(&mut sub, 0x238, 0x1_8439_d000);
        put_u64_le(&mut sub, 0x240, 0x1000);
        put_u64_le(&mut sub, 0x248, 0x1000);
        put_u32_le(&mut sub, 0x254, 5);
        put_u32_le(&mut sub, 0x1744, 0x5280_0049);
        put_u32_le(&mut sub, 0x1758, 0x5280_0028);
        put_u32_le(&mut sub, 0x175c, 0x9a88_9508);
        let sub_path = dir.join("dyld_shared_cache_arm64e.01");
        write_file(&sub_path, &sub, 0o644).unwrap();

        patch_cache(dir).unwrap();
        patch_cache(dir).unwrap(); // idempotent on second pass
        let patched = std::fs::read(&sub_path).unwrap();
        assert_eq!(u32_le(&patched, 0x1744), 0x5280_0069);
        assert_eq!(u32_le(&patched, 0x1758), 0x5280_0068);
        assert_eq!(u32_le(&patched, 0x175c), INSN_NOP);
        assert!(!dir.join(RESTORE_FILE).exists(), "preferredScale @3x patch must not be undone for GPU");
    }
}
