//! `tyttyy listen` with a Tailscale that is not one, the streams of the client protocol, and
//! the program next to an older version of itself.
#![cfg(unix)]
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tyttyy::agent_log::{AgentLog, Certainty};
use tyttyy::front::{self, FrontClient};
use tyttyy::proto::{
    ClientReply, ClientRequest, HolderRequest, PROTOCOL_MAJOR, PROTOCOL_MINOR, PtySize, Role,
    UNKNOWN_REQUEST,
};

const NEW: &str = env!("CARGO_BIN_EXE_tyttyy");
const OWNER: &str = "me@example.com";

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A state directory whose sessions end with it.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!(
            "/tmp/ptl-{}-{n}",
            tyttyy::paths::generate_session_id()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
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

/// With another process: while this one has the file open for writing, a test at the same time
/// can start a program that inherits it, and then the copy is too busy to run.
fn copy(from: impl AsRef<OsStr>, to: impl AsRef<OsStr>) {
    let status = Command::new("cp").arg(from).arg(to).status().unwrap();
    assert!(status.success());
}

/// Answers like the LocalAPI: 100.64.0.1 and .5 are of the owner, .2 of another user, .3 has tags.
fn fake_tailscaled(dir: &Path, own_tags: &str) -> PathBuf {
    fake_tailscaled_with(dir, own_tags, || {})
}

fn fake_tailscaled_with(
    dir: &Path,
    own_tags: &str,
    on_whois: impl FnOnce() + Send + 'static,
) -> PathBuf {
    let file = dir.join("config/tyttyy/devices");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, "box1\nbox2\nbox3\nbox4\n").unwrap();
    let path = dir.join("tailscaled.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let own_tags = own_tags.to_owned();
    let state = dir.to_path_buf();
    let mut on_whois = Some(on_whois);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            reader.read_line(&mut line).unwrap();
            let mut rest = String::new();
            while reader.read_line(&mut rest).unwrap() > 2 {}
            let last = line.split("addr=100.64.0.").nth(1);
            let last = last.and_then(|rest| rest.split(':').next()).unwrap_or("");
            // The host name is what the device says itself.
            let user = |login: &str, tags: &str| {
                format!(
                    r#"{{"Node":{{"ID":1,"User":42,"Addresses":["100.64.0.{last}/32"],"StableID":"n{last}CNTRL","Name":"box{last}.tail1.ts.net.","Hostinfo":{{"Hostname":"phone"}},"Tags":{tags}}},"UserProfile":{{"ID":42,"LoginName":"{login}"}},"CapMap":null}}"#
                )
            };
            let body = if line.contains("/status?") {
                let owner = if state.join("changed").exists() {
                    "new@example.com"
                } else {
                    OWNER
                };
                // Tailscale before 1.100.0 names no users.
                let users = if state.join("no-users").exists() {
                    "null".to_owned()
                } else {
                    format!(r#"{{"42":{{"ID":42,"LoginName":"{owner}"}}}}"#)
                };
                format!(
                    r#"{{"BackendState":"Running","Self":{{"UserID":42,"Tags":{own_tags},"TailscaleIPs":["100.64.0.5"]}},"User":{users}}}"#
                )
            } else if ["1", "5"].contains(&last) {
                if let Some(check) = on_whois.take() {
                    check();
                }
                user(OWNER, "null")
            } else if last == "6" {
                user(OWNER, "null").replace(":42", ":43")
            } else if line.contains("addr=100.64.0.2:") {
                user("you@example.com", "null")
            } else if line.contains("addr=100.64.0.3:") {
                user(OWNER, r#"["tag:server"]"#)
            } else {
                let _ = stream.write_all(b"HTTP/1.0 404 Not Found\r\n\r\nno match\n");
                continue;
            };
            let _ = write!(stream, "HTTP/1.0 200 OK\r\n\r\n{body}");
        }
    });
    path
}

struct Listener {
    child: Child,
    port: u16,
    log: Arc<Mutex<String>>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if thread::panicking() {
            eprintln!("listener log:\n{}", self.log.lock().unwrap());
        }
    }
}

impl Listener {
    fn start(binary: &Path, dir: &Path, args: &[&str]) -> Self {
        let mut child = Command::new(binary)
            .args(["listen", "--port", "0"])
            .args(args)
            .env("TYTTYY_STATE_DIR", dir)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut errors = BufReader::new(child.stderr.take().unwrap());
        let mut port = None;
        let log = Arc::new(Mutex::new(String::new()));
        let mut line = String::new();
        while port.is_none() && errors.read_line(&mut line).unwrap() > 0 {
            log.lock().unwrap().push_str(&line);
            if let Some((_, address)) = line.trim().split_once("listening on ") {
                port = Some(address.parse::<SocketAddr>().unwrap().port());
            }
            line.clear();
        }
        // Keeps the pipe open for the rest.
        let all = log.clone();
        thread::spawn(move || {
            for line in errors.lines().map_while(Result::ok) {
                let mut log = all.lock().unwrap();
                log.push_str(&line);
                log.push('\n');
            }
        });
        let port = port.expect("the listener did not start");
        Self { child, port, log }
    }

    fn open(dir: &Path) -> Self {
        Self::with_proxy(Path::new(NEW), dir)
    }

    fn with_proxy(binary: &Path, dir: &Path) -> Self {
        let socket = fake_tailscaled(dir, "null");
        Self::start(binary, dir, &["--tailscaled", socket.to_str().unwrap()])
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        stream
    }

