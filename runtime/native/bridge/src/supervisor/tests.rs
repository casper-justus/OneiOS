use super::*;
use crate::Message;
use std::{
    io::{Read, Write},
    os::fd::AsFd,
    os::unix::process::ExitStatusExt,
    time::Duration,
};

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(3)
}

fn fixture(mode: &str) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "supervisor::tests::engine_fixture"]).env("ONEIOS_TEST_ENGINE_MODE", mode);
    cmd.stdout(Stdio::null());
    cmd
}

#[test]
#[allow(unsafe_code)]
fn engine_fixture() {
    let Ok(mode) = std::env::var("ONEIOS_TEST_ENGINE_MODE") else { return };
    // SAFETY: Engine::spawn gave this isolated test child a duplex
    // socket on fd 0. The fixture exclusively owns and accesses it.
    let mut stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(0) });
    if mode == "malformed" {
        stream.write_all(b"badframe").unwrap();
    } else if mode == "starting" {
        // Startup may already have been cancelled before this process writes.
        let _ = Message::Hello.write(&mut stream);
    } else {
        Message::Hello.write(&mut stream).unwrap();
        if mode == "truncated" {
            stream.write_all(b"ONRT").unwrap();
        } else {
            Message::Ready.write(&mut stream).unwrap();
            if mode == "exit-without-stop" {
                // The separate test gate controls the exact moment the engine
                // exits. A plain exit still has no Stop/Stopped exchange.
                let mut gate = UnixStream::from(std::io::stdout().as_fd().try_clone_to_owned().unwrap());
                gate.read_exact(&mut [0; 1]).unwrap();
                return;
            }
            assert_eq!(Message::read(&mut stream).unwrap(), Message::Stop);
            Message::Stopped.write(&mut stream).unwrap();
            match mode.as_str() {
                "normal" => return,
                "failing-exit" => std::process::exit(17),
                _ => {}
            }
        }
    }
    // Stand-in for an engine that ignores a closed connection. Blocking
    // forever makes the tests prove the parent owns termination.
    let _ = stream.read(&mut [0; 1]);
    let (_keep_open, block) = std::sync::mpsc::channel::<()>();
    let _ = block.recv();
}

#[test]
fn graceful_shutdown_observes_exit_and_reaps() {
    let mut engine = Engine::spawn(fixture("normal")).unwrap();
    engine.wait_ready(deadline()).unwrap();
    assert_eq!(engine.state(), HostState::Ready);
    assert!(engine.stop(deadline()).unwrap().success());
    assert_eq!(engine.state(), HostState::Stopped);
    assert!(engine.child.status.unwrap().success());
}

