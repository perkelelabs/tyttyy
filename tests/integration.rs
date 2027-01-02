//! End-to-end integration tests for `tyttyy` (holder + front + CLI).
#![cfg(unix)]

use std::io::{BufReader, BufWriter};
use std::net::UdpSocket;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tyttyy::front::{self, FrontClient};
use tyttyy::holder;
use tyttyy::osc::{ProgramState, ProgramStatusReport};
use tyttyy::proto::{
    ClientReply, ClientRequest, EVENT_ALL, HolderReply, HolderRequest, PROTOCOL_MAJOR,
    PROTOCOL_MINOR, PtySize, Role, SessionEvent, SessionLifecycle, SessionSummary, read_frame,
    write_frame,
};
use tyttyy::udp::{
    self, DIR_CLIENT_TO_SERVER, DIR_SERVER_TO_CLIENT, DatagramKind, Reassembler, ReplayWindow,
    UdpSender,
};
use tyttyy::vt::HolderVt;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let n = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        // Keep path short for Unix socket SUN_LEN (~104 bytes).
        let path = PathBuf::from(format!("/tmp/ptd-{label}-{pid}-{n}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Ok(sessions) = front::list_sessions(&self.path) {
            for s in sessions {
                let sock = tyttyy::paths::socket_path(&self.path, &s.id);
                let _ = front::call_holder(
                    &sock,
                    HolderRequest::Kill {
                        signal: libc::SIGKILL,
                    },
                );
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    if let Ok(info) = holder::query_holder_info(&sock)
                        && !matches!(info.state, SessionLifecycle::Running)
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                let _ = front::call_holder(&sock, HolderRequest::Forget);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if front::list_sessions(&self.path)
                .map(|v| v.is_empty())
                .unwrap_or(true)
            {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tyttyy"))
}

struct ServeProc {
    child: Child,
    client: FrontClient,
}

impl ServeProc {
    fn start(state_dir: &Path, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(bin_path());
        cmd.arg("serve")
            .env("TYTTYY_STATE_DIR", state_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let client = FrontClient::new(Box::new(stdout), Box::new(stdin));
        let hello = client
            .call(ClientRequest::Hello {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
            })
            .unwrap();
        assert!(matches!(hello, ClientReply::Hello { .. }));
        Self { child, client }
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ServeProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for_history(
    client: &FrontClient,
    session: &str,
    needle: &str,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    let mut last = String::new();
    while Instant::now() < deadline {
        if let Ok(ClientReply::History { data, .. }) = client.call(ClientRequest::History {
            session: session.to_owned(),
            vt: false,
        }) {
            last = String::from_utf8_lossy(&data).into_owned();
            if last.contains(needle) {
                return last;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("history did not contain {needle:?} within {timeout:?}; got:\n{last}");
}

#[test]
fn spawn_list_history_kill_forget_lifecycle() {
    let dir = TestDir::new("life");
    let srv = ServeProc::start(&dir.path, &[]);

    let spawned = srv
        .client
        .call(ClientRequest::Spawn {
            name: Some("worker".into()),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'LIFECYCLE_OK\\n'; sleep 30".into(),
            ],
            cwd: None,
            env: vec![("SECRET_TEST_ENV".into(), "must_not_leak".into())],
            size: PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
            tags: vec![("role".into(), "test".into())],
        })
        .unwrap();

    let id = match spawned {
        ClientReply::Spawned(summary) => {
            assert_eq!(summary.name.as_deref(), Some("worker"));
            assert_eq!(summary.tags, vec![("role".into(), "test".into())]);
            assert!(matches!(summary.state, SessionLifecycle::Running));
            summary.id
        }
        other => panic!("unexpected reply: {other:?}"),
    };

    wait_for_history(&srv.client, &id, "LIFECYCLE_OK", Duration::from_secs(5));

    let list = srv.client.call(ClientRequest::Sessions).unwrap();
    match list {
        ClientReply::Sessions(items) => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].id, id);
        }
        other => panic!("unexpected reply: {other:?}"),
    }

    assert!(matches!(
        srv.client
            .call(ClientRequest::Kill {
                session: "worker".into(),
                signal: libc::SIGTERM,
            })
            .unwrap(),
        ClientReply::Ok
    ));

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let ClientReply::Sessions(items) = srv.client.call(ClientRequest::Sessions).unwrap()
            && items.len() == 1
            && matches!(items[0].state, SessionLifecycle::Exited(_))
        {
            break;
        }
        assert!(Instant::now() < deadline, "session did not exit in time");
        thread::sleep(Duration::from_millis(25));
    }

    assert!(matches!(
        srv.client
            .call(ClientRequest::Forget {
                session: id.clone()
            })
            .unwrap(),
        ClientReply::Ok
    ));

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let ClientReply::Sessions(items) = srv.client.call(ClientRequest::Sessions).unwrap()
            && items.is_empty()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "holder did not exit after forget"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn front_restart_preserves_session_and_snapshot() {
    let dir = TestDir::new("pers");
    let srv1 = ServeProc::start(&dir.path, &[]);

    let spawned = srv1
        .client
        .call(ClientRequest::Spawn {
            name: Some("persist".into()),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '\\033]2;PersistTitle\\033\\\\\\033]7501;state=working:app=demo\\033\\\\\\033[32mSURVIVED_FRONT\\033[0m\\n'; sleep 30".into(),
            ],
            cwd: None,
            env: vec![],
            size: PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
            tags: vec![],
        })
        .unwrap();
    let id = match spawned {
        ClientReply::Spawned(s) => s.id,
        other => panic!("unexpected: {other:?}"),
    };
    wait_for_history(&srv1.client, &id, "SURVIVED_FRONT", Duration::from_secs(5));

    // Kill the first front abruptly; holder must stay alive.
    srv1.kill();

    let srv2 = ServeProc::start(&dir.path, &[]);
    let attach = srv2
        .client
        .call(ClientRequest::Attach {
            session: id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: true,
            client_key: String::new(),
        })
        .unwrap();

    match attach {
        ClientReply::Attached { snapshot, .. } => {
            let snap = snapshot.expect("expected VT snapshot on fresh attach");
            let mut vt = HolderVt::new(PtySize::default()).unwrap();
            let _ = vt.feed(&snap);
            let plain = String::from_utf8_lossy(&vt.history_plain()).into_owned();
            assert!(plain.contains("SURVIVED_FRONT"), "plain={plain:?}");
            assert_eq!(vt.title(), "PersistTitle");
            assert_eq!(vt.status().unwrap().state, ProgramState::Working);
        }
        other => panic!("unexpected attach reply: {other:?}"),
    }
}

#[test]
fn multi_attach_viewer_rejection_and_writer_takeover() {
    let dir = TestDir::new("mult");
    let srv1 = ServeProc::start(&dir.path, &[]);
    let srv2 = ServeProc::start(&dir.path, &[]);

    let spawned = srv1
        .client
        .call(ClientRequest::Spawn {
            name: Some("shared".into()),
            command: vec!["/bin/sh".into(), "-c".into(), "cat".into()],
            cwd: None,
            env: vec![],
            size: PtySize::default(),
            tags: vec![],
        })
        .unwrap();
    let id = match spawned {
        ClientReply::Spawned(s) => s.id,
        other => panic!("unexpected: {other:?}"),
    };

    assert!(matches!(
        srv1.client
            .call(ClientRequest::Subscribe { events: EVENT_ALL })
            .unwrap(),
        ClientReply::Ok
    ));

    match srv1
        .client
        .call(ClientRequest::Attach {
            session: id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: true,
            client_key: String::new(),
        })
        .unwrap()
    {
        ClientReply::Attached { role, .. } => assert_eq!(role, Role::Writer),
        other => panic!("unexpected: {other:?}"),
    }

    match srv2
        .client
        .call(ClientRequest::Attach {
            session: id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: true,
            client_key: String::new(),
        })
        .unwrap()
    {
        ClientReply::Attached { role, .. } => assert_eq!(role, Role::Writer),
        other => panic!("unexpected: {other:?}"),
    }

    // Both attached writers can write simultaneously without demoting each other.
    assert!(matches!(
        srv1.client
            .call(ClientRequest::Input {
                session: id.clone(),
                seq: 1,
                data: b"WRITER1_OK\r".to_vec(),
            })
            .unwrap(),
        ClientReply::Ok
    ));
    assert!(matches!(
        srv2.client
            .call(ClientRequest::Input {
                session: id.clone(),
                seq: 1,
                data: b"WRITER2_OK\r".to_vec(),
            })
            .unwrap(),
        ClientReply::Ok
    ));
    wait_for_history(&srv1.client, &id, "WRITER1_OK", Duration::from_secs(5));
    wait_for_history(&srv1.client, &id, "WRITER2_OK", Duration::from_secs(5));

    // Explicit viewer is read-only and cannot write, without affecting srv1.
    match srv2
        .client
        .call(ClientRequest::Attach {
            session: id.clone(),
            role: Role::Viewer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: false,
            client_key: String::new(),
        })
        .unwrap()
    {
        ClientReply::Attached { role, .. } => assert_eq!(role, Role::Viewer),
        other => panic!("unexpected: {other:?}"),
    }
    match srv2
        .client
        .call(ClientRequest::Input {
            session: id.clone(),
            seq: 2,
            data: b"blocked\n".to_vec(),
        })
        .unwrap()
    {
        ClientReply::Failed(_) => {}
        other => panic!("expected Failed for viewer input, got {other:?}"),
    }
    assert!(matches!(
        srv1.client
            .call(ClientRequest::Input {
                session: id.clone(),
                seq: 2,
                data: b"STILL_WRITER_OK\r".to_vec(),
            })
            .unwrap(),
        ClientReply::Ok
    ));
    wait_for_history(&srv1.client, &id, "STILL_WRITER_OK", Duration::from_secs(5));
}

#[test]
fn input_dedup_and_delta_reconnect() {
    let dir = TestDir::new("dedp");
    let srv = ServeProc::start(&dir.path, &[]);

    let id = match srv
        .client
        .call(ClientRequest::Spawn {
            name: None,
            command: vec!["/bin/sh".into(), "-c".into(), "cat".into()],
            cwd: None,
            env: vec![],
            size: PtySize::default(),
            tags: vec![],
        })
        .unwrap()
    {
        ClientReply::Spawned(s) => s.id,
        other => panic!("unexpected: {other:?}"),
    };

    let offset0 = match srv
        .client
        .call(ClientRequest::Attach {
            session: id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: true,
            client_key: String::new(),
        })
        .unwrap()
    {
        ClientReply::Attached { offset, .. } => offset,
        other => panic!("unexpected: {other:?}"),
    };

    // Send seq=1 twice: second copy must be deduplicated by the holder.
    assert!(matches!(
        srv.client
            .call(ClientRequest::Input {
                session: id.clone(),
                seq: 1,
                data: b"ONCE_TOKEN\r".to_vec(),
            })
            .unwrap(),
        ClientReply::Ok
    ));
    assert!(matches!(
        srv.client
            .call(ClientRequest::Input {
                session: id.clone(),
                seq: 1,
                data: b"ONCE_TOKEN\r".to_vec(),
            })
            .unwrap(),
        ClientReply::Ok
    ));

    let hist = wait_for_history(&srv.client, &id, "ONCE_TOKEN", Duration::from_secs(5));
    // Note: cat echoes input via PTY tty echo plus its own output; verify the input was not written twice.
    assert!(hist.matches("ONCE_TOKEN").count() <= 2, "hist={hist:?}");

    let _ = srv.client.call(ClientRequest::Detach {
        session: id.clone(),
    });

    // Reconnect from offset0: must receive delta without snapshot when inside the ring.
    // Use offset0 + 1 if offset0 == 0 is treated as fresh attach.
    let start_off = if offset0 == 0 {
        let mut cur = 0;
        if let ClientReply::Sessions(list) = srv.client.call(ClientRequest::Sessions).unwrap() {
            cur = list[0].offset.saturating_sub(4);
        }
        cur.max(1)
    } else {
        offset0
    };

    match srv
        .client
        .call(ClientRequest::Attach {
            session: id,
            role: Role::Viewer,
            from_offset: start_off,
            force_writer: false,
            want_snapshot: false,
            client_key: String::new(),
        })
        .unwrap()
    {
        ClientReply::Attached {
            snapshot, replay, ..
        } => {
            assert!(snapshot.is_none(), "expected delta without snapshot");
            assert!(!replay.is_empty(), "expected non-empty replay delta");
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn status_events_and_wait_cli() {
    let dir = TestDir::new("stat");
    let srv = ServeProc::start(&dir.path, &[]);

    let id = match srv
        .client
        .call(ClientRequest::Spawn {
            name: Some("agent".into()),
            command: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: None,
            env: vec![],
            size: PtySize::default(),
            tags: vec![],
        })
        .unwrap()
    {
        ClientReply::Spawned(s) => s.id,
        other => panic!("unexpected: {other:?}"),
    };

    assert!(matches!(
        srv.client
            .call(ClientRequest::Subscribe { events: EVENT_ALL })
            .unwrap(),
        ClientReply::Ok
    ));

    // Start `tyttyy wait agent --state done --timeout 5` in a thread.
    let dir_path = dir.path.clone();
    let waiter = thread::spawn(move || {
        Command::new(bin_path())
            .env("TYTTYY_STATE_DIR", &dir_path)
            .args(["wait", "agent", "--state", "done", "--timeout", "5"])
            .status()
            .unwrap()
    });

    thread::sleep(Duration::from_millis(150));

    let report_status = Command::new(bin_path())
        .env("TYTTYY_STATE_DIR", &dir.path)
        .args([
            "report",
            "--session",
            &id,
            "--state",
            "done",
            "--app",
            "demo",
            "--msg",
            "finished",
        ])
        .status()
        .unwrap();
    assert!(report_status.success());

    let wait_res = waiter.join().unwrap();
    assert!(wait_res.success(), "tyttyy wait failed");

    // Subscriber must receive StatusChanged(done).
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_done = false;
    while Instant::now() < deadline && !saw_done {
        if let Ok(Some((
            0,
            ClientReply::Event(SessionEvent::StatusChanged {
                status: Some(st),
                status_unix_ms,
                ..
            }),
        ))) = srv.client.recv()
            && st.state == ProgramState::Done
        {
            assert_ne!(status_unix_ms, 0, "the event has the time of the result");
            saw_done = true;
        }
    }
    assert!(saw_done, "did not receive StatusChanged(done)");

    // Clear via protocol Report.
    assert!(matches!(
        srv.client
            .call(ClientRequest::Report {
                session: id,
                report: ProgramStatusReport::new(
                    None,
                    ProgramState::Clear,
                    None,
                    None,
                    None,
                    None,
                    None
                )
                .unwrap(),
            })
            .unwrap(),
        ClientReply::Ok
    ));
}

#[test]
fn slow_client_triggers_resync_without_stalling_pty() {
    let dir = TestDir::new("rsyn");
    let srv = ServeProc::start(&dir.path, &[("TYTTYY_RING_BYTES", "65536")]);

    let id = match srv
        .client
        .call(ClientRequest::Spawn {
            name: Some("flood".into()),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "read x; head -c 4194304 /dev/zero | tr '\\0' 'A'; printf '\\nFLOOD_END\\n'; sleep 30"
                    .into(),
            ],
            cwd: None,
            env: vec![],
            size: PtySize::default(),
            tags: vec![],
        })
        .unwrap()
    {
        ClientReply::Spawned(s) => s.id,
        other => panic!("unexpected: {other:?}"),
    };

    // Attach a direct holder viewer socket and confirm Attached before triggering the flood,
    // then stop reading so its outbound queue overflows.
    let sock = tyttyy::paths::socket_path(&dir.path, &id);
    let (stream, ..) = holder::connect_holder(&sock).unwrap();
    let mut w = BufWriter::new(stream.try_clone().unwrap());
    let (tag, body) = HolderRequest::Attach {
        role: Role::Viewer,
        from_offset: 0,
        force_writer: false,
        want_snapshot: false,
        client_key: String::new(),
    }
    .encode();
    write_frame(&mut w, tag, 5, &body).unwrap();
    let mut r = BufReader::new(stream);
    let attached = read_frame(&mut r).unwrap().unwrap();
    assert!(matches!(
        HolderReply::decode(attached.tag, &attached.body).unwrap(),
        Some(HolderReply::Attached { .. })
    ));

    // Trigger the 4 MiB flood while the viewer is attached and paused.
    let _ = srv
        .client
        .call(ClientRequest::Attach {
            session: id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: false,
            client_key: String::new(),
        })
        .unwrap();
    let _ = srv
        .client
        .call(ClientRequest::Input {
            session: id.clone(),
            seq: 1,
            data: b"go\r".to_vec(),
        })
        .unwrap();

    // Confirm the PTY finishes the entire 4 MiB flood cleanly.
    wait_for_history(&srv.client, &id, "FLOOD_END", Duration::from_secs(10));

    // Drain the paused socket: we must see a Resync frame cleanly.
    let _ = r
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(500)));
    let mut saw_resync = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match read_frame(&mut r) {
            Ok(Some(frame)) => {
                if let Ok(Some(HolderReply::Resync { .. })) =
                    HolderReply::decode(frame.tag, &frame.body)
                {
                    saw_resync = true;
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(
        saw_resync,
        "expected Resync frame after 4 MiB flood on paused viewer"
    );
    eprintln!("slow_client saw_resync={saw_resync}");
}

#[test]
fn throughput_and_echo_latency_smoke() {
    let dir = TestDir::new("perf");
    let srv = ServeProc::start(&dir.path, &[]);

    let id = match srv
        .client
        .call(ClientRequest::Spawn {
            name: Some("bench".into()),
            command: vec!["/bin/sh".into(), "-c".into(), "cat".into()],
            cwd: None,
            env: vec![],
            size: PtySize::default(),
            tags: vec![],
        })
        .unwrap()
    {
        ClientReply::Spawned(s) => s.id,
        other => panic!("unexpected: {other:?}"),
    };

    let _ = srv
        .client
        .call(ClientRequest::Attach {
            session: id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: false,
            client_key: String::new(),
        })
        .unwrap();

    // Measure single-byte echo round-trip latency (median over 20 samples).
    let mut samples = Vec::new();
    for seq in 1..=20u64 {
        let ch = b'a' + (seq as u8 % 26);
        let t0 = Instant::now();
        let _ = srv
            .client
            .send(ClientRequest::Input {
                session: id.clone(),
                seq,
                data: vec![ch],
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some((0, ClientReply::Output { data, .. }))) = srv.client.recv()
                && data.contains(&ch)
            {
                samples.push(t0.elapsed());
                break;
            }
        }
    }
    samples.sort();
    assert!(!samples.is_empty());
    let median = samples[samples.len() / 2];
    eprintln!(
        "tyttyy echo RTT median={:?} samples={}",
        median,
        samples.len()
    );
}

#[test]
fn reconnect_persistent_client_key_dedup() {
    let dir = TestDir::new("ckey");
    let srv1 = ServeProc::start(&dir.path, &[]);

    let id = match srv1
        .client
        .call(ClientRequest::Spawn {
            name: Some("ckey".into()),
            command: vec!["/bin/sh".into(), "-c".into(), "cat".into()],
            cwd: None,
            env: vec![],
            size: PtySize::default(),
            tags: vec![],
        })
        .unwrap()
    {
        ClientReply::Spawned(s) => s.id,
        other => panic!("unexpected: {other:?}"),
    };

    assert!(matches!(
        srv1.client
            .call(ClientRequest::Attach {
                session: id.clone(),
                role: Role::Writer,
                from_offset: 0,
                force_writer: false,
                want_snapshot: false,
                client_key: "laptop-persist-key".into(),
            })
            .unwrap(),
        ClientReply::Attached {
            role: Role::Writer,
            ..
        }
    ));

    assert!(matches!(
        srv1.client
            .call(ClientRequest::Input {
                session: id.clone(),
                seq: 7,
                data: b"FIRST_UNIQUE\r".to_vec(),
            })
            .unwrap(),
        ClientReply::Ok
    ));
    wait_for_history(&srv1.client, &id, "FIRST_UNIQUE", Duration::from_secs(5));
    srv1.kill();

    // Reconnect via a brand-new front process using the same persistent client_key.
    let srv2 = ServeProc::start(&dir.path, &[]);
    let last_ack = match srv2
        .client
        .call(ClientRequest::Attach {
            session: id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: true,
            want_snapshot: true,
            client_key: "laptop-persist-key".into(),
        })
        .unwrap()
    {
        ClientReply::Attached { last_input_ack, .. } => last_input_ack,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(last_ack, 7);

    // Re-send seq=7 with a poison token: holder MUST drop it as duplicate.
    assert!(matches!(
        srv2.client
            .call(ClientRequest::Input {
                session: id.clone(),
                seq: 7,
                data: b"SHOULD_BE_DROPPED\r".to_vec(),
            })
            .unwrap(),
        ClientReply::Ok
    ));
    // Send seq=8: MUST be accepted.
    assert!(matches!(
        srv2.client
            .call(ClientRequest::Input {
                session: id.clone(),
                seq: 8,
                data: b"SECOND_ACCEPTED\r".to_vec(),
            })
            .unwrap(),
        ClientReply::Ok
    ));

    let hist = wait_for_history(&srv2.client, &id, "SECOND_ACCEPTED", Duration::from_secs(5));
    assert!(
        !hist.contains("SHOULD_BE_DROPPED"),
        "duplicate seq after reconnect leaked into PTY: {hist:?}"
    );
}

#[test]
fn live_binary_upgrade_keeps_old_holder_alive() {
    let dir = TestDir::new("upgr");
    let v1_bin = dir.path.join("tyttyy-v1");
    let v2_bin = dir.path.join("tyttyy-v2");
    std::fs::copy(bin_path(), &v1_bin).unwrap();
    std::fs::copy(bin_path(), &v2_bin).unwrap();

    let out1 = Command::new(&v1_bin)
        .env("TYTTYY_STATE_DIR", &dir.path)
        .args([
            "spawn",
            "--name",
            "old",
            "--",
            "/bin/sh",
            "-c",
            "printf 'OLD_OK\\n'; sleep 30",
        ])
        .output()
        .unwrap();
    assert!(out1.status.success());
    let id1 = String::from_utf8_lossy(&out1.stdout).trim().to_owned();

    let out2 = Command::new(&v2_bin)
        .env("TYTTYY_STATE_DIR", &dir.path)
        .args([
            "spawn",
            "--name",
            "new",
            "--",
            "/bin/sh",
            "-c",
            "printf 'NEW_OK\\n'; sleep 30",
        ])
        .output()
        .unwrap();
    assert!(out2.status.success());
    let id2 = String::from_utf8_lossy(&out2.stdout).trim().to_owned();

    // v2 lists both old and new holders cleanly.
    let list = Command::new(&v2_bin)
        .env("TYTTYY_STATE_DIR", &dir.path)
        .args(["list", "--json"])
        .output()
        .unwrap();
    assert!(list.status.success());
    let json = String::from_utf8_lossy(&list.stdout);
    assert!(json.contains(&id1), "missing old session in {json}");
    assert!(json.contains(&id2), "missing new session in {json}");
    assert!(json.contains("\"running\""));
}

#[test]
fn interactive_attach_over_real_pty() {
    use std::io::{Read, Write};
    use std::os::fd::FromRawFd;

    let dir = TestDir::new("attp");
    let id_out = Command::new(bin_path())
        .env("TYTTYY_STATE_DIR", &dir.path)
        .args(["spawn", "--name", "tty", "--", "/bin/sh", "-c", "cat"])
        .output()
        .unwrap();
    assert!(id_out.status.success());
    let id = String::from_utf8_lossy(&id_out.stdout).trim().to_owned();

    // Open a real PTY pair for `tyttyy attach`.
    let master = rustix::pty::openpt(
        rustix::pty::OpenptFlags::RDWR
            | rustix::pty::OpenptFlags::NOCTTY
            | rustix::pty::OpenptFlags::CLOEXEC,
    )
    .unwrap();
    rustix::pty::grantpt(&master).unwrap();
    rustix::pty::unlockpt(&master).unwrap();
    let slave_path = rustix::pty::ptsname(&master, Vec::new()).unwrap();
    let slave_in = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(slave_path.to_str().unwrap())
        .unwrap();
    let slave_out = slave_in.try_clone().unwrap();
    let slave_err = slave_in.try_clone().unwrap();

    // Resize the outer PTY.
    let ws = rustix::termios::Winsize {
        ws_row: 33,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    rustix::termios::tcsetwinsize(&master, ws).unwrap();

    let mut child = Command::new(bin_path())
        .env("TYTTYY_STATE_DIR", &dir.path)
        .args(["attach", "tty"])
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave_err))
        .spawn()
        .unwrap();

    let master_fd = master.as_raw_fd();
    let mut master_file = unsafe { std::fs::File::from_raw_fd(master_fd) };
    std::mem::forget(master);
    tyttyy::pty::set_nonblocking(&master_file).unwrap();

    thread::sleep(Duration::from_millis(150));
    master_file.write_all(b"REAL_PTY_OK\r").unwrap();
    master_file.flush().unwrap();

    let mut collected = String::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !collected.contains("REAL_PTY_OK") {
        match master_file.read(&mut buf) {
            Ok(n) if n > 0 => collected.push_str(&String::from_utf8_lossy(&buf[..n])),
            _ => thread::sleep(Duration::from_millis(20)),
        }
    }
    assert!(
        collected.contains("REAL_PTY_OK"),
        "outer PTY never received echoed output: {collected:?}"
    );

    // Send Ctrl+P, Ctrl+Q (0x10, 0x11) to detach cleanly.
    master_file.write_all(&[0x10, 0x11]).unwrap();
    master_file.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            assert!(st.success(), "tyttyy attach exited non-zero: {st}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "tyttyy attach did not detach on Ctrl+P, Ctrl+Q"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Session must still be running after detach!
    let info = holder::query_holder_info(&tyttyy::paths::socket_path(&dir.path, &id)).unwrap();
    assert!(matches!(info.state, SessionLifecycle::Running));
    assert!(!info.has_writer);
}

#[test]
fn interactive_attach_exits_when_child_exits() {
    use std::io::Write;
    use std::os::fd::FromRawFd;

    let dir = TestDir::new("attx");
    let id_out = Command::new(bin_path())
        .env("TYTTYY_STATE_DIR", &dir.path)
        .args(["spawn", "--name", "ctrld", "--", "/bin/sh", "-c", "cat"])
        .output()
        .unwrap();
    assert!(id_out.status.success());
    let id = String::from_utf8_lossy(&id_out.stdout).trim().to_owned();

    let master = rustix::pty::openpt(
        rustix::pty::OpenptFlags::RDWR
            | rustix::pty::OpenptFlags::NOCTTY
            | rustix::pty::OpenptFlags::CLOEXEC,
    )
    .unwrap();
    rustix::pty::grantpt(&master).unwrap();
    rustix::pty::unlockpt(&master).unwrap();
    let slave_path = rustix::pty::ptsname(&master, Vec::new()).unwrap();
    let slave_in = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(slave_path.to_str().unwrap())
        .unwrap();
    let slave_out = slave_in.try_clone().unwrap();
    let slave_err = slave_in.try_clone().unwrap();

    let mut child = Command::new(bin_path())
        .env("TYTTYY_STATE_DIR", &dir.path)
        .args(["attach", "ctrld"])
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave_err))
        .spawn()
        .unwrap();

    let master_fd = master.as_raw_fd();
    let mut master_file = unsafe { std::fs::File::from_raw_fd(master_fd) };
    std::mem::forget(master);
    tyttyy::pty::set_nonblocking(&master_file).unwrap();

    thread::sleep(Duration::from_millis(150));
    // Send Ctrl+D (EOF) so `cat` exits.
    master_file.write_all(&[0x04]).unwrap();
    master_file.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            assert!(st.success(), "tyttyy attach exited non-zero: {st}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "tyttyy attach did not exit after child exited on Ctrl+D"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let info = holder::query_holder_info(&tyttyy::paths::socket_path(&dir.path, &id)).unwrap();
    assert!(matches!(info.state, SessionLifecycle::Exited(_)));
}

#[test]
fn udp_transport_multiplexing_and_roaming() {
    let dir = TestDir::new("udpt");
    let srv = ServeProc::start(&dir.path, &[]);

    let id_a = match srv
        .client
        .call(ClientRequest::Spawn {
            name: Some("udp-a".into()),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "head -c 65536 /dev/zero | tr '\\0' 'X'; sleep 30".into(),
            ],
            cwd: None,
            env: vec![],
            size: PtySize::default(),
            tags: vec![],
        })
        .unwrap()
    {
        ClientReply::Spawned(s) => s.id,
        other => panic!("unexpected: {other:?}"),
    };
    let id_b = match srv
        .client
        .call(ClientRequest::Spawn {
            name: Some("udp-b".into()),
            command: vec!["/bin/sh".into(), "-c".into(), "cat".into()],
            cwd: None,
            env: vec![],
            size: PtySize::default(),
            tags: vec![],
        })
        .unwrap()
    {
        ClientReply::Spawned(s) => s.id,
        other => panic!("unexpected: {other:?}"),
    };

    let (port, key) = match srv
        .client
        .call(ClientRequest::OpenUdp {
            bind_ip: Some("127.0.0.1".into()),
        })
        .unwrap()
    {
        ClientReply::UdpReady { port, key } => (port, key),
        other => panic!("unexpected: {other:?}"),
    };
    let server_addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    // First client socket: Ping -> Pong.
    let sock1 = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock1
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let sender1 = UdpSender::new(sock1.try_clone().unwrap(), key, DIR_CLIENT_TO_SERVER);
    sender1
        .send_kind(server_addr, DatagramKind::Ping, 0, b"p1")
        .unwrap();
    let mut buf = [0u8; 2048];
    let (n, _) = sock1.recv_from(&mut buf).unwrap();
    let pong = udp::decode_datagram(&key, DIR_SERVER_TO_CLIENT, &buf[..n]).unwrap();
    assert_eq!(pong.kind, DatagramKind::Pong);
    assert_eq!(pong.payload, b"p1");

    // Roam to a brand-new UDP socket (new ephemeral source port) keeping the same key
    // and continuing the monotonic nonce sequence (required by anti-replay).
    let sock2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock2
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let sender2 = UdpSender::with_nonce_start(
        sock2.try_clone().unwrap(),
        key,
        DIR_CLIENT_TO_SERVER,
        sender1.next_nonce(),
    );
    let send_req = |sender: &UdpSender, req_id: u64, req: ClientRequest| {
        let (tag, body) = req.encode();
        let mut framed = Vec::with_capacity(9 + body.len());
        framed.push(tag);
        framed.extend_from_slice(&req_id.to_le_bytes());
        framed.extend_from_slice(&body);
        sender
            .send_frame(server_addr, DatagramKind::ClientFrame, 1, &framed)
            .unwrap();
    };

    send_req(
        &sender2,
        10,
        ClientRequest::Attach {
            session: id_b.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: false,
            client_key: "udp-b".into(),
        },
    );
    send_req(
        &sender2,
        11,
        ClientRequest::Attach {
            session: id_a,
            role: Role::Viewer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: true,
            client_key: "udp-a".into(),
        },
    );
    send_req(
        &sender2,
        12,
        ClientRequest::Input {
            session: id_b,
            seq: 1,
            data: b"ROAM_UDP_OK\r".to_vec(),
        },
    );

    let mut replay = ReplayWindow::new();
    let mut reassembler = Reassembler::new();
    let mut saw_roam_output = false;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline && !saw_roam_output {
        let Ok((n, _)) = sock2.recv_from(&mut buf) else {
            continue;
        };
        let Some(dgram) = udp::decode_datagram(&key, DIR_SERVER_TO_CLIENT, &buf[..n]) else {
            continue;
        };
        if !replay.accept(dgram.nonce) || dgram.kind != DatagramKind::ServerFrame {
            continue;
        }
        let Some(frame) = reassembler.push(dgram.channel, &dgram.payload) else {
            continue;
        };
        if frame.len() < 9 {
            continue;
        }
        let tag = frame[0];
        let body = &frame[9..];
        if let Ok(Some(ClientReply::Output { data, .. })) = ClientReply::decode(tag, body)
            && String::from_utf8_lossy(&data).contains("ROAM_UDP_OK")
        {
            saw_roam_output = true;
        }
    }
    assert!(
        saw_roam_output,
        "did not receive ROAM_UDP_OK over roamed UDP socket"
    );
}

#[test]
fn bulk_throughput_benchmark() {
    let dir = TestDir::new("bulk");
    let srv = ServeProc::start(&dir.path, &[]);
    let bytes_total: usize = 16 * 1024 * 1024;

    let id = match srv
        .client
        .call(ClientRequest::Spawn {
            name: Some("bulk".into()),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("read x; head -c {bytes_total} /dev/zero | tr '\\0' 'M'; printf 'DONE'"),
            ],
            cwd: None,
            env: vec![],
            size: PtySize::default(),
            tags: vec![],
        })
        .unwrap()
    {
        ClientReply::Spawned(s) => s.id,
        other => panic!("unexpected: {other:?}"),
    };

    let _ = srv
        .client
        .call(ClientRequest::Attach {
            session: id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: false,
            client_key: String::new(),
        })
        .unwrap();

    let t0 = Instant::now();
    let _ = srv
        .client
        .send(ClientRequest::Input {
            session: id,
            seq: 1,
            data: b"go\r".to_vec(),
        })
        .unwrap();

    let mut received = 0usize;
    let mut resyncs = 0usize;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && received < bytes_total {
        match srv.client.recv() {
            Ok(Some((0, ClientReply::Output { offset, data, .. }))) => {
                received = received.max(offset as usize).max(received + data.len());
                if data.ends_with(b"DONE") {
                    break;
                }
            }
            Ok(Some((0, ClientReply::Resync { offset, .. }))) => {
                resyncs += 1;
                received = received.max(offset as usize);
            }
            Ok(Some((0, ClientReply::Event(SessionEvent::Exited { .. })))) => break,
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    let elapsed = t0.elapsed();
    assert!(
        received >= bytes_total,
        "only received {received} / {bytes_total} (resyncs={resyncs})"
    );
    let mib_per_s = (received as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64();
    eprintln!(
        "tyttyy bulk throughput: {:.1} MiB/s ({} bytes in {:?}, resyncs={})",
        mib_per_s, received, elapsed, resyncs
    );
}

#[test]
fn remote_cli_verbs_over_udp() {
    let dir = TestDir::new("rcli");
    let bin = bin_path();
    let transport = format!("{} serve", bin.display());

    let spawn = Command::new(&bin)
        .env("TYTTYY_STATE_DIR", &dir.path)
        .env("TYTTYY_TRANSPORT", &transport)
        .env("TYTTYY_UDP_HOST", "127.0.0.1")
        .args([
            "-v",
            "127.0.0.1",
            "spawn",
            "--name",
            "rtest",
            "--",
            "/bin/sh",
            "-c",
            "cat",
        ])
        .output()
        .unwrap();
    assert!(
        spawn.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&spawn.stderr)
    );
    let stderr = String::from_utf8_lossy(&spawn.stderr);
    assert!(
        stderr.contains("udp connected to 127.0.0.1:"),
        "expected UDP upgrade log, got stderr={stderr:?}"
    );

    let list = Command::new(&bin)
        .env("TYTTYY_STATE_DIR", &dir.path)
        .env("TYTTYY_TRANSPORT", &transport)
        .env("TYTTYY_UDP_HOST", "127.0.0.1")
        .args(["127.0.0.1", "list", "--json"])
        .output()
        .unwrap();
    assert!(list.status.success());
    let json = String::from_utf8_lossy(&list.stdout);
    assert!(json.contains("\"rtest\""), "json={json}");

    let send = Command::new(&bin)
        .env("TYTTYY_STATE_DIR", &dir.path)
        .env("TYTTYY_TRANSPORT", &transport)
        .env("TYTTYY_UDP_HOST", "127.0.0.1")
        .args(["127.0.0.1", "send", "rtest", "--enter", "CLI_UDP_OK"])
        .status()
        .unwrap();
    assert!(send.success());

    thread::sleep(Duration::from_millis(100));

    let hist = Command::new(&bin)
        .env("TYTTYY_STATE_DIR", &dir.path)
        .env("TYTTYY_TRANSPORT", &transport)
        .env("TYTTYY_UDP_HOST", "127.0.0.1")
        .args(["127.0.0.1", "history", "rtest"])
        .output()
        .unwrap();
    assert!(hist.status.success());
    let hist_text = String::from_utf8_lossy(&hist.stdout);
    assert!(
        hist_text.contains("CLI_UDP_OK"),
        "history did not contain CLI_UDP_OK: {hist_text:?}"
    );

    let kill = Command::new(&bin)
        .env("TYTTYY_STATE_DIR", &dir.path)
        .env("TYTTYY_TRANSPORT", &transport)
        .env("TYTTYY_UDP_HOST", "127.0.0.1")
        .args(["127.0.0.1", "kill", "--forget", "rtest"])
        .status()
        .unwrap();
    assert!(kill.success());
}

/// The transport does not answer, as an ssh to a machine that sleeps.
#[test]
fn a_bridge_that_is_terminated_ends_its_transport() {
    let dir = TestDir::new("bterm");
    let pid_file = dir.path.join("pid");
    let script = dir.path.join("transport");
    std::fs::write(
        &script,
        format!(
            "echo $$ > {}.new\nmv {0}.new {0}\nexec sleep 60\n",
            pid_file.display()
        ),
    )
    .unwrap();
    let mut bridge = Command::new(bin_path())
        .env("TYTTYY_STATE_DIR", &dir.path)
        .env("TYTTYY_TRANSPORT", format!("/bin/sh {}", script.display()))
        .args(["far", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let transport: i32 = loop {
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            break pid.trim().parse().unwrap();
        }
        assert!(Instant::now() < deadline, "the transport did not start");
        thread::sleep(Duration::from_millis(5));
    };
    unsafe { libc::kill(bridge.id().cast_signed(), libc::SIGTERM) };
    let status = bridge.wait().unwrap();
    assert!(!status.success());
    // Nobody may reap it here, so a zombie counts as ended.
    let runs = || {
        std::fs::read_to_string(format!("/proc/{transport}/stat"))
            .is_ok_and(|stat| !stat.contains(") Z "))
    };
    while runs() {
        assert!(Instant::now() < deadline, "the transport stays");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn udp_survives_stdio_eof_and_exits_on_close() {
    let dir = TestDir::new("ueof");
    let mut cmd = Command::new(bin_path());
    cmd.arg("serve")
        .env("TYTTYY_STATE_DIR", &dir.path)
        .env("TYTTYY_UDP_IDLE_SECS", "30")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = cmd.spawn().unwrap();
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let client = FrontClient::new(Box::new(stdout), Box::new(stdin));
    assert!(matches!(
        client
            .call(ClientRequest::Hello {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
            })
            .unwrap(),
        ClientReply::Hello { .. }
    ));

    let (port, key) = match client
        .call(ClientRequest::OpenUdp {
            bind_ip: Some("127.0.0.1".into()),
        })
        .unwrap()
    {
        ClientReply::UdpReady { port, key } => (port, key),
        other => panic!("unexpected: {other:?}"),
    };
    let server_addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let sender = UdpSender::new(sock.try_clone().unwrap(), key, DIR_CLIENT_TO_SERVER);

    sender
        .send_kind(server_addr, DatagramKind::Ping, 0, b"before-eof")
        .unwrap();
    let mut buf = [0u8; 2048];
    let (n, _) = sock.recv_from(&mut buf).unwrap();
    let pong = udp::decode_datagram(&key, DIR_SERVER_TO_CLIENT, &buf[..n]).unwrap();
    assert_eq!(pong.kind, DatagramKind::Pong);

    // Close SSH stdio completely by dropping FrontClient.
    drop(client);
    thread::sleep(Duration::from_millis(200));

    // Remote `serve` must still be alive and answering authenticated UDP pings!
    assert!(
        child.try_wait().unwrap().is_none(),
        "serve exited prematurely after stdio EOF"
    );
    sender
        .send_kind(server_addr, DatagramKind::Ping, 0, b"after-eof")
        .unwrap();
    let (n, _) = sock.recv_from(&mut buf).unwrap();
    let pong = udp::decode_datagram(&key, DIR_SERVER_TO_CLIENT, &buf[..n]).unwrap();
    assert_eq!(pong.kind, DatagramKind::Pong);
    assert_eq!(pong.payload, b"after-eof");

    // Sending authenticated Close must shut down `serve` promptly.
    sender
        .send_kind(server_addr, DatagramKind::Close, 0, b"bye")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            assert!(st.success(), "serve exited non-zero after Close: {st}");
            break;
        }
        assert!(Instant::now() < deadline, "serve did not exit after Close");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn remote_serve_bridge_over_udp() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let dir = TestDir::new("bridge");
    let bin = bin_path();
    let transport = format!("{} serve", bin.display());
    // A deadline around recv() alone cannot interrupt a blocked pipe read.
    let (stdout, writer) = UnixStream::pair().unwrap();
    let wait = Duration::from_secs(5);
    stdout.set_read_timeout(Some(wait)).unwrap();
    let mut child = Command::new(&bin)
        .args(["-v", "127.0.0.1", "serve"])
        .env("TYTTYY_STATE_DIR", &dir.path)
        .env("TYTTYY_TRANSPORT", &transport)
        .env("TYTTYY_UDP_HOST", "127.0.0.1")
        .stdin(Stdio::piped())
        .stdout(OwnedFd::from(writer))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdin = child.stdin.take().unwrap();
    let client = FrontClient::new(Box::new(stdout.try_clone().unwrap()), Box::new(stdin));
    let recv_before = |deadline: Instant| {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "bridge deadline expired");
        stdout.set_read_timeout(Some(left)).unwrap();
        let frame = client.recv().unwrap().expect("bridge closed");
        stdout.set_read_timeout(Some(wait)).unwrap();
        frame
    };

    let hello = client
        .call(ClientRequest::Hello {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
        })
        .unwrap();
    assert!(matches!(hello, ClientReply::Hello { .. }));

    let sub = client
        .call(ClientRequest::Subscribe { events: EVENT_ALL })
        .unwrap();
    assert!(matches!(sub, ClientReply::Ok));

    let spawned = match client
        .call(ClientRequest::Spawn {
            name: Some("bridge-test".into()),
            command: vec!["/bin/sh".into(), "-c".into(), "cat".into()],
            cwd: None,
            env: Vec::new(),
            size: PtySize::default(),
            tags: Vec::new(),
        })
        .unwrap()
    {
        ClientReply::Spawned(s) => s,
        other => panic!("unexpected spawn reply: {other:?}"),
    };

    let attached = client
        .call(ClientRequest::Attach {
            session: spawned.id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: false,
            client_key: "bridge-it".into(),
        })
        .unwrap();
    assert!(matches!(attached, ClientReply::Attached { .. }));

    client
        .send(ClientRequest::Input {
            session: spawned.id.clone(),
            seq: 1,
            data: b"bridge-udp-ok\n".to_vec(),
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got = Vec::new();
    while Instant::now() < deadline {
        if let (_, ClientReply::Output { data, .. }) = recv_before(deadline) {
            got.extend_from_slice(&data);
            if String::from_utf8_lossy(&got).contains("bridge-udp-ok") {
                break;
            }
        }
    }
    assert!(
        String::from_utf8_lossy(&got).contains("bridge-udp-ok"),
        "expected echoed marker, got {:?}",
        String::from_utf8_lossy(&got)
    );

    assert!(matches!(
        client
            .call(ClientRequest::Detach {
                session: spawned.id.clone(),
            })
            .unwrap(),
        ClientReply::Ok
    ));
    // call() discards unsolicited events. The holder can report the exit before
    // the front has forwarded the Kill reply, even with no packet reordering.
    let kill = client
        .send(ClientRequest::Kill {
            session: spawned.id.clone(),
            signal: libc::SIGKILL,
        })
        .unwrap();
    let exit_deadline = Instant::now() + Duration::from_secs(3);
    let (mut acknowledged, mut exited) = (false, false);
    while !acknowledged || !exited {
        match recv_before(exit_deadline) {
            (id, reply) if id == kill => {
                assert_eq!(reply, ClientReply::Ok);
                acknowledged = true;
            }
            (0, ClientReply::Event(SessionEvent::Exited { session, .. }))
                if session == spawned.id =>
            {
                exited = true;
            }
            _ => {}
        }
    }
    assert!(matches!(
        client
            .call(ClientRequest::Forget {
                session: spawned.id,
            })
            .unwrap(),
        ClientReply::Ok
    ));

    drop(client);
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "bridge exited non-zero: {}\nstderr: {stderr}",
        output.status
    );
    assert!(
        stderr.contains("[tyttyy] udp connected to 127.0.0.1:"),
        "expected UDP connection log, got stderr: {stderr}"
    );
}

#[test]
fn sighup_terminates_child_process() {
    let dir = TestDir::new("sighup");
    let srv = ServeProc::start(&dir.path, &[]);

    let spawned = match srv
        .client
        .call(ClientRequest::Spawn {
            name: Some("hup-test".into()),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'READY\\n'; sleep 30".into(),
            ],
            cwd: None,
            env: Vec::new(),
            size: PtySize::default(),
            tags: Vec::new(),
        })
        .unwrap()
    {
        ClientReply::Spawned(s) => s,
        other => panic!("unexpected spawn reply: {other:?}"),
    };

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let ClientReply::History { data, .. } = srv
            .client
            .call(ClientRequest::History {
                session: spawned.id.clone(),
                vt: false,
            })
            .unwrap()
            && String::from_utf8_lossy(&data).contains("READY")
        {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "did not observe READY from child"
        );
        thread::sleep(Duration::from_millis(25));
    }

    let kill_reply = srv
        .client
        .call(ClientRequest::Kill {
            session: spawned.id.clone(),
            signal: libc::SIGHUP,
        })
        .unwrap();
    assert!(
        matches!(kill_reply, ClientReply::Ok),
        "unexpected Kill reply: {kill_reply:?}"
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let ClientReply::Sessions(list) = srv.client.call(ClientRequest::Sessions).unwrap()
            && list
                .iter()
                .any(|s| s.id == spawned.id && matches!(s.state, SessionLifecycle::Exited(_)))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "session {} did not exit on SIGHUP",
            spawned.id
        );
        thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn rapid_spawn_while_subscribed_and_listing() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = TestDir::new("rapid-spawn");
    let srv = ServeProc::start(&dir.path, &[]);

    let sub_reply = srv
        .client
        .call(ClientRequest::Subscribe {
            events: tyttyy::proto::EVENT_ALL,
        })
        .unwrap();
    assert!(matches!(sub_reply, ClientReply::Ok));

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let dir_bg = dir.path.clone();
    let lister = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            let _ = front::list_sessions(&dir_bg);
        }
    });

    let mut ids = Vec::new();
    for i in 0..25 {
        let reply = srv
            .client
            .call(ClientRequest::Spawn {
                name: Some(format!("rapid-{i}")),
                command: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
                cwd: None,
                env: Vec::new(),
                size: PtySize::default(),
                tags: Vec::new(),
            })
            .unwrap();
        match reply {
            ClientReply::Spawned(s) => ids.push(s.id),
            other => panic!("spawn {i} failed: {other:?}"),
        }
    }

    stop.store(true, Ordering::Relaxed);
    lister.join().unwrap();

    let listed = match srv.client.call(ClientRequest::Sessions).unwrap() {
        ClientReply::Sessions(list) => list,
        other => panic!("unexpected Sessions reply: {other:?}"),
    };
    for id in &ids {
        assert!(
            listed.iter().any(|s| &s.id == id),
            "session {id} missing from Sessions reply"
        );
        let sock = tyttyy::paths::socket_path(&dir.path, id);
        assert!(sock.exists(), "socket missing for session {id}: {sock:?}");
    }
}

#[test]
fn adopt_and_handoff_roundtrip_preserves_live_shell() {
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, FromRawFd};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use tyttyy::proto::{AdoptReply, AdoptRequest, recv_frame_with_fd, send_frame_with_fd};

    let dir = TestDir::new("migrate");
    let raw = tyttyy::pty::spawn_pty(
        &["/bin/sh".into()],
        Some("/tmp"),
        &[],
        PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        },
    )
    .unwrap();
    let orig_pid = raw.pid.as_raw_pid().unsigned_abs();

    let mut raw_file = unsafe { std::fs::File::from_raw_fd(raw.master.as_raw_fd()) };
    std::mem::forget(raw.master);
    raw_file.write_all(b"echo BEFORE_ADOPT_$$\n").unwrap();
    raw_file.flush().unwrap();
    thread::sleep(Duration::from_millis(100));

    // Reconstruct OwnedFd from raw_file for adopt transfer.
    let adopt_master = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw_file.as_raw_fd()) };
    std::mem::forget(raw_file);

    // 1. Adopt raw PTY into tyttyy via `tyttyy adopt --socket-fd 3`.
    let (sock_a, sock_b) = UnixStream::pair().unwrap();
    let sock_b_fd = sock_b.as_raw_fd();
    let mut adopt_cmd = Command::new(bin_path());
    adopt_cmd
        .env("TYTTYY_STATE_DIR", &dir.path)
        .args(["adopt", "--socket-fd", "3"]);
    unsafe {
        adopt_cmd.pre_exec(move || {
            if sock_b_fd == 3 {
                let flags = libc::fcntl(3, libc::F_GETFD);
                libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            } else if libc::dup2(sock_b_fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut adopt_child = adopt_cmd.spawn().unwrap();
    drop(sock_b);

    let (tag, body) = AdoptRequest {
        child_pid: orig_pid,
        size: PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        },
        name: Some("migrated".into()),
        cwd: Some("/tmp".into()),
        command: vec!["/bin/sh".into()],
        tags: vec![("origin".into(), "raw".into())],
        seed: b"SEED_LINE\r\n".to_vec(),
    }
    .encode();
    send_frame_with_fd(&sock_a, tag, 1, &body, Some(adopt_master.as_fd())).unwrap();
    drop(adopt_master);

    let (reply_frame, _) = recv_frame_with_fd(&sock_a).unwrap().unwrap();
    let session_id = match AdoptReply::decode(reply_frame.tag, &reply_frame.body).unwrap() {
        AdoptReply::Adopted { session_id } => session_id,
        AdoptReply::Failed(msg) => panic!("adopt failed: {msg}"),
    };
    assert!(adopt_child.wait().unwrap().success());

    // 2. Attach via front, verify seed + live shell I/O inside tyttyy.
    let srv = ServeProc::start(&dir.path, &[]);
    assert!(matches!(
        srv.client
            .call(ClientRequest::Attach {
                session: session_id.clone(),
                role: Role::Writer,
                from_offset: 0,
                force_writer: false,
                want_snapshot: true,
                client_key: "mig-test".into(),
            })
            .unwrap(),
        ClientReply::Attached { .. }
    ));
    assert!(matches!(
        srv.client
            .call(ClientRequest::Input {
                session: session_id.clone(),
                seq: 1,
                data: b"echo INSIDE_TYTTYY_$$\n".to_vec(),
            })
            .unwrap(),
        ClientReply::Ok
    ));
    let expected_inside = format!("INSIDE_TYTTYY_{orig_pid}");
    let hist = wait_for_history(
        &srv.client,
        &session_id,
        &expected_inside,
        Duration::from_secs(5),
    );
    assert!(hist.contains("SEED_LINE"), "seed lost: {hist:?}");
    srv.kill();

    // 3. Hand off back to a raw PTY via `tyttyy handoff --socket-fd 3 <id>`.
    let (h_a, h_b) = UnixStream::pair().unwrap();
    let h_b_fd = h_b.as_raw_fd();
    let mut handoff_cmd = Command::new(bin_path());
    handoff_cmd.env("TYTTYY_STATE_DIR", &dir.path).args([
        "handoff",
        "--socket-fd",
        "3",
        &session_id,
    ]);
    unsafe {
        handoff_cmd.pre_exec(move || {
            if h_b_fd == 3 {
                let flags = libc::fcntl(3, libc::F_GETFD);
                libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            } else if libc::dup2(h_b_fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut handoff_child = handoff_cmd.spawn().unwrap();
    drop(h_b);

    let (h_frame, h_fd) = recv_frame_with_fd(&h_a).unwrap().unwrap();
    let handed_fd = h_fd.expect("expected PTY master fd from handoff");
    match HolderReply::decode(h_frame.tag, &h_frame.body).unwrap() {
        Some(HolderReply::HandedOff {
            child_pid,
            snapshot,
            name,
            ..
        }) => {
            assert_eq!(child_pid, orig_pid);
            assert_eq!(name.as_deref(), Some("migrated"));
            assert!(!snapshot.is_empty());
        }
        other => panic!("unexpected handoff reply: {other:?}"),
    }
    assert!(handoff_child.wait().unwrap().success());

    // 4. Verify the original shell PID is still alive and interactive on the returned fd.
    let mut back = unsafe { std::fs::File::from_raw_fd(handed_fd.as_raw_fd()) };
    std::mem::forget(handed_fd);
    tyttyy::pty::set_nonblocking(&back).unwrap();
    back.write_all(b"echo AFTER_HANDOFF_$$\n").unwrap();
    back.flush().unwrap();
    let expected_after = format!("AFTER_HANDOFF_{orig_pid}");
    let mut collected = String::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !collected.contains(&expected_after) {
        match back.read(&mut buf) {
            Ok(n) if n > 0 => collected.push_str(&String::from_utf8_lossy(&buf[..n])),
            _ => thread::sleep(Duration::from_millis(20)),
        }
    }
    assert!(
        collected.contains(&expected_after),
        "live shell did not respond after handoff: {collected:?}"
    );
    back.write_all(b"exit\n").unwrap();
    drop(back);
    let _ = rustix::process::waitpid(Some(raw.pid), rustix::process::WaitOptions::empty());
}

#[test]
fn attached_and_process_info_expose_pids_and_wrapped_names() {
    let dir = TestDir::new("procinfo");
    let srv = ServeProc::start(&dir.path, &[]);

    let summary = match srv
        .client
        .call(ClientRequest::Spawn {
            name: Some("procinfo".into()),
            command: vec!["/bin/sh".into()],
            cwd: Some("/tmp".into()),
            env: vec![],
            size: PtySize::default(),
            tags: vec![],
        })
        .unwrap()
    {
        ClientReply::Spawned(s) => s,
        other => panic!("unexpected spawn reply: {other:?}"),
    };

    let attached_pid = match srv
        .client
        .call(ClientRequest::Attach {
            session: summary.id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: false,
            client_key: "procinfo-test".into(),
        })
        .unwrap()
    {
        ClientReply::Attached { child_pid, .. } => child_pid,
        other => panic!("unexpected attach reply: {other:?}"),
    };
    assert!(attached_pid > 0, "expected nonzero child_pid from Attached");

    // Run a foreground wrapper subshell that spawns `sleep` in the same process group.
    srv.client
        .call(ClientRequest::Input {
            session: summary.id.clone(),
            seq: 1,
            data: b"sh -c 'sleep 30'\n".to_vec(),
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_wrapped = false;
    let mut last_reply = None;
    while Instant::now() < deadline {
        let reply = srv
            .client
            .call(ClientRequest::ProcessInfo {
                session: summary.id.clone(),
            })
            .unwrap();
        if let ClientReply::ProcessInfo {
            child_pid,
            foreground_pid,
            ref foreground_names,
            ref cwd,
            ..
        } = reply
            && child_pid == attached_pid
            && foreground_pid > 0
            && foreground_names.iter().any(|n| n == "sleep")
            && cwd.as_deref() == Some("/tmp")
        {
            saw_wrapped = true;
            break;
        }
        last_reply = Some(reply);
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saw_wrapped,
        "ProcessInfo did not expose wrapped foreground sleep process: {last_reply:?}"
    );

    let _ = srv.client.call(ClientRequest::Kill {
        session: summary.id,
        signal: libc::SIGKILL,
    });
    srv.kill();
}

#[test]
fn rapid_spawn_and_attach_with_subscribe_keeps_all_writers() {
    let dir = TestDir::new("sub-race");
    let srv = ServeProc::start(&dir.path, &[]);
    let _ = srv.client.call(ClientRequest::Hello {
        major: PROTOCOL_MAJOR,
        minor: PROTOCOL_MINOR,
    });
    match srv
        .client
        .call(ClientRequest::Subscribe { events: EVENT_ALL })
        .unwrap()
    {
        ClientReply::Ok => {}
        other => panic!("unexpected subscribe reply: {other:?}"),
    }

    let count = 20;
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let summary = match srv
            .client
            .call(ClientRequest::Spawn {
                name: Some(format!("race-{i}")),
                command: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
                cwd: Some("/tmp".into()),
                env: vec![],
                size: PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tags: vec![],
            })
            .unwrap()
        {
            ClientReply::Spawned(s) => s,
            other => panic!("spawn {i} failed: {other:?}"),
        };
        match srv
            .client
            .call(ClientRequest::Attach {
                session: summary.id.clone(),
                role: Role::Writer,
                from_offset: 0,
                force_writer: false,
                want_snapshot: false,
                client_key: format!("client-race-{i}"),
            })
            .unwrap()
        {
            ClientReply::Attached { role, .. } => assert_eq!(role, Role::Writer),
            other => panic!("attach {i} failed: {other:?}"),
        }
        ids.push(summary.id);
    }

    // Give the inotify watcher time to process any queued session events.
    thread::sleep(Duration::from_millis(200));

    let sessions = match srv.client.call(ClientRequest::Sessions).unwrap() {
        ClientReply::Sessions(list) => list,
        other => panic!("unexpected sessions reply: {other:?}"),
    };
    assert_eq!(sessions.len(), count);
    for s in &sessions {
        assert!(
            s.has_writer,
            "session {} lost its writer after concurrent subscribe/attach",
            s.id
        );
    }

    for id in ids {
        let _ = srv.client.call(ClientRequest::Kill {
            session: id,
            signal: libc::SIGKILL,
        });
    }
    srv.kill();
}

#[test]
fn front_ends_when_its_client_goes_away_in_the_middle_of_a_session() {
    let dir = TestDir::new("eof");
    let run = |args: &[&str]| {
        let out = Command::new(bin_path())
            .args(args)
            .env("TYTTYY_STATE_DIR", &dir.path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let id = run(&["spawn", "--", "cat"]);
    let mut front = Command::new(bin_path())
        .arg("serve")
        .env("TYTTYY_STATE_DIR", &dir.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = front.stdin.take().unwrap();
    let mut stdout = BufReader::new(front.stdout.take().unwrap());
    for (req_id, request) in [
        ClientRequest::Hello {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
        },
        ClientRequest::Attach {
            session: id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: true,
            client_key: "test".into(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        let (tag, body) = request.encode();
        write_frame(&mut stdin, tag, req_id as u64 + 1, &body).unwrap();
        assert!(read_frame(&mut stdout).unwrap().is_some());
    }
    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(3);
    while front.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = front.kill();
            panic!("the front still runs");
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(run(&["list"]).contains("running"), "the session stays");
}

/// The holder starts threads for each connection, and one thread frees what another allocated.
/// An allocator that keeps such memory for the thread that freed it grows without a limit.
#[cfg(target_os = "linux")]
#[test]
fn connections_do_not_leak_memory() {
    let dir = TestDir::new("leak");
    let srv = ServeProc::start(&dir.path, &[]);
    let script = "seq 500; echo FILLED; exec sleep 600";
    let spawned = srv.client.call(ClientRequest::Spawn {
        name: None,
        command: vec!["/bin/sh".into(), "-c".into(), script.into()],
        cwd: None,
        env: vec![],
        size: PtySize::default(),
        tags: vec![],
    });
    let Ok(ClientReply::Spawned(SessionSummary { id, .. })) = spawned else {
        panic!("unexpected reply: {spawned:?}");
    };
    wait_for_history(&srv.client, &id, "FILLED", Duration::from_secs(5));
    let sock = tyttyy::paths::socket_path(&dir.path, &id);
    let holder = holder_pid(&dir.path);
    let resident = || -> usize {
        let status = std::fs::read_to_string(format!("/proc/{holder}/status")).unwrap();
        let line = status.lines().find(|l| l.starts_with("RssAnon:")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    let connect = |times| {
        for _ in 0..times {
            holder::query_holder_info(&sock).unwrap();
            front::call_holder(&sock, HolderRequest::History { vt: true }).unwrap();
        }
        // The threads of the last connections end.
        thread::sleep(Duration::from_millis(200));
    };
    connect(200);
    let before = resident();
    connect(800);
    let after = resident();
    assert!(after < before + 1024, "{before} kB grew to {after} kB");
}

/// The process that holds the only session of `state_dir`.
#[cfg(target_os = "linux")]
fn holder_pid(state_dir: &Path) -> u32 {
    let dir = state_dir.to_str().unwrap();
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .find(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmd| {
                let mut args = cmd.split(|&b| b == 0);
                args.any(|a| a == b"__holder") && args.any(|a| a == dir.as_bytes())
            })
        })
        .unwrap()
}
