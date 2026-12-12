// SPDX-License-Identifier: MIT
//! The Mali kbase ioctls and the Panfrost ccmd protocol (virglrenderer's DRM native context, capset 6), as the
//! SM-A175F's /dev/mali0 speaks them (MT6789, Mali-G57 MC2, kbase VERSION_CHECK 11.46: every number and layout
//! here was measured on that device: the gpuprops blob, the MEM_IMPORT flags_out, the ccmd offsets the guest
//! Mesa stage's vdrm backend sends).
#![allow(clippy::undocumented_unsafe_blocks)]

use std::os::fd::RawFd;
use xh_core::ioctl::{iow, iowr};
use xh_core::sys::Errno;

/// The kbase ioctl type byte.
pub const KBASE_TYPE: u8 = 0x80;

/// `KBASE_IOCTL_VERSION_CHECK` (0xC0048000): one packed word, major low, minor high (11.46 here).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KbaseVersionCheck {
    pub version: u32,
}
/// `KBASE_IOCTL_MEM_SET_FLAGS` (0x40048001): the context-create call kbase_init makes (flags 0).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KbaseSetFlags {
    pub flags: u32,
}
/// `KBASE_IOCTL_GET_GPUPROPS` (0x40108003): in: buffer pointer and size; out: the size it wrote (the return
/// value too: a first call with size 0 returns the blob size the driver needs).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KbaseGetGpuprops {
    pub props: u64,
    pub size: u64,
}
/// `KBASE_IOCTL_JOB_SUBMIT` (0x40108002): jc is a user pointer to an array of `nr` GPU VAs of job descriptors.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KbaseJobSubmit {
    pub jc: u64,
    pub nr: u32,
    pub flags: u32,
}
/// `KBASE_IOCTL_MEM_FREE` (0x40088007).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KbaseMemFree {
    pub gpu_addr: u64,
}
/// `KBASE_IOCTL_MEM_SYNC` (0x4020800f): type 1 (invalidate) is the one this kernel takes; type 0 is EINVAL.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KbaseMemSync {
    pub addr: u64,
    pub gpu_addr: u64,
    pub len: u64,
    pub ty: u32,
    pub pad: u32,
}
/// `KBASE_IOCTL_MEM_IMPORT` (0xc0188016): in: flags, a pointer to the dma-buf fd, the type (2 = UMM);
/// out: the flags the kernel reports, the GPU VA (cookie), the VA page count.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KbaseMemImport {
    pub flags: u64,
    pub addr: u64,
    pub ty: u32,
    pub pad: u32,
}

impl KbaseMemImport {
    pub fn new_in(flags: u64, addr: u64, ty: u32) -> Self {
        KbaseMemImport { flags, addr, ty, pad: 0 }
    }
    pub fn out_flags(&self) -> u64 {
        self.flags
    }
    pub fn out_gpu_va(&self) -> u64 {
        self.addr
    }
    pub fn out_va_pages(&self) -> u32 {
        self.ty
    }
}

/// Memory protections (BASE_MEM_PROT_*): the import flags the renderer builds from these.
pub const BASE_MEM_PROT_CPU_RD: u64 = 0x1;
pub const BASE_MEM_PROT_CPU_WR: u64 = 0x2;
pub const BASE_MEM_PROT_GPU_RD: u64 = 0x4;
pub const BASE_MEM_PROT_GPU_WR: u64 = 0x8;
pub const BASE_MEM_PROT_GPU_EX: u64 = 0x10;
/// BASE_MEM_IMPORT_SHARED.
pub const BASE_MEM_IMPORT_SHARED: u64 = 0x400;
/// BASE_MEM_COHERENT_SYSTEM.
pub const BASE_MEM_COHERENT_SYSTEM: u64 = 0x40000;
/// flags_out bits this DDK reports for a UMM import: the mmap VA is the GPU VA.
pub const BASE_MEM_SAME_VA: u64 = 0x2000;
pub const BASE_MEM_NEED_MMAP: u64 = 0x4000;
/// BASE_MEM_IMPORT_TYPE_UMM.
pub const BASE_MEM_IMPORT_TYPE_UMM: u32 = 2;

