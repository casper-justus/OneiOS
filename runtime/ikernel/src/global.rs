// SPDX-License-Identifier: GPL-3.0-or-later

//! Not a file of kernel/: what the C++ gets from the language for its plain globals. A C++ global that is an aggregate
//! (a char array, a struct) is a `Global<T>` here, with the C++ rules: it is set at start-up before other threads run,
//! or under the kernel lock that guards it, and read through a raw pointer. Scalar globals are atomics with Relaxed
//! loads and stores instead (the same plain loads and stores on arm64).

use core::cell::UnsafeCell;
use core::ffi::CStr;

#[repr(transparent)]
pub struct Global<T>(UnsafeCell<T>);

// SAFETY: as for the C++ global it stands for: whoever writes it keeps the C++ code's rule (start-up only, or a lock).
unsafe impl<T> Sync for Global<T> {}

impl<T> Global<T> {
    pub const fn new(v: T) -> Self {
        Self(UnsafeCell::new(v))
    }
    pub const fn get(&self) -> *mut T {
        self.0.get()
    }
}

/// A C string in a fixed buffer (`char buf[N]`): the bytes up to the first NUL, or the empty string if there is none.
pub fn cbuf(buf: &[u8]) -> &CStr {
    CStr::from_bytes_until_nul(buf).unwrap_or(c"")
}

/// strlen of a C string in a fixed buffer (its length if there is no NUL).
pub fn cstrlen(buf: &[u8]) -> usize {
    buf.iter().position(|&b| b == 0).unwrap_or(buf.len())
}

/// snprintf(dst, sizeof dst, "%s", src): copies what fits, always NUL-terminated (when dst is not empty).
pub fn copy_cstr(dst: &mut [u8], src: &[u8]) {
    if dst.is_empty() {
        return;
    }
    let n = src.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&src[..n]);
    dst[n] = 0;
}

/// strstr on byte strings: the index of the first `needle` in `hay`.
pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_string_helpers() {
        let mut b = [0xffu8; 4];
        copy_cstr(&mut b, b"abcdef");
        assert_eq!(&b, b"abc\0");
        assert_eq!(cbuf(&b), c"abc");
        assert_eq!(cstrlen(&b), 3);
        assert_eq!(cbuf(b"xy"), c"");
        assert_eq!(find(b"/a/NetworkCache/b", b"/NetworkCache/"), Some(2));
        assert_eq!(find(b"abc", b"d"), None);
    }
}
