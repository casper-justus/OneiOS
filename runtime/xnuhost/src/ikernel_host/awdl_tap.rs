// SPDX-License-Identifier: MIT
//! Session-owned Ethernet interface for the native AWDL engine.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use xh_core::{fd, ioctl};

const NAME: &[u8; 5] = b"awdl0";
const MTU: usize = 1560;
const ETH_HEADER_LEN: usize = 14;
pub(super) const FRAME_MAX: usize = MTU + ETH_HEADER_LEN;

/// The Linux interface exists only while this TAP descriptor is open.
pub(super) struct AwdlTap {
    tun: OwnedFd,
    ifindex: i32,
}

impl AwdlTap {
    pub(super) fn open(mac: [u8; 6]) -> io::Result<Self> {
        if mac[0] & 1 != 0 || mac == [0; 6] {
            return Err(io::Error::new(ErrorKind::InvalidInput, "AWDL TAP needs a unicast MAC address"));
        }
        let open = |path| OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(path);
        let tun = match open("/dev/net/tun") {
            Err(e) if e.kind() == ErrorKind::NotFound => open("/dev/tun")?,
            first => first?,
        };
        // SAFETY: ifreq contains only integer fields and a union of C representations. Zero initializes all bytes.
        let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
        for (out, &byte) in req.ifr_name.iter_mut().zip(NAME) {
            *out = byte as libc::c_char;
        }
        req.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_TUN_EXCL) as libc::c_short;
        // SAFETY: TUNSETIFF reads and writes an ifreq despite its encoded argument size of sizeof(int).
        // EXCL rejects a named device that already exists. Persistence is never enabled.
        unsafe { ioctl::ioctl(tun.as_raw_fd(), ioctl::iow(b'T', 202, 4), &mut req) }?;

        // SAFETY: socket returns a new descriptor, checked before taking ownership.
        let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if sock < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: sock is a fresh socket with no other owners.
        let sock = unsafe { OwnedFd::from_raw_fd(sock) };
        let mut addr = libc::sockaddr { sa_family: libc::ARPHRD_ETHER as libc::sa_family_t, sa_data: [0; 14] };
        for (out, byte) in addr.sa_data.iter_mut().zip(mac) {
            *out = byte as libc::c_char;
        }
        req.ifr_ifru.ifru_hwaddr = addr;
        // SAFETY: the ioctl requests operate on an ifreq for our still-down TAP device.
        unsafe { ioctl::ioctl(sock.as_raw_fd(), libc::SIOCSIFHWADDR as u32, &mut req) }?;
        req.ifr_ifru.ifru_mtu = MTU as libc::c_int;
        // SAFETY: same ifreq, with its MTU member populated.
        unsafe { ioctl::ioctl(sock.as_raw_fd(), libc::SIOCSIFMTU as u32, &mut req) }?;

