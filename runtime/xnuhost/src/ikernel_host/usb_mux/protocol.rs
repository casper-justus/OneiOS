// SPDX-License-Identifier: MIT
//! Device half of USB mux v2. One frame per bulk transfer, network byte order.
//! Only forward opaque bytes. The real guest handles TLS, Trust and StartService.
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};
use xh_core::{loge, logi};

pub(super) const MAX_FRAME: usize = 65536;
const MAX_STREAMS: usize = 16;
const MAGIC: u32 = 0xfeedface;
const SYN: u8 = 2;
const RST: u8 = 4;
const ACK: u8 = 16;
const HEADER: usize = 36;
const TIMEOUT: Duration = Duration::from_secs(5);
pub(super) type Ports = (u16, u16); // guest, desktop

fn word(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[..4].try_into().unwrap())
}
fn short(p: &[u8]) -> u16 {
    u16::from_be_bytes(p[..2].try_into().unwrap())
}

/// Reject stale registrations, including a closed socket whose fd was reused by launchd.
/// The private session directory is outside the firmware root. Still require a second
/// confirmation, from the stock daemon's accept on *this* TCP connection.
fn registered(dir: &Path, port: u16) -> Option<SocketAddr> {
    [4, 6].into_iter().find_map(|family| {
        let record = fs::read_to_string(dir.join(format!("listen-{family}-{port}"))).ok()?;
        let mut fields = record.split_ascii_whitespace();
        let pid = fields.next()?.parse::<u32>().ok()?;
        let fd = fields.next()?.parse::<u32>().ok()?;
        let inode = fields.next()?;
        if !inode.starts_with("socket:[") || fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok()? != Path::new(inode) {
            return None;
        }
        Some(if family == 4 { (Ipv4Addr::LOCALHOST, port).into() } else { (Ipv6Addr::LOCALHOST, port).into() })
    })
}

struct Flow {
    stream: TcpStream,
    pending: Option<Instant>,
    seq: u32,
    ack: u32,
    credit: u32,
}

#[derive(Default)]
pub(super) struct Mux {
    flows: BTreeMap<Ports, Flow>,
    version: bool,
    pub active: bool,
    tx: u16,
    rx: u16,
}

impl Mux {
    fn tcp(&mut self, ports: Ports, flags: u8, data: &[u8]) -> Vec<u8> {
        let (seq, ack) = self.flows.get(&ports).map_or((0, 0), |flow| (flow.seq, flow.ack));
        let mut packet = Vec::with_capacity(HEADER + data.len());
        packet.extend(6u32.to_be_bytes());
        packet.extend(((HEADER + data.len()) as u32).to_be_bytes());
        packet.extend(MAGIC.to_be_bytes());
        packet.extend(self.tx.to_be_bytes());
        packet.extend(self.rx.to_be_bytes());
        self.tx = self.tx.wrapping_add(1);
        packet.extend(ports.0.to_be_bytes());
        packet.extend(ports.1.to_be_bytes());
        packet.extend(seq.to_be_bytes());
        packet.extend(ack.to_be_bytes());
        packet.extend([0x50, flags]);
        packet.extend(256u16.to_be_bytes()); // 64 KiB, USB mux window units are 256 bytes
        packet.extend([0; 4]);
        packet.extend(data);
        if flags & RST != 0 {
            self.flows.remove(&ports);
        } else if let Some(flow) = self.flows.get_mut(&ports) {
            flow.seq = flow.seq.wrapping_add(data.len() as u32 + u32::from(flags & SYN != 0));
            flow.credit = flow.credit.saturating_sub(data.len() as u32);
        }
        packet
    }

