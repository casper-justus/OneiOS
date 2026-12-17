// SPDX-License-Identifier: GPL-3.0-or-later

//! AirLink UserClient and IO80211's shared event ring for native AWDL.

use core::ffi::{c_int, c_void};
use core::mem::MaybeUninit;
use core::ptr;
use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};

use super::{
    async_message, kIOReturnBadArgument, kIOReturnNoDevice, kIOReturnNoMemory, kIOReturnNoResources,
    kIOReturnUnsupported, kIOUCAsync64Flag, kMachMsgTypeMakeSend,
};
use crate::{bsd_if, ipc, vm, wifi};

pub(super) const CLASS: &[u8] = b"OneiOSAwdlInterface";
const RING_BYTES: usize = 64 * 1024;
const STATE_BYTES: usize = vm::kPage as usize;
const MAPPING_BYTES: usize = RING_BYTES + STATE_BYTES;
const HEADER: usize = 0x30;
const MAX_PAYLOAD: usize = 0xff0;
const EVENT_MAGIC: u32 = 0x57;
const PAD_MAGIC: u32 = 0x50;

struct Ring {
    file: OwnedFd,
    producer: usize,
}

impl Ring {
    fn new() -> Result<Self, i32> {
        // SAFETY: creates a fresh memfd for the two mappings shared with the guest.
        let fd = unsafe { libc::syscall(libc::SYS_memfd_create, c"ikernel-awdl-ring".as_ptr(), 1u32) as c_int };
        if fd < 0 {
            return Err(kIOReturnNoResources);
        }
        // SAFETY: we own fd and its file starts empty.
        let file = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::ftruncate(fd, MAPPING_BYTES as _) } != 0 {
            return Err(kIOReturnNoMemory);
        }
        // The producer has a private writable alias. The mapped ring returned to the guest is read-only.
        // SAFETY: the file is padded to cover this shared mapping.
        let producer = unsafe {
            libc::mmap(ptr::null_mut(), MAPPING_BYTES, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        if producer == libc::MAP_FAILED {
            return Err(kIOReturnNoMemory);
        }
        Ok(Self { file, producer: producer as usize })
    }

    fn offsets(&self) -> &[AtomicU32; 2] {
        // SAFETY: the state page is aligned, mapped for this Ring's lifetime, and contains two atomic cursors.
        unsafe { &*((self.producer + RING_BYTES) as *const [AtomicU32; 2]) }
    }

    fn reset(&self) {
        // SAFETY: only the current monitor writes the ring. Callers serialize reset and post under the client lock.
        unsafe { ptr::write_bytes(self.producer as *mut u8, 0, RING_BYTES) };
        let [read, written] = self.offsets();
        read.store(0, Ordering::Relaxed);
        written.store(0, Ordering::Release);
    }

    fn pending(&self) -> bool {
        let [read, written] = self.offsets();
        read.load(Ordering::Acquire) != written.load(Ordering::Acquire)
    }

    fn post(&self, event: u32, payload: &[u8]) -> bool {
        let [read_slot, write_slot] = self.offsets();
        let read = read_slot.load(Ordering::Acquire) as usize;
        let write = write_slot.load(Ordering::Relaxed) as usize;
        if (read | write) & 3 != 0 || read >= RING_BYTES || write >= RING_BYTES || payload.len() > MAX_PAYLOAD {
            // The consumer owns the state page, so validate both cursor values before using them.
            return false;
        }
        let pad = payload.len().wrapping_neg() & 3;
        let record = HEADER + payload.len() + pad;
        let tail = RING_BYTES - write;
        let skip = if tail < HEADER { tail } else { 0 };
        let used = (write + RING_BYTES - read) % RING_BYTES;
        if skip + record > RING_BYTES - used - 4 {
            return false;
        }

        let mut header = [0u8; HEADER];
        header[..4].copy_from_slice(&EVENT_MAGIC.to_le_bytes());
        header[24..26].copy_from_slice(&(payload.len() as u16).to_le_bytes());
        header[26..28].copy_from_slice(&(pad as u16).to_le_bytes());
        header[28..32].copy_from_slice(&event.to_le_bytes());
        header[32..37].copy_from_slice(bsd_if::IFNAME_AWDL.to_bytes());
        for off in (0..skip).step_by(4) {
            self.copy(write + off, &PAD_MAGIC.to_le_bytes());
        }
        let start = if skip == 0 { write } else { 0 };
        self.copy(start, &header);
        self.copy((start + HEADER) % RING_BYTES, payload);
        self.copy((start + HEADER + payload.len()) % RING_BYTES, &[0; 3][..pad]);
        write_slot.store(((start + record) % RING_BYTES) as u32, Ordering::Release);
        true
    }

    fn copy(&self, offset: usize, bytes: &[u8]) {
        let head = bytes.len().min(RING_BYTES - offset);
        // SAFETY: validated cursor offsets and the bounded event size make both writes fit the alias.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), (self.producer + offset) as *mut u8, head);
            ptr::copy_nonoverlapping(bytes.as_ptr().add(head), self.producer as *mut u8, bytes.len() - head);
        }
    }

