// SPDX-License-Identifier: GPL-3.0-or-later

//! Linux loopback comparisons and receive regressions. The measurements cover only the BSD translator.

use super::tests::with_guest_page;
use super::*;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::time::Instant;

const BLOCK: usize = 16 * 1024;
const TRANSFER: usize = 25 * 1024 * 1024;

fn guest(n: c_int, args: &[u64]) -> u64 {
    let mut result = Sys::default();
    assert!(net_call(n, args, &mut result));
    assert_eq!(result.err, 0);
    result.v0
}

#[test]
#[ignore = "repeated TCP_INFO source classification, run in the isolated wlan0 fixture"]
fn tcp_interface_lookup() {
    // SAFETY: both synthetic socket addresses fit in sockaddr_storage. No packet is sent to either address.
    let inet = |last| unsafe {
        let mut ss: sockaddr_storage = zeroed();
        let ip = &mut *ptr::from_mut(&mut ss).cast::<sockaddr_in>();
        ip.sin_family = AF_INET as _;
        ip.sin_addr.s_addr = u32::from_ne_bytes([192, 0, 2, last]);
        ss
    };
    let (local, peer) = (inet(2), inet(3));
    assert_eq!(bsd_if::net_if_ipv4(INTERFACE_INDEX), source_ipv4(&local));
    let start = Instant::now();
    for _ in 0..8192 {
        assert_eq!(connection_interface(-1, &local, &peer), Ok(INTERFACE_INDEX));
    }
    eprintln!("TCP interface lookup {:.2} us/query", start.elapsed().as_secs_f64() * 1e6 / 8192.0);
}

#[test]
#[ignore = "loopback throughput comparison, also runs under isolated netem"]
fn tcp_loopback() {
    for flows in [1, 3] {
        for requested in [0, 256 * 1024, 32 * 1024 * 1024] {
            let threads: Vec<_> =
                (0..flows).map(|i| std::thread::spawn(move || receive_stream(requested, i))).collect();
            let times: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            // Account for overlap and staggered starts, without summing per-stream rates.
            let start = times.iter().map(|t| t.0).min().unwrap();
            let finish = times.iter().map(|t| t.1).max().unwrap();
            eprintln!(
                "TCP flows={flows} requested={requested} aggregate {:.1} Mbps",
                (8 * TRANSFER * flows) as f64 / (finish - start).as_secs_f64() / 1e6
            );
        }
    }
}

fn receive_stream(requested: c_int, flow: usize) -> (Instant, Instant) {
    let offset = flow as u64 * 0x20000;
    let translated = requested != 0;
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let rx = TcpStream::connect(server.local_addr().unwrap()).unwrap();
    let (mut tx, _) = server.accept().unwrap();
    let fd = rx.as_raw_fd();
    let mut received = 0;
    let mut calls = 0;
    let mut times = None;
    // SAFETY: metadata and payload use separate mapped guest pages. Both receivers use the same iovec.
    with_guest_page(0x990000 + offset, |meta| {
        with_guest_page(0x9a0000 + offset, |data| unsafe {
            if translated {
                meta.cast::<c_int>().write(requested);
                guest(B_setsockopt, &[fd as u64, 0xffff, 0x1002, meta as u64, 4]);
            }
            let iov = meta.add(128).cast::<iovec>();
            iov.write(iovec { iov_base: data.cast(), iov_len: BLOCK });
            let mut msg: msghdr = zeroed();
            msg.msg_iov = iov;
            msg.msg_iovlen = 1;
            meta.cast::<DarwinMsghdr>().write(DarwinMsghdr { iov, count: 1, ..zeroed() });
            let start = Instant::now();
            let writer = std::thread::spawn(move || {
                for _ in 0..TRANSFER / BLOCK {
                    tx.write_all(&[0x5a; BLOCK]).unwrap();
                }
                tx
            });
            while received < TRANSFER {
                let size = if translated {
                    guest(B_recvmsg_nocancel, &[fd as u64, meta as u64, 0]) as isize
                } else {
                    recvmsg(fd, &mut msg, 0)
                };
                assert!(size > 0);
                assert_eq!(*data.add(size as usize - 1), 0x5a);
                received += size as usize;
                calls += 1;
            }
            times = Some((start, Instant::now()));
            let tx = writer.join().unwrap();
            let mut info: LinuxTcpInfoRaw = zeroed();
            let mut len = size_of::<LinuxTcpInfoRaw>() as socklen_t;
            assert_eq!(getsockopt(tx.as_raw_fd(), IPPROTO_TCP, TCP_INFO, ptr::from_mut(&mut info).cast(), &mut len), 0);
            let rb = get_socket_int(fd, SO_RCVBUF).unwrap();
            eprintln!(
                "TCP flow={flow} translated={translated} requested={requested} bytes={received} calls={calls} \
                 rb={rb} rtt={}us rwnd_limited={}us sndbuf_limited={}us",
                info.tcpi_rtt, info.tcpi_rwnd_limited, info.tcpi_sndbuf_limited
            );
            assert_eq!(received, TRANSFER);
        })
    });
    times.unwrap()
}

