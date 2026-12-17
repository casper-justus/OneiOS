//! Bounded lifecycle exchanges over a private, already connected Unix stream.

use crate::{receive_from, HostState};
use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    time::Instant,
};

/// The host side of a private control channel. The caller owns the child
/// process and must reap it, even after `Stopped` or any channel error.
pub struct Control {
    stream: UnixStream,
    state: HostState,
}

impl Control {
    /// Takes ownership of a connected stream, normally from a socket pair.
    /// This does not authenticate a peer or open a named socket.
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(false)?;
        Ok(Self { stream, state: HostState::default() })
    }

    pub fn state(&self) -> HostState {
        self.state
    }

    /// Both frames share one absolute deadline, even with fragmented reads.
    pub fn wait_ready(&mut self, deadline: Instant) -> io::Result<()> {
        if self.state != HostState::AwaitHello {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "startup has already been attempted"));
        }
        let input = DeadlineStream(&self.stream, deadline);
        let result = receive_from(&mut self.state, &input).and_then(|()| receive_from(&mut self.state, &input));
        self.finish(result)
    }

    /// Only available after readiness. The write and peer reply share one
    /// deadline. Startup cancellation is handled by the caller instead.
    pub fn stop(&mut self, deadline: Instant) -> io::Result<()> {
        let msg = self.state.begin_stop()?;
        let stream = DeadlineStream(&self.stream, deadline);
        let result = msg.write(&stream).and_then(|()| receive_from(&mut self.state, &stream));
        self.finish(result)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn clone_stream(&self) -> io::Result<UnixStream> {
        self.stream.try_clone()
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn abort(&mut self) {
        self.state = HostState::Failed;
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn finish(&mut self, result: io::Result<()>) -> io::Result<()> {
        if result.is_err() {
            self.state = HostState::Failed;
        }
        if matches!(self.state, HostState::Failed | HostState::Stopped) {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
        result
    }
}

struct DeadlineStream<'a>(&'a UnixStream, Instant);

fn timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "native runtime control deadline")
}

fn deadline_result<T>(deadline: Instant, result: io::Result<T>) -> io::Result<T> {
    if Instant::now() >= deadline || matches!(&result, Err(err) if err.kind() == io::ErrorKind::WouldBlock) {
        return Err(timeout());
    }
    result
}

impl Read for &DeadlineStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.1.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout());
        }
        let mut stream = self.0;
        stream.set_read_timeout(Some(remaining))?;
        deadline_result(self.1, stream.read(buf))
    }
}

impl Write for &DeadlineStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let remaining = self.1.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout());
        }
        let mut stream = self.0;
        stream.set_write_timeout(Some(remaining))?;
        deadline_result(self.1, stream.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Message;
    use std::{thread, time::Duration};

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(3)
    }

    #[test]
    fn private_socket_pair_reports_ready_and_stopped() {
        let (host, mut peer) = UnixStream::pair().unwrap();
        let engine = thread::spawn(move || {
            let mut frame = Vec::new();
            Message::Hello.write(&mut frame).unwrap();
            peer.write_all(&frame[..3]).unwrap();
            peer.write_all(&frame[3..]).unwrap();
            Message::Ready.write(&mut peer).unwrap();
            assert_eq!(Message::read(&mut peer).unwrap(), Message::Stop);
            Message::Stopped.write(&mut peer).unwrap();
        });
        let mut control = Control::new(host).unwrap();
        control.wait_ready(deadline()).unwrap();
        assert_eq!(control.state(), HostState::Ready);
        control.stop(deadline()).unwrap();
        assert_eq!(control.state(), HostState::Stopped);
        engine.join().unwrap();
    }

    #[test]
    fn incomplete_frame_times_out_and_closes_channel() {
        let (host, mut peer) = UnixStream::pair().unwrap();
        Message::Hello.write(&mut peer).unwrap();
        peer.write_all(b"ONRT").unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut control = Control::new(host).unwrap();
        let err = control.wait_ready(Instant::now() + Duration::from_millis(25)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(control.state(), HostState::Failed);
        assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
        assert!(control.stop(deadline()).is_err());
    }

    #[test]
    fn expired_deadline_rejects_buffered_readiness() {
        let (host, mut peer) = UnixStream::pair().unwrap();
        Message::Hello.write(&mut peer).unwrap();
        Message::Ready.write(&mut peer).unwrap();
        let mut control = Control::new(host).unwrap();
        let err = control.wait_ready(Instant::now()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(control.state(), HostState::Failed);
    }

    #[test]
    fn peer_disconnect_after_stop_is_not_clean_shutdown() {
        let (host, mut peer) = UnixStream::pair().unwrap();
        let engine = thread::spawn(move || {
            Message::Hello.write(&mut peer).unwrap();
            Message::Ready.write(&mut peer).unwrap();
            assert_eq!(Message::read(&mut peer).unwrap(), Message::Stop);
        });
        let mut control = Control::new(host).unwrap();
        control.wait_ready(deadline()).unwrap();
        assert_eq!(control.stop(deadline()).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(control.state(), HostState::Failed);
        engine.join().unwrap();
    }
}
