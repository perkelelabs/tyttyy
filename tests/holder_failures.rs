//! A stalled holder must not block discovery. A failed transfer must leave the PTY usable.
#![cfg(unix)]

use std::net::Shutdown;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

use tyttyy::proto::{HolderReply, HolderRequest, Role, read_frame, write_frame};
use tyttyy::{front, holder, paths};

struct TestDir(PathBuf, Option<Child>);

impl TestDir {
    fn new() -> Self {
        let path = PathBuf::from(format!("/tmp/ptf-{}", paths::generate_session_id()));
        std::fs::create_dir(&path).unwrap();
        paths::ensure_state_dirs(&path).unwrap();
        Self(path, None)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Some(child) = &mut self.1 {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn discovery_skips_a_silent_holder_without_unlinking_it() {
    let dir = TestDir::new();
    let path = paths::socket_path(&dir.0, "sleeping");
    let _silent = UnixListener::bind(&path).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let state_dir = dir.0.clone();
    thread::spawn(move || {
        let _ = tx.send(front::list_sessions(&state_dir));
    });
    let sessions = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    assert!(sessions.is_empty());
    assert!(path.exists());
}

#[test]
fn failed_handoff_keeps_the_pty_and_its_writer() {
    let mut dir = TestDir::new();
    let path = paths::socket_path(&dir.0, "test");
    dir.1 = Some(
        Command::new(env!("CARGO_BIN_EXE_tyttyy"))
            .args(["__holder", "--id", "test", "--state-dir"])
            .arg(&dir.0)
            .args(["--", "/bin/cat"])
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(Instant::now() < deadline, "holder did not start");
        thread::sleep(Duration::from_millis(10));
    }
    let (mut writer, ..) = holder::connect_holder(&path).unwrap();
    assert_eq!(writer.read_timeout().unwrap(), None);
    writer
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (tag, body) = HolderRequest::Attach {
        role: Role::Writer,
        from_offset: 0,
        force_writer: false,
        want_snapshot: false,
        client_key: "test".into(),
    }
    .encode();
    write_frame(&mut writer, tag, 2, &body).unwrap();
    assert_eq!(read_frame(&mut writer).unwrap().unwrap().req_id, 2);

    // The request reaches the holder, but the reply with the master fd cannot be sent.
    let (mut receiver, ..) = holder::connect_holder(&path).unwrap();
    receiver.shutdown(Shutdown::Read).unwrap();
    let (tag, body) = HolderRequest::HandOff.encode();
    write_frame(&mut receiver, tag, 3, &body).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let (tag, body) = HolderRequest::Ack { offset: 0 }.encode();
    while write_frame(&mut receiver, tag, 0, &body).is_ok() {
        assert!(Instant::now() < deadline, "handoff did not finish");
        thread::sleep(Duration::from_millis(10));
    }

    let (tag, body) = HolderRequest::Input {
        seq: 1,
        data: b"alive\n".to_vec(),
    }
    .encode();
    write_frame(&mut writer, tag, 4, &body).unwrap();
    let mut output = Vec::new();
    while !output.windows(5).any(|s| s == b"alive") {
        let frame = read_frame(&mut writer).unwrap().unwrap();
        if let Some(HolderReply::Output { data, .. }) =
            HolderReply::decode(frame.tag, &frame.body).unwrap()
        {
            output.extend(data);
        }
    }
}

#[test]
fn discovery_and_duplicate_start_never_unlink_an_existing_socket() {
    use std::os::unix::fs::MetadataExt;

    let dir = TestDir::new();
    let path = paths::socket_path(&dir.0, "old");
    let listener = UnixListener::bind(&path).unwrap();
    let inode = path.metadata().unwrap().ino();
    let result = Command::new(env!("CARGO_BIN_EXE_tyttyy"))
        .args(["__holder", "--id", "old", "--state-dir"])
        .arg(&dir.0)
        .env("TYTTYY_RETENTION_SECS", "0")
        .args(["--", "/bin/true"])
        .status()
        .unwrap();
    assert!(!result.success());
    assert_eq!(path.metadata().unwrap().ino(), inode);
    drop(listener);
    assert!(front::list_sessions(&dir.0).unwrap().is_empty());
    assert_eq!(path.metadata().unwrap().ino(), inode);
}