    fn map(&self, kind: usize, size: usize) -> Result<u64, i32> {
        let read_only_fd;
        let (fd, prot, offset) = if kind == 0 {
            read_only_fd = self.read_only_fd()?;
            (read_only_fd.as_raw_fd(), libc::PROT_READ, 0)
        } else {
            (self.file.as_raw_fd(), libc::PROT_READ | libc::PROT_WRITE, RING_BYTES)
        };
        let addr = vm::allocate(size as u64, vm::kAllocHint, vm::kPage);
        if addr == 0 {
            return Err(kIOReturnNoMemory);
        }
        // SAFETY: vm::allocate reserved this guest range. The memfd covers both view offsets and sizes.
        let result =
            unsafe { libc::mmap(addr as *mut c_void, size, prot, libc::MAP_SHARED | libc::MAP_FIXED, fd, offset as _) };
        if result == libc::MAP_FAILED {
            vm::release(addr, size as u64);
            return Err(kIOReturnNoMemory);
        }
        Ok(addr)
    }

    fn read_only_fd(&self) -> Result<std::fs::File, i32> {
        // A read-only descriptor also bars making the guest's shared view writable with mprotect.
        std::fs::File::open(format!("/proc/self/fd/{}", self.file.as_raw_fd())).map_err(|_| kIOReturnNoResources)
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        // SAFETY: this Ring owns the writable producer alias, never mapped at a guest address.
        unsafe { libc::munmap(self.producer as *mut c_void, MAPPING_BYTES) };
    }
}

#[derive(Clone, Copy)]
struct Wake {
    port: u32,
    reference: [u64; 8],
}

impl Wake {
    fn send(self) {
        let mut pending = 0;
        if !ipc::port_is_receive(self.port) || ipc::peek(self.port, &mut pending, None) {
            return;
        }
        let msg = async_message(self.port, kMachMsgTypeMakeSend, &self.reference, &[]);
        ipc::kernel_send(self.port, kMachMsgTypeMakeSend, &msg[..100], 0);
    }
}

#[derive(Default)]
struct State {
    stream: Option<Arc<OwnedFd>>,
    reader: Option<libc::pthread_t>,
    wake: Option<Wake>,
    maps: [u64; 2],
}

pub(super) struct Client {
    ring: Ring,
    state: Mutex<State>,
    // Read after fork without touching a lock that the parent's receiver could have held.
    stream_fd: AtomicI32,
}

