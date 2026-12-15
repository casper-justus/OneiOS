// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from kernel/isa_compat.cpp and kernel/isa_compat.h in iDroid commit 2340844.

//! ARM64 instructions the guest uses that the host lacks or traps
//! (FJCVTZS, PACGA, address PAuth, LDAPR, the timer counters), done in software from the SIGILL handler.

use core::ffi::c_void;
use core::mem::size_of;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::sys::*;
use crate::vm;

static g_jscvt: AtomicBool = AtomicBool::new(false);
static g_address_pac: AtomicBool = AtomicBool::new(false);
static g_generic_pac: AtomicBool = AtomicBool::new(false);
static g_rcpc: AtomicBool = AtomicBool::new(false);
static g_generic_key: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

fn fp_context(m: &mut mcontext_t) -> *mut fpsimd_context {
    let base = m.__reserved.as_mut_ptr();
    let len = m.__reserved.len();
    let mut off = 0usize;
    while len - off >= size_of::<_aarch64_ctx>() {
        // SAFETY: off + 8 <= len, inside __reserved.
        let header = unsafe { base.add(off).cast::<_aarch64_ctx>().read_unaligned() };
        if (header.size as usize) < size_of::<_aarch64_ctx>()
            || (header.size & 15) != 0
            || header.size as usize > len - off
        {
            break;
        }
        if header.magic == FPSIMD_MAGIC && header.size as usize == size_of::<fpsimd_context>() {
            // SAFETY: the record is inside __reserved; __reserved is 16-aligned and records are multiples of 16.
            return unsafe { base.add(off).cast::<fpsimd_context>() };
        }
        off += header.size as usize;
    }
    core::ptr::null_mut()
}

/// FJCVTZS truncates toward zero modulo 2^32. The Z flag records whether the signed conversion was exact, with negative
/// zero treated as inexact.
fn jscvt(m: &mut mcontext_t, insn: u32) -> bool {
    let fp = fp_context(m);
    if fp.is_null() {
        return false;
    }
    // SAFETY: fp_context found the record inside m.
    let fp = unsafe { &mut *fp };
    if fp.fpcr & 3 != 0 {
        return false; // Alternate FP modes (AH/FIZ).
    }
    let bits = fp.vregs[((insn >> 5) & 31) as usize] as u64;
    let (result, exception, exact) = jscvt_result(bits, fp.fpcr);
    if fp.fpcr & (exception << 8) != 0 {
        return false; // Trapping FP exceptions.
    }
    fp.fpsr |= exception;
    if (insn & 31) != 31 {
        m.regs[(insn & 31) as usize] = result as u64;
    }
    m.pstate = (m.pstate & !0xf0000000u64) | if exact { 1u64 << 30 } else { 0 };
    m.pc += 4;
    true
}

fn jscvt_result(bits: u64, fpcr: u32) -> (u32, u32, bool) {
    let exponent = ((bits >> 52) & 0x7ff) as u32;
    let fraction = bits & ((1u64 << 52) - 1);
    let negative = (bits >> 63) != 0;
    const kInvalid: u32 = 1;
    const kInexact: u32 = 1 << 4;
    const kInputDenormal: u32 = 1 << 7;
    let mut result: u32 = 0;
    let mut exception: u32 = 0;
    let mut exact = bits == 0;

    if exponent == 0x7ff {
        exception = kInvalid;
    } else if exponent < 1023 {
        if exponent != 0 || fraction != 0 {
            exception = if exponent == 0 && (fpcr & (1u32 << 24)) != 0 { kInputDenormal } else { kInexact };
        }
    } else {
        let shift = exponent - 1023;
        let significand = (1u64 << 52) | fraction;
        let mut magnitude: u64 = 0;
        let mut integral = true;
        if shift < 52 {
            let right = 52 - shift;
            magnitude = significand >> right;
            integral = (significand & ((1u64 << right) - 1)) == 0;
        } else if shift < 84 {
            magnitude = significand << (shift - 52);
        }
        result = (if negative { 0u64.wrapping_sub(magnitude) } else { magnitude }) as u32;
        let in_range = shift <= 31 && magnitude <= if negative { 0x80000000u64 } else { 0x7fffffffu64 };
        exception = if !in_range {
            kInvalid
        } else if !integral {
            kInexact
        } else {
            0
        };
        exact = exception == 0;
    }
    (result, exception, exact)
}

