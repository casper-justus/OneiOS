//! Serve one generated stereo WAV to Safari through a temporary adb reverse.
//! No external address, filesystem input, playlists or playback commands.
//! The direct URL takes a different WebKit path from MediaSource playback.
use crate::{adb::Adb, log};
use anyhow::{bail, ensure, Context, Result};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

const RATE: usize = 48_000;
const BYTES: usize = 40 * RATE * 4 + 44;
const MAX_HEADERS: usize = 8192;

// A short test at approximately -30 dBFS. Left and right have different
// frequencies. Compute just one period and keep it outside the phone.
fn sample() -> Vec<u8> {
    let mut wav = Vec::with_capacity(BYTES);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&((BYTES - 8) as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
    wav.extend_from_slice(&(RATE as u32).to_le_bytes());
    wav.extend_from_slice(&((RATE * 4) as u32).to_le_bytes());
    wav.extend_from_slice(b"\x04\0\x10\0data");
    wav.extend_from_slice(&((BYTES - 44) as u32).to_le_bytes());
    let mut period = Vec::with_capacity(RATE / 20 * 4);
    for frame in 0..RATE / 20 {
        for hz in [440., 660.] {
            let phase = std::f64::consts::TAU * hz * frame as f64 / RATE as f64;
            period.extend_from_slice(&((1024. * phase.sin()).round() as i16).to_le_bytes());
        }
    }
    for _ in 0..800 {
        wav.extend_from_slice(&period);
    }
    wav
}

fn span(value: &str) -> Option<Range<usize>> {
    let (from, to) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
    let number = |s: &str| if s.bytes().all(|b| b.is_ascii_digit()) { s.parse::<usize>().ok() } else { None };
    let (lo, hi) = if from.is_empty() {
        (BYTES.saturating_sub(number(to)?), BYTES)
    } else {
        (number(from)?, if to.is_empty() { BYTES } else { number(to)?.saturating_add(1).min(BYTES) })
    };
    (lo < hi).then_some(lo..hi)
}

fn reply(request: &str, wav: &[u8], mut out: impl Write) -> io::Result<Range<usize>> {
    let mut lines = request.lines();
    let head = match lines.next() {
        Some("GET / HTTP/1.1" | "GET / HTTP/1.0") => false,
        Some("HEAD / HTTP/1.1" | "HEAD / HTTP/1.0") => true,
        _ => {
            out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
            return Ok(0..0);
        }
    };
    let mut range = None;
    for (k, v) in lines.filter_map(|l| l.split_once(':')) {
        if k.eq_ignore_ascii_case("Range") {
            let Some(r) = span(v).filter(|_| range.is_none()) else {
                write!(out, "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{BYTES}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
                return Ok(0..0);
            };
            range = Some(r);
        }
    }
    let body = match range {
        Some(r) => {
            write!(out, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{BYTES}\r\n", r.start, r.end - 1)?;
            r
        }
        None => {
            out.write_all(b"HTTP/1.1 200 OK\r\n")?;
            0..BYTES
        }
    };
    write!(
        out,
        "Content-Type: audio/wav\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n\
        Cache-Control: private, max-age=0\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    if head {
        return Ok(0..0);
    }
    out.write_all(&wav[body.clone()])?;
    Ok(body)
}

fn serve_one(stream: &mut TcpStream, wav: &[u8]) -> io::Result<Range<usize>> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut bytes = Vec::new();
    let mut reader = BufReader::new((&mut *stream).take(MAX_HEADERS as u64));
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) && reader.read_until(b'\n', &mut bytes)? > 0 {
        if bytes.ends_with(b"\r\n\r\n") {
            if let Ok(headers) = std::str::from_utf8(&bytes) {
                return reply(headers, wav, stream);
            }
            break;
        }
    }
    Ok(0..0)
}

// Retries and overlapping reads can exceed the size of a file without
// delivering it all. Only count ranges written in full to the local socket.
fn contiguous(requests: &mut [Range<usize>]) -> usize {
    requests.sort_unstable_by_key(|r| r.start);
    let mut prefix = 0;
    for r in requests {
        if r.start > prefix {
            break;
        }
        prefix = prefix.max(r.end);
    }
    prefix
}

fn serve(listener: TcpListener, port: u16) -> Result<()> {
    let wav = sample();
    let mut out = io::stdout().lock();
    writeln!(out, "Open http://127.0.0.1:{port}/ in Safari for a quiet 40 s WAV. Waiting up to 120 s.")?;
    out.flush()?;
    let mut spans = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut ready = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    for _ in 0..24 {
        let mut left = deadline.saturating_duration_since(Instant::now());
        if contiguous(&mut spans) == BYTES {
            left = left.min(Duration::from_secs(6));
        }
        if left.is_zero() || log::stopped() {
            break;
        }
        // SAFETY: one live file description for the entire blocking wait.
        let n = unsafe { libc::poll(&mut ready, 1, left.as_millis() as i32) };
        if n == 0 || log::stopped() {
            break;
        }
        if n < 0 {
            return Err(io::Error::last_os_error().into());
        }
        ensure!(ready.revents & libc::POLLIN != 0, "media listener failed");
        let (mut stream, peer) = listener.accept()?;
        ensure!(peer.ip().is_loopback(), "nonlocal connection");
        match serve_one(&mut stream, &wav) {
            Ok(r) => {
                writeln!(out, "media-sample served_bytes={}", r.len())?;
                spans.push(r);
            }
            // Safari can cancel the initial URL load and reopen a smaller range.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let prefix = contiguous(&mut spans);
    ensure!(prefix == BYTES, "incomplete local media transfer ({prefix}/{BYTES} consecutive bytes)");
    writeln!(out, "media-sample contiguous_bytes={prefix}")?;
    Ok(())
}

fn matches_mapping(row: &str, remote: &str, local: &str) -> bool {
    let mut fields = row.split_ascii_whitespace().rev();
    fields.next() == Some(local) && fields.next() == Some(remote)
}

pub fn run(serial: Option<&str>) -> Result<()> {
    let adb = Adb::connect(serial)?;
    adb.need_root()?;
    ensure!(adb.session_open()?, "media-sample requires an active iOS session");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let local = format!("tcp:{}", listener.local_addr()?.port());
    log::catch_stop();
    let install = adb.adb().args(["reverse", "--no-rebind", "tcp:0", &local]).output()?;
    ensure!(install.status.success(), "cannot create temporary media reverse");
    let port: u16 = std::str::from_utf8(&install.stdout)?.trim().parse().context("adb returned no media port")?;
    ensure!(port != 0, "adb returned an invalid reverse port");
    let remote = format!("tcp:{port}");
    let result = serve(listener, port);
    // Never delete a replacement mapping if the USB session changed.
    let list = adb.adb().args(["reverse", "--list"]).output()?;
    ensure!(list.status.success(), "could not check temporary adb reverse {remote} on the selected phone");
    if String::from_utf8_lossy(&list.stdout).lines().any(|l| matches_mapping(l, &remote, &local)) {
        let removed = adb.adb().args(["reverse", "--remove", &remote]).output()?;
        if !removed.status.success() {
            bail!("failed to remove temporary adb reverse {remote}");
        }
    }
    let check = adb.adb().args(["reverse", "--list"]).output()?;
    ensure!(
        check.status.success()
            && !String::from_utf8_lossy(&check.stdout).lines().any(|l| matches_mapping(l, &remote, &local)),
        "could not confirm removal of the temporary media reverse {remote}"
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safari_probe_and_tail_reconstruct_the_media_file() {
        let wav = sample();
        assert_eq!(wav.len(), BYTES);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[36..40], b"data");
        assert_ne!(&wav[48..50], &wav[50..52]);
        let mut body = Vec::new();
        for (s, len) in [("0-1", 2), ("2-", BYTES - 2)] {
            let mut buf = Vec::new();
            assert_eq!(
                reply(&format!("GET / HTTP/1.1\r\nrange: bytes={s}\r\n\r\n"), &wav, &mut buf).unwrap().len(),
                len
            );
            assert!(buf.starts_with(b"HTTP/1.1 206"));
            let at = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            body.extend_from_slice(&buf[at..]);
        }
        assert_eq!(body, wav);
        assert_eq!(contiguous(&mut [0..2, 3..BYTES, 3..BYTES]), 2);
        assert_eq!(contiguous(&mut [2..BYTES, 0..3, 3..14]), BYTES);
        assert_eq!(span("bytes=-80"), Some(BYTES - 80..BYTES));
        assert!(matches_mapping("usb tcp:40555 tcp:40222", "tcp:40555", "tcp:40222"));
        assert!(!matches_mapping("usb tcp:40555 tcp:40223", "tcp:40555", "tcp:40222"));
    }

    #[test]
    fn no_file_input_and_reject_invalid_ranges() {
        let wav = sample();
        for (r, status) in [
            ("GET /anything HTTP/1.1", "404"),
            ("HEAD / HTTP/1.1", "200"),
            ("GET / HTTP/1.1\r\nRange: bytes=8-1", "416"),
            ("GET / HTTP/1.1\r\nRange: bytes=1-2,4-5", "416"),
            ("GET / HTTP/1.1\r\nRange: bytes=9-\r\nRange: bytes=4-7", "416"),
        ] {
            let mut buf = Vec::new();
            assert_eq!(reply(r, &wav, &mut buf).unwrap().len(), 0);
            assert!(buf.starts_with(format!("HTTP/1.1 {status}").as_bytes()));
            assert!(buf.ends_with(b"\r\n\r\n"));
        }
    }
}