#[test]
fn udp_batch_lengths_truncation_and_packet_info() {
    let rx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    rx.set_read_timeout(Some(std::time::Duration::from_secs(1))).unwrap();
    let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    tx.connect(rx.local_addr().unwrap()).unwrap();
    let fd = rx.as_raw_fd();
    // SAFETY: guest page holds three 56-byte Darwin msghdr_x entries, three vectors and their distinct buffers.
    with_guest_page(0x9c0000, |page| unsafe {
        assert_eq!(setsockopt(fd, IPPROTO_IP, IP_PKTINFO, ptr::from_ref(&1i32).cast(), 4), 0);
        let header = |i: usize| page.cast::<DarwinMsghdrX>().add(i);
        let reset = |i: usize| {
            let iov = page.add(256).cast::<iovec>().add(i);
            iov.write(iovec { iov_base: page.add(512 + 16 * i).cast(), iov_len: 4 });
            header(i).write(DarwinMsghdrX {
                header: DarwinMsghdr {
                    iov,
                    count: 1,
                    control: page.add(1024 + 128 * i) as u64,
                    control_len: 128,
                    ..zeroed()
                },
                data_len: 0,
            });
        };
        let invoke = |count, flags| {
            let mut result = Sys::default();
            assert!(net_call(B_recvmsg_x, &[fd as u64, page as u64, count, flags], &mut result));
            result
        };
        for i in 0..3 {
            reset(i);
        }
        assert_eq!(invoke(3, 0x80), Sys::fail(d::EAGAIN_));
        assert_eq!(invoke(0, 0), Sys::fail(d::EINVAL_));
        assert_eq!(invoke(1025, 0), Sys::fail(d::EINVAL_));
        assert_eq!(invoke(3, 2), Sys::fail(d::EINVAL_));
        assert_eq!(receive_datagrams(fd, vm::kGuestHi - 55, 1, 0x80), Sys::fail(d::EFAULT_));
        let stream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert_eq!(receive_datagrams(stream.as_raw_fd(), page as u64, 1, 0x80), Sys::fail(d::EOPNOTSUPP_));
        (*header(0)).header.flags = 1;
        assert_eq!(invoke(3, 0x80), Sys::fail(d::EINVAL_));
        reset(0);
        for bytes in [b"abc".as_slice(), b"12345", b"xy"] {
            tx.send(bytes).unwrap();
        }
        assert_eq!(invoke(3, 0x80), Sys::ok(2));
        assert_eq!(((*header(0)).data_len, (*header(1)).data_len, (*header(2)).data_len), (3, 4, 0));
        assert_eq!(((*header(0)).header.flags, (*header(1)).header.flags), (0, 0x10));
        let cmsg = page.add(1024).cast::<DarwinCmsg>();
        assert_eq!((*cmsg).ty, DARWIN_IP_PKTINFO);
        assert_eq!(cmsg.add(1).cast::<in_pktinfo>().read_unaligned().ipi_ifindex, bsd_if::IFINDEX_LO as i32);
        reset(0);
        reset(1);
        assert_eq!(invoke(3, 0), Sys::ok(1));
        assert_eq!((*header(0)).data_len, 2);
        assert_eq!(page.add(512).cast::<[u8; 2]>().read(), *b"xy");
    });
}

