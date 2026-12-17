// SPDX-License-Identifier: GPL-3.0-or-later
//! Short, opt-in scanout comparison. No pixel data leaves the mapped buffers.
use super::*;
use std::os::fd::BorrowedFd;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::thread;

pub(super) struct Sample {
    layout: Layout,
    fd: OwnedFd,
    tx: SyncSender<Frame>,
}

pub(super) struct Frame {
    layout: Layout,
    fd: OwnedFd,
    seq: u32,
    image: Option<ImageToken>,
    fence: Option<OwnedFd>,
}

impl Drop for Frame {
    fn drop(&mut self) {
        if let Some(image) = self.image.take() {
            image.release(self.fence.take().map_or(-1, into_raw));
        }
    }
}

impl Sample {
    pub(super) fn capture(layout: Layout, fd: RawFd, tx: &SyncSender<Frame>) -> Option<Box<Self>> {
        if fd < 0 {
            return None;
        }
        // SAFETY: the queue owns this dma-buf through presentation.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned().ok()?;
        Some(Box::new(Self { layout, fd, tx: tx.clone() }))
    }

    pub(super) fn offer(self, seq: u32, image: ImageToken, fence: Option<OwnedFd>) {
        // No backlog. If the worker isn't waiting, Drop returns the image immediately.
        let _ = self.tx.try_send(Frame { layout: self.layout, fd: self.fd, seq, image: Some(image), fence });
    }
}

struct Read<'a> {
    data: &'a [u32],
    fd: RawFd,
}

const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x40086200;
fn mapping_size(l: Layout) -> Result<usize, String> {
    if l.modifier != 0
        || !matches!(l.fourcc, DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888)
        || l.offset != 0
        || l.width == 0
        || l.height < 4
        || l.stride % 4 != 0
        || l.width > l.stride / 4
    {
        return Err("requires linear AB24 or XB24".into());
    }
    let size = (l.stride as usize).checked_mul(l.height as usize).filter(|&n| n <= 64 << 20).ok_or("invalid size")?;
    Ok(size)
}

impl Frame {
    fn read(&self) -> Result<Read<'_>, String> {
        let size = mapping_size(self.layout)?;
        let fd = self.fd.as_raw_fd();
        // SAFETY: descriptors remain owned by this Frame. Only read CPU-visible bytes
        // after the display fence signals and the dma-buf exporter grants CPU access.
        unsafe {
            if let Some(fence) = &self.fence {
                let mut p = libc::pollfd { fd: fence.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                if libc::poll(&mut p, 1, 40) != 1 || p.revents != libc::POLLIN {
                    return Err("release fence unavailable".into());
                }
            }
            let mut st = std::mem::zeroed();
            if libc::fstat(fd, &mut st) != 0 || st.st_size < size as i64 {
                return Err("short dma-buf".into());
            }
            let ptr = libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ, libc::MAP_SHARED, fd, 0);
            if ptr == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error().to_string());
            }
            if libc::ioctl(fd, DMA_BUF_IOCTL_SYNC as _, &1u64) != 0 {
                let err = std::io::Error::last_os_error();
                libc::munmap(ptr, size);
                return Err(format!("sync: {err}"));
            }
            Ok(Read { data: std::slice::from_raw_parts(ptr.cast(), size / 4), fd })
        }
    }
}

impl Drop for Read<'_> {
    fn drop(&mut self) {
        // SAFETY: exactly one matching END|READ and unmap before returning this image.
        unsafe {
            libc::ioctl(self.fd, DMA_BUF_IOCTL_SYNC as _, &5u64);
            libc::munmap(self.data.as_ptr() as *mut _, std::mem::size_of_val(self.data));
        }
    }
}

fn count(a: &[u32], b: &[u32], stride: usize, width: usize) -> Result<usize, String> {
    let strip = (a.len() / stride).div_ceil(4) * stride;
    thread::scope(|scope| {
        let mut workers = Vec::with_capacity(4);
        for (left, right) in a.chunks(strip).zip(b.chunks(strip)) {
            workers.push(
                thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        left.chunks_exact(stride)
                            .zip(right.chunks_exact(stride))
                            .map(|(x, y)| {
                                x[..width]
                                    .iter()
                                    .zip(&y[..width])
                                    .map(|(&p, &q)| usize::from((p ^ q) & 0xffffff != 0))
                                    .sum::<usize>()
                            })
                            .sum::<usize>()
                    })
                    .map_err(|e| e.to_string())?,
            );
        }
        workers.into_iter().map(|w| w.join().map_err(|_| "worker failed".to_string())).sum()
    })
}

