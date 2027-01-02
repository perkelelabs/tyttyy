//! Sessions in the ConPTY of the package, and in that of Windows when the package is not
//! complete. Each test has a copy of `tyttyy.exe` in a folder of its own.
#![cfg(windows)]

#[allow(dead_code)]
mod windows_client;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::thread;
use std::time::{Duration, Instant};

use tyttyy::holder;
use tyttyy::proto::{HolderReply, HolderRequest, PtySize, SessionEvent, SessionLifecycle};
use tyttyy::vt::HolderVt;
use windows_client::{Client, end, tyttyy_exe};
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleScreenBufferInfo, GetNumberOfConsoleInputEvents,
    GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    SetConsoleMode, SetConsoleOutputCP,
};

const ALL: &[&str] = &["conpty.dll", "OpenConsole.exe"];
const ONLY_DLL: &[&str] = &["conpty.dll"];
const NONE: &[&str] = &[];

/// The test that measures a time runs alone, and the other ones at the same time.
static LOAD: RwLock<()> = RwLock::new(());

const FAMILY: &str = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
const FLAG: &str = "\u{1f1eb}\u{1f1ee}";
const SIXEL: &str = "\x1bPq#0;2;0;0;0#0~~@@vv@@~~@@~~$#1;2;100;0;0#1??}}GG}}??}}??-\x1b\\";
const KITTY: &str = "\x1b_Ga=T,f=24,s=1,v=1;/wAA\x1b\\";

/// A copy of the program with `files` of the package, and a state directory.
struct Place {
    dir: PathBuf,
}

impl Place {
    fn new(name: &str, files: &[&str]) -> Self {
        // Short: the path of a socket has a limit of 108 bytes.
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let version = include_str!("../third_party/conpty/package")
            .lines()
            .find_map(|line| line.strip_prefix("version="))
            .expect("version");
        let folder = Path::new("tyttyy-conpty").join(version);
        let from = tyttyy_exe();
        let source = from.with_file_name("").join(&folder);
        assert!(
            source.join("conpty.dll").is_file(),
            "{} has no package: run scripts/fetch-conpty.sh",
            source.display()
        );
        let target = dir.join("bin").join(&folder);
        std::fs::create_dir_all(&target).expect("bin");
        std::fs::create_dir_all(dir.join("state/sessions")).expect("state");
        std::fs::copy(&from, dir.join("bin/tyttyy.exe")).expect("copy the program");
        for file in files {
            std::fs::copy(source.join(file), target.join(file)).expect("copy the package");
        }
        Self { dir }
    }

    fn state(&self) -> PathBuf {
        self.dir.join("state")
    }

    /// Starts a session with [`program`] in the mode `mode`.
    fn start(&self, id: &str, mode: &str) -> PathBuf {
        let program = std::env::current_exe().expect("test program");
        let args: Vec<String> = [
            "__holder",
            "--id",
            id,
            "--state-dir",
            self.state().to_str().expect("path"),
            "--rows",
            "24",
            "--cols",
            "80",
            "--env",
            &format!("TYTTYY_TEST_PROGRAM={mode}"),
            "--",
            program.to_str().expect("path"),
            "--ignored",
            "--exact",
            "program",
            "--nocapture",
        ]
        .map(String::from)
        .to_vec();
        let exe = self.dir.join("bin/tyttyy.exe");
        holder::spawn_detached_holder(&exe, &args, &self.log()).expect("holder");
        tyttyy::paths::socket_path(&self.state(), id)
    }

    fn log(&self) -> PathBuf {
        self.state().join("holder.log")
    }

    fn open(&self, id: &str, mode: &str) -> (Client, PathBuf) {
        let socket = self.start(id, mode);
        let mut client = Client::connect(&socket);
        client.attach();
        (client, socket)
    }

    /// Ends the session of `client`. Then no program of this folder may run: Windows does
    /// not delete a program that does.
    fn end(self, client: Client, socket: &Path) {
        self.forget(client, socket);
        self.remove();
    }