    /// A connection of the device 100.64.0.`last`.
    fn device(&self, last: u8) -> TcpStream {
        let mut stream = self.connect();
        stream.write_all(&proxy_header([100, 64, 0, last])).unwrap();
        stream
    }

    fn logs(&self, text: &str) -> bool {
        let until = Instant::now() + Duration::from_secs(5);
        while !self.log.lock().unwrap().contains(text) {
            if Instant::now() > until {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
        true
    }

    fn client(&self) -> Client {
        Client::new(self.device(1))
    }
}

fn proxy_header(from: [u8; 4]) -> Vec<u8> {
    let mut out = b"\r\n\r\n\0\r\nQUIT\n\x21\x11\x00\x0c".to_vec();
    out.extend(from);
    out.extend([100, 64, 0, 9, 0x30, 0x39, 0x23, 0x84]);
    out
}

/// A client that answers pings.
struct Client(FrontClient);

impl Client {
    fn new(stream: TcpStream) -> Self {
        let client = Self(FrontClient::new(
            Box::new(stream.try_clone().unwrap()),
            Box::new(stream),
        ));
        let hello = ClientRequest::Hello {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
        };
        let reply = client
            .0
            .call(hello)
            .expect("connection failed during Hello");
        assert!(matches!(reply, ClientReply::Hello { .. }), "{reply:?}");
        client
    }

    fn next(&self) -> (u64, ClientReply) {
        loop {
            match self.0.recv().unwrap().expect("the connection ended") {
                (_, ClientReply::Ping) => {
                    self.0.send(ClientRequest::Pong).unwrap();
                }
                reply => return reply,
            }
        }
    }

    fn call(&self, request: ClientRequest) -> ClientReply {
        let id = self.0.send(request).unwrap();
        loop {
            let (of, reply) = self.next();
            if of == id {
                return reply;
            }
        }
    }

    fn open_port(&self, stream: u32, window: u32, port: u16) -> ClientReply {
        self.call(ClientRequest::OpenPort {
            stream,
            window,
            port,
        })
    }

    fn give(&self, stream: u32, bytes: u32) {
        let credit = ClientRequest::StreamCredit { stream, bytes };
        self.0.send(credit).unwrap();
    }

    /// The data of a stream until its end or until `most` bytes, with new credit.
    fn read(&self, id: u32, most: usize) -> (Vec<u8>, Option<Option<String>>) {
        let mut all = Vec::new();
        while all.len() < most {
            match self.next().1 {
                ClientReply::StreamData { stream, data } if stream == id => {
                    self.give(id, data.len() as u32);
                    all.extend(data);
                }
                ClientReply::StreamEnd { stream, error } if stream == id => {
                    return (all, Some(error));
                }
                _ => {}
            }
        }
        (all, None)
    }

    fn spawn(&self, script: &str) -> String {
        let spawn = ClientRequest::Spawn {
            name: None,
            command: ["/bin/sh", "-c", script].map(str::to_owned).to_vec(),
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

    fn attach(&self, session: &str) {
        let attach = ClientRequest::Attach {
            session: session.to_owned(),
            role: Role::Writer,
            from_offset: 0,
            force_writer: true,
            want_snapshot: false,
            client_key: "test".into(),
        };
        let reply = self.call(attach);
        assert!(matches!(reply, ClientReply::Attached { .. }), "{reply:?}");
    }

    /// Types a line; the time until the terminal echoes it.
    fn type_line(&self, session: &str, seq: u64, text: &str) -> Duration {
        let started = Instant::now();
        let input = ClientRequest::Input {
            session: session.to_owned(),
            seq,
            data: format!("{text}\n").into_bytes(),
        };
        self.0.send(input).unwrap();
        let mut seen = Vec::new();
        loop {
            match self.next().1 {
                ClientReply::Output { data, .. } => {
                    seen.extend(data);
                    if String::from_utf8_lossy(&seen).contains(text) {
                        return started.elapsed();
                    }
                }
                ClientReply::StreamData { stream, data } => {
                    self.give(stream, data.len() as u32);
                }
                _ => {}
            }
        }
    }
}

/// Whether the server closes without a word.
fn is_refused(mut stream: TcpStream) -> bool {
    match stream.read(&mut [0; 16]) {
        Ok(n) => n == 0,
        Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
    }
}

#[test]
fn only_the_devices_of_the_owner_get_in() {
    let dir = Dir::new();
    let socket = fake_tailscaled(&dir.0, "null");
    let args = ["--tailscaled", socket.to_str().unwrap()];
    let listener = Listener::start(Path::new(NEW), &dir.0, &args);
    for last in [2, 3, 4] {
        let mut stream = listener.connect();
        stream.write_all(&proxy_header([100, 64, 0, last])).unwrap();
        assert!(is_refused(stream), "100.64.0.{last}");
    }
    let mut stream = listener.connect();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    assert!(is_refused(stream), "no header");

    let mut stream = listener.connect();
    let header = proxy_header([100, 64, 0, 1]);
    // In two parts, as a network can bring it.
    stream.write_all(&header[..20]).unwrap();
    thread::sleep(Duration::from_millis(50));
    stream.write_all(&header[20..]).unwrap();
    let client = Client::new(stream);
    let session = client.spawn("cat");
    assert!(matches!(client.call(ClientRequest::Sessions),
        ClientReply::Sessions(list) if list.len() == 1 && list[0].id == session));
}

#[test]
fn a_status_without_users_is_sufficient() {
    let dir = Dir::new();
    std::fs::write(dir.0.join("no-users"), "").unwrap();
    let listener = Listener::open(&dir.0);
    let reply = listener.client().call(ClientRequest::Sessions);
    assert!(matches!(reply, ClientReply::Sessions(_)), "{reply:?}");
    assert!(is_refused(listener.device(2)));
}

#[test]
fn identity_changes_and_equal_names_with_different_ids_are_refused() {
    let dir = Dir::new();
    let listener = Listener::open(&dir.0);
    let status = Command::new(NEW)
        .args([
            "listen",
            "--port",
            "0",
            "--owner",
            "new@example.com",
            "--tailscaled",
        ])
        .arg(dir.0.join("tailscaled.sock"))
        .status()
        .unwrap();
    assert!(!status.success());
    std::fs::write(dir.0.join("config/tyttyy/devices"), "box1\nbox6\n").unwrap();
    assert!(is_refused(listener.device(6)));
    std::fs::write(dir.0.join("changed"), "").unwrap();
    assert!(is_refused(listener.device(1)));
}

#[test]
fn queued_hello_after_fin_is_never_passed_to_a_front() {
    let dir = Dir::new();
    // The LocalAPI may reply only after Hello is queued and the client has
    // sent FIN. Do both inside the first WhoIs, after the initial sender check.
    let (send, receive) = mpsc::channel::<TcpStream>();
    let (done, finished) = mpsc::channel();
    let socket = fake_tailscaled_with(&dir.0, "null", move || {
        let mut stream = receive.recv().unwrap();
        let (tag, body) = ClientRequest::Hello { major: 1, minor: 3 }.encode();
        tyttyy::proto::write_frame(&mut stream, tag, 1, &body).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        done.send(()).unwrap();
    });
    let args = ["--tailscaled", socket.to_str().unwrap()];
    let listener = Listener::start(Path::new(NEW), &dir.0, &args);
    let stream = listener.device(1);
    send.send(stream.try_clone().unwrap()).unwrap();
    assert!(is_refused(stream));
    finished.try_recv().expect("refused before WhoIs and FIN");
    assert!(listener.logs("refused a connection"));
    listener.client();
}

#[test]
fn a_list_lets_in_only_its_devices() {
    let dir = Dir::new();
    let socket = fake_tailscaled(&dir.0, "null");
    let args = ["--tailscaled", socket.to_str().unwrap()];
    // The file at its usual place counts without an option and without a restart.
    std::fs::remove_file(dir.0.join("config/tyttyy/devices")).unwrap();
    let listener = Listener::start(Path::new(NEW), &dir.0, &args);
    assert!(listener.logs("nobody"));
    assert!(listener.logs(dir.0.join("config/tyttyy/devices").to_str().unwrap()));
    assert!(listener.logs("add its Tailscale ID"));
    #[cfg(target_os = "macos")]
    assert!(listener.logs("cannot distinguish connections from other local users"));
    assert!(is_refused(listener.device(5)));
    let file = dir.0.join("config/tyttyy/devices");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    // Neither the name that the device says itself nor a device of another user.
    std::fs::write(&file, "phone\nbox1 # mine\nbox2\nbox3\n").unwrap();
    Client::new(listener.device(1));
    for last in [2, 3, 5] {
        assert!(is_refused(listener.device(last)), "100.64.0.{last}");
    }
    assert!(listener.logs("box5.tail1.ts.net (id n5CNTRL"));
    std::fs::write(&file, "box1\nn5CNTRL\n").unwrap();
    Client::new(listener.device(5));
    std::fs::remove_file(&file).unwrap();
    assert!(is_refused(listener.device(1)), "the list went away");
    drop(listener);

    let other = dir.0.join("other");
    std::fs::write(&other, "box1\n").unwrap();
    let mut args = args.to_vec();
    args.extend(["--device", "n5CNTRL", "--devices", other.to_str().unwrap()]);
    let listener = Listener::start(Path::new(NEW), &dir.0, &args);
    Client::new(listener.device(1));
    Client::new(listener.device(5));
    std::fs::write(&other, "").unwrap();
    assert!(is_refused(listener.device(1)));
    Client::new(listener.device(5));
    let output = Command::new(NEW)
        .args(["listen", "--no-identity-check", "--device", "box1"])
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[test]
fn a_front_checks_the_list_before_serving_queued_requests() {
    let dir = Dir::new();
    let file = dir.0.join("devices");
    std::fs::write(&file, "box1\n").unwrap();
    let output = Command::new(NEW)
        .env("TYTTYY_STATE_DIR", &dir.0)
        .args([
            "serve",
            "--socket",
            "--peer-id",
            "n5CNTRL",
            "--peer-name",
            "box5.tail.",
        ])
        .arg("--devices")
        .arg(&file)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("not in the list"));
}

#[test]
fn a_device_that_leaves_the_list_loses_its_connections() {
    // Drain queued replies. Only EOF and reset count as revocation.
    let assert_closed = |client: &Client, started: Instant| loop {
        assert!(started.elapsed() < Duration::from_secs(10));
        match client.0.recv() {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(err) => {
                assert_eq!(err.kind(), std::io::ErrorKind::ConnectionReset);
                break;
            }
        }
    };
    let dir = Dir::new();
    let socket = fake_tailscaled(&dir.0, "null");
    let args = ["--tailscaled", socket.to_str().unwrap()];
    let file = dir.0.join("config/tyttyy/devices");
    std::fs::write(&file, "box1\nn5CNTRL\n").unwrap();
    let listener = Listener::start(Path::new(NEW), &dir.0, &args);
    let stays = listener.client();
    let client = Client::new(listener.device(5));
    let session = client.spawn("cat");
    client.attach(&session);
    client.type_line(&session, 1, "before");
    // A stream to a port ends with it, and nothing goes on over UDP.
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    assert!(matches!(
        client.open_port(1, 1 << 18, server.local_addr().unwrap().port()),
        ClientReply::Opened { .. }
    ));
    let (port, _) = server.accept().unwrap();
    port.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let udp = client.call(ClientRequest::OpenUdp { bind_ip: None });
    assert!(matches!(udp, ClientReply::Failed(_)), "{udp:?}");

    // The fronts must keep checking even after the listener exits.
    drop(listener);
    let replacement = file.with_extension("new");
    std::fs::write(&replacement, "n1CNTRL\n").unwrap();
    std::fs::rename(replacement, &file).unwrap();
    let started = Instant::now();
    assert!(is_refused(port));
    assert_closed(&client, started);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(matches!(stays.call(ClientRequest::Sessions),
        ClientReply::Sessions(list) if list.len() == 1 && list[0].id == session));
    stays.attach(&session);
    // The clients here have one key, so the numbers go on.
    stays.type_line(&session, 2, "after");

    std::fs::remove_file(&file).unwrap();
    let started = Instant::now();
    assert_closed(&stays, started);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(front::list_sessions(&dir.0).unwrap().len(), 1);
}

#[test]
fn a_full_log_cannot_delay_revocation_of_a_command_line_device() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let dir = Dir::new();
    let file = dir.0.join("custom-list");
    std::fs::write(&file, "").unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let (tcp, _) = listener.accept().unwrap();
    let (mut log, unread) = UnixStream::pair().unwrap();
    log.set_nonblocking(true).unwrap();
    let err = log.write_all(&vec![0; 8 << 20]).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    log.set_nonblocking(false).unwrap();
    let mut child = Command::new(NEW)
        .env("TYTTYY_STATE_DIR", &dir.0)
        .args([
            "serve",
            "--socket",
            "--peer-id",
            "n5CNTRL",
            "--peer-name",
            "box5.tail.",
        ])
        .args(["--device", "box5", "--devices"])
        .arg(&file)
        .stdin(OwnedFd::from(tcp.try_clone().unwrap()))
        .stdout(OwnedFd::from(tcp))
        .stderr(OwnedFd::from(log))
        .spawn()
        .unwrap();
    let peer = Client::new(client.try_clone().unwrap());
    std::fs::remove_file(file).unwrap();
    let closed = is_refused(client);
    drop(unread);
    drop(peer);
    if !closed {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    assert!(closed && status.success());
}

#[test]
fn a_silent_stranger_does_not_stay() {
    let dir = Dir::new();
    let socket = fake_tailscaled(&dir.0, "null");
    let args = ["--tailscaled", socket.to_str().unwrap()];
    let listener = Listener::start(Path::new(NEW), &dir.0, &args);
    let started = Instant::now();
    let mut silent: Vec<TcpStream> = (0..32).map(|_| listener.connect()).collect();
    // The listener accepts in order. The extra connection must close while
    // every earlier one is still waiting for its header.
    let extra = listener.connect();
    let waiting = Instant::now();
    assert!(is_refused(extra), "one more than allowed");
    assert!(waiting.elapsed() < Duration::from_secs(3));
    for (i, stream) in silent.iter().enumerate() {
        stream.set_nonblocking(true).unwrap();
        let result = stream.peek(&mut [0]);
        stream.set_nonblocking(false).unwrap();
        assert!(
            matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "pending connection {i}: {result:?}"
        );
    }
    // Completing a check frees one slot even while that client stays connected.
    let mut listed = silent.pop().unwrap();
    listed.write_all(&proxy_header([100, 64, 0, 1])).unwrap();
    let _admitted = Client::new(listed);
    listener.client();
    // One that sends a byte from time to time has no more time.
    let slow = silent[0].try_clone().unwrap();
    thread::spawn(move || {
        for byte in proxy_header([100, 64, 0, 1]) {
            thread::sleep(Duration::from_millis(400));
            if (&slow).write_all(&[byte]).is_err() {
                return;
            }
        }
    });
    for stream in silent {
        assert!(is_refused(stream));
        assert!(started.elapsed() >= Duration::from_secs(5));
    }
    assert!(started.elapsed() < Duration::from_secs(8));
    let mut stream = listener.connect();
    stream.write_all(&proxy_header([100, 64, 0, 1])).unwrap();
    Client::new(stream);
}

#[test]
fn a_device_with_tags_needs_an_owner() {
    let dir = Dir::new();
    let socket = fake_tailscaled(&dir.0, r#"["tag:server"]"#);
    let socket = socket.to_str().unwrap();
    let output = Command::new(NEW)
        .args(["listen", "--port", "0", "--tailscaled", socket])
        .env("TYTTYY_STATE_DIR", &dir.0)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--owner"));
    let args = ["--tailscaled", socket, "--owner", "you@example.com"];
    let listener = Listener::start(Path::new(NEW), &dir.0, &args);
    let mut stream = listener.connect();
    stream.write_all(&proxy_header([100, 64, 0, 2])).unwrap();
    Client::new(stream);
}

#[test]
fn the_check_cannot_be_left_out_by_accident() {
    let output = Command::new(NEW)
        .args(["listen", "--port", "0", "--address", "0.0.0.0"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    for args in [
        vec!["--owner", ""],
        vec!["--no-identity-check", "--address", "0.0.0.0"],
        vec!["--no-identity-check", "--owner", OWNER],
        vec!["--no-identity-check", "--devices", "devices"],
    ] {
        assert!(
            !Command::new(NEW)
                .args(["listen", "--port", "0"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}

#[test]
fn unchecked_tests_are_local_warn_and_still_refuse_udp() {
    let dir = Dir::new();
    let listener = Listener::start(Path::new(NEW), &dir.0, &["--no-identity-check"]);
    assert!(listener.logs("WARNING: --no-identity-check"));
    assert!(listener.logs("listening on 127.0.0.1:"));
    let client = Client::new(listener.connect());
    assert!(matches!(
        client.call(ClientRequest::Sessions),
        ClientReply::Sessions(_)
    ));
    assert!(matches!(
        client.call(ClientRequest::OpenUdp { bind_ip: None }),
        ClientReply::Failed(_)
    ));
}

#[test]
fn a_failed_writer_shuts_down_the_supplied_connection() {
    let dir = Dir::new();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (socket, _) = listener.accept().unwrap();
    // Keep a descriptor open so that only shutdown can give the client EOF.
    let _keep = socket.try_clone().unwrap();
    let (writer, closed) = std::os::unix::net::UnixStream::pair().unwrap();
    drop(closed);
    let path = dir.0.clone();
    let front = thread::spawn(move || {
        front::serve_stream(path, socket.try_clone().unwrap(), writer, Some(socket))
    });
    let (tag, body) = ClientRequest::Hello { major: 1, minor: 3 }.encode();
    tyttyy::proto::write_frame(&mut client, tag, 1, &body).unwrap();
    assert!(is_refused(client));
    front.join().unwrap().unwrap();
}

#[test]
fn network_requires_one_hello_and_cannot_switch_to_udp() {
    let dir = Dir::new();
    let listener = Listener::open(&dir.0);
    let stream = listener.device(1);
    let client = Client(FrontClient::new(
        Box::new(stream.try_clone().unwrap()),
        Box::new(stream),
    ));
    assert!(matches!(
        client.call(ClientRequest::Sessions),
        ClientReply::Failed(_)
    ));
    hello(&client, 3);
    assert!(matches!(
        client.call(ClientRequest::Hello { major: 1, minor: 0 }),
        ClientReply::Failed(_)
    ));
    assert!(matches!(
        client.call(ClientRequest::OpenUdp { bind_ip: None }),
        ClientReply::Failed(_)
    ));
    let mut large = listener.device(1);
    large.write_all(&(64u32 << 20).to_le_bytes()).unwrap();
    assert!(is_refused(large));
}

#[test]
fn a_client_that_went_away_without_a_word_is_noticed() {
    let dir = Dir::new();
    // A program in between, for the variable that only this test has.
    let program = dir.0.join("quick");
    let script = format!("#!/bin/sh\nTYTTYY_PING_SECS=1 exec {NEW} \"$@\"\n");
    std::fs::write(dir.0.join("script"), script).unwrap();
    copy(dir.0.join("script"), &program);
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let listener = Listener::with_proxy(&program, &dir.0);
    // It reads, but never answers a ping. Then one that does not even say hello.
    for version in [Some((1, 3)), Some((2, 1)), None] {
        let started = Instant::now();
        let stream = listener.device(1);
        let silent = FrontClient::new(Box::new(stream.try_clone().unwrap()), Box::new(stream));
        if let Some((major, minor)) = version {
            let reply = silent.call(ClientRequest::Hello { major, minor }).unwrap();
            if major == 1 {
                assert!(matches!(reply, ClientReply::Hello { .. }), "{reply:?}");
                assert_eq!(silent.recv().unwrap(), Some((0, ClientReply::Ping)));
            } else {
                assert_eq!(reply, ClientReply::Failed("invalid Hello".into()));
            }
        }
        while let Some(frame) = silent.recv().unwrap() {
            assert_eq!(version, Some((1, 3)));
            assert_eq!(frame, (0, ClientReply::Ping));
            assert!(started.elapsed() < Duration::from_secs(8));
        }
        let took = started.elapsed();
        assert!(
            took >= Duration::from_secs(3) && took < Duration::from_secs(8),
            "{version:?} closed after {took:?}"
        );
    }
    // A client that answers stays, and so does one that is too old to be asked.
    let new = listener.client();
    let legacy = [0, 1, 2].map(|minor| {
        let (tag, body) = ClientRequest::Hello { major: 1, minor }.encode();
        let mut old = listener.device(1);
        tyttyy::proto::write_frame(&mut old, tag, 1, &body).unwrap();
        old
    });
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        new.call(ClientRequest::Sessions);
        thread::sleep(Duration::from_millis(100));
    }
    let (tag, body) = ClientRequest::Sessions.encode();
    for mut old in legacy {
        tyttyy::proto::write_frame(&mut old, tag, 2, &body).unwrap();
        let mut old = BufReader::new(old);
        let hello = tyttyy::proto::read_frame(&mut old).unwrap().unwrap();
        let sessions = tyttyy::proto::read_frame(&mut old).unwrap().unwrap();
        assert_eq!((hello.req_id, sessions.req_id), (1, 2), "no ping between");
    }
}

#[test]
fn a_port_goes_both_ways() {
    let dir = Dir::new();
    let listener = Listener::open(&dir.0);
    let client = listener.client();
    // The server gets all until the end of the client, and then answers in reverse.
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = server.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in server.incoming() {
            let mut stream = stream.unwrap();
            let mut got = Vec::new();
            stream.read_to_end(&mut got).unwrap();
            got.reverse();
            stream.write_all(&got).unwrap();
        }
    });
    let sent: Vec<u8> = (0..700_000u32).map(|n| (n % 251) as u8).collect();
    let ClientReply::Opened { window, .. } = client.open_port(5, 1 << 18, port) else {
        panic!("not open");
    };
    let mut credit = window as usize;
    for data in sent.chunks(16 << 10) {
        while credit < data.len() {
            if let ClientReply::StreamCredit { stream: 5, bytes } = client.next().1 {
                credit += bytes as usize;
            }
        }
        credit -= data.len();
        let data = data.to_vec();
        client
            .0
            .send(ClientRequest::StreamData { stream: 5, data })
            .unwrap();
    }
    let end = ClientRequest::StreamEnd {
        stream: 5,
        error: None,
    };
    client.0.send(end).unwrap();
    let (mut got, end) = client.read(5, usize::MAX);
    got.reverse();
    assert_eq!(end, Some(None));
    assert!(got == sent);

    // The number is free again; nothing answers at a port that is not open.
    let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let reply = client.open_port(5, 1 << 18, port);
    assert!(matches!(reply, ClientReply::Failed(_)), "{reply:?}");
}

#[test]
fn an_aborted_stream_closes_the_port() {
    let dir = Dir::new();
    let listener = Listener::open(&dir.0);
    let client = listener.client();
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = server.local_addr().unwrap().port();
    let accept = || {
        let (stream, _) = server.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    };
    client.open_port(1, 1 << 18, port);
    let mut stream = accept();
    let error = Some(String::new());
    client
        .0
        .send(ClientRequest::StreamEnd { stream: 1, error })
        .unwrap();
    assert!(matches!(stream.read(&mut [0]), Ok(0)));
    // The same when the client goes, with data on the way that nobody takes.
    client.open_port(2, 1000, port);
    let mut stream = accept();
    stream.write_all(&[7; 5000]).unwrap();
    assert_eq!(client.read(2, 100).0.len(), 1000);
    drop(client);
    assert!(matches!(stream.read(&mut [0]), Ok(0) | Err(_)));
    let _ = stream.shutdown(Shutdown::Both);
}

/// A network of 2 MB/s between the client and the server.
fn slow_network(port: u16) -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let own = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let (client, _) = listener.accept().unwrap();
        let server = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let (mut up, mut to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
        thread::spawn(move || std::io::copy(&mut up, &mut to));
        let (mut from, mut down) = (server, client);
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            thread::sleep(Duration::from_micros(n as u64 / 2));
            if down.write_all(&buf[..n]).is_err() {
                return;
            }
        }
    });
    own
}

#[test]
fn a_download_does_not_stop_the_typing() {
    let dir = Dir::new();
    let listener = Listener::open(&dir.0);
    let port = slow_network(listener.port);
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream.write_all(&proxy_header([100, 64, 0, 1])).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let client = Client::new(stream);
    let session = client.spawn("stty -echo; cat");
    client.attach(&session);
    thread::sleep(Duration::from_millis(300));
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let from = server.local_addr().unwrap().port();
    thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        while stream.write_all(&[7; 1 << 16]).is_ok() {}
    });
    client.open_port(1, 1 << 18, from);
    client.read(1, 1 << 20);
    for seq in 1..=10 {
        let took = client.type_line(&session, seq, &format!("line-{seq}-"));
        // What was on the way needs 130 ms. The download never ends.
        assert!(took < Duration::from_millis(600), "{took:?}");
    }
}

/// The version that is in use now: a real binary, from the environment.
fn old_binary() -> Option<PathBuf> {
    let path = std::env::var_os("TYTTYY_OLD_BINARY").map(PathBuf::from);
    if path.is_none() {
        eprintln!("TYTTYY_OLD_BINARY is not set: nothing tested");
    }
    path
}

struct Serve(Child, Client);

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(binary: &Path, dir: &Path) -> Serve {
    let mut child = Command::new(binary)
        .arg("serve")
        .env("TYTTYY_STATE_DIR", dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (input, output) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let client = Client(FrontClient::new(Box::new(output), Box::new(input)));
    Serve(child, client)
}

fn hello(client: &Client, minor: u16) -> u16 {
    match client.call(ClientRequest::Hello { major: 1, minor }) {
        ClientReply::Hello { major: 1, minor } => minor,
        other => panic!("{other:?}"),
    }
}

/// The user replaces the binary while many sessions run, and their fronts too.
#[test]
fn sessions_of_an_old_version_live_on_after_an_update() {
    let Some(old) = old_binary() else { return };
    let dir = Dir::new();
    let program = dir.0.join("tyttyy");
    copy(&old, &program);
    let old_front = serve(&program, &dir.0);
    assert_eq!(hello(&old_front.1, 2), 2);
    let sessions: Vec<String> = (0..37)
        .map(|_| {
            old_front
                .1
                .spawn("stty -echo; echo ready; while read -r l; do echo \"$$ $l\"; done")
        })
        .collect();
    for session in &sessions {
        old_front.1.attach(session);
    }
    old_front.1.type_line(&sessions[0], 1, "before");
    let pids = |client: &Client| -> Vec<u32> {
        let pid = |id: &String| match client.call(ClientRequest::ProcessInfo {
            session: id.clone(),
        }) {
            ClientReply::ProcessInfo { child_pid, .. } => child_pid,
            other => panic!("{other:?}"),
        };
        sessions.iter().map(pid).collect()
    };
    let before = pids(&old_front.1);

    // As the install script does it.
    let new = dir.0.join("tyttyy.new");
    copy(NEW, &new);
    std::fs::rename(&new, &program).unwrap();

    let listener = Listener::with_proxy(&program, &dir.0);
    let client = listener.client();
    match client.call(ClientRequest::Sessions) {
        ClientReply::Sessions(list) => assert_eq!(list.len(), sessions.len()),
        other => panic!("{other:?}"),
    }
    assert_eq!(pids(&client), before);
    for (n, session) in sessions.iter().enumerate() {
        client.attach(session);
        client.type_line(session, 100, &format!("after-{n}-"));
    }
    // The old front still works next to the new one.
    old_front.1.type_line(&sessions[5], 200, "old-front");
    // The new front starts sessions of the new version, which an old front can show.
    let session = client.spawn("stty -echo; cat");
    let other_old = serve(&old, &dir.0);
    hello(&other_old.1, 2);
    other_old.1.attach(&session);
    other_old.1.type_line(&session, 1, "old-with-new");
    // Everything goes, only the holders stay.
    drop((client, listener, old_front, other_old));
    let last = serve(&program, &dir.0);
    hello(&last.1, PROTOCOL_MINOR);
    assert_eq!(pids(&last.1), before);
}

#[test]
fn an_old_server_refuses_what_it_does_not_know() {
    let Some(old) = old_binary() else { return };
    let dir = Dir::new();
    let front = serve(&old, &dir.0);
    assert_eq!(hello(&front.1, PROTOCOL_MINOR), 2);
    let unknown = ClientReply::Failed(UNKNOWN_REQUEST.into());
    assert_eq!(front.1.open_port(1, 1000, 1), unknown);
    let session = front.1.spawn("cat");
    front.1.attach(&session);
    front.1.type_line(&session, 1, "works");
}

/// The command line of the old version as the client, and of the new one with an old server,
/// each with and without UDP.
#[test]
fn the_command_line_works_with_the_other_version() {
    let Some(old) = old_binary() else { return };
    let new = PathBuf::from(NEW);
    for (client, server) in [(&old, &new), (&new, &old)] {
        for udp in [true, false] {
            let dir = Dir::new();
            let run = |args: &[&str]| {
                let output = Command::new(client)
                    .args((!udp).then_some("--no-udp"))
                    .arg("127.0.0.1")
                    .args(args)
                    .env("TYTTYY_STATE_DIR", &dir.0)
                    .env("TYTTYY_TRANSPORT", format!("{} serve", server.display()))
                    .env("TYTTYY_UDP_HOST", "127.0.0.1")
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{args:?}: {output:?}");
                String::from_utf8_lossy(&output.stdout).into_owned()
            };
            // By its id: over UDP the client can send the request again, and start two.
            let id = run(&["spawn", "--name", "a", "--", "/bin/cat"]);
            let id = id.trim();
            run(&["send", id, "--enter", "hello-there"]);
            thread::sleep(Duration::from_millis(200));
            assert!(run(&["history", id]).contains("hello-there"));
            assert!(run(&["list", "--json"]).contains("\"a\""));
            run(&["kill", "--forget", id]);
        }
    }
}

/// A listener runs for months: the sessions that it starts after an update are of the new
/// version. When there is no new file, they still start on Linux.
#[test]
fn a_listener_starts_sessions_after_its_file_was_replaced() {
    let dir = Dir::new();
    let program = dir.0.join("tyttyy");
    copy(NEW, &program);
    let listener = Listener::with_proxy(&program, &dir.0);
    let before = listener.client();
    let new = dir.0.join("new");
    copy(NEW, &new);
    std::fs::rename(&new, &program).unwrap();
    // A real file can have Linux's deletion marker in its name.
    std::fs::write(dir.0.join("tyttyy (deleted)"), "unrelated").unwrap();
    before.spawn("cat");
    listener.client().spawn("cat");
    if cfg!(target_os = "linux") {
        std::fs::remove_file(&program).unwrap();
        before.spawn("cat");
        listener.client().spawn("cat");
    }
}

/// A false Claude Code: the file of its process id names the conversation.
const FALSE_CLAUDE: &str = r#"#!/bin/sh
mkdir -p "$HOME/.claude/sessions" "$HOME/.claude/projects/-work"
use() { echo "{\"sessionId\":\"$1\",\"status\":\"idle\"}" > "$HOME/.claude/sessions/$$.json"; }
log() { echo "$HOME/.claude/projects/-work/$1.jsonl"; }
a=01a2a979-287c-70f0-b250-da16011ecc19
b=01a2a978-53b0-7083-9806-d0a2f0d4e834
use $a
echo ready
while read -r word; do
  case $word in
    say) echo one >> "$(log $a)" ;;
    clear) echo new > "$(log $b)"; use $b ;;
    shrink) : > "$(log $b)" ;;
  esac
done
"#;

#[test]
fn a_client_reads_and_follows_the_log_of_the_agent_in_a_session() {
    let dir = Dir::new();
    let home = dir.0.join("home");
    std::fs::create_dir(&home).unwrap();
    let program = dir.0.join("claude");
    let script = dir.0.join("script");
    std::fs::write(&script, FALSE_CLAUDE).unwrap();
    copy(&script, &program);
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let front = serve(Path::new(NEW), &dir.0);
    let client = &front.1;
    let session = client.spawn(&format!(
        "export HOME='{}'; env '{}'; sleep 100",
        home.display(),
        program.display()
    ));
    // `sh -c` has no job control: the leader of the group is the shell, the agent is below it.
    let ask = |known: Option<&AgentLog>, wait_ms: u32| {
        let request = ClientRequest::AgentLog {
            session: session.clone(),
            hint: String::new(),
            file: known.map_or("", |log| &log.file).to_owned(),
            size: known.map_or(0, |log| log.size),
            status: known.map_or("", |log| &log.status).to_owned(),
            wait_ms,
        };
        match client.call(request) {
            ClientReply::AgentLog(log) => log,
            other => panic!("{other:?}"),
        }
    };
    let until = |known: Option<&AgentLog>, wanted: &dyn Fn(&AgentLog) -> bool| {
        for _ in 0..200 {
            let log = ask(known, 0);
            if wanted(&log) {
                return log;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("the log did not come: {:?}", ask(known, 0));
    };
    let read = |log: &AgentLog, id: u32, from: u64, window: u32| {
        let request = ClientRequest::ReadLog {
            stream: id,
            window,
            session: session.clone(),
            file: log.file.clone(),
            from,
            len: 100,
        };
        match client.call(request) {
            ClientReply::Opened { window: 0 } => Ok(client.read(id, usize::MAX)),
            ClientReply::Failed(why) => Err(why),
            other => panic!("{other:?}"),
        }
    };
    let empty = until(None, &|log| log.certainty == Certainty::Empty);
    assert_eq!((empty.agent.as_str(), empty.size), ("claude", 0));
    client.attach(&session);
    client.type_line(&session, 1, "say");
    let first = until(None, &|log| log.size == 4);
    assert_eq!(first.certainty, Certainty::Sure);
    assert_eq!(read(&first, 1, 0, 2), Ok((b"one\n".to_vec(), Some(None))));
    assert_eq!(read(&first, 1, 2, 99), Ok((b"e\n".to_vec(), Some(None))));
    assert_eq!(read(&first, 1, 9, 99), Ok((Vec::new(), Some(None))));

    // A wait ends soon after the log grows, and else at its limit.
    let started = Instant::now();
    assert_eq!(ask(Some(&first), 300), first);
    assert!(started.elapsed() >= Duration::from_millis(300));
    client.type_line(&session, 2, "say");
    let started = Instant::now();
    assert_eq!(ask(Some(&first), 20_000).size, 8);
    assert!(started.elapsed() < Duration::from_secs(5));

    client.type_line(&session, 3, "clear");
    let second = until(None, &|log| log.conversation.starts_with("01a2a978"));
    assert_ne!(first.file, second.file);
    assert!(read(&first, 1, 0, 9).is_err(), "not of the session now");
    assert_eq!(read(&second, 1, 0, 9).unwrap().0, b"new\n");
    client.type_line(&session, 4, "shrink");
    let shrunk = ask(Some(&second), 20_000);
    assert_eq!((shrunk.file, shrunk.size), (second.file, 0));

    let shell = client.spawn("sleep 100");
    let request = ClientRequest::AgentLog {
        session: shell,
        hint: String::new(),
        file: String::new(),
        size: 0,
        status: String::new(),
        wait_ms: 0,
    };
    assert!(matches!(client.call(request),
        ClientReply::AgentLog(log) if log.certainty == Certainty::NoAgent));
}

#[test]
fn a_line_goes_to_the_program_that_names_its_control_socket() {
    use std::io::{BufRead, BufReader, Write};
    let dir = Dir::new();
    let program = dir.0.join("claude");
    let script = dir.0.join("script");
    std::fs::write(&script, FALSE_CLAUDE).unwrap();
    copy(&script, &program);
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let socket = dir.0.join("control");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let answers = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        reader.read_line(&mut line).unwrap();
        stream.write_all(b"{\"is\":1}\nmore\n").unwrap();
        line
    });
    let front = serve(Path::new(NEW), &dir.0);
    let client = &front.1;
    let control = |session: &str| {
        client.call(ClientRequest::Control {
            session: session.to_owned(),
            text: "{\"do\":\n\"state\"}".into(),
        })
    };
    let session = client.spawn(&format!(
        "export HOME='{}' TYTTYY_CONTROL='{}'; '{}'; sleep 100",
        dir.0.display(),
        socket.display(),
        program.display()
    ));
    let answer = (0..200).find_map(|_| match control(&session) {
        ClientReply::Control(text) if text.is_empty() => {
            thread::sleep(Duration::from_millis(50));
            None
        }
        other => Some(other),
    });
    assert!(matches!(answer, Some(ClientReply::Control(text)) if text == "{\"is\":1}"));
    assert_eq!(answers.join().unwrap(), "{\"do\": \"state\"}\n");
    assert!(
        matches!(control(&session), ClientReply::Failed(_)),
        "nobody listens any more"
    );
    let other = client.spawn("sleep 100");
    assert!(matches!(control(&other), ClientReply::Control(text) if text.is_empty()));
}
