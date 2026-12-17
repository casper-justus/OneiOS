// SPDX-License-Identifier: GPL-3.0-or-later

//! Go's `io.ReaderAt`, as fwprep uses it: a source read at any offset by several threads at once (an `*os.File`,
//! an `io.SectionReader` of a ZIP member, the AEA reader). A read fills the whole buffer or fails; a read past the
//! end fails with `UnexpectedEof` (Go's `io.EOF`).

use std::io;
use std::sync::Arc;

pub trait ReadAt: Send + Sync {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()>;
}

impl ReadAt for std::fs::File {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(self, buf, off)
    }
}

impl ReadAt for [u8] {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        let end = off.checked_add(buf.len() as u64).filter(|e| *e <= self.len() as u64);
        match end {
            Some(end) => {
                buf.copy_from_slice(&self[off as usize..end as usize]);
                Ok(())
            }
            None => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }
}

impl ReadAt for Vec<u8> {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        self.as_slice().read_exact_at(buf, off)
    }
}

impl<T: ReadAt + ?Sized> ReadAt for Arc<T> {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        (**self).read_exact_at(buf, off)
    }
}

impl<T: ReadAt + ?Sized> ReadAt for &T {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        (**self).read_exact_at(buf, off)
    }
}

/// `io.NewSectionReader(source, off, n)`.
pub struct Section {
    pub source: Arc<dyn ReadAt>,
    pub off: u64,
    pub size: u64,
}

impl ReadAt for Section {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        if off.checked_add(buf.len() as u64).is_none_or(|end| end > self.size) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.source.read_exact_at(buf, self.off + off)
    }
}

/// Sequential reads over a positional source, bounded by its declared size.
pub struct ReadAtStream<'a> {
    source: &'a dyn ReadAt,
    offset: u64,
    size: u64,
}

impl<'a> ReadAtStream<'a> {
    pub fn new(source: &'a dyn ReadAt, size: u64) -> Self {
        Self { source, offset: 0, size }
    }
}

impl io::Read for ReadAtStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = (buf.len() as u64).min(self.size - self.offset) as usize;
        if count != 0 {
            self.source.read_exact_at(&mut buf[..count], self.offset)?;
            self.offset += count as u64;
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn section_and_stream_bounds() {
        let data: Arc<dyn ReadAt> = Arc::new(b"0123456789".to_vec());
        let sec = Section { source: data, off: 2, size: 5 };
        let mut buf = [0u8; 3];
        sec.read_exact_at(&mut buf, 1).unwrap();
        assert_eq!(&buf, b"345");
        assert_eq!(sec.read_exact_at(&mut buf, 3).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        let mut stream = ReadAtStream::new(&sec, sec.size);
        let mut out = Vec::new();
        stream.read_to_end(&mut out).unwrap();
        assert_eq!(&out, b"23456");
    }
}