    fn forget(&self, mut client: Client, socket: &Path) {
        // A holder does not forget a program that runs.
        client.call(HolderRequest::Kill { signal: 15 });
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(
            holder::query_holder_info(socket).expect("info").state,
            SessionLifecycle::Running
        ) {
            assert!(Instant::now() < deadline, "the program did not end");
            thread::sleep(Duration::from_millis(50));
        }
        end(client, socket);
    }

    fn remove(self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Err(err) = std::fs::remove_dir_all(&self.dir) {
            assert!(
                Instant::now() < deadline,
                "{}: a program still runs: {err}",
                self.dir.display()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn exited(client: &mut Client) -> Option<i32> {
    client.until("Exited", |client, reply| match reply {
        HolderReply::Event(SessionEvent::Exited { status, .. }) => Some(status.code),
        HolderReply::Output { data, .. } => {
            client.seen.push_str(&String::from_utf8_lossy(&data));
            None
        }
        _ => None,
    })
}

fn write(text: &str) {
    let mut out = std::io::stdout();
    out.write_all(text.as_bytes()).expect("write");
    out.flush().expect("flush");
}

fn screen() -> CONSOLE_SCREEN_BUFFER_INFO {
    // SAFETY: a struct of numbers, and a valid out pointer.
    unsafe {
        let mut info = std::mem::zeroed();
        assert_ne!(
            GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info),
            0
        );
        info
    }
}

/// The column of the cursor as the console tells it to a program.
fn column() -> i16 {
    screen().dwCursorPosition.X
}

/// Counts the keys that arrive within `time`.
fn keys(time: Duration) -> u32 {
    let deadline = Instant::now() + time;
    let mut keys = 0;
    // SAFETY: the handle of the console and valid out pointers.
    unsafe {
        let input = GetStdHandle(STD_INPUT_HANDLE);
        while Instant::now() < deadline {
            let mut count = 0;
            assert_ne!(GetNumberOfConsoleInputEvents(input, &mut count), 0);
            if count == 0 {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            let mut record: INPUT_RECORD = std::mem::zeroed();
            assert_ne!(ReadConsoleInputW(input, &mut record, 1, &mut count), 0);
            if u32::from(record.EventType) == KEY_EVENT && record.Event.KeyEvent.bKeyDown != 0 {
                keys += 1;
            }
        }
    }
    keys
}

/// Not a test: the program in the sessions of these tests.
#[test]
#[ignore = "the program that the other tests start"]
#[expect(clippy::zombie_processes, reason = "the child must outlive its parent")]
fn program() {
    let Ok(mode) = std::env::var("TYTTYY_TEST_PROGRAM") else {
        return;
    };
    // SAFETY: modes of the console of this program.
    unsafe {
        SetConsoleOutputCP(65001);
        SetConsoleMode(
            GetStdHandle(STD_OUTPUT_HANDLE),
            ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        );
        SetConsoleMode(
            GetStdHandle(STD_INPUT_HANDLE),
            ENABLE_VIRTUAL_TERMINAL_INPUT,
        );
    }
    match mode.as_str() {
        "widths" => {
            write(&format!("\r\n{FAMILY}"));
            let family = column();
            write(&format!("\r\n{FLAG}"));
            let flag = column();
            write(&format!(
                "\r\nfamily={family} flag={flag}.\r\n{FAMILY}{FLAG}\x1b]2;written\x1b\\"
            ));
            thread::sleep(Duration::from_secs(60));
        }
        "images" => {
            write(&format!("{SIXEL}{KITTY}images-end"));
            thread::sleep(Duration::from_secs(60));
        }
        "started" => {
            let state = std::env::var_os("TYTTYY_STATE_DIR").expect("state");
            std::fs::write(Path::new(&state).join("started"), "").expect("started");
            thread::sleep(Duration::from_secs(60));
        }
        "keys" => {
            let keys = keys(Duration::from_secs(2));
            write(&format!("\r\nkeys={keys}."));
            thread::sleep(Duration::from_secs(60));
        }
        "flood" => {
            let line = "x".repeat(78) + "\r\n";
            write(&(line.repeat(1024 * 1024 / line.len()) + "last-line"));
        }
        "size" => {
            write("size-ready");
            let deadline = Instant::now() + Duration::from_secs(30);
            while screen().dwSize.X != 101 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            let size = screen().dwSize;
            write(&format!("\r\nsize={}x{}.", size.X, size.Y));
            thread::sleep(Duration::from_secs(60));
        }
        "parent" => {
            std::process::Command::new(std::env::current_exe().expect("program"))
                .args(["--ignored", "--exact", "program", "--nocapture"])
                .env("TYTTYY_TEST_PROGRAM", "child")
                .spawn()
                .expect("child");
            thread::sleep(Duration::from_millis(500));
            write("parent-ends");
        }
        "child" => {
            write("child-runs");
            thread::sleep(Duration::from_secs(60));
        }
        other => panic!("{other}"),
    }
    std::process::exit(5);
}

#[test]
fn emoji_have_the_width_of_their_cluster() {
    let _load = LOAD.read().unwrap_or_else(|err| err.into_inner());
    let place = Place::new("widths", ALL);
    let (mut client, socket) = place.open("0123456789ab0001", "widths");
    client.expect("family=2 flag=2.");
    client.expect("written");
    // A new client starts with the snapshot, in a terminal that counts code points.
    let mut second = Client::connect(&socket);
    second.attach();
    let size = PtySize {
        rows: 24,
        cols: 80,
        ..PtySize::default()
    };
    let mut vt = HolderVt::new(size).expect("vt");
    vt.feed(second.seen.as_bytes());
    assert_eq!(vt.cursor_pos().0, 4, "{:?}", second.seen);
    drop(second);
    place.end(client, &socket);
}

#[test]
fn images_arrive_unchanged() {
    let _load = LOAD.read().unwrap_or_else(|err| err.into_inner());
    let place = Place::new("images", ALL);
    let socket = place.start("0123456789ab0002", "images");
    // From the first byte, not from a snapshot: that has no images.
    let mut client = Client::connect(&socket);
    client.send(HolderRequest::Attach {
        role: tyttyy::proto::Role::Writer,
        from_offset: 0,
        force_writer: true,
        want_snapshot: false,
        client_key: String::new(),
    });
    client.expect("images-end");
    assert!(client.seen.contains(SIXEL), "{:?}", client.seen);
    assert!(client.seen.contains(KITTY), "{:?}", client.seen);
    place.end(client, &socket);
}

/// The console asks the terminal `ESC[c` at its start. Without a client the holder answers.
#[test]
fn a_session_without_a_client_starts_at_once() {
    let _load = LOAD.write().unwrap_or_else(|err| err.into_inner());
    for (name, files) in [("start", ALL), ("start-w", NONE)] {
        let place = Place::new(name, files);
        let mut times = Vec::new();
        for index in 0..4 {
            let began = Instant::now();
            let socket = place.start(&format!("0123456789ab002{index}"), "started");
            let started = place.state().join("started");
            while !started.exists() {
                assert!(began.elapsed() < Duration::from_secs(20), "no start");
                thread::sleep(Duration::from_millis(5));
            }
            times.push(began.elapsed());
            std::fs::remove_file(started).expect("started");
            place.forget(Client::connect(&socket), &socket);
        }
        place.remove();
        println!("{name}: {times:?}");
        // The first start of new files can wait for an antivirus program.
        let fastest = times[1..].iter().min().expect("time");
        assert!(*fastest < Duration::from_secs(1), "{name}: {times:?}");
    }
}

/// The program must not get the answer to the question of the console as typed keys.
#[test]
fn a_client_that_attaches_during_the_start_types_nothing() {
    let _load = LOAD.read().unwrap_or_else(|err| err.into_inner());
    thread::scope(|scope| {
        for (index, delay) in [0, 0, 5, 10, 20, 40, 80, 160].into_iter().enumerate() {
            scope.spawn(move || {
                let place = Place::new(&format!("keys-{index}"), ALL);
                let socket = place.start(&format!("0123456789ab001{index}"), "keys");
                thread::sleep(Duration::from_millis(delay));
                let mut client = Client::connect(&socket);
                client.attach();
                let mut answers = 0;
                loop {
                    // As a terminal: one answer for each question.
                    while client.seen.matches("\x1b[c").count() > answers {
                        answers += 1;
                        client.send(HolderRequest::Answer {
                            seq: answers as u64,
                            data: b"\x1b[?62;22c".to_vec(),
                        });
                    }
                    if client.seen.contains("keys=") && client.seen.contains("keys=0.") {
                        break;
                    }
                    assert!(!client.seen.contains("keys=1"), "{:?}", client.seen);
                    client.until("output", |client, reply| match reply {
                        HolderReply::Output { data, .. } => {
                            client.seen.push_str(&String::from_utf8_lossy(&data));
                            Some(())
                        }
                        _ => None,
                    });
                }
                println!("delay {delay} ms: {answers} answers of the client");
                place.end(client, &socket);
            });
        }
    });
}

#[test]
fn the_last_output_comes_before_the_exit() {
    let _load = LOAD.read().unwrap_or_else(|err| err.into_inner());
    for (name, files) in [("flood", ALL), ("flood-w", NONE)] {
        let place = Place::new(name, files);
        for index in 0..5 {
            let (mut client, socket) = place.open(&format!("0123456789ab003{index}"), "flood");
            assert_eq!(exited(&mut client), Some(5));
            assert!(client.seen.contains("last-line"), "{name} {index}");
            place.forget(client, &socket);
        }
        place.remove();
    }
}

#[test]
fn resize_reaches_the_program() {
    let _load = LOAD.read().unwrap_or_else(|err| err.into_inner());
    for (name, files) in [("size", ALL), ("size-w", NONE)] {
        let place = Place::new(name, files);
        let (mut client, socket) = place.open("0123456789ab0005", "size");
        client.expect("size-ready");
        client.send(HolderRequest::Resize {
            seq: 1,
            size: PtySize {
                rows: 31,
                cols: 101,
                ..PtySize::default()
            },
        });
        client.expect("size=101x31.");
        place.end(client, &socket);
    }
}

#[test]
fn kill_and_exit_end_all_programs() {
    let _load = LOAD.read().unwrap_or_else(|err| err.into_inner());
    for (name, files) in [("kill", ALL), ("kill-w", NONE)] {
        let place = Place::new(name, files);
        let (mut client, socket) = place.open("0123456789ab0006", "child");
        client.expect("child-runs");
        let began = Instant::now();
        client.send(HolderRequest::Kill { signal: 15 });
        exited(&mut client);
        println!("{name}: exit {:?} after the kill", began.elapsed());
        assert!(began.elapsed() < Duration::from_millis(500), "{name}");
        place.end(client, &socket);

        // The first program ends and leaves one that it started.
        let place = Place::new(name, files);
        let (mut client, socket) = place.open("0123456789ab0007", "parent");
        client.expect("parent-ends");
        let began = Instant::now();
        assert_eq!(exited(&mut client), Some(5));
        println!("{name}: exit {:?} after the end", began.elapsed());
        assert!(client.seen.contains("child-runs"));
        place.end(client, &socket);

        // A client that does not wait for the exit event, such as the tests of pytty.
        let place = Place::new(name, files);
        let (mut client, socket) = place.open("0123456789ab0009", "child");
        client.expect("child-runs");
        client.call(HolderRequest::Kill { signal: 15 });
        thread::sleep(Duration::from_millis(50));
        end(client, &socket);
        place.remove();
    }
}

#[test]
fn an_incomplete_package_is_not_used() {
    let _load = LOAD.read().unwrap_or_else(|err| err.into_inner());
    for (name, files, missing) in [
        ("none", NONE, "conpty.dll"),
        ("only-dll", ONLY_DLL, "OpenConsole.exe"),
    ] {
        let place = Place::new(name, files);
        let (mut client, socket) = place.open("0123456789ab0008", "child");
        client.expect("child-runs");
        let log = std::fs::read_to_string(place.log()).expect("holder.log");
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("uses the ConPTY of Windows"), "{log}");
        assert!(log.contains(missing), "{log}");
        place.end(client, &socket);
    }
}