#[test]
fn startup_timeout_reaps_unresponsive_child() {
    let mut engine = Engine::spawn(fixture("truncated")).unwrap();
    let error = engine.wait_ready(Instant::now() + Duration::from_millis(100)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(engine.state(), HostState::Failed);
    assert_eq!(engine.child.status.unwrap().signal(), Some(libc::SIGKILL));
}

#[test]
fn invalid_frame_reaps_child() {
    let mut engine = Engine::spawn(fixture("malformed")).unwrap();
    let error = engine.wait_ready(deadline()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(engine.state(), HostState::Failed);
    assert_eq!(engine.child.status.unwrap().signal(), Some(libc::SIGKILL));
}

#[test]
fn external_startup_cancellation_interrupts_exchange_and_reaps() {
    let mut engine = Engine::spawn(fixture("starting")).unwrap();
    let cancellation = engine.startup_cancellation().unwrap();
    let request = std::thread::spawn(move || cancellation.cancel());
    let error = engine.wait_ready(deadline()).unwrap_err();
    request.join().unwrap().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(engine.state(), HostState::Failed);
    assert_eq!(engine.child.status.unwrap().signal(), Some(libc::SIGKILL));
}

#[test]
fn stopped_frame_without_process_exit_forces_termination() {
    let mut engine = Engine::spawn(fixture("hang-after-stopped")).unwrap();
    engine.wait_ready(deadline()).unwrap();
    let error = engine.stop(Instant::now() + Duration::from_millis(100)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(engine.state(), HostState::Failed);
    assert_eq!(engine.child.status.unwrap().signal(), Some(libc::SIGKILL));
}

#[test]
fn completed_startup_cannot_be_cancelled_by_a_stale_handle() {
    let mut engine = Engine::spawn(fixture("normal")).unwrap();
    let cancellation = engine.startup_cancellation().unwrap();
    engine.wait_ready(deadline()).unwrap();
    cancellation.cancel().unwrap();
    assert!(engine.stop(deadline()).unwrap().success());
}

#[test]
fn stopped_frame_and_failed_process_exit_are_an_error() {
    let mut engine = Engine::spawn(fixture("failing-exit")).unwrap();
    engine.wait_ready(deadline()).unwrap();
    assert!(engine.stop(deadline()).is_err());
    assert_eq!(engine.state(), HostState::Failed);
    assert_eq!(engine.child.status.unwrap().code(), Some(17));
}

#[test]
fn dropping_starting_engine_terminates_even_without_a_protocol_exchange() {
    let engine = Engine::spawn(fixture("starting")).unwrap();
    let exit = engine.pidfd.try_clone().unwrap();
    drop(engine);
    wait_for_exit(&exit, deadline()).unwrap();
}

#[test]
fn foreground_return_requests_and_reaps_an_acknowledged_stop() {
    let mut engine = Engine::spawn(fixture("normal")).unwrap();
    engine.wait_ready(deadline()).unwrap();
    let (notice, mut trigger) = UnixStream::pair().unwrap();
    trigger.write_all(b"r").unwrap();
    let outcome = engine.run_until_return(notice.as_fd(), Duration::from_secs(3)).unwrap();
    assert_eq!(outcome, SessionExit::ReturnCompleted(engine.exit_status().unwrap()));
    assert_eq!(engine.state(), HostState::Stopped);
}

#[test]
fn foreground_spontaneous_signal_is_reported_without_waiting_for_host_return() {
    let mut engine = Engine::spawn(fixture("normal")).unwrap();
    engine.wait_ready(deadline()).unwrap();
    let (notice, _trigger) = UnixStream::pair().unwrap();
    engine.child.child.kill().unwrap();
    let outcome = engine.run_until_return(notice.as_fd(), Duration::from_secs(3)).unwrap();
    let status = engine.exit_status().unwrap();
    assert_eq!(outcome, SessionExit::EngineExited(status));
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert_eq!(engine.state(), HostState::Failed);
}

#[test]
fn simultaneous_return_preserves_unsolicited_clean_exit() {
    let (mut gate, child_gate) = UnixStream::pair().unwrap();
    let mut command = fixture("exit-without-stop");
    command.stdout(Stdio::from(OwnedFd::from(child_gate)));
    let mut engine = Engine::spawn(command).unwrap();
    engine.wait_ready(deadline()).unwrap();
    gate.write_all(b"e").unwrap();
    wait_for_exit(&engine.pidfd, deadline()).unwrap();

    let (notice, mut trigger) = UnixStream::pair().unwrap();
    trigger.write_all(b"r").unwrap();
    let outcome = engine.run_until_return(notice.as_fd(), Duration::from_secs(3)).unwrap();
    let status = engine.exit_status().unwrap();
    assert_eq!(outcome, SessionExit::EngineExited(status));
    assert!(status.success());
}

#[test]
fn failed_return_preserves_original_exit_status() {
    let mut engine = Engine::spawn(fixture("failing-exit")).unwrap();
    engine.wait_ready(deadline()).unwrap();
    let (notice, mut trigger) = UnixStream::pair().unwrap();
    trigger.write_all(b"r").unwrap();
    assert!(engine.run_until_return(notice.as_fd(), Duration::from_secs(3)).is_err());
    assert_eq!(engine.exit_status().unwrap().code(), Some(17));
    assert_eq!(engine.state(), HostState::Failed);
}