fn compare(a: &Frame, b: &Frame) -> Result<usize, String> {
    let layout = a.layout;
    if (Layout { id: b.layout.id, ..layout }) != b.layout {
        return Err("layout changed".into());
    }
    let left = a.read()?;
    let right = b.read()?;
    count(left.data, right.data, layout.stride as usize / 4, layout.width as usize)
}

impl Scanout {
    pub(crate) fn compare_frames(self: &Arc<Self>) {
        let mut state = self.lock();
        if state.compare.is_some() || self.config.images < 4 {
            return;
        }
        let (tx, rx) = sync_channel::<Frame>(0);
        let link = Arc::downgrade(self);
        let say = self.say;
        let task = thread::Builder::new().name("scanout-diff".into()).spawn(move || {
            let start = Instant::now();
            let mut counts = Vec::with_capacity(24);
            let mut same = 0;
            let mut small = 0;
            let mut peak = 0;
            let mut pixels = 0;
            let mut error = None;
            while counts.len() < 24 && start.elapsed() < Duration::from_secs(2) {
                let Ok(a) = rx.recv_timeout(Duration::from_millis(100)) else {break};
                let Ok(b) = rx.recv_timeout(Duration::from_millis(50)) else {break};
                if a.seq.wrapping_add(1) != b.seq { continue; }
                match compare(&a,&b) {
                    Ok(n) => {
                        pixels = a.layout.width as usize * a.layout.height as usize;
                        counts.push((b.seq, n));
                        same += usize::from(n == 0);
                        small += usize::from(n > 0 && n*100 < pixels);
                        peak = peak.max(n);
                    }
                    Err(e) => {error=Some(e);break;}
                }
            }
            if let Some(s) = link.upgrade() { s.lock().compare = None; }
            let pairs = counts.len();
            let detail = error.map(|e| format!(", stopped: {e}")).unwrap_or_default();
            say(&format!(
                "the scanout: RGB changes: {pairs} adjacent pairs, {same} identical, {small} changed below 1%, peak {peak}/{pixels} pixels{detail}"
            ));
            if pairs != 0 {
                say(&format!("the scanout: RGB changes: (ending seq, changed pixels) {counts:?}"));
            }
        });
        if task.is_ok() {
            state.compare = Some(tx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn busy_sampler_returns_the_image_and_its_original_fence() {
        struct Return(SyncSender<RawFd>);
        impl Image for Return {
            fn release(self: Box<Self>, fence: RawFd) {
                self.0.send(fence).unwrap();
            }
        }
        let (tx, _busy) = sync_channel(0);
        let (released, rx) = sync_channel(1);
        let fd = std::fs::File::open("/dev/null").unwrap();
        let sample = Sample::capture(Layout::default(), fd.as_raw_fd(), &tx).unwrap();
        let fence = fd.as_raw_fd();
        sample.offer(1, ImageToken::Other(Box::new(Return(released))), Some(fd.into()));
        let returned = rx.try_recv().unwrap();
        // SAFETY: Image::release passed ownership of the original descriptor back.
        let owned = unsafe { OwnedFd::from_raw_fd(returned) };
        assert_eq!(owned.as_raw_fd(), fence);
    }

    #[test]
    fn direct_gralloc_and_panel_alias_have_the_same_visible_rgb() {
        let mut l = Layout { width: 1440, height: 3120, stride: 5888, ..Layout::default() };
        for fourcc in [DRM_FORMAT_ABGR8888, DRM_FORMAT_XBGR8888] {
            l.fourcc = fourcc;
            assert_eq!(mapping_size(l), Ok(5888 * 3120));
        }
        l.modifier = DRM_FORMAT_MOD_QCOM_COMPRESSED;
        assert!(mapping_size(l).is_err());
    }

    #[test]
    fn rgb_skips_padding_and_x_but_counts_each_visible_pixel_once() {
        let a = [0u32; 40];
        let mut b = [0xff000000; 40];
        for row in b.chunks_mut(4) {
            row[3] = 123;
        }
        assert_eq!(count(&a, &b, 4, 3), Ok(0));
        b[0] = 0xffffff;
        b[38] = 1;
        assert_eq!(count(&a, &b, 4, 3), Ok(2));
    }
}
