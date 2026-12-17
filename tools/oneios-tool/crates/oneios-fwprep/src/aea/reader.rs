// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from fwprep's aea/reader.go (pkg/aea of github.com/blacktop/ipsw v3.1.758, MIT).

use crate::aea::decrypt::{
    read_prologue, validate_root, walk_segments, DecryptSegment, RootHeader, SegmentDecoder, DECRYPT_MEMORY_BUDGET,
};
use crate::readat::ReadAt;
use crate::util::{Error, Result};
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Condvar, Mutex};

/// Maximum number of segments indexed in memory (`maxIndexedSegments`).
const MAX_INDEXED_SEGMENTS: u64 = 1 << 20;

/// Single-flight state for a segment currently being decrypted by one reader.
struct Pending {
    result: Mutex<Option<std::result::Result<Arc<Vec<u8>>, String>>>,
    done: Condvar,
}

impl Pending {
    fn new() -> Self {
        Self { result: Mutex::new(None), done: Condvar::new() }
    }

    fn wait(&self) -> Result<Arc<Vec<u8>>> {
        let mut guard = self.result.lock().unwrap();
        while guard.is_none() {
            guard = self.done.wait(guard).unwrap();
        }
        match guard.as_ref().unwrap() {
            Ok(data) => Ok(Arc::clone(data)),
            Err(msg) => Err(Error::Msg(msg.clone())),
        }
    }

    fn complete(&self, res: std::result::Result<Arc<Vec<u8>>, String>) {
        let mut guard = self.result.lock().unwrap();
        *guard = Some(res);
        self.done.notify_all();
    }
}

struct LruCache {
    cap: usize,
    tick: u64,
    entries: HashMap<usize, (Arc<Vec<u8>>, u64)>,
}

impl LruCache {
    fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), tick: 0, entries: HashMap::new() }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn get(&mut self, key: usize) -> Option<Arc<Vec<u8>>> {
        let entry = self.entries.get_mut(&key)?;
        self.tick = self.tick.wrapping_add(1);
        entry.1 = self.tick;
        Some(Arc::clone(&entry.0))
    }

    fn remove_oldest(&mut self) -> Option<Arc<Vec<u8>>> {
        let &evict_key = self.entries.iter().min_by_key(|(_, (_, last))| *last).map(|(k, _)| k)?;
        self.entries.remove(&evict_key).map(|(val, _)| val)
    }

    fn insert(&mut self, key: usize, val: Arc<Vec<u8>>) {
        self.tick = self.tick.wrapping_add(1);
        if self.entries.contains_key(&key) {
            self.entries.insert(key, (val, self.tick));
            return;
        }
        if self.entries.len() >= self.cap {
            let _ = self.remove_oldest();
        }
        self.entries.insert(key, (val, self.tick));
    }
}

struct ReaderState {
    cache: LruCache,
    inflight: HashMap<usize, Arc<Pending>>,
}

/// Random-access AEA1 reader. Authenticates cluster metadata on open and
/// decrypts requested segments on demand, concurrently across distinct
/// segments while deduplicating concurrent reads of the same segment.
pub struct Reader {
    pub(crate) source: Arc<dyn ReadAt>,
    pub(crate) root: RootHeader,
    pub(crate) segments: Vec<DecryptSegment>,
    capacity: usize,
    state: Mutex<ReaderState>,
    decoders: Mutex<Vec<SegmentDecoder>>,
}

impl Reader {
    /// Open an AEA1 symmetric archive over a concurrent `ReadAt` source.
    /// `cache_bytes` bounds plaintext segments kept (at least one, defaulting
    /// to `DECRYPT_MEMORY_BUDGET` when 0).
    pub fn new(source: Arc<dyn ReadAt>, size: u64, key: &[u8], mut cache_bytes: usize) -> Result<Self> {
        let (main_key, root, cluster_mac, offset) = read_prologue(source.as_ref(), size, key)?;
        let checksum_bytes = validate_root(root, size)?;
        let seg_size = root.segment_size as u64;
        let seg_count = if root.file_size == 0 { 0 } else { (root.file_size - 1) / seg_size + 1 };
        if seg_count > MAX_INDEXED_SEGMENTS {
            return Err(Error::msg("AEA segment index exceeds limit"));
        }
        if cache_bytes == 0 {
            cache_bytes = DECRYPT_MEMORY_BUDGET;
        }
        let capacity = (cache_bytes / root.segment_size as usize).max(1);
        let mut segments = Vec::with_capacity(seg_count as usize);
        walk_segments(None, source.as_ref(), offset, size, &main_key, cluster_mac, root, checksum_bytes, |job| {
            segments.push(job);
            Ok(())
        })?;
        Ok(Self {
            source,
            root,
            segments,
            capacity,
            state: Mutex::new(ReaderState { cache: LruCache::new(capacity), inflight: HashMap::new() }),
            decoders: Mutex::new(Vec::new()),
        })
    }

