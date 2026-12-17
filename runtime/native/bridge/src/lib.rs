//! OneiOS-owned handshake between session supervision and a separate native engine.
//! This version only reports lifecycle; it grants no hardware access.

#![deny(unsafe_code)]

#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod motion;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod supervisor;
#[cfg(unix)]
pub mod unix;

use std::io::{self, Read, Write};

const MAGIC: [u8; 4] = *b"ONRT";
const VERSION: u16 = 1;
const FRAME_SIZE: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Message {
    Hello = 1,
    Ready = 2,
    Stop = 3,
    Stopped = 4,
}

impl Message {
    pub fn read(mut input: impl Read) -> io::Result<Self> {
        let mut buf = [0; FRAME_SIZE];
        input.read_exact(&mut buf)?;
        if buf[..4] != MAGIC || u16::from_le_bytes([buf[4], buf[5]]) != VERSION || buf[7] != 0 {
            return Err(protocol_error("invalid native runtime frame"));
        }
        match buf[6] {
            1 => Ok(Self::Hello),
            2 => Ok(Self::Ready),
            3 => Ok(Self::Stop),
            4 => Ok(Self::Stopped),
            _ => Err(protocol_error("unknown native runtime message")),
        }
    }

    pub fn write(self, mut output: impl Write) -> io::Result<()> {
        let mut buf = [0; FRAME_SIZE];
        buf[..4].copy_from_slice(&MAGIC);
        buf[4..6].copy_from_slice(&VERSION.to_le_bytes());
        buf[6] = self as u8;
        output.write_all(&buf)
    }
}

fn protocol_error(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Stream ownership, peer identity, timeouts and process cleanup belong to the supervisor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostState {
    #[default]
    AwaitHello,
    AwaitReady,
    Ready,
    Stopping,
    Stopped,
    Failed,
}

impl HostState {
    /// Reject out-of-order messages permanently. A peer report is never a substitute for process cleanup.
    pub fn receive(&mut self, msg: Message) -> io::Result<()> {
        *self = match (*self, msg) {
            (Self::AwaitHello, Message::Hello) => Self::AwaitReady,
            (Self::AwaitReady, Message::Ready) => Self::Ready,
            (Self::Stopping, Message::Stopped) => Self::Stopped,
            _ => {
                *self = Self::Failed;
                return Err(protocol_error("out-of-order native runtime message"));
            }
        };
        Ok(())
    }

    /// Startup cancellation belongs to the supervisor; graceful stop begins only after readiness.
    pub fn begin_stop(&mut self) -> io::Result<Message> {
        match self {
            Self::Ready => {
                *self = Self::Stopping;
                Ok(Message::Stop)
            }
            _ => Err(protocol_error("cannot stop native runtime from this state")),
        }
    }
}

/// Host control stream wrapper: a decode error or EOF is terminal, like an out-of-order message.
pub fn receive_from(state: &mut HostState, input: impl Read) -> io::Result<()> {
    match Message::read(input) {
        Ok(msg) => state.receive(msg),
        Err(err) => {
            *state = HostState::Failed;
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(msg: Message) -> Vec<u8> {
        let mut raw = Vec::new();
        msg.write(&mut raw).unwrap();
        raw
    }

    #[test]
    fn wire_format_and_consecutive_frames() {
        let mut raw = frame(Message::Hello);
        assert_eq!(raw, b"ONRT\x01\x00\x01\x00");
        Message::Ready.write(&mut raw).unwrap();
        let mut reader = raw.as_slice();
        assert_eq!(Message::read(&mut reader).unwrap(), Message::Hello);
        assert_eq!(Message::read(&mut reader).unwrap(), Message::Ready);
        assert!(reader.is_empty());
    }

    #[test]
    fn only_known_message_codes_and_current_version_are_valid() {
        let good = frame(Message::Hello);
        for (i, val) in [(0, 0), (4, 2), (6, 99), (7, 1)] {
            let mut raw = good.clone();
            raw[i] = val;
            assert_eq!(Message::read(raw.as_slice()).unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
        assert_eq!(Message::read(&good[..7]).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn orderly_start_and_stop() {
        let mut state = HostState::default();
        receive_from(&mut state, frame(Message::Hello).as_slice()).unwrap();
        assert_eq!(state, HostState::AwaitReady);
        receive_from(&mut state, frame(Message::Ready).as_slice()).unwrap();
        assert_eq!(state, HostState::Ready);
        assert_eq!(state.begin_stop().unwrap(), Message::Stop);
        receive_from(&mut state, frame(Message::Stopped).as_slice()).unwrap();
        assert_eq!(state, HostState::Stopped);
    }

    #[test]
    fn readiness_cannot_be_claimed_before_hello_and_failure_stays_failed() {
        let mut state = HostState::default();
        assert!(state.receive(Message::Ready).is_err());
        assert_eq!(state, HostState::Failed);
        assert!(state.receive(Message::Hello).is_err());
        assert!(state.begin_stop().is_err());
    }

    #[test]
    fn startup_cancel_is_external_and_eof_is_terminal() {
        let mut state = HostState::default();
        assert!(state.begin_stop().is_err());
        assert_eq!(state, HostState::AwaitHello);
        assert!(receive_from(&mut state, &b""[..]).is_err());
        assert_eq!(state, HostState::Failed);
    }
}
