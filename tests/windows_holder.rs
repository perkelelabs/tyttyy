//! A holder keeps its PowerShell while clients come and go.
#![cfg(windows)]

use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tyttyy::holder;
use tyttyy::proto::{HolderReply, HolderRequest, Role, SessionEvent, read_frame, write_frame};
use tyttyy::sock::UnixStream;

struct Client {
    writer: UnixStream,
    replies: mpsc::Receiver<HolderReply>,
    /// The output so far, as text.
    seen: String,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let (stream, ..) = holder::connect_holder(socket).expect("connect");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let (sender, replies) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(Some(frame)) = read_frame(&mut reader) {
                if let Ok(Some(reply)) = HolderReply::decode(frame.tag, &frame.body)
                    && sender.send(reply).is_err()
                {
                    break;
                }
            }
        });
        Self {
            writer: stream,
            replies,
            seen: String::new(),
        }
    }

    fn send(&mut self, request: HolderRequest) {
        let (tag, body) = request.encode();
        write_frame(&mut self.writer, tag, 9, &body).expect("send");
        self.writer.flush().expect("flush");
    }

    fn until<T>(
        &mut self,
        what: &str,
        mut found: impl FnMut(&mut Self, HolderReply) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let reply = self
                .replies
                .recv_timeout(left)
                .unwrap_or_else(|err| panic!("no {what} ({err}): {:?}", self.seen));
            if let Some(value) = found(self, reply) {
                return value;
            }
        }
    }

    fn attach(&mut self) {
        self.send(HolderRequest::Attach {
            role: Role::Writer,
            from_offset: 0,
            force_writer: true,
            want_snapshot: true,
            client_key: String::new(),
        });
        self.until("Attached", |client, reply| match reply {
            HolderReply::Attached { snapshot, .. } => {
                client.seen = String::from_utf8_lossy(&snapshot.unwrap_or_default()).into_owned();
                Some(())
            }
            _ => None,
        });
    }

    fn expect(&mut self, wanted: &str) {
        if self.seen.contains(wanted) {
            return;
        }
        self.until(wanted, |client, reply| {
            if let HolderReply::Output { data, .. } = reply {
                client.seen.push_str(&String::from_utf8_lossy(&data));
            }
            client.seen.contains(wanted).then_some(())
        });
    }

    fn type_line(&mut self, seq: u64, line: &str) {
        self.send(HolderRequest::Input {
            seq,
            data: format!("{line}\r").into_bytes(),
        });
    }
}

#[test]
fn session_outlives_its_client() {
    let state = std::env::temp_dir().join(format!("tyttyy-test-{}", std::process::id()));
    std::fs::create_dir_all(state.join("sessions")).expect("state");
    let id = "0123456789abcdef";
    let args: Vec<String> = [
        "__holder",
        "--id",
        id,
        "--state-dir",
        state.to_str().expect("path"),
        "--rows",
        "24",
        "--cols",
        "80",
    ]
    .map(String::from)
    .to_vec();
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_tyttyy"));
    holder::spawn_detached_holder(&exe, &args, &state.join("holder.log")).expect("holder");
    let socket = tyttyy::paths::socket_path(&state, id);

    let mut first = Client::connect(&socket);
    first.attach();
    first.expect(">");
    first.type_line(1, "$kept = 'still-here'; Write-Output \"set-$(1+1)\"");
    first.expect("set-2");
    first
        .writer
        .shutdown(std::net::Shutdown::Both)
        .expect("close");
    drop(first);

    let summary = holder::query_holder_info(&socket).expect("info");
    assert_eq!(summary.id, id);

    let mut second = Client::connect(&socket);
    second.attach();
    // The screen from before, and the variable of the same shell.
    second.expect("set-2");
    second.type_line(1, "Write-Output \"$kept-$(2+3)\"");
    second.expect("still-here-5");

    second.type_line(2, "exit 3");
    let code = second.until("Exited", |_, reply| match reply {
        HolderReply::Event(SessionEvent::Exited { status, .. }) => Some(status.code),
        _ => None,
    });
    assert_eq!(code, Some(3));

    second.send(HolderRequest::Forget);
    // A holder stays as long as it has a client.
    second
        .writer
        .shutdown(std::net::Shutdown::Both)
        .expect("close");
    drop(second);
    let deadline = Instant::now() + Duration::from_secs(10);
    while socket.symlink_metadata().is_ok() {
        assert!(Instant::now() < deadline, "the holder did not end");
        thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_dir_all(&state);
}
