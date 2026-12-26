//! Several terminals on one session, whose program asks them something: one answer. Also with
//! the holder, the front or the client of an older version, from `TYTTYY_OLD_BINARY`.
#![cfg(unix)]
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::cell::RefCell;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use tyttyy::front;
use tyttyy::proto::{
    ClientReply, ClientRequest, HolderRequest, PROTOCOL_MAJOR, PROTOCOL_MINOR, PtySize, Role,
    UNKNOWN_REQUEST, read_frame, write_frame,
};

const NEW: &str = env!("CARGO_BIN_EXE_tyttyy");
const WAIT: Duration = Duration::from_secs(10);
/// What the program prints to ask.
const QUESTION: &str = "\x1b[6n";

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A state directory whose sessions end with it.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/pta-{}-{n}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    /// What the program of [`Client::spawn`] got so far.
    fn got(&self) -> String {
        std::fs::read_to_string(self.0.join("got")).unwrap_or_default()
    }

    fn wait_for(&self, expected: &str) {
        let end = Instant::now() + WAIT;
        while self.got() != expected {
            assert!(
                Instant::now() < end,
                "got {:?}, not {expected:?}",
                self.got()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        for session in front::list_sessions(&self.0).unwrap_or_default() {
            let path = tyttyy::paths::socket_path(&self.0, &session.id);
            let _ = front::call_holder(&path, HolderRequest::Kill { signal: 9 });
            for _ in 0..100 {
                let _ = front::call_holder(&path, HolderRequest::Forget);
                if !path.exists() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn old_binary() -> Option<PathBuf> {
    let path = std::env::var_os("TYTTYY_OLD_BINARY").map(PathBuf::from);
    if path.is_none() {
        eprintln!("TYTTYY_OLD_BINARY is not set: nothing tested");
    }
    path
}

/// A client with its own `tyttyy serve`.
struct Client {
    process: Child,
    input: Option<ChildStdin>,
    replies: Receiver<(u64, ClientReply)>,
    /// Output that [`Client::wait_for`] did not look at yet.
    seen: RefCell<Vec<u8>>,
    next_id: AtomicU64,
    minor: u16,
}

impl Drop for Client {
    fn drop(&mut self) {
        // A bridge tells its server to end: over UDP that would live on otherwise.
        drop(self.input.take());
        // A server before 1.3 does not end with its input.
        let end = Instant::now() + Duration::from_secs(1);
        while matches!(self.process.try_wait(), Ok(None)) && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Client {
    fn new(binary: &Path, dir: &Dir) -> Self {
        Self::start(Command::new(binary).arg("serve"), dir)
    }

    fn start(command: &mut Command, dir: &Dir) -> Self {
        let mut process = command
            .env("TYTTYY_STATE_DIR", &dir.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(process.stdout.take().unwrap());
        let (tx, replies) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(Some(frame)) = read_frame(&mut output) {
                if let Some(reply) = ClientReply::decode(frame.tag, &frame.body).unwrap()
                    && tx.send((frame.req_id, reply)).is_err()
                {
                    break;
                }
            }
        });
        let mut client = Self {
            input: process.stdin.take(),
            process,
            replies,
            seen: RefCell::default(),
            next_id: AtomicU64::new(1),
            minor: 0,
        };
        let hello = ClientRequest::Hello {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
        };
        match client.call(hello) {
            ClientReply::Hello { minor, .. } => client.minor = minor,
            other => panic!("{other:?}"),
        }
        client
    }

    fn write(&self, id: u64, request: ClientRequest) {
        let (tag, body) = request.encode();
        write_frame(&mut self.input.as_ref().unwrap(), tag, id, &body).unwrap();
    }

    fn next(&self) -> (u64, ClientReply) {
        let (id, reply) = self.replies.recv_timeout(WAIT).unwrap();
        if let ClientReply::Output { data, .. } = &reply {
            self.seen.borrow_mut().extend(data);
        }
        (id, reply)
    }

    fn call(&self, request: ClientRequest) -> ClientReply {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.write(id, request);
        loop {
            let (of, reply) = self.next();
            if of == id {
                return reply;
            }
        }
    }

    /// A program that writes what it gets to a file and asks each time that [`ask`] says so.
    fn spawn(&self, dir: &Dir) -> String {
        let script = format!(
            "cd {}; stty raw -echo; exec 3<&0; cat <&3 >got & echo ready
             while :; do rm ask 2>/dev/null && printf '\\033[6n'; sleep 0.02; done",
            dir.0.display()
        );
        let spawn = ClientRequest::Spawn {
            name: None,
            command: ["/bin/sh", "-c", &script].map(str::to_owned).to_vec(),
            cwd: None,
            env: Vec::new(),
            size: PtySize::default(),
            tags: Vec::new(),
        };
        match self.call(spawn) {
            ClientReply::Spawned(summary) => summary.id,
            other => panic!("{other:?}"),
        }
    }

    /// Its output from the start.
    fn attach(&self, session: &str) {
        let attach = ClientRequest::Attach {
            session: session.to_owned(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: true,
            want_snapshot: false,
            client_key: format!("client-{}", self.process.id()),
        };
        match self.call(attach) {
            ClientReply::Attached { replay, .. } => {
                self.seen.borrow_mut().splice(..0, replay);
            }
            other => panic!("{other:?}"),
        }
        self.wait_for("ready");
    }

    /// Waits for output with `text`, which is then used up.
    fn wait_for(&self, text: &str) {
        loop {
            let mut seen = self.seen.borrow_mut();
            let at = (seen.windows(text.len())).position(|part| part == text.as_bytes());
            if let Some(at) = at {
                seen.drain(..at + text.len());
                return;
            }
            drop(seen);
            self.next();
        }
    }

    fn input(&self, session: &str, seq: u64, text: &str) {
        let (session, data) = (session.to_owned(), text.into());
        let reply = self.call(ClientRequest::Input { session, seq, data });
        assert_eq!(reply, ClientReply::Ok);
    }

    fn answer(&self, session: &str, seq: u64, text: &str) -> ClientReply {
        let (session, data) = (session.to_owned(), text.into());
        self.call(ClientRequest::Answer { session, seq, data })
    }

    /// Sees the question and answers it, as each terminal does.
    fn is_asked(&self, session: &str, seq: u64, text: &str) {
        self.wait_for(QUESTION);
        assert_eq!(self.answer(session, seq, text), ClientReply::Ok);
    }
}

fn ask(dir: &Dir) {
    std::fs::write(dir.0.join("ask"), "").unwrap();
}

#[test]
fn a_program_gets_one_answer_from_the_active_client() {
    let dir = Dir::new();
    let clients: Vec<Client> = (0..3).map(|_| Client::new(Path::new(NEW), &dir)).collect();
    let [a, b, c] = &clients[..] else { panic!() };
    let id = a.spawn(&dir);
    for client in [a, b, c] {
        client.attach(&id);
    }
    // Nobody typed: the first one.
    ask(&dir);
    b.is_asked(&id, 1, "b1.");
    a.is_asked(&id, 1, "a1.");
    c.is_asked(&id, 1, "c1.");
    dir.wait_for("a1.");
    // Typing, then a new size, moves it.
    b.input(&id, 2, "typed.");
    ask(&dir);
    a.is_asked(&id, 2, "a2.");
    b.is_asked(&id, 3, "b2.");
    c.is_asked(&id, 2, "c2.");
    dir.wait_for("a1.typed.b2.");
    let resize = ClientRequest::Resize {
        session: id.clone(),
        seq: 3,
        size: PtySize::default(),
    };
    assert_eq!(c.call(resize), ClientReply::Ok);
    ask(&dir);
    a.is_asked(&id, 3, "a3.");
    b.is_asked(&id, 4, "b3.");
    c.is_asked(&id, 4, "c3.");
    dir.wait_for("a1.typed.b2.c3.");

    // It leaves, or its connection breaks: the one before it takes over, and then the last.
    let detach = ClientRequest::Detach {
        session: id.clone(),
    };
    assert_eq!(c.call(detach), ClientReply::Ok);
    ask(&dir);
    a.is_asked(&id, 4, "a4.");
    b.is_asked(&id, 5, "b4.");
    dir.wait_for("a1.typed.b2.c3.b4.");
    let mut clients = clients;
    drop(clients.remove(1));
    // The holder notices the end of the connection by itself.
    thread::sleep(Duration::from_millis(300));
    ask(&dir);
    clients[0].is_asked(&id, 5, "a5.");
    dir.wait_for("a1.typed.b2.c3.b4.a5.");
    // Each reply came after the holder wrote or dropped the bytes: nothing comes later.
    clients[0].input(&id, 6, "end");
    dir.wait_for("a1.typed.b2.c3.b4.a5.end");
}

/// Without a wait between them, as a pasted text around a question.
#[test]
fn typing_and_answers_stay_in_order() {
    let dir = Dir::new();
    let client = Client::new(Path::new(NEW), &dir);
    let id = client.spawn(&dir);
    client.attach(&id);
    let mut expected = String::new();
    for seq in 1..=400 {
        let (session, text) = (id.clone(), format!("{seq}."));
        let data = text.clone().into_bytes();
        client.write(
            0,
            if seq % 3 == 0 {
                ClientRequest::Answer { session, seq, data }
            } else {
                ClientRequest::Input { session, seq, data }
            },
        );
        expected += &text;
    }
    dir.wait_for(&expected);
    // Sent again after a lost connection: once is enough.
    assert_eq!(client.answer(&id, 399, "again"), ClientReply::Ok);
    client.input(&id, 401, "end");
    dir.wait_for(&(expected + "end"));
}

/// An update replaces the fronts, and leaves the holders: their programs run on and get all
/// answers, as before. New sessions get one, also when the client before it is old.
#[test]
fn old_holders_fronts_and_clients_work() {
    let Some(old) = old_binary() else { return };
    let dir = Dir::new();
    let old_client = Client::new(&old, &dir);
    assert!(old_client.minor < 4);
    let id = old_client.spawn(&dir);
    old_client.attach(&id);
    let clients = [(); 2].map(|()| Client::new(Path::new(NEW), &dir));
    for client in &clients {
        client.attach(&id);
        assert_eq!(client.answer(&id, 1, "x"), ClientReply::Ok);
    }
    old_client.input(&id, 1, "o");
    dir.wait_for("xxo");

    // An old front does not know the request, so its clients send input.
    let dir = Dir::new();
    let old_client = Client::new(&old, &dir);
    let new_client = Client::new(Path::new(NEW), &dir);
    let id = new_client.spawn(&dir);
    new_client.attach(&id);
    old_client.attach(&id);
    assert_eq!(
        old_client.answer(&id, 1, "?"),
        ClientReply::Failed(UNKNOWN_REQUEST.into())
    );
    old_client.input(&id, 1, "old.");
    // That made it the active one, which has answered.
    assert_eq!(new_client.answer(&id, 1, "new."), ClientReply::Ok);
    new_client.input(&id, 2, "end");
    dir.wait_for("old.end");
}

/// `tyttyy <host> serve` between the client and the server.
#[test]
fn answers_go_over_the_bridge() {
    let old = old_binary();
    for server in [Some(PathBuf::from(NEW)), old].into_iter().flatten() {
        for udp in [false, true] {
            let dir = Dir::new();
            let mut command = Command::new(NEW);
            command
                .args((!udp).then_some("--no-udp"))
                .args(["127.0.0.1", "serve"])
                .env("TYTTYY_TRANSPORT", format!("{} serve", server.display()))
                .env("TYTTYY_UDP_HOST", "127.0.0.1");
            let client = Client::start(&mut command, &dir);
            let id = client.spawn(&dir);
            client.attach(&id);
            let mut expected = String::new();
            for seq in 1..=20 {
                let text = format!("{seq}.");
                if seq % 2 == 0 {
                    assert_eq!(client.answer(&id, seq, &text), ClientReply::Ok);
                } else {
                    client.input(&id, seq, &text);
                }
                expected += &text;
            }
            dir.wait_for(&expected);
        }
    }
}
