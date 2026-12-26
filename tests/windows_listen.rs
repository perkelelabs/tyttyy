//! `tyttyy listen`: the protocol over TCP, and who does not get in.
#![cfg(windows)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tyttyy::front::FrontClient;
use tyttyy::proto::{ClientReply, ClientRequest, PROTOCOL_MAJOR, PROTOCOL_MINOR};

/// A listener on a free port, with what it wrote to stderr until then.
fn listen(flags: &[&str]) -> (Child, u16) {
    let state = std::env::temp_dir().join(format!("tyttyy-listen-{}", std::process::id()));
    let mut child = Command::new(env!("CARGO_BIN_EXE_tyttyy"))
        .args(["listen", "--port", "0"])
        .args(flags)
        .env("TYTTYY_STATE_DIR", state)
        .stderr(Stdio::piped())
        .spawn()
        .expect("listen");
    let mut lines = BufReader::new(child.stderr.take().expect("stderr")).lines();
    let port = loop {
        let line = lines.next().expect("the listener ended").expect("line");
        if let Some((_, address)) = line.split_once("listening on ") {
            break address.rsplit(':').next().unwrap().parse().expect("port");
        }
    };
    std::thread::spawn(move || {
        lines
            .map_while(Result::ok)
            .for_each(|line| eprintln!("{line}"))
    });
    (child, port)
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
    let (mut listener, port) = listen(&["--no-identity-check"]);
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
    let _ = listener.kill();
    let _ = listener.wait();
}

/// Any program of the machine can write a header that names any device.
#[test]
fn another_program_does_not_get_in() {
    let (mut listener, port) = listen(&[]);
    let mut stream = connect(port);
    let mut header = b"\r\n\r\n\0\r\nQUIT\n".to_vec();
    header.extend([0x21, 0x11, 0, 12]);
    header.extend([100, 64, 0, 1, 127, 0, 0, 1, 0x30, 0x39, 0x23, 0x84]);
    let _ = stream.write_all(&header);
    let mut answer = Vec::new();
    // Closed or reset, and nothing was said.
    let _ = stream.read_to_end(&mut answer);
    assert!(answer.is_empty(), "{answer:?}");
    let _ = listener.kill();
    let _ = listener.wait();
}