    pub fn receive(&mut self, dir: &Path, p: &[u8]) -> Option<Vec<u8>> {
        if !(8..=MAX_FRAME).contains(&p.len()) || word(&p[4..]) as usize != p.len() {
            return None;
        }
        let proto = word(p);
        if proto == 0 && p.len() == 20 && word(&p[8..]) == 2 {
            *self = Self { version: true, ..Self::default() };
            return Some([0u32, 20, 2, 0, 0].into_iter().flat_map(u32::to_be_bytes).collect());
        }
        if !self.version || p.len() < 16 || word(&p[8..]) != MAGIC {
            return None;
        }
        self.rx = short(&p[12..]);
        if proto == 2 && p[16..] == [7] {
            self.active = true;
            self.flows.clear();
            self.tx = 0;
            return None;
        }
        if !self.active || proto != 6 || p.len() < HEADER {
            return None;
        }
        let ports = (short(&p[18..]), short(&p[16..]));
        let flags = p[29];
        if flags & RST != 0 {
            self.flows.remove(&ports);
            return None;
        }
        let seq = word(&p[20..]);
        let ack = word(&p[24..]);
        let window = u32::from(short(&p[30..])) << 8;
        let offset = 16 + usize::from(p[28] >> 4) * 4;
        if !(HEADER..=p.len()).contains(&offset) {
            return Some(self.tcp(ports, RST, &[]));
        }
        let data = &p[offset..];
        if flags == SYN && data.is_empty() && !self.flows.contains_key(&ports) && self.flows.len() < MAX_STREAMS {
            let Some(addr) = registered(dir, ports.0) else {
                return Some(self.tcp(ports, RST, &[]));
            };
            // Keep the entire transport responsive even on a full launchd backlog.
            if let Ok(stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(100)) {
                if stream.set_nonblocking(true).is_ok() {
                    self.flows.insert(
                        ports,
                        Flow {
                            stream,
                            pending: Some(Instant::now() + TIMEOUT),
                            seq: 0,
                            ack: seq.wrapping_add(1),
                            credit: 0,
                        },
                    );
                    return None;
                }
            }
        }
        if let Some(flow) = self.flows.get_mut(&ports) {
            if flags == ACK && flow.pending.is_none() && seq == flow.ack {
                let sent = flow.seq.wrapping_sub(ack);
                if sent <= 0x00ff_ffff {
                    flow.credit = window.saturating_sub(sent);
                    if data.is_empty() {
                        return None;
                    }
                    // On pressure, reset this flow rather than acknowledge a partial write or
                    // stall adb/other streams behind an unbounded per-peer queue.
                    if flow.stream.write_all(data).is_ok() {
                        flow.ack = flow.ack.wrapping_add(data.len() as u32);
                        return Some(self.tcp(ports, ACK, &[]));
                    }
                }
            }
        }
        Some(self.tcp(ports, RST, &[]))
    }

    pub fn accepted(&mut self, msg: [u8; 4]) -> Option<Vec<u8>> {
        let port = short(&msg);
        let local = short(&msg[2..]);
        let (&ports, flow) = self.flows.iter_mut().find(|((service, _), f)| {
            *service == port && f.pending.is_some() && f.stream.local_addr().is_ok_and(|a| a.port() == local)
        })?;
        flow.pending = None;
        logi!("usb-mux: lockdownd accepted TCP {port}");
        Some(self.tcp(ports, SYN | ACK, &[]))
    }