/// Software PACGA yields a keyed 32-bit code in the upper half of the result. Keep the key across guest forks so
/// related processes compute the same code.
fn generic_code(pointer: u64, modifier: u64, [k0, k1]: [u64; 2]) -> u64 {
    let mut v0 = 0x736f6d6570736575u64 ^ k0;
    let mut v1 = 0x646f72616e646f6du64 ^ k1;
    let mut v2 = 0x6c7967656e657261u64 ^ k0;
    let mut v3 = 0x7465646279746573u64 ^ k1;
    // SipHash-2-4 over the two 64-bit operands.
    let round = |v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64| {
        *v0 = v0.wrapping_add(*v1);
        *v1 = v1.rotate_left(13) ^ *v0;
        *v0 = v0.rotate_left(32);
        *v2 = v2.wrapping_add(*v3);
        *v3 = v3.rotate_left(16) ^ *v2;
        *v0 = v0.wrapping_add(*v3);
        *v3 = v3.rotate_left(21) ^ *v0;
        *v2 = v2.wrapping_add(*v1);
        *v1 = v1.rotate_left(17) ^ *v2;
        *v2 = v2.rotate_left(32);
    };
    for word in [pointer, modifier, 16u64 << 56] {
        v3 ^= word;
        round(&mut v0, &mut v1, &mut v2, &mut v3);
        round(&mut v0, &mut v1, &mut v2, &mut v3);
        v0 ^= word;
    }
    v2 ^= 0xff;
    for _ in 0..4 {
        round(&mut v0, &mut v1, &mut v2, &mut v3);
    }
    (v0 ^ v1 ^ v2 ^ v3) & 0xffffffff00000000u64
}

/// process_vm_readv of the calling process: reads guest memory without faulting in the signal handler. errno is kept.
fn read_guest(addr: u64, dst: *mut c_void, size: usize) -> bool {
    let local = libc::iovec { iov_base: dst, iov_len: size };
    let remote = libc::iovec { iov_base: addr as *mut c_void, iov_len: size };
    // A bad guest operand should fail without faulting in the host signal handler.
    let saved_errno = errno();
    // SAFETY: reads into dst, which holds size bytes; a bad remote address only fails the call.
    let bytes = unsafe { libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0) };
    set_errno(saved_errno);
    bytes == size as isize
}

/// The cache already contains unsigned addresses and ikernel disables guest address-authentication keys on hosts that
/// implement them. The shared cache's authenticated branches, PAC/AUT, XPACD and most LDRAA are rewritten to plain
/// forms when it is prepared, and XPACI and the stubs' BRAA where fwprep ran on a host without PAuth
/// (tools/fwprep/cache.go: rewriteCode); what reaches here is the LDRAA whose offset no LDR takes, corecrypto, and code
/// outside the cache (dyld, the programs).
fn address_pac(m: &mut mcontext_t, insn: u32) -> bool {
    let op = insn & 0xffffe000;
    let unary = insn & 0xffffffe0;
    if op == 0xdac10000 || (op == 0xdac12000 && ((insn >> 5) & 31) == 31) || unary == 0xdac143e0 || unary == 0xdac147e0
    {
        m.pc += 4; // PAC/AUT, their zero-modifier variants, and XPAC.
        return true;
    }

    let branch = insn & 0xffdff800;
    let reg_branch = branch == 0xd71f0800 || (branch == 0xd61f0800 && (insn & 31) == 31);
    let ret = insn == 0xd65f0bff || insn == 0xd65f0fff;
    if reg_branch || ret {
        let reg = if ret { 30 } else { (insn >> 5) & 31 };
        if reg == 31 {
            return false;
        }
        let target = m.regs[reg as usize];
        if (target & 3) != 0 || !vm::range_in_guest(target, 4) {
            return false;
        }
        if !ret && (insn & (1u32 << 21)) != 0 {
            m.regs[30] = m.pc + 4;
        }
        m.pc = target;
        return true;
    }

    if (insn & 0xff200400) != 0xf8200400 {
        return false; // LDRAA/LDRAB.
    }
    let rn = (insn >> 5) & 31;
    let rt = insn & 31;
    let write_back = (insn & (1u32 << 11)) != 0;
    if write_back && rn == rt && rn != 31 {
        return false;
    }
    if rn == 31 && (m.sp & 15) != 0 {
        return false;
    }
    let imm = ((insn >> 12) & 0x1ff) as i32 - ((insn >> 13) & 0x200) as i32;
    let addr = (if rn == 31 { m.sp } else { m.regs[rn as usize] }).wrapping_add((imm as i64 * 8) as u64);
    let mut value: u64 = 0;
    if !vm::range_in_guest(addr, size_of::<u64>() as u64) {
        return false;
    }
    if !read_guest(addr, (&mut value as *mut u64).cast(), size_of::<u64>()) {
        return false;
    }
    if rt != 31 {
        m.regs[rt as usize] = value;
    }
    if write_back {
        if rn == 31 {
            m.sp = addr;
        } else {
            m.regs[rn as usize] = addr;
        }
    }
    m.pc += 4;
    true
}

