//! End-to-end integration tests for `pyttyd` (holder + front + CLI).

use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use pyttyd::front::{self, FrontClient};
use pyttyd::holder;
use pyttyd::osc::{ProgramState, ProgramStatusReport};
use pyttyd::proto::{
    ClientReply, ClientRequest, EVENT_ALL, HolderReply, HolderRequest, PROTOCOL_MAJOR,
    PROTOCOL_MINOR, PtySize, Role, SessionEvent, SessionLifecycle, read_frame, write_frame,
};
use pyttyd::vt::HolderVt;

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
                let sock = pyttyd::paths::socket_path(&self.path, &s.id);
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
    PathBuf::from(env!("CARGO_BIN_EXE_pyttyd"))
}

struct ServeProc {
    child: Child,
    client: FrontClient,
}

impl ServeProc {
    fn start(state_dir: &Path, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(bin_path());
        cmd.arg("serve")
            .env("PYTTYD_STATE_DIR", state_dir)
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
            role: Role::Viewer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: true,
        })
        .unwrap()
    {
        ClientReply::Attached { role, .. } => assert_eq!(role, Role::Viewer),
        other => panic!("unexpected: {other:?}"),
    }

    // Viewer cannot write.
    match srv2
        .client
        .call(ClientRequest::Input {
            session: id.clone(),
            seq: 1,
            data: b"blocked\n".to_vec(),
        })
        .unwrap()
    {
        ClientReply::Failed(_) => {}
        other => panic!("expected Failed for viewer input, got {other:?}"),
    }

    // Viewer takes over as writer.
    match srv2
        .client
        .call(ClientRequest::Attach {
            session: id.clone(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: true,
            want_snapshot: false,
        })
        .unwrap()
    {
        ClientReply::Attached { role, .. } => assert_eq!(role, Role::Writer),
        other => panic!("unexpected: {other:?}"),
    }

    // Old writer is now demoted and its input must be rejected.
    match srv1
        .client
        .call(ClientRequest::Input {
            session: id.clone(),
            seq: 2,
            data: b"demoted\n".to_vec(),
        })
        .unwrap()
    {
        ClientReply::Failed(_) => {}
        other => panic!("expected Failed for demoted writer, got {other:?}"),
    }

    // New writer can write and output appears in history.
    assert!(matches!(
        srv2.client
            .call(ClientRequest::Input {
                session: id.clone(),
                seq: 1,
                data: b"TAKEOVER_OK\r".to_vec(),
            })
            .unwrap(),
        ClientReply::Ok
    ));
    wait_for_history(&srv1.client, &id, "TAKEOVER_OK", Duration::from_secs(5));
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

    // Start `pyttyd wait agent --state done --timeout 5` in a thread.
    let dir_path = dir.path.clone();
    let waiter = thread::spawn(move || {
        Command::new(bin_path())
            .env("PYTTYD_STATE_DIR", &dir_path)
            .args(["wait", "agent", "--state", "done", "--timeout", "5"])
            .status()
            .unwrap()
    });

    thread::sleep(Duration::from_millis(150));

    let report_status = Command::new(bin_path())
        .env("PYTTYD_STATE_DIR", &dir.path)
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
    assert!(wait_res.success(), "pyttyd wait failed");

    // Subscriber must receive StatusChanged(done).
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_done = false;
    while Instant::now() < deadline && !saw_done {
        if let Ok(Some((
            0,
            ClientReply::Event(SessionEvent::StatusChanged {
                status: Some(st), ..
            }),
        ))) = srv.client.recv()
            && st.state == ProgramState::Done
        {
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
    let srv = ServeProc::start(&dir.path, &[("PYTTYD_RING_BYTES", "65536")]);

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
    let sock = pyttyd::paths::socket_path(&dir.path, &id);
    let (stream, _) = holder::connect_holder(&sock).unwrap();
    let mut w = BufWriter::new(stream.try_clone().unwrap());
    let (tag, body) = HolderRequest::Attach {
        role: Role::Viewer,
        from_offset: 0,
        force_writer: false,
        want_snapshot: false,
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
        "pyttyd echo RTT median={:?} samples={}",
        median,
        samples.len()
    );
}