impl Client {
    pub(super) fn new() -> Result<Self, i32> {
        Ok(Self { ring: Ring::new()?, state: Mutex::new(State::default()), stream_fd: AtomicI32::new(-1) })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn region(memory_type: u32) -> Result<(usize, usize), i32> {
        match memory_type {
            1 => Ok((0, RING_BYTES)),
            2 => Ok((1, STATE_BYTES)),
            _ => Err(kIOReturnBadArgument),
        }
    }

    pub(super) fn map(&self, memory_type: u32) -> Result<(u64, u64), i32> {
        let (kind, size) = Self::region(memory_type)?;
        let mut state = self.state();
        if state.maps[kind] == 0 {
            state.maps[kind] = self.ring.map(kind, size)?;
        }
        Ok((state.maps[kind], size as u64))
    }

    pub(super) fn unmap(&self, memory_type: u32) -> Result<(), i32> {
        let (kind, size) = Self::region(memory_type)?;
        let addr = std::mem::take(&mut self.state().maps[kind]);
        if addr != 0 {
            vm::release(addr, size as u64);
        }
        Ok(())
    }

    pub(super) fn close(&self) {
        self.stop(true);
        let _ = self.unmap(1);
        let _ = self.unmap(2);
    }

    pub(super) fn detach_after_fork(&self) {
        // The forked child has no receive thread. Close its copies without shutting down the parent's stream.
        let fd = self.stream_fd.load(Ordering::Relaxed);
        // SAFETY: these are the inherited descriptor numbers and the inherited producer mapping, local to the child.
        unsafe {
            if fd >= 0 {
                libc::close(fd);
            }
            libc::close(self.ring.file.as_raw_fd());
            libc::munmap(self.ring.producer as *mut c_void, MAPPING_BYTES);
        }
    }

    fn stop(&self, disarm: bool) {
        let (stream, thread) = {
            let mut state = self.state();
            if disarm {
                state.wake = None;
            }
            (state.stream.take(), state.reader.take())
        };
        if let Some(stream) = &stream {
            // SAFETY: the socket is still held by the reader. Shutdown unblocks its recv before that copy drops.
            unsafe { libc::shutdown(stream.as_raw_fd(), libc::SHUT_RDWR) };
        }
        if let Some(thread) = thread {
            // SAFETY: the now-unblocked joinable worker is only joined by its owning connection, outside its lock.
            unsafe { libc::pthread_join(thread, ptr::null_mut()) };
        }
        self.stream_fd.store(-1, Ordering::Relaxed);
    }

    fn start(self: &Arc<Self>) -> Result<(), i32> {
        self.stop(false);
        let stream = Arc::new(wifi::open_awdl_event_stream().map_err(|_| kIOReturnNoDevice)?);
        {
            let mut state = self.state();
            self.ring.reset();
            self.stream_fd.store(stream.as_raw_fd(), Ordering::Relaxed);
            state.stream = Some(stream.clone());
        }
        let args = Box::into_raw(Box::new((Arc::clone(self), stream)));
        let mut thread = MaybeUninit::<libc::pthread_t>::uninit();
        let rc = crate::signals::create_host_thread(thread.as_mut_ptr(), ptr::null(), reader, args.cast());
        if rc != 0 {
            // SAFETY: thread creation failed and no reader took the arguments.
            drop(unsafe { Box::from_raw(args) });
            self.stop(false);
            return Err(kIOReturnNoResources);
        }
        // SAFETY: successful creation initialized the thread handle.
        self.state().reader = Some(unsafe { thread.assume_init() });
        Ok(())
    }

    fn receive(&self, stream: &Arc<OwnedFd>) {
        let mut packet = [0u8; 4 + MAX_PAYLOAD];
        loop {
            // SAFETY: recv writes into this stack buffer, with MSG_TRUNC reporting any oversized seqpacket.
            let count =
                unsafe { libc::recv(stream.as_raw_fd(), packet.as_mut_ptr().cast(), packet.len(), libc::MSG_TRUNC) };
            if count <= 0 {
                if count < 0 && crate::sys::errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            if !(4..=packet.len()).contains(&(count as usize)) {
                continue;
            }
            let event = u32::from_le_bytes(packet[..4].try_into().unwrap());
            let state = self.state();
            if !state.stream.as_ref().is_some_and(|current| Arc::ptr_eq(current, stream)) {
                break;
            }
            if self.ring.post(event, &packet[4..count as usize]) {
                if let Some(wake) = state.wake {
                    wake.send();
                }
            }
        }
        let mut state = self.state();
        if state.stream.as_ref().is_some_and(|current| Arc::ptr_eq(current, stream)) {
            self.stream_fd.store(-1, Ordering::Relaxed);
            state.stream = None;
        }
    }

    pub(super) fn method(
        self: &Arc<Self>,
        selector: u32,
        input: &[u8],
        out_cap: usize,
        port: u32,
        async_count: u32,
        mut reference: [u64; 8],
    ) -> Result<Vec<u8>, i32> {
        match selector {
            0 => passthrough(input, out_cap),
            1 | 5 | 7 if out_cap >= 1 => Ok(vec![u8::from(selector == 5)]),
            1 | 5 | 7 => Err(kIOReturnBadArgument),
            2 => {
                // IO80211 gives a receive port in its own task and eight async reference words.
                if async_count != 8 || port == 0 || !ipc::port_is_receive(port) {
                    return Err(kIOReturnBadArgument);
                }
                reference[0] = u64::from(port) | kIOUCAsync64Flag;
                let wake = Wake { port, reference };
                let mut state = self.state();
                state.wake = Some(wake);
                if state.stream.is_some() && self.ring.pending() {
                    wake.send();
                }
                Ok(Vec::new())
            }
            3 => {
                self.start()?;
                Ok(Vec::new())
            }
            4 => {
                self.stop(true);
                Ok(Vec::new())
            }
            _ => Err(kIOReturnUnsupported),
        }
    }
}

extern "C" fn reader(arg: *mut c_void) -> *mut c_void {
    // SAFETY: start passed this boxed pair and transferred ownership to the new reader.
    let (client, stream) = *unsafe { Box::from_raw(arg.cast::<(Arc<Client>, Arc<OwnedFd>)>()) };
    client.receive(&stream);
    ptr::null_mut()
}

fn passthrough(input: &[u8], out_cap: usize) -> Result<Vec<u8>, i32> {
    let (set, rq, inline) = airlink_request(input, out_cap)?;
    wifi::userclient_request(set, &rq, inline, out_cap, bsd_if::fallback_wifi_state_now).map_err(|e| {
        if e == crate::darwin::EINVAL_ {
            kIOReturnBadArgument
        } else {
            kIOReturnUnsupported
        }
    })
}

fn airlink_request(input: &[u8], out_cap: usize) -> Result<(bool, wifi::Apple80211Req, &[u8]), i32> {
    let size = input.len();
    if !(0x38..=0x40000).contains(&size) {
        return Err(kIOReturnBadArgument);
    }
    let set = match u32::from_le_bytes(input[..4].try_into().unwrap()) {
        0xc028_69c9 | 0xc02c_69c9 => false,
        0x8028_69c8 | 0x802c_69c8 => true,
        _ => return Err(kIOReturnUnsupported),
    };
    let req = &input[size - 0x28..];
    let requested = u32::from_le_bytes(req[24..28].try_into().unwrap()) as usize;
    let inline = &input[8..size - 0x28];
    if set && requested > inline.len() {
        return Err(kIOReturnBadArgument);
    }
    // The interface is selected by the AirLink service. Never redirect a peer
    // command to the station based on the inline request's interface field.
    let mut name = [0; 16];
    name[..5].copy_from_slice(bsd_if::IFNAME_AWDL.to_bytes());
    let rq = wifi::Apple80211Req {
        req_if_name: name,
        req_type: i32::from_le_bytes(req[16..20].try_into().unwrap()),
        req_val: i32::from_le_bytes(req[20..24].try_into().unwrap()),
        req_len: if set { requested } else { out_cap.min(wifi::AWDL_MAX_REQUEST) } as u32,
        ..Default::default()
    };
    Ok((set, rq, inline))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exposed_bytes(ring: &Ring) -> &[u8] {
        // SAFETY: the tests hold the only producer and inspect bytes after their publication.
        unsafe { core::slice::from_raw_parts(ring.producer as *const u8, RING_BYTES) }
    }

    #[test]
    fn airlink_inline_controls_stay_on_the_peer_and_allow_the_whole_advertiser_list() {
        let mut input = [0u8; 0x3c30];
        input[..4].copy_from_slice(&0x8028_69c8u32.to_le_bytes());
        input[8..20].copy_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0]);
        input[0x3c08..0x3c0b].copy_from_slice(b"en0");
        input[0x3c18..0x3c1c].copy_from_slice(&wifi::IOC_AWDL_SYNC_ENABLED.to_le_bytes());
        input[0x3c20..0x3c24].copy_from_slice(&12u32.to_le_bytes());
        let (set, rq, bytes) = airlink_request(&input, 0).unwrap();
        assert!(set);
        assert_eq!(&rq.req_if_name[..6], b"awdl0\0");
        assert_eq!(rq.req_len, 12);
        assert_eq!(&bytes[..12], &input[8..20]);
        input[0x3c20..0x3c24].copy_from_slice(&0x3c01u32.to_le_bytes());
        assert!(matches!(airlink_request(&input, 0), Err(kIOReturnBadArgument)));
        input[..4].copy_from_slice(&0xc028_69c9u32.to_le_bytes());
        let (set, rq, _) = airlink_request(&input, 32 * 44).unwrap();
        assert!(!set);
        assert_eq!(rq.req_len, 32 * 44);
    }