    pub fn interests(&self, fds: &mut Vec<libc::pollfd>, ports: &mut Vec<Ports>) -> i32 {
        let mut timeout = -1;
        for (&key, flow) in &self.flows {
            if let Some(deadline) = flow.pending {
                let t = deadline.saturating_duration_since(Instant::now()).as_millis() as i32 + 1;
                if timeout < 0 || t < timeout {
                    timeout = t;
                }
            } else if flow.credit > 0 {
                ports.push(key);
                fds.push(libc::pollfd { fd: flow.stream.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            }
        }
        timeout
    }

    pub fn expire(&mut self) -> Option<Vec<u8>> {
        let key = self.flows.iter().find(|(_, f)| f.pending.is_some_and(|t| t <= Instant::now())).map(|(k, _)| *k)?;
        loge!("usb-mux: no lockdownd accept for TCP {}", key.0);
        Some(self.tcp(key, RST, &[]))
    }

    pub fn readable(&mut self, ports: Ports) -> Option<Vec<u8>> {
        let flow = self.flows.get_mut(&ports)?;
        let mut buf = [0u8; 16384 - HEADER];
        let limit = buf.len().min(flow.credit as usize);
        if limit == 0 {
            return None;
        }
        match flow.stream.read(&mut buf[..limit]) {
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => None,
            Err(_) | Ok(0) => Some(self.tcp(ports, RST, &[])),
            Ok(n) => Some(self.tcp(ports, ACK, &buf[..n])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn start(dir: &Path) -> Mux {
        let mut mux = Mux::default();
        let version: Vec<_> = [0u32, 20, 2, 0, 0].into_iter().flat_map(u32::to_be_bytes).collect();
        let mut setup: Vec<_> = [2u32, 17, MAGIC, 0xffff].into_iter().flat_map(u32::to_be_bytes).collect();
        setup.push(7);
        assert!(mux.receive(dir, &setup).is_none());
        assert!(!mux.active);
        assert_eq!(mux.receive(dir, &version).unwrap(), version);
        assert!(!mux.active);
        assert!(mux.receive(dir, &setup).is_none());
        assert!(mux.active);
        mux
    }

    fn packet(port: u16, flags: u8, data: &[u8]) -> Vec<u8> {
        let mut frame = Mux::default().tcp((1, port), flags, data);
        if flags == ACK {
            frame[23] = 1;
            frame[27] = 1;
        }
        frame
    }

    #[test]
    fn unknown_and_malformed_never_connect() {
        let dir = Path::new("/nonexistent-oneios-usb");
        let mut mux = start(dir);
        let mut syn = packet(5555, SYN, &[]);
        for i in 0..syn.len() {
            assert!(mux.receive(dir, &syn[..i]).is_none());
        }
        assert_eq!(mux.receive(dir, &syn).unwrap()[29], RST);
        syn[28] = 0xf0;
        assert_eq!(mux.receive(dir, &syn).unwrap()[29], RST);
        assert!(mux.flows.is_empty());
    }

    #[test]
    fn wait_for_real_accept_relay_bidirectionally_then_refuse_stale_fd() {
        let dir = std::env::temp_dir().join(format!("mux-relay-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let fd = listener.as_raw_fd();
        let inode = fs::read_link(format!("/proc/self/fd/{fd}")).unwrap();
        fs::write(dir.join(format!("listen-4-{port}")), format!("{} {fd} {}", std::process::id(), inode.display()))
            .unwrap();
        let mut mux = start(&dir);
        assert!(mux.receive(&dir, &packet(port, SYN, &[])).is_none());
        listener.set_nonblocking(true).unwrap();
        let (mut guest, peer) = listener.accept().unwrap();
        guest.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        assert!(mux.accepted([0; 4]).is_none());
        let [a, b] = port.to_be_bytes();
        let [c, d] = peer.port().to_be_bytes();
        let reply = mux.accepted([a, b, c, d]).unwrap();
        assert_eq!(reply[29], SYN | ACK);
        assert_eq!(word(&reply[24..]), 1);
        let mut req = packet(port, ACK, b"\x16\x03\x01\0");
        req[30..32].copy_from_slice(&0u16.to_be_bytes());
        let reply = mux.receive(&dir, &req).unwrap();
        assert_eq!(word(&reply[24..]), 5);
        let mut raw = [0u8; 4];
        guest.read_exact(&mut raw).unwrap();
        assert_eq!(&raw, &req[HEADER..]);
        guest.write_all(b"opaque").unwrap();
        assert!(mux.readable((port, 1)).is_none());
        let mut ack = packet(port, ACK, &[]);
        ack[23] = 5;
        assert!(mux.receive(&dir, &ack).is_none());
        assert_eq!(&mux.readable((port, 1)).unwrap()[HEADER..], b"opaque");
        assert!(mux.receive(&dir, &packet(port, RST, &[])).is_none());
        assert!(mux.flows.is_empty());
        drop(listener);
        assert_eq!(mux.receive(&dir, &packet(port, SYN, &[])).unwrap()[29], RST);
        fs::remove_dir_all(dir).unwrap();
    }
}