#[test]
#[ignore = "UDP packet-info cost with single receives and batches of eight"]
fn udp_loopback() {
    const PACKETS: usize = 8192;
    const BYTES: usize = 1200;
    for (batch, translated) in [(1, false), (1, true), (8, false), (8, true)] {
        let rx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        let fd = rx.as_raw_fd();
        // SAFETY: the 16 KiB guest page has room for eight disjoint headers, vectors, cmsgs and payloads.
        with_guest_page(0x9b0000, |page| unsafe {
            assert_eq!(setsockopt(fd, IPPROTO_IP, IP_PKTINFO, ptr::from_ref(&1i32).cast(), 4), 0);
            let headers = page.cast::<DarwinMsghdrX>();
            let mut messages: [mmsghdr; 8] = zeroed();
            for (i, msg) in messages[..batch].iter_mut().enumerate() {
                let iov = page.add(512).cast::<iovec>().add(i);
                iov.write(iovec { iov_base: page.add(2048 + i * BYTES).cast(), iov_len: BYTES });
                msg.msg_hdr.msg_iov = iov;
                msg.msg_hdr.msg_iovlen = 1;
                msg.msg_hdr.msg_control = page.add(1024 + i * 128).cast();
            }
            let start = Instant::now();
            for _ in 0..PACKETS / batch {
                for (i, msg) in messages[..batch].iter_mut().enumerate() {
                    assert_eq!(tx.send(&[0x5a; BYTES]).unwrap(), BYTES);
                    if translated {
                        headers.add(i).write(DarwinMsghdrX {
                            header: DarwinMsghdr {
                                iov: msg.msg_hdr.msg_iov,
                                count: 1,
                                control: msg.msg_hdr.msg_control as u64,
                                control_len: 128,
                                ..zeroed()
                            },
                            data_len: 0,
                        });
                    } else {
                        msg.msg_hdr.msg_controllen = 128;
                    }
                }
                if translated {
                    if batch == 1 {
                        assert_eq!(guest(B_recvmsg, &[fd as u64, page as u64, 0]), BYTES as u64);
                    } else {
                        assert_eq!(guest(B_recvmsg_x, &[fd as u64, page as u64, batch as u64, 0x80]), batch as u64);
                        assert_eq!((*headers.add(batch - 1)).data_len, BYTES);
                    }
                    assert_eq!(messages[0].msg_hdr.msg_control.cast::<DarwinCmsg>().read().ty, DARWIN_IP_PKTINFO);
                } else {
                    if batch == 1 {
                        assert_eq!(recvmsg(fd, &mut messages[0].msg_hdr, 0), BYTES as isize);
                    } else {
                        assert_eq!(
                            recvmmsg(fd, messages.as_mut_ptr(), batch as _, MSG_DONTWAIT, ptr::null_mut()),
                            batch as c_int
                        );
                        assert_eq!(messages[batch - 1].msg_len as usize, BYTES);
                    }
                    assert_eq!((*CMSG_FIRSTHDR(&messages[0].msg_hdr)).cmsg_type, IP_PKTINFO);
                }
            }
            eprintln!(
                "UDP translated={translated} datagrams={PACKETS} batch={batch} {:.2} us/datagram (send + receive)",
                start.elapsed().as_secs_f64() * 1e6 / PACKETS as f64
            );
        });
    }
}
