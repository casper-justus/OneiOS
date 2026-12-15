// SPDX-License-Identifier: MIT
//! Opt-in USB mux for a native takeover. See docs/usb.md.
mod gadget;
mod protocol;

use crate::config::{Config, SessionMode};
use gadget::Gadget;
use protocol::{Mux, MAX_FRAME};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use xh_core::{loge, logi};

const DIR: &str = "/data/session/usb-mux";

pub(super) struct Session {
    gadget: Arc<Mutex<Gadget>>,
    stop: UnixStream,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(std::net::Shutdown::Both);
        // Unbind first: a FunctionFS write may be waiting for the PC to read.
        // Never join a USB I/O thread on the return guard.
        if let Ok(mut g) = self.gadget.lock() {
            if let Err(e) = g.restore() {
                loge!("usb-mux: restore: {e}");
            }
        }
    }
}

pub(super) fn start(config: &Config) -> Option<Session> {
    if config.session_mode != SessionMode::Takeover
        || config.session != "/data/session"
        || !Path::new("/data/usb-mux.on").is_file()
        || Path::new("/data/usb-repair.off").exists()
    {
        return None;
    }
    match open() {
        Ok(session) => Some(session),
        Err(e) => {
            loge!("usb-mux: unavailable: {e}");
            None
        }
    }
}

fn open() -> io::Result<Session> {
    let dir = Path::new(DIR);
    let base = fs::read_to_string("/data/control/base/usb")?;
    let mut gadget = Gadget::new(Path::new("/config/usb_gadget/g1"), dir, &base)?;
    fs::create_dir(dir)?;
    let accepted = UnixDatagram::bind(dir.join("accepted"))?;
    let (stop, signal) = UnixStream::pair()?;
    let (control, input, output) = gadget.open()?;
    fs::write(dir.join("ready"), b"1")?;
    let session = Session { gadget: Arc::new(Mutex::new(gadget)), stop };
    let owner = session.gadget.clone();
    thread::Builder::new().name("xh-usb-mux".into()).spawn(move || {
        if let Err(e) = serve(dir, signal, control, input, output, accepted) {
            loge!("usb-mux: transport ended: {e}");
        }
        let _ = fs::remove_file(dir.join("active"));
        let _ = fs::remove_file(dir.join("ready"));
        if let Ok(mut g) = owner.lock() {
            if let Err(e) = g.restore() {
                loge!("usb-mux: restore: {e}");
            }
        }
    })?;
    Ok(session)
}

// FunctionFS bulk fds do not implement readiness polling. One blocking reader per
// enable period, with a bounded datagram queue; DISABLE cancels outstanding reads.
fn bulk_reader(mut input: File) -> io::Result<UnixDatagram> {
    let (tx, rx) = UnixDatagram::pair()?;
    thread::Builder::new().name("xh-usb-out".into()).spawn(move || {
        let mut frame = vec![0; MAX_FRAME];
        loop {
            match input.read(&mut frame) {
                Ok(0) => continue, // host ZLP
                Ok(n) => {
                    if tx.send(&frame[..n]).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    let _ = tx.send(&[]);
                    break;
                }
            }
        }
    })?;
    Ok(rx)
}

fn send(output: &mut File, frame: Option<Vec<u8>>, packet_size: usize) -> io::Result<()> {
    let Some(frame) = frame else {
        return Ok(());
    };
    if output.write(&frame)? != frame.len() {
        return Err(io::Error::other("short USB transfer"));
    }
    // Terminate a short, packet-aligned transfer before the desktop's 16 KiB URB fills.
    if frame.len() < 16384 && frame.len().is_multiple_of(packet_size) {
        let _ = output.write(&[])?;
    }
    Ok(())
}

fn max_packet(output: &File) -> io::Result<usize> {
    let mut desc = [0u8; 9];
    // SAFETY: FUNCTIONFS_ENDPOINT_DESC = _IOR('g',130,struct usb_endpoint_descriptor).
    // The kernel returns the current speed's packed descriptor into these nine bytes.
    if unsafe { libc::ioctl(output.as_raw_fd(), 0x80096782u32 as _, desc.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    match u16::from_le_bytes([desc[4], desc[5]]) {
        size @ (64 | 512 | 1024) => Ok(size.into()),
        _ => Err(io::Error::other("bad USB maxpacket")),
    }
}

fn serve(
    dir: &Path,
    stop: UnixStream,
    mut control: File,
    input: File,
    mut output: File,
    accepted: UnixDatagram,
) -> io::Result<()> {
    let mut mux = Mux::default();
    let mut reader: Option<UnixDatagram> = None;
    let mut packet_size = 64;
    let mut buf = vec![0; MAX_FRAME];
    let poll_in = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let mut fds = Vec::new();
    let mut ports = Vec::new();
    loop {
        fds.clear();
        ports.clear();
        fds.extend(
            [
                stop.as_raw_fd(),
                control.as_raw_fd(),
                accepted.as_raw_fd(),
                reader.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            ]
            .map(poll_in),
        );
        let timeout = mux.interests(&mut fds, &mut ports);
        // SAFETY: the pollfd array and all owning descriptors live through this blocking call.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[0].revents != 0 {
            return Ok(());
        }
        if fds[1].revents != 0 {
            let mut event = [0; 12];
            control.read_exact(&mut event)?;
            match event[8] {
                2 => {
                    packet_size = max_packet(&output)?;
                    reader = Some(bulk_reader(input.try_clone()?)?);
                }
                1 | 3 => {
                    reader = None;
                    mux = Mux::default();
                    let _ = fs::remove_file(dir.join("active"));
                }
                4 => {
                    // Stall unsupported control operations by using the opposite data direction.
                    if event[0] & 0x80 != 0 {
                        let _ = control.read(&mut [0]);
                    } else {
                        let _ = control.write(&[0]);
                    }
                }
                _ => {}
            }
            continue;
        }
        if fds[2].revents != 0 {
            let mut msg = [0; 5];
            if accepted.recv(&mut msg)? == 4 {
                send(&mut output, mux.accepted(msg[..4].try_into().unwrap()), packet_size)?;
            }
        }
        if fds[3].revents != 0 {
            let n = reader.as_ref().unwrap().recv(&mut buf)?;
            if n == 0 {
                reader = None;
                mux = Mux::default();
                let _ = fs::remove_file(dir.join("active"));
                continue;
            }
            let was_active = mux.active;
            send(&mut output, mux.receive(dir, &buf[..n]), packet_size)?;
            if was_active != mux.active {
                if mux.active {
                    fs::write(dir.join("active"), b"1")?;
                    logi!("usb-mux: v2 setup received");
                } else {
                    let _ = fs::remove_file(dir.join("active"));
                }
            }
        }
        for (fd, key) in fds[4..].iter().zip(ports.iter()) {
            if fd.revents != 0 {
                send(&mut output, mux.readable(*key), packet_size)?;
            }
        }
        send(&mut output, mux.expire(), packet_size)?;
    }
}