    #[test]
    fn event_ring_encodes_header_padding_wrap_and_full_state() {
        let ring = Ring::new().unwrap();
        let [read, written] = ring.offsets();
        assert!(!ring.pending());
        assert!(ring.post(48, &[1, 2, 3]));
        assert!(ring.pending());
        let bytes = exposed_bytes(&ring);
        assert_eq!(&bytes[..4], &EVENT_MAGIC.to_le_bytes());
        assert_eq!(&bytes[24..28], &[3, 0, 1, 0]);
        assert_eq!(&bytes[28..32], &48u32.to_le_bytes());
        assert_eq!(&bytes[32..38], b"awdl0\0");
        assert_eq!(&bytes[HEADER..HEADER + 4], &[1, 2, 3, 0]);
        assert_eq!(written.load(Ordering::Acquire), (HEADER + 4) as u32);

        let tail = (RING_BYTES - 8) as u32;
        read.store(tail, Ordering::Relaxed);
        written.store(tail, Ordering::Relaxed);
        assert!(ring.post(46, &[]));
        let bytes = exposed_bytes(&ring);
        assert_eq!(&bytes[tail as usize..], &[0x50, 0, 0, 0, 0x50, 0, 0, 0]);
        assert_eq!(&bytes[28..32], &46u32.to_le_bytes());
        assert_eq!(written.load(Ordering::Acquire), HEADER as u32);

        read.store((HEADER + 4) as u32, Ordering::Relaxed);
        assert!(!ring.post(46, &[]), "a full ring keeps its current producer offset");
        assert_eq!(written.load(Ordering::Acquire), HEADER as u32);
        read.store(1, Ordering::Relaxed);
        assert!(!ring.post(46, &[]), "the guest cannot supply an unaligned offset");
        read.store(HEADER as u32, Ordering::Relaxed);
        assert!(!ring.post(48, &[0; MAX_PAYLOAD + 1]));
    }

