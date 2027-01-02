//! A client of a holder, for the tests in Windows.

use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tyttyy::holder;
use tyttyy::proto::{HolderReply, HolderRequest, Role, read_frame, write_frame};
use tyttyy::sock::UnixStream;

/// The program under test. A cross-build runs in another place than where it was built, so
/// `just windows test` names the program.
pub fn tyttyy_exe() -> PathBuf {
    std::env::var_os("TYTTYY_TEST_EXE")
        .map_or_else(|| env!("CARGO_BIN_EXE_tyttyy").into(), PathBuf::from)
}

pub struct Client {
    pub writer: UnixStream,
    replies: mpsc::Receiver<(u64, HolderReply)>,
    last_id: u64,
    /// The output so far, as text.
    pub seen: String,
}

impl Client {
    pub fn connect(socket: &Path) -> Self {
        let (stream, ..) = holder::connect_holder(socket).expect("connect");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let (sender, replies) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(Some(frame)) = read_frame(&mut reader) {
                if let Ok(Some(reply)) = HolderReply::decode(frame.tag, &frame.body)
                    && sender.send((frame.req_id, reply)).is_err()
                {
                    break;
                }
            }
        });
        Self {
            writer: stream,
            replies,
            last_id: 0,
            seen: String::new(),
        }
    }

    pub fn send(&mut self, request: HolderRequest) {
        let (tag, body) = request.encode();
        self.last_id += 1;
        let id = self.last_id;
        write_frame(&mut self.writer, tag, id, &body).expect("send");
        self.writer.flush().expect("flush");
    }

    /// Sends `request` and gives the reply to it.
    pub fn call(&mut self, request: HolderRequest) -> HolderReply {
        self.send(request);
        loop {
            let (id, reply) = self
                .replies
                .recv_timeout(Duration::from_secs(60))
                .expect("reply");
            if id == self.last_id {
                return reply;
            }
        }
    }

    pub fn until<T>(
        &mut self,
        what: &str,
        mut found: impl FnMut(&mut Self, HolderReply) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (_, reply) = self
                .replies
                .recv_timeout(left)
                .unwrap_or_else(|err| panic!("no {what} ({err}): {:?}", self.seen));
            if let Some(value) = found(self, reply) {
                return value;
            }
        }
    }

    pub fn attach(&mut self) {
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

    pub fn expect(&mut self, wanted: &str) {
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

    pub fn type_line(&mut self, seq: u64, line: &str) {
        self.send(HolderRequest::Input {
            seq,
            data: format!("{line}\r").into_bytes(),
        });
    }
}

/// Makes a holder forget its program, which has ended, and waits for the end of the holder.
pub fn end(mut client: Client, socket: &Path) {
    // Windows can drop a request that the holder has not read when the connection closes, so
    // wait for the reply.
    let reply = client.call(HolderRequest::Forget);
    assert!(matches!(reply, HolderReply::Ok), "{reply:?}");
    // A holder stays as long as it has a client.
    client
        .writer
        .shutdown(std::net::Shutdown::Both)
        .expect("close");
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(10);
    while socket.symlink_metadata().is_ok() {
        assert!(Instant::now() < deadline, "the holder did not end");
        thread::sleep(Duration::from_millis(50));
    }
}
