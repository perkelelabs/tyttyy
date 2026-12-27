//! A real PowerShell in a pseudo console.
#![cfg(windows)]

use std::io::{Read, Write};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tyttyy::conpty;

/// Reads until `wanted` is in the output, or fails after 60 seconds.
fn expect(output: &mpsc::Receiver<Vec<u8>>, seen: &mut Vec<u8>, wanted: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !String::from_utf8_lossy(seen).contains(wanted) {
        let left = deadline.saturating_duration_since(Instant::now());
        match output.recv_timeout(left) {
            Ok(bytes) => seen.extend(bytes),
            Err(err) => panic!("no {wanted:?} ({err}): {:?}", String::from_utf8_lossy(seen)),
        }
    }
}

#[test]
fn shell_takes_input_resizes_and_ends() {
    let env = [("TYTTYY_TEST".to_string(), "from-env".to_string())];
    let mut spawned = conpty::spawn(&[], None, &env, 24, 80).expect("spawn");
    let (sender, output) = mpsc::channel();
    let mut reader = spawned.output;
    let reading = thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(read @ 1..) = reader.read(&mut buffer) {
            let _ = sender.send(buffer[..read].to_vec());
        }
    });

    let mut seen = Vec::new();
    expect(&output, &mut seen, ">");
    spawned.console.resize(30, 100).expect("resize");
    // The sum and the variable are not in the echo of the input.
    spawned
        .input
        .write_all(b"Write-Output \"$(40+2)-$env:TYTTYY_TEST\"\r")
        .expect("write");
    expect(&output, &mut seen, "42-from-env");
    spawned.input.write_all(b"exit 7\r").expect("write");
    assert_eq!(spawned.process.wait().expect("wait"), 7);

    drop(spawned.console);
    reading.join().expect("reader");
}

#[test]
fn batch_files_are_refused() {
    for name in ["x.bat", "x.CMD", "x.cmd. "] {
        assert!(
            conpty::spawn(&[name.to_string()], None, &[], 24, 80).is_err(),
            "{name}"
        );
    }
}
