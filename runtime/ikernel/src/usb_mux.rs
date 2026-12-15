// SPDX-License-Identifier: GPL-3.0-or-later
//! Publish native lockdown sockets to the USB function in xnuhost. Never change the peer,
//! socket options, pairing policy or any bytes exchanged with the guest.
use std::fs;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixDatagram;
use std::path::Path;

const DIR: &str = "/data/session/usb-mux";

pub fn available() -> bool {
    Path::new(DIR).join("ready").is_file()
}

pub fn active() -> bool {
    Path::new(DIR).join("active").is_file()
}

fn authorized(exe: &[u8], port: u16, listener: bool) -> bool {
    (listener && port == 62078 && exe == b"/sbin/launchd") || (port != 0 && exe == b"/usr/libexec/lockdownd")
}

pub fn publish(fd: RawFd, listener: bool) {
    // SAFETY: set at exec, immutable under the syscall lock.
    let exe = crate::global::cbuf(unsafe { &*crate::g_exe_path.get() }).to_bytes();
    if !matches!(exe, b"/sbin/launchd" | b"/usr/libexec/lockdownd") || !available() {
        return;
    }
    if !matches!(crate::bsd_net::get_socket_int(fd, libc::SO_DOMAIN), Some(libc::AF_INET | libc::AF_INET6)) {
        return;
    }
    // SAFETY: only borrow the live socket for address queries. The guest retains ownership.
    let socket = std::mem::ManuallyDrop::new(unsafe { TcpStream::from_raw_fd(fd) });
    let Ok(addr) = socket.local_addr() else { return };
    if !authorized(exe, addr.port(), listener) || !(addr.ip().is_loopback() || addr.ip().is_unspecified()) {
        return;
    }
    let _ = publish_at(Path::new(DIR), fd, addr, if listener { None } else { socket.peer_addr().ok() }, listener);
}

fn publish_at(dir: &Path, fd: RawFd, addr: SocketAddr, peer: Option<SocketAddr>, listener: bool) -> io::Result<()> {
    let port = addr.port();
    if listener {
        let inode = fs::read_link(format!("/proc/self/fd/{fd}"))?;
        let family = if addr.is_ipv4() { 4 } else { 6 };
        fs::write(
            dir.join(format!("listen-{family}-{port}")),
            format!("{} {fd} {}", std::process::id(), inode.display()),
        )?;
    } else if let Some(peer) = peer.filter(|p| p.ip().is_loopback()) {
        // No forwarded byte until stock lockdownd itself has accepted this exact connection.
        let confirm = UnixDatagram::unbound()?;
        confirm.set_nonblocking(true)?;
        confirm.send_to(&[port.to_be_bytes(), peer.port().to_be_bytes()].concat(), dir.join("accepted"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::os::fd::AsRawFd;
    #[test]
    fn only_lockdown_can_acknowledge_a_port() {
        assert!(authorized(b"/sbin/launchd", 62078, true));
        assert!(!authorized(b"/sbin/launchd", 62078, false));
        assert!(!authorized(b"/sbin/launchd", 5555, true));
        assert!(!authorized(b"/tmp/lockdownd", 62078, true));
        assert!(authorized(b"/usr/libexec/lockdownd", 54291, true));
        assert!(authorized(b"/usr/libexec/lockdownd", 54291, false));
    }
    #[test]
    fn publishes_the_real_listener_and_accepted_pair() {
        let dir = std::env::temp_dir().join(format!("ik-usb-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let ack = UnixDatagram::bind(dir.join("accepted")).unwrap();
        ack.set_nonblocking(true).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        publish_at(&dir, listener.as_raw_fd(), addr, None, true).unwrap();
        assert!(fs::read_to_string(dir.join(format!("listen-4-{}", addr.port()))).unwrap().contains("socket:["));
        let client = TcpStream::connect(addr).unwrap();
        let (server, peer) = listener.accept().unwrap();
        publish_at(&dir, server.as_raw_fd(), addr, Some(peer), false).unwrap();
        let mut buf = [0; 4];
        assert_eq!(ack.recv(&mut buf).unwrap(), 4);
        assert_eq!(
            buf.to_vec(),
            [addr.port().to_be_bytes(), client.local_addr().unwrap().port().to_be_bytes()].concat()
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