        // Give awdl0 its own EUI-64 link-local address and scope, without accepting nearby peers as IPv6 routers.
        // These controls belong to the new interface and disappear automatically when the descriptor closes.
        for key in ["accept_ra", "autoconf", "accept_redirects", "forwarding", "addr_gen_mode", "disable_ipv6"] {
            fs::write(format!("/proc/sys/net/ipv6/conf/awdl0/{key}"), b"0\n")?;
        }
        // SAFETY: these ioctls use the same ifreq. Each getter fills its corresponding union member on success.
        let ifindex = unsafe {
            ioctl::ioctl(sock.as_raw_fd(), libc::SIOCGIFFLAGS as u32, &mut req)?;
            req.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_MULTICAST) as libc::c_short;
            ioctl::ioctl(sock.as_raw_fd(), libc::SIOCSIFFLAGS as u32, &mut req)?;
            ioctl::ioctl(sock.as_raw_fd(), libc::SIOCGIFINDEX as u32, &mut req)?;
            req.ifr_ifru.ifru_ifindex
        };
        Ok(Self { tun: tun.into(), ifindex })
    }

    /// AWDL exchanges peer MACs in action frames. Install the corresponding link-local neighbor on this TAP
    /// so traffic does not wait for a separate IPv6 neighbor solicitation on the air.
    pub(super) fn set_peer(&self, mac: [u8; 6], present: bool) -> io::Result<()> {
        if mac[0] & 1 != 0 || mac == [0; 6] {
            return Err(io::Error::new(ErrorKind::InvalidInput, "AWDL peer needs a unicast MAC address"));
        }

        // Each peer transition has one request and one ACK. A separate socket avoids keeping a timed-out
        // request or late reply around to affect a later transition.
        // SAFETY: socket returns a fresh descriptor, checked before it becomes owned.
        let sock = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE) };
        if sock < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: sock is a fresh descriptor with no other owners.
        let sock = unsafe { OwnedFd::from_raw_fd(sock) };
        // SAFETY: sockaddr_nl consists of integers and zero denotes the kernel port and no multicast groups.
        let mut kernel: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        kernel.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        let addr_len = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
        let mut msg = [0u8; 60];
        let len = if present { msg.len() } else { 48 };
        let kind = if present { libc::RTM_NEWNEIGH } else { libc::RTM_DELNEIGH };
        let mut flags = libc::NLM_F_REQUEST | libc::NLM_F_ACK;
        if present {
            flags |= libc::NLM_F_CREATE | libc::NLM_F_REPLACE;
        }
        let seq = 1u32;
        // nlmsghdr, ndmsg, NDA_DST (IPv6 EUI-64 link-local), optional padded NDA_LLADDR (Ethernet MAC).
        msg[..4].copy_from_slice(&(len as u32).to_ne_bytes());
        msg[4..6].copy_from_slice(&kind.to_ne_bytes());
        msg[6..8].copy_from_slice(&(flags as u16).to_ne_bytes());
        msg[8..12].copy_from_slice(&seq.to_ne_bytes());
        msg[16] = libc::AF_INET6 as u8;
        msg[20..24].copy_from_slice(&self.ifindex.to_ne_bytes());
        if present {
            msg[24..26].copy_from_slice(&libc::NUD_PERMANENT.to_ne_bytes());
            msg[48..50].copy_from_slice(&10u16.to_ne_bytes());
            msg[50..52].copy_from_slice(&libc::NDA_LLADDR.to_ne_bytes());
            msg[52..58].copy_from_slice(&mac);
        }
        msg[28..30].copy_from_slice(&20u16.to_ne_bytes());
        msg[30..32].copy_from_slice(&libc::NDA_DST.to_ne_bytes());
        msg[32..48].copy_from_slice(&[
            0xfe,
            0x80,
            0,
            0,
            0,
            0,
            0,
            0,
            mac[0] ^ 2,
            mac[1],
            mac[2],
            0xff,
            0xfe,
            mac[3],
            mac[4],
            mac[5],
        ]);

        // SAFETY: sendto reads `len` bytes of msg and one sockaddr_nl identifying the kernel route endpoint.
        let written = fd::retry(|| unsafe {
            libc::sendto(
                sock.as_raw_fd(),
                msg.as_ptr().cast(),
                len,
                libc::MSG_DONTWAIT,
                (&raw const kernel).cast(),
                addr_len,
            )
        })?;
        if written as usize != len {
            return Err(io::Error::new(ErrorKind::WriteZero, "incomplete AWDL neighbor request"));
        }
        if fd::poll_one(sock.as_fd(), libc::POLLIN, 25, false)? == 0 {
            return Err(io::Error::new(ErrorKind::TimedOut, "AWDL neighbor ACK timed out"));
        }

        let mut reply = [0u8; 128];
        let mut sender = kernel;
        let mut sender_len = addr_len;
        // SAFETY: recvfrom writes into reply and the sockaddr_nl. MSG_TRUNC lets us detect an oversized datagram.
        let n = unsafe {
            libc::recvfrom(
                sock.as_raw_fd(),
                reply.as_mut_ptr().cast(),
                reply.len(),
                libc::MSG_DONTWAIT | libc::MSG_TRUNC,
                (&raw mut sender).cast(),
                &mut sender_len,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let ack_len = u32::from_ne_bytes(reply[..4].try_into().unwrap()) as usize;
        if sender_len != addr_len
            || sender.nl_family != kernel.nl_family
            || sender.nl_pid != 0
            || n as usize > reply.len()
            || ack_len < 36
            || ack_len > n as usize
            || u16::from_ne_bytes(reply[4..6].try_into().unwrap()) != libc::NLMSG_ERROR as u16
            || u32::from_ne_bytes(reply[8..12].try_into().unwrap()) != seq
            || u16::from_ne_bytes(reply[24..26].try_into().unwrap()) != kind
        {
            return Err(io::Error::new(ErrorKind::InvalidData, "invalid AWDL neighbor ACK"));
        }
        let status = i32::from_ne_bytes(reply[16..20].try_into().unwrap());
        match status.checked_neg() {
            Some(0) => Ok(()),
            Some(libc::ENOENT | libc::ESRCH) if !present => Ok(()),
            Some(errno) if errno > 0 => Err(io::Error::from_raw_os_error(errno)),
            _ => Err(io::Error::new(ErrorKind::InvalidData, "invalid AWDL neighbor status")),
        }
    }

    /// The caller supplies room for at least [`FRAME_MAX`] bytes. Each read yields one Linux Ethernet frame.
    pub(super) fn read_frame(&self, buf: &mut [u8]) -> io::Result<usize> {
        debug_assert!(buf.len() >= FRAME_MAX);
        // SAFETY: buf names a writable allocation for the requested length.
        fd::retry(|| unsafe { libc::read(self.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) }).map(|n| n as usize)
    }

    /// Write one complete Ethernet frame. A partial write may never be retried as a second frame.
    pub(super) fn write_frame(&self, frame: &[u8]) -> io::Result<()> {
        if !(ETH_HEADER_LEN..=FRAME_MAX).contains(&frame.len()) {
            return Err(io::Error::new(ErrorKind::InvalidInput, "invalid AWDL Ethernet frame size"));
        }
        // SAFETY: frame names a readable allocation for the requested length.
        let written = fd::retry(|| unsafe { libc::write(self.as_raw_fd(), frame.as_ptr().cast(), frame.len()) })?;
        if written as usize != frame.len() {
            return Err(io::Error::new(ErrorKind::WriteZero, "incomplete AWDL TAP frame"));
        }
        Ok(())
    }
}