/// One ioctl call: the request number from the type's encoding, the argument by pointer.
pub fn call<T>(fd: RawFd, request: u32, arg: &mut T) -> Result<(), Errno> {
    match unsafe { xh_core::ioctl::ioctl(fd, request, arg as *mut T as *mut _) } {
        Ok(_) => Ok(()),
        Err(e) => Err(Errno(e.raw_os_error().unwrap_or(libc::EIO))),
    }
}

pub const KBASE_IOCTL_VERSION_CHECK: u32 = iowr(KBASE_TYPE, 0, 4);
pub const KBASE_IOCTL_SET_FLAGS: u32 = iow(KBASE_TYPE, 1, 4);
pub const KBASE_IOCTL_JOB_SUBMIT: u32 = iow(KBASE_TYPE, 2, 16);
pub const KBASE_IOCTL_GET_GPUPROPS: u32 = iow(KBASE_TYPE, 3, 16);
pub const KBASE_IOCTL_MEM_FREE: u32 = iow(KBASE_TYPE, 7, 8);
pub const KBASE_IOCTL_MEM_SYNC: u32 = iow(KBASE_TYPE, 15, 32);
pub const KBASE_IOCTL_MEM_IMPORT: u32 = iowr(KBASE_TYPE, 22, 24);

/// The Panfrost ccmds (virglrenderer's panfrost protocol, `panfrost_proto.h` in the guest Mesa tree).
pub mod ccmd {
    pub const SUBMIT: u32 = 1;
    pub const WAIT_BO: u32 = 2;
    pub const CREATE_BO: u32 = 3;
    pub const MMAP_BO: u32 = 4;
    pub const GET_PARAM: u32 = 5;
    pub const GET_BO_OFFSET: u32 = 6;
    pub const MADVISE: u32 = 7;

    /// The request header (vdrm_ccmd_req): cmd, len, seqno, rsp_off.
    pub const REQ_LEN: usize = 4;
    pub const REQ_SEQNO: usize = 8;
    pub const REQ_RSP_OFF: usize = 12;
    /// SUBMIT: jc @16, requirements @24, res_id_count @28, payload (res_ids) @32.
    pub const SUBMIT_JC: usize = 16;
    pub const SUBMIT_REQUIREMENTS: usize = 24;
    pub const SUBMIT_RES_COUNT: usize = 28;
    pub const SUBMIT_PAYLOAD: usize = 32;
    /// CREATE_BO: size @20, blob_id @24, flags @28.
    pub const CREATE_BO_SIZE: usize = 20;
    pub const CREATE_BO_BLOB_ID: usize = 24;
    pub const CREATE_BO_FLAGS: usize = 28;
    /// GET_PARAM: param @20 (after the pad word).
    pub const GET_PARAM_PARAM: usize = 20;
    /// GET_PARAM response: ret @4, value @8.
    pub const GET_PARAM_RSP_RET: usize = 4;
    pub const GET_PARAM_RSP_VALUE: usize = 8;
    /// GET_BO_OFFSET: res_id @20; response ret @4, offset @8.
    pub const GET_BO_OFFSET_RES_ID: usize = 20;
    pub const GET_BO_OFFSET_RSP_RET: usize = 4;
    pub const GET_BO_OFFSET_RSP_OFFSET: usize = 8;
    /// MMAP_BO: res_id @16, flags @20; response ret @4, offset @8.
    pub const MMAP_BO_RES_ID: usize = 16;
    pub const MMAP_BO_RSP_RET: usize = 4;
    pub const MMAP_BO_RSP_OFFSET: usize = 8;
    /// WAIT_BO: res_id @16.
    pub const WAIT_BO_RES_ID: usize = 16;
    /// MADVISE: res_id @16, madv @20.
    pub const MADVISE_RES_ID: usize = 16;
    /// Every response: ret at +4 (the rsp header is just its length word).
    pub const RSP_RET: usize = 4;

    /// Panfrost job requirements (the guest's mask, translated host-side at submit).
    pub const JD_REQ_FS: u32 = 0x01;
}

/// The shmem control area: the seqno word at 0, responses begin at 8.
pub const SHMEM_SIZE: u64 = 8;
pub const SHMEM_SEQNO: u64 = 0;

/// The largest BO one import carries here (the 64 MiB kernel cap re-exported for the renderer).
pub const MAX_BO: u64 = 64 << 20;
