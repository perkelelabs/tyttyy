//! `tyttyy serve` as pytty uses it: a session goes on when its `serve` ends.
#![cfg(windows)]

#[allow(dead_code)]
mod windows_client;

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tyttyy::front::FrontClient;
use tyttyy::proto::{ClientReply, ClientRequest, PROTOCOL_MAJOR, PROTOCOL_MINOR, PtySize, Role};
use windows_client::tyttyy_exe;

struct Serve {
    child: Child,
    client: std::sync::Arc<FrontClient>,
    replies: mpsc::Receiver<(u64, ClientReply)>,
}

impl Serve {
    fn start(state: &Path) -> Self {
        let mut child = Command::new(tyttyy_exe())
            .arg("serve")
            .env("TYTTYY_STATE_DIR", state)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("serve");
        let client = std::sync::Arc::new(FrontClient::new(
            Box::new(child.stdout.take().expect("stdout")),
            Box::new(child.stdin.take().expect("stdin")),
        ));
        let (sender, replies) = mpsc::channel();
        let reader = client.clone();
        thread::spawn(move || {
            while let Ok(Some(reply)) = reader.recv() {
                if sender.send(reply).is_err() {
                    break;
                }
            }
        });
        let mut serve = Self {
            child,
            client,
            replies,
        };
        let hello = serve.call(ClientRequest::Hello {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
        });
        assert!(matches!(hello, ClientReply::Hello { .. }), "{hello:?}");
        serve
    }

    fn next(&mut self) -> (u64, ClientReply) {
        self.replies
            .recv_timeout(Duration::from_secs(60))
            .expect("reply")
    }

    fn call(&mut self, request: ClientRequest) -> ClientReply {
        let id = self.client.send(request).expect("send");
        loop {
            let (reply_id, reply) = self.next();
            if reply_id == id {
                return reply;
            }
        }
    }

    /// Attaches and gives the screen as it is now.
    fn attach(&mut self, session: &str) -> String {
        match self.call(ClientRequest::Attach {
            session: session.to_owned(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: true,
            want_snapshot: true,
            client_key: String::new(),
        }) {
            ClientReply::Attached { snapshot, .. } => {
                String::from_utf8_lossy(&snapshot.unwrap_or_default()).into_owned()
            }
            other => panic!("attach: {other:?}"),
        }
    }

    fn type_line(&mut self, session: &str, seq: u64, line: &str) {
        self.client
            .send(ClientRequest::Input {
                session: session.to_owned(),
                seq,
                data: format!("{line}\r").into_bytes(),
            })
            .expect("input");
    }

    fn expect(&mut self, mut seen: String, wanted: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !seen.contains(wanted) {
            assert!(Instant::now() < deadline, "no {wanted:?}: {seen:?}");
            if let (_, ClientReply::Output { data, .. }) = self.next() {
                seen.push_str(&String::from_utf8_lossy(&data));
            }
        }
    }

    fn end(mut self) {
        self.child.kill().expect("kill serve");
        let _ = self.child.wait();
    }
}

#[test]
fn session_goes_on_when_serve_ends() {
    let state = std::env::temp_dir().join(format!("tyttyy-serve-{}", std::process::id()));
    let mut first = Serve::start(&state);
    let spawned = first.call(ClientRequest::Spawn {
        name: Some("win".into()),
        command: Vec::new(),
        cwd: None,
        env: Vec::new(),
        size: PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        },
        tags: Vec::new(),
    });
    let ClientReply::Spawned(session) = spawned else {
        panic!("spawn: {spawned:?}");
    };
    let screen = first.attach(&session.id);
    first.expect(screen, ">");
    first.type_line(
        &session.id,
        1,
        "$kept = 'here'; Write-Output \"one-$(1+1)\"",
    );
    first.expect(String::new(), "one-2");
    first.end();

    let mut second = Serve::start(&state);
    let listed = second.call(ClientRequest::Sessions);
    let ClientReply::Sessions(sessions) = listed else {
        panic!("sessions: {listed:?}");
    };
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].name.as_deref(), Some("win"));
    let screen = second.attach(&session.id);
    assert!(screen.contains("one-2"), "{screen:?}");
    second.type_line(&session.id, 1, "Write-Output \"$kept-$(2+3)\"");
    second.expect(String::new(), "here-5");

    let killed = second.call(ClientRequest::Kill {
        session: session.id.clone(),
        signal: 9,
    });
    assert!(matches!(killed, ClientReply::Ok), "{killed:?}");
    let forgot = second.call(ClientRequest::Detach {
        session: session.id.clone(),
    });
    assert!(matches!(forgot, ClientReply::Ok), "{forgot:?}");
    let deadline = Instant::now() + Duration::from_secs(20);
    // The exit takes a moment: the console brings its last output first.
    while !matches!(
        second.call(ClientRequest::Forget {
            session: session.id.clone(),
        }),
        ClientReply::Ok
    ) {
        assert!(Instant::now() < deadline, "the session did not end");
        thread::sleep(Duration::from_millis(100));
    }
    second.end();
    let socket = tyttyy::paths::socket_path(&state, &session.id);
    while socket.symlink_metadata().is_ok() {
        assert!(Instant::now() < deadline, "the holder did not end");
        thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_dir_all(&state);
}