    #[test]
    fn guest_ring_view_cannot_become_writable() {
        let ring = Ring::new().unwrap();
        let file = ring.read_only_fd().unwrap();
        // SAFETY: the fresh direct map covers the ring bytes; the producer writes through a different alias.
        let addr =
            unsafe { libc::mmap(ptr::null_mut(), RING_BYTES, libc::PROT_READ, libc::MAP_SHARED, file.as_raw_fd(), 0) };
        assert_ne!(addr, libc::MAP_FAILED);
        assert_eq!(unsafe { libc::mprotect(addr, RING_BYTES, libc::PROT_READ | libc::PROT_WRITE) }, -1);
        assert!(ring.post(46, &[]));
        assert_eq!(unsafe { addr.cast::<u32>().read() }, EVENT_MAGIC);
        assert_eq!(unsafe { libc::munmap(addr, RING_BYTES) }, 0);
    }

    #[test]
    fn seqpacket_reader_publishes_complete_events_and_ignores_oversized_packets() {
        let client = Arc::new(Client::new().unwrap());
        let mut pair = [-1; 2];
        // SAFETY: creates two fds in this array. Each gets a single owner below.
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, pair.as_mut_ptr()) }, 0);
        let (receiver, sender) = unsafe { (Arc::new(OwnedFd::from_raw_fd(pair[0])), OwnedFd::from_raw_fd(pair[1])) };
        client.state().stream = Some(receiver.clone());
        for packet in [&[0u8; MAX_PAYLOAD + 5][..], &[46, 0, 0, 0], &[47, 0, 0, 0, 7, 9]] {
            assert_eq!(
                unsafe { libc::send(sender.as_raw_fd(), packet.as_ptr().cast(), packet.len(), 0) },
                packet.len() as isize
            );
        }
        drop(sender);
        client.receive(&receiver);
        assert!(client.state().stream.is_none());
        let bytes = exposed_bytes(&client.ring);
        assert_eq!(&bytes[28..32], &46u32.to_le_bytes());
        assert_eq!(&bytes[HEADER + 28..HEADER + 32], &47u32.to_le_bytes());
        assert_eq!(&bytes[2 * HEADER..2 * HEADER + 4], &[7, 9, 0, 0]);
        assert_eq!(client.ring.offsets()[1].load(Ordering::Acquire), (2 * HEADER + 4) as u32);
    }

    #[test]
    fn arming_after_the_first_event_delivers_a_single_async_wake() {
        let _guard = crate::shm::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::shm::init();
        ipc::init(1);
        crate::proc::init_first(1);
        let client = Arc::new(Client::new().unwrap());
        client.state().stream = Some(Arc::new(std::fs::File::open("/dev/null").unwrap().into()));
        let port = ipc::port_allocate(1);
        let mut reference = [0; 8];
        reference[1] = 0xcafe;
        reference[2] = 0xbeef;
        assert!(client.ring.post(46, &[]));
        assert_eq!(client.method(2, &[], 0, port, 8, reference), Ok(Vec::new()));
        assert_eq!(client.method(2, &[], 0, port, 8, reference), Ok(Vec::new()));
        let mut size = 0;
        assert!(ipc::peek(port, &mut size, None));
        let mut message = [0; 256];
        assert_eq!(ipc::receive_into(port, 0, message.as_mut_ptr() as u64, 256, &mut size), 0);
        assert_eq!(size, 100);
        assert_eq!(u32::from_ne_bytes(message[20..24].try_into().unwrap()), 57);
        assert_eq!(u32::from_ne_bytes(message[28..32].try_into().unwrap()), 150);
        assert_eq!(u64::from_ne_bytes(message[40..48].try_into().unwrap()), 0xcafe);
        assert_eq!(u64::from_ne_bytes(message[48..56].try_into().unwrap()), 0xbeef);
        assert!(!ipc::peek(port, &mut size, None));
        assert_eq!(client.method(4, &[], 0, 0, 0, [0; 8]), Ok(Vec::new()));
    }

    #[test]
    fn airlink_entry_and_client_match_hosted_contract() {
        let node = super::super::awdl_service(1, 2, [2, 3, 4, 5, 6, 7]);
        assert_eq!(node.cls, CLASS);
        assert_eq!(node.props.get(b"IOInterfaceName").unwrap().s, b"awdl0");
        assert_eq!(node.props.get(b"IO80211InterfaceRole").unwrap().s, b"AirLink");
        assert_eq!(node.props.get(b"IO80211VirtualInterfaceRole").unwrap().s, b"AirLink");
        let client = Arc::new(Client::new().unwrap());
        for (selector, value) in [(1, 0), (5, 1), (7, 0)] {
            assert_eq!(client.method(selector, &[], 1, 0, 0, [0; 8]), Ok(vec![value]));
            assert_eq!(client.method(selector, &[], 0, 0, 0, [0; 8]), Err(kIOReturnBadArgument));
        }
        assert_eq!(client.method(2, &[], 0, 0, 0, [0; 8]), Err(kIOReturnBadArgument));
        assert_eq!(client.method(4, &[], 0, 0, 0, [0; 8]), Ok(Vec::new()));
        assert_eq!(Client::region(1), Ok((0, RING_BYTES)));
        assert_eq!(Client::region(2), Ok((1, STATE_BYTES)));
        assert_eq!(Client::region(3), Err(kIOReturnBadArgument));
    }
}
