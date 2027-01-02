//! The program of a holder and the terminal it runs in: a PTY, or on Windows a pseudo
//! console.

#[cfg(unix)]
pub use unix::Terminal;
#[cfg(windows)]
pub use windows::{Event, Terminal};

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use rustix::process::Pid;

    use crate::proto::{ExitStatus, PtySize};
    use crate::pty::{self, ForegroundInfo};

    pub struct Terminal {
        pub master: OwnedFd,
        pub child: Pid,
        wake: OwnedFd,
    }

    impl Terminal {
        /// The end of the pipe that [`Terminal::wake`] writes to comes back with it.
        pub fn new(master: OwnedFd, child: Pid) -> io::Result<(Self, OwnedFd)> {
            let (wake_rx, wake) = pty::wake_pipe()?;
            Ok((
                Self {
                    master,
                    child,
                    wake,
                },
                wake_rx,
            ))
        }

        /// Makes the reader thread look at the state again.
        pub fn wake(&self) {
            pty::ring_wake(&self.wake);
        }

        pub fn pid(&self) -> u32 {
            self.child.as_raw_pid().unsigned_abs()
        }

        /// Gives up after two seconds, when the program does not read.
        pub fn write(&self, data: &[u8]) {
            let mut remaining = data;
            let deadline = Instant::now() + Duration::from_secs(2);
            while !remaining.is_empty() {
                match rustix::io::write(&self.master, remaining) {
                    Ok(0) => break,
                    Ok(n) => remaining = &remaining[n..],
                    Err(rustix::io::Errno::AGAIN) | Err(rustix::io::Errno::INTR) => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        let mut pfd = libc::pollfd {
                            fd: self.master.as_raw_fd(),
                            events: libc::POLLOUT,
                            revents: 0,
                        };
                        unsafe {
                            libc::poll(&mut pfd, 1, 10);
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        pub fn resize(&self, size: PtySize) -> io::Result<()> {
            pty::resize_pty(&self.master, size)
        }

        pub fn echo_enabled(&self) -> bool {
            pty::echo_enabled(&self.master)
        }

        pub fn foreground_info(&self) -> Option<ForegroundInfo> {
            pty::foreground_info(&self.master)
        }

        pub fn foreground_process(&self) -> Option<String> {
            pty::foreground_process(&self.master)
        }

        pub fn process_cwd(&self, pid: u32) -> Option<PathBuf> {
            pty::process_cwd(pid)
        }

        pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
            pty::try_wait(self.child)
        }

        pub fn kill(&self, signal: i32) -> io::Result<()> {
            pty::kill_process_group(self.child, signal)
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
    use std::thread;

    use parking_lot::Mutex;

    use crate::conpty::{self, Console, Process};
    use crate::proto::{ExitStatus, PtySize};

    /// What the reader thread of a holder waits for.
    pub enum Event {
        Output(Vec<u8>),
        /// The console is closed and all its output is read.
        End,
        Wake,
    }

    /// Not known on Windows yet: a console has no foreground process group.
    pub struct ForegroundInfo {
        pub pid: u32,
        pub name: String,
        pub names: Vec<String>,
    }

    pub struct Terminal {
        console: Mutex<Option<Console>>,
        input: Mutex<File>,
        process: Process,
        events: SyncSender<Event>,
        /// See [`Console::is_package`].
        pub package: bool,
    }

    impl Terminal {
        pub fn spawn(
            command: &[String],
            cwd: Option<&str>,
            env: &[(String, String)],
            size: PtySize,
        ) -> io::Result<(Self, Receiver<Event>)> {
            // Without a folder a session starts at home, not where `tyttyy` was started
            // from: that is System32 for a task at logon.
            let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
            let cwd = cwd.map(Path::new).or(home.as_deref());
            let spawned = conpty::spawn(command, cwd, env, size.rows, size.cols)?;
            // A full channel makes conhost wait, as a full PTY buffer makes a program wait.
            let (events, receiver) = sync_channel(64);
            let sender = events.clone();
            let mut output = spawned.output;
            thread::Builder::new().spawn(move || {
                let mut buf = [0u8; 32 * 1024];
                while let Ok(n @ 1..) = output.read(&mut buf) {
                    if sender.send(Event::Output(buf[..n].to_vec())).is_err() {
                        return;
                    }
                }
                let _ = sender.send(Event::End);
            })?;
            Ok((
                Self {
                    package: spawned.console.is_package(),
                    console: Mutex::new(Some(spawned.console)),
                    input: Mutex::new(spawned.input),
                    process: spawned.process,
                    events,
                },
                receiver,
            ))
        }

        pub fn wake(&self) {
            // A full channel wakes the reader anyway.
            let _ = self.events.try_send(Event::Wake);
        }

        pub fn pid(&self) -> u32 {
            self.process.pid
        }

        pub fn write(&self, data: &[u8]) {
            let _ = self.input.lock().write_all(data);
        }

        pub fn resize(&self, size: PtySize) -> io::Result<()> {
            match &*self.console.lock() {
                Some(console) => console.resize(size.rows, size.cols),
                None => Ok(()),
            }
        }

        /// A console does not tell. False, so that no client shows typed text before the
        /// program does: it could be a password.
        pub fn echo_enabled(&self) -> bool {
            false
        }

        pub fn foreground_info(&self) -> Option<ForegroundInfo> {
            None
        }

        pub fn foreground_process(&self) -> Option<String> {
            None
        }

        pub fn process_cwd(&self, _pid: u32) -> Option<PathBuf> {
            None
        }

        pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
            let code = self.process.try_wait()?;
            Ok(code.map(|code| ExitStatus::code(code.cast_signed())))
        }

        /// Ends the program and, with its console, all programs that it started. Windows
        /// has no signals: each one does this.
        pub fn kill(&self, _signal: i32) -> io::Result<()> {
            let result = self.process.kill();
            self.close();
            result
        }

        /// Closes the console on a thread of its own, because that can wait until the
        /// output is read.
        pub fn close(&self) {
            if let Some(console) = self.console.lock().take() {
                thread::spawn(move || drop(console));
            }
        }
    }
}
