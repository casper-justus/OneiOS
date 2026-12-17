// SPDX-License-Identifier: GPL-3.0-or-later

//! Rust port of iDroid's `gpu/host` (tiann/iDroid 3bf37771): the GPU's host process for ikernel's guests, and the
//! scanout link that hands each presented frame to xnuhost as a dma-buf (PROTOCOL.md).

pub mod display_link;
pub mod display_out;
pub mod frame_hint;
pub mod gpulink;
pub mod host;
pub mod ndk;
pub mod rgfx;
pub mod rvg;
pub mod scanout;
pub mod scanout_window;
pub mod wire;