/// LDAPR{B,H}: a load-acquire, done as LDAR's stronger one. The shared cache's are LDAR already where fwprep ran on a
/// host without RCpc (tools/fwprep/cache.go); this is for the rest (corecrypto, dyld, the programs).
fn ldapr(m: &mut mcontext_t, insn: u32) -> bool {
    let size = 1u32 << (insn >> 30);
    let rn = (insn >> 5) & 31;
    let rt = insn & 31;
    let addr = if rn == 31 { m.sp } else { m.regs[rn as usize] };
    // What the hardware would fault on faults here too: unaligned, or not readable (looked at without touching it, so
    // as not to fault in the signal handler).
    if (addr & (size as u64 - 1)) != 0 || !vm::range_in_guest(addr, size as u64) {
        return false;
    }
    let mut probe: u64 = 0;
    if !read_guest(addr, (&mut probe as *mut u64).cast(), size as usize) {
        return false;
    }
    use core::sync::atomic::{AtomicU16, AtomicU32, AtomicU8};
    // SAFETY: addr is aligned and readable guest memory (checked above).
    let value: u64 = unsafe {
        match size {
            1 => (*(addr as *const AtomicU8)).load(Ordering::Acquire) as u64,
            2 => (*(addr as *const AtomicU16)).load(Ordering::Acquire) as u64,
            4 => (*(addr as *const AtomicU32)).load(Ordering::Acquire) as u64,
            _ => (*(addr as *const AtomicU64)).load(Ordering::Acquire),
        }
    };
    if rt != 31 {
        m.regs[rt as usize] = value;
    }
    m.pc += 4;
    true
}

pub fn init() {
    // SAFETY: getauxval has no precondition.
    let hwcap = unsafe { libc::getauxval(libc::AT_HWCAP) } as u64;
    g_jscvt.store(hwcap & HWCAP_JSCVT == 0, Ordering::Relaxed);
    g_address_pac.store(hwcap & HWCAP_PACA == 0, Ordering::Relaxed);
    g_generic_pac.store(hwcap & HWCAP_PACG == 0, Ordering::Relaxed);
    g_rcpc.store(hwcap & HWCAP_LRCPC == 0, Ordering::Relaxed);
    let (jscvt_, address_pac_, generic_pac_, rcpc_) = flags();
    if generic_pac_ {
        let mut key = [0u64; 2];
        // SAFETY: fills key.
        let n = unsafe { libc::getrandom(key.as_mut_ptr().cast(), size_of::<[u64; 2]>(), 0) };
        if n != size_of::<[u64; 2]>() as isize {
            fatal!("cannot initialize software PACGA key");
        }
        g_generic_key[0].store(key[0], Ordering::Relaxed);
        g_generic_key[1].store(key[1], Ordering::Relaxed);
    }
    if jscvt_ || address_pac_ || generic_pac_ || rcpc_ {
        ilog!(
            kLoad,
            "software ARM64 instructions:%s%s%s%s",
            if jscvt_ { c" JSCVT" } else { c"" }.as_ptr(),
            if address_pac_ { c" address PAuth" } else { c"" }.as_ptr(),
            if generic_pac_ { c" PACGA" } else { c"" }.as_ptr(),
            if rcpc_ { c" RCpc" } else { c"" }.as_ptr()
        );
    }
}

fn flags() -> (bool, bool, bool, bool) {
    (
        g_jscvt.load(Ordering::Relaxed),
        g_address_pac.load(Ordering::Relaxed),
        g_generic_pac.load(Ordering::Relaxed),
        g_rcpc.load(Ordering::Relaxed),
    )
}