    #[cfg(test)]
    pub(crate) fn from_parts_for_test(
        source: Arc<dyn ReadAt>,
        root: RootHeader,
        segments: Vec<DecryptSegment>,
        capacity: usize,
    ) -> Self {
        let capacity = capacity.max(1);
        Self {
            source,
            root,
            segments,
            capacity,
            state: Mutex::new(ReaderState { cache: LruCache::new(capacity), inflight: HashMap::new() }),
            decoders: Mutex::new(Vec::new()),
        }
    }

    pub fn size(&self) -> u64 {
        self.root.file_size
    }

    /// Pin the plaintext of segment `index` until the caller drops the returned `Arc`.
    /// Each pin is acquired under `state`, so an evicted buffer with no remaining readers
    /// (`Arc::try_unwrap` succeeds) can safely be reused by a decoder without copying.
    pub(crate) fn segment(&self, index: usize) -> Result<Arc<Vec<u8>>> {
        let pending = {
            let mut state = self.state.lock().unwrap();
            if let Some(data) = state.cache.get(index) {
                return Ok(data);
            }
            if let Some(existing) = state.inflight.get(&index) {
                let wait_for = Arc::clone(existing);
                drop(state);
                return wait_for.wait();
            }
            let p = Arc::new(Pending::new());
            state.inflight.insert(index, Arc::clone(&p));
            p
        };

        let mut decoder = self.decoders.lock().unwrap().pop().unwrap_or_default();
        let job = &self.segments[index];
        let stored = job.header.compressed_size == job.header.decompressed_size;
        let decrypted =
            decoder.decrypt(self.source.as_ref(), job, self.root.compression, self.root.checksum).map(|_| ());

        let outcome = {
            let mut state = self.state.lock().unwrap();
            let res = match decrypted {
                Ok(()) => {
                    // Give the decoder's output buffer to the cache instead of copying
                    // a whole segment. Stored segments were decrypted in the input buffer.
                    let mut spare = Vec::new();
                    if state.cache.len() == self.capacity {
                        if let Some(old) = state.cache.remove_oldest() {
                            if let Ok(reusable) = Arc::try_unwrap(old) {
                                spare = reusable;
                            }
                        }
                    }
                    let data = Arc::new(decoder.swap_output(stored, spare));
                    state.cache.insert(index, Arc::clone(&data));
                    Ok(data)
                }
                Err(err) => Err(err),
            };
            state.inflight.remove(&index);
            res
        };

        let notify_res = match &outcome {
            Ok(data) => Ok(Arc::clone(data)),
            Err(err) => Err(err.to_string()),
        };
        pending.complete(notify_res);
        drop(pending);
        self.decoders.lock().unwrap().push(decoder);
        outcome
    }

    /// Read up to `buf.len()` bytes starting at `off`, returning `(bytes_read, status)`.
    /// Mirrors Go's `io.ReaderAt.ReadAt` semantics: returns `(n, Err(UnexpectedEof))` on EOF
    /// and `(n, Err(err))` if a later segment fails after earlier segments were copied.
    pub(crate) fn read_at_partial(&self, buf: &mut [u8], mut off: u64) -> (usize, io::Result<()>) {
        let mut n = 0usize;
        let total = self.size();
        let seg_size = self.root.segment_size as u64;
        while n < buf.len() && off < total {
            let index = (off / seg_size) as usize;
            let data = match self.segment(index) {
                Ok(data) => data,
                Err(e) => return (n, Err(io::Error::other(e.to_string()))),
            };
            let local_off = (off - self.segments[index].output) as usize;
            let avail = &data[local_off..];
            let count = avail.len().min(buf.len() - n);
            buf[n..n + count].copy_from_slice(&avail[..count]);
            n += count;
            off += count as u64;
        }
        if n < buf.len() {
            return (n, Err(io::ErrorKind::UnexpectedEof.into()));
        }
        (n, Ok(()))
    }

    /// Go-style `ReadAt`: fills `buf` starting at `off`, returning `Err(UnexpectedEof)` on EOF.
    pub fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<usize> {
        let (n, res) = self.read_at_partial(buf, off);
        res.map(|()| n)
    }
}

impl ReadAt for Reader {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        self.read_at(buf, off)?;
        Ok(())
    }
}