impl AsRawFd for AwdlTap {
    fn as_raw_fd(&self) -> RawFd {
        self.tun.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Write};

    #[test]
    fn transports_whole_ethernet_frames_and_respects_nonblocking_reads() {
        let (local, peer) = fd::socket_pair(libc::SOCK_DGRAM | libc::SOCK_CLOEXEC).unwrap();
        fd::set_nonblocking(local.as_fd(), true).unwrap();
        fd::set_nonblocking(peer.as_fd(), true).unwrap();
        let tap = AwdlTap { tun: local, ifindex: 0 };
        let mut peer = File::from(peer);
        let mut buf = [0; FRAME_MAX];
        assert_eq!(tap.read_frame(&mut buf).unwrap_err().kind(), ErrorKind::WouldBlock);

        let first = [0xaa; 64];
        let second = [0x55; FRAME_MAX];
        peer.write_all(&first).unwrap();
        peer.write_all(&second).unwrap();
        let n = tap.read_frame(&mut buf).unwrap();
        assert_eq!(&buf[..n], &first);
        let n = tap.read_frame(&mut buf).unwrap();
        assert_eq!(&buf[..n], &second);

        tap.write_frame(&second).unwrap();
        let n = peer.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], &second);
        assert_eq!(tap.write_frame(&[0; 13]).unwrap_err().kind(), ErrorKind::InvalidInput);
        assert_eq!(tap.write_frame(&[0; FRAME_MAX + 1]).unwrap_err().kind(), ErrorKind::InvalidInput);
    }
}