// The host lets a guest read these counters only where its kernel enables them at EL0 (CNTKCTL_EL1), and Android
// leaves the physical counter off: a guest that times its frames reads CNTPCT_EL0 and takes SIGILL. Both counters
// count the same ticks at the same rate, so the physical one answers with the virtual one's reading, and CNTFRQ_EL0
// with the host's rate.
#[cfg(target_arch = "aarch64")]
fn host_counter() -> u64 {
    let v: u64;
    // SAFETY: reads a register EL0 may read.
    unsafe { core::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack)) };
    v
}

#[cfg(target_arch = "aarch64")]
fn host_frequency() -> u64 {
    let f: u64;
    // SAFETY: as host_counter.
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack)) };
    f
}

// Host unit tests (x86_64) only.
#[cfg(not(target_arch = "aarch64"))]
fn host_counter() -> u64 {
    0
}

#[cfg(not(target_arch = "aarch64"))]
fn host_frequency() -> u64 {
    0
}

/// # Safety
/// `uc` is the ucontext_t of a SIGILL on a guest instruction at uc_mcontext.pc.
pub unsafe fn emulate(uc: *mut ucontext_t) -> bool {
    // SAFETY: the caller's.
    let m = unsafe { &mut (*uc).uc_mcontext };
    // SAFETY: the faulting instruction is mapped (it was fetched).
    let insn = unsafe { (m.pc as *const u32).read_unaligned() };
    // Before the feature flags: a host that has all of JSCVT, PAuth and RCpc still traps these.
    let op = insn & 0xffffffe0;
    if op == 0xd53be000 || // mrs xN, CNTFRQ_EL0
        op == 0xd53be020 || // mrs xN, CNTPCT_EL0
        op == 0xd53be040
    {
        // mrs xN, CNTVCT_EL0
        let rt = insn & 31;
        if rt != 31 {
            m.regs[rt as usize] = if op == 0xd53be000 { host_frequency() } else { host_counter() };
        }
        m.pc += 4;
        return true;
    }
    let (jscvt_, address_pac_, generic_pac_, rcpc_) = flags();
    if !jscvt_ && !address_pac_ && !generic_pac_ && !rcpc_ {
        return false;
    }
    if jscvt_ && (insn & 0xfffffc00) == 0x1e7e0000 {
        return jscvt(m, insn);
    }
    if generic_pac_ && (insn & 0xffe0fc00) == 0x9ac03000 {
        let rd = insn & 31;
        let rn = (insn >> 5) & 31;
        let rm = (insn >> 16) & 31;
        if rd != 31 {
            m.regs[rd as usize] = generic_code(
                if rn == 31 { 0 } else { m.regs[rn as usize] },
                if rm == 31 { m.sp } else { m.regs[rm as usize] },
                [g_generic_key[0].load(Ordering::Relaxed), g_generic_key[1].load(Ordering::Relaxed)],
            );
        }
        m.pc += 4;
        return true;
    }
    if rcpc_ && (insn & 0x3ffffc00) == 0x38bfc000 {
        return ldapr(m, insn);
    }
    address_pac_ && address_pac(m, insn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jscvt_preserves_exactness_and_wraps_to_32_bits() {
        assert_eq!(jscvt_result(0.0f64.to_bits(), 0), (0, 0, true));
        assert_eq!(jscvt_result((-0.0f64).to_bits(), 0), (0, 0, false));
        assert_eq!(jscvt_result((-1.5f64).to_bits(), 0), (u32::MAX, 1 << 4, false));
        assert_eq!(jscvt_result((-2_147_483_648.0f64).to_bits(), 0), (0x80000000, 0, true));
        assert_eq!(jscvt_result(4_294_967_297.0f64.to_bits(), 0), (1, 1, false));
    }

    #[test]
    fn jscvt_reports_fp_exceptions() {
        assert_eq!(jscvt_result(f64::NAN.to_bits(), 0), (0, 1, false));
        assert_eq!(jscvt_result(1, 0), (0, 1 << 4, false));
        assert_eq!(jscvt_result(1, 1 << 24), (0, 1 << 7, false));
    }

    #[test]
    fn pacga_uses_the_upper_half_of_siphash_2_4() {
        let key = [0x0706050403020100, 0x0f0e0d0c0b0a0908];
        assert_eq!(generic_code(key[0], key[1], key), 0x3f2acc7f00000000);
    }
}
