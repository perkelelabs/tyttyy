//! `tyttyy listen`: the protocol over TCP, and who does not get in.
#![cfg(windows)]

#[allow(dead_code)]
mod windows_client;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tyttyy::front::FrontClient;
use tyttyy::proto::{ClientReply, ClientRequest, PROTOCOL_MAJOR, PROTOCOL_MINOR};
use windows_client::tyttyy_exe;

/// A listener on a free port, with what it wrote to stderr until then.
fn listen(flags: &[&str]) -> (Listener, u16) {
    let state = std::env::temp_dir().join(format!("tyttyy-listen-{}", std::process::id()));
    let mut child = Command::new(tyttyy_exe())
        .args(["listen", "--port", "0"])
        .args(flags)
        .env("TYTTYY_STATE_DIR", state)
        .stderr(Stdio::piped())
        .spawn()
        .expect("listen");
    let lines = BufReader::new(child.stderr.take().expect("stderr")).lines();
    let (sender, written) = mpsc::channel();
    std::thread::spawn(move || {
        lines.map_while(Result::ok).for_each(|line| {
            eprintln!("{line}");
            let _ = sender.send(line);
        })
    });
    let listener = Listener(child);
    // It tries again without end while it gets no good answer from Tailscale.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = written.recv_timeout(left).expect("the listener listens");
        if let Some((_, address)) = line.split_once("listening on ") {
            let port = address.rsplit(':').next().unwrap().parse().expect("port");
            return (listener, port);
        }
    }
}

/// Ends with the test, also when the test fails.
struct Listener(Child);

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn connect(port: u16) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("timeout");
    stream
}

#[test]
fn the_protocol_goes_through() {
    let (_listener, port) = listen(&["--no-identity-check"]);
    let stream = connect(port);
    let client = FrontClient::new(
        Box::new(stream.try_clone().expect("clone")),
        Box::new(stream),
    );
    let hello = client
        .call(ClientRequest::Hello {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
        })
        .expect("hello");
    assert!(matches!(hello, ClientReply::Hello { .. }), "{hello:?}");
    let sessions = client.call(ClientRequest::Sessions).expect("sessions");
    assert!(matches!(sessions, ClientReply::Sessions(_)), "{sessions:?}");
}

/// Any program of the machine can write a header that names any device.
#[test]
fn another_program_does_not_get_in() {
    // Without Tailscale there is no identity to ask for. A Tailscale whose answer the
    // listener refuses is an error, and the test fails.
    let programs = std::env::var_os("ProgramFiles").expect("ProgramFiles");
    if !Path::new(&programs)
        .join(r"Tailscale\tailscale.exe")
        .is_file()
    {
        eprintln!("skipped: Tailscale is not installed");
        return;
    }
    let (_listener, port) = listen(&[]);
    let mut stream = connect(port);
    let mut header = b"\r\n\r\n\0\r\nQUIT\n".to_vec();
    header.extend([0x21, 0x11, 0, 12]);
    header.extend([100, 64, 0, 1, 127, 0, 0, 1, 0x30, 0x39, 0x23, 0x84]);
    let _ = stream.write_all(&header);
    let mut answer = Vec::new();
    // Closed or reset, and nothing was said.
    let _ = stream.read_to_end(&mut answer);
    assert!(answer.is_empty(), "{answer:?}");
}
