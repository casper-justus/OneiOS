// SPDX-License-Identifier: GPL-3.0-or-later

use crate::util::{chmod, Error, Result};
use std::fs::File;
use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::time::{Duration, Instant};

/// Receive a single IPSW file descriptor from the app over a private Unix socket.
pub fn receive_firmware_fd(path: impl AsRef<Path>) -> Result<File> {
    let path = path.as_ref();
    let bind_error =
        |err: io::Error| Error::msg(format!("listen unix {}: bind: {}", path.display(), crate::util::errno_text(&err)));
    let listener = UnixListener::bind(path).map_err(bind_error)?;
    struct Unlink<'a>(&'a Path);
    impl Drop for Unlink<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0);
        }
    }
    let _unlink = Unlink(path);
    chmod(path, 0o600)?;
    let accept_error =
        |err: io::Error| Error::msg(format!("accept unix {}: {}", path.display(), crate::util::errno_text(&err)));
    listener.set_nonblocking(true).map_err(accept_error)?;
    let mut pollfd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let deadline = Instant::now() + Duration::from_secs(20);
    let stream = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(accept_error(io::Error::other("i/o timeout")));
        }
        // SAFETY: pollfd is a writable array of one entry for the listener's live descriptor.
        let ready = unsafe { libc::poll(&mut pollfd, 1, remaining.as_millis().max(1) as i32) };
        if ready == 0 {
            return Err(accept_error(io::Error::other("i/o timeout")));
        }
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(accept_error(err));
        }
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if matches!(err.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => continue,
            Err(err) => return Err(accept_error(err)),
        }
    };
    let read_error = |err: io::Error| {
        let text = match err.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "i/o timeout".to_owned(),
            _ => crate::util::errno_text(&err),
        };
        Error::msg(format!("read unix {}->@: {text}", path.display()))
    };
    stream.set_nonblocking(false).map_err(read_error)?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).map_err(read_error)?;
    let mut byte = 0u8;
    let mut iov = libc::iovec { iov_base: (&mut byte as *mut u8).cast(), iov_len: 1 };
    // A cmsghdr array supplies the platform's required alignment.
    let mut control = [mem::MaybeUninit::<libc::cmsghdr>::uninit(); 8];
    // SAFETY: zero is a valid initial msghdr, and the iovec and control storage outlive recvmsg.
    let mut message: libc::msghdr = unsafe { mem::zeroed() };
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // SAFETY: this computes an allocation size for four bytes of ancillary data.
    message.msg_controllen = unsafe { libc::CMSG_SPACE(4) * 4 } as _;
    debug_assert!(message.msg_controllen as usize <= mem::size_of_val(&control));
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flags = 0;
    // SAFETY: message points to valid buffers of the stated lengths.
    let read = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut message, flags) };
    if read < 0 {
        return Err(read_error(io::Error::last_os_error()));
    }
    if read == 0 && message.msg_controllen == 0 {
        return Err(Error::msg("EOF"));
    }

    let mut descriptors = Vec::new();
    // SAFETY: the kernel supplied the control records. The CMSG helpers walk the returned range.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            let contents = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let fds = libc::CMSG_DATA(header).cast::<libc::c_int>();
                for index in 0..contents / mem::size_of::<libc::c_int>() {
                    descriptors.push(OwnedFd::from_raw_fd(fds.add(index).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    if read != 1 || byte != 1 || message.msg_flags & libc::MSG_CTRUNC != 0 || descriptors.len() != 1 {
        return Err(Error::msg("invalid firmware descriptor message"));
    }
    let fd = descriptors.pop().unwrap();
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    // SAFETY: fd is live. CLOEXEC is the only descriptor flag.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(read_error(io::Error::last_os_error()));
    }
    Ok(File::from(fd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testutil::TempDir;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::net::UnixStream;

    fn send_fd(stream: &UnixStream, marker: u8, fds: &[libc::c_int]) -> io::Result<()> {
        let mut byte = marker;
        let mut iov = libc::iovec { iov_base: (&mut byte as *mut u8).cast(), iov_len: 1 };
        let mut control = [mem::MaybeUninit::<libc::cmsghdr>::uninit(); 8];
        // SAFETY: zero-initialized msghdr with valid iovec and control buffer.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if !fds.is_empty() {
            let payload_len = mem::size_of_val(fds) as libc::c_uint;
            msg.msg_control = control.as_mut_ptr().cast();
            // SAFETY: computing CMSG buffer size for `fds`.
            msg.msg_controllen = unsafe { libc::CMSG_SPACE(payload_len) } as _;
            // SAFETY: control buffer is large enough and properly aligned.
            unsafe {
                let hdr = libc::CMSG_FIRSTHDR(&msg);
                (*hdr).cmsg_level = libc::SOL_SOCKET;
                (*hdr).cmsg_type = libc::SCM_RIGHTS;
                (*hdr).cmsg_len = libc::CMSG_LEN(payload_len) as _;
                let dst = libc::CMSG_DATA(hdr).cast::<libc::c_int>();
                for (i, &fd) in fds.iter().enumerate() {
                    dst.add(i).write_unaligned(fd);
                }
            }
        }
        // SAFETY: msg references live buffers for sendmsg.
        let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, 0) };
        if sent < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    #[test]
    fn receive_firmware_fd_round_trip() {
        let dir = TempDir::new();
        let sock = dir.join("fd.sock");
        let input_path = dir.join("input");
        let mut f = File::create(&input_path).unwrap();
        f.write_all(b"firmware").unwrap();
        let f = File::open(&input_path).unwrap();

        let sock_rx = sock.clone();
        let handle = std::thread::spawn(move || receive_firmware_fd(&sock_rx));

        let deadline = Instant::now() + Duration::from_secs(2);
        let stream = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::yield_now();
                }
                Err(e) => panic!("connect to firmware fd socket: {e}"),
            }
        };
        send_fd(&stream, 1, &[f.as_raw_fd()]).unwrap();
        let mut received = handle.join().unwrap().unwrap();
        received.seek(SeekFrom::Start(0)).unwrap();
        let mut buf = [0u8; 8];
        received.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"firmware");
        assert!(!sock.exists(), "socket should be unlinked");
    }

    #[test]
    fn receive_firmware_fd_rejects_bad_marker() {
        let dir = TempDir::new();
        let sock = dir.join("bad.sock");
        let input_path = dir.join("input");
        let f = File::create(&input_path).unwrap();

        let sock_rx = sock.clone();
        let handle = std::thread::spawn(move || receive_firmware_fd(&sock_rx));

        let deadline = Instant::now() + Duration::from_secs(2);
        let stream = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::yield_now();
                }
                Err(e) => panic!("connect to firmware fd socket: {e}"),
            }
        };
        send_fd(&stream, 2, &[f.as_raw_fd()]).unwrap();
        let err = handle.join().unwrap().unwrap_err();
        assert_eq!(err.to_string(), "invalid firmware descriptor message");
    }
}
