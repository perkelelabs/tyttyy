//! Per-session holder process (`tyttyy __holder`).
//!
//! Owns one PTY master, one child process, one headless `HolderVt`, one `OutputRing`, and
//! one Unix domain socket speaking the small, stable holder protocol.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::paths;
use crate::proto::{
    AdoptRequest, ExitStatus, HolderReply, HolderRequest, PROTOCOL_MAJOR, PROTOCOL_MINOR, PtySize,
    SessionEvent, SessionLifecycle, SessionSummary, UNKNOWN_REQUEST, read_frame,
    recv_frame_with_fd, send_frame_with_fd, write_frame,
};
use crate::pty::{self, SpawnedPty};
use crate::ring::OutputRing;
use crate::scope;
use crate::state::{InputDecision, SessionStateMachine};
use crate::vt::HolderVt;

/// Per-client outbound byte buffer limit before dropping pending `Output` and flagging `Resync`.
const CLIENT_QUEUE_LIMIT: usize = 512 << 10;

/// Adopted PTY configuration passed to `tyttyy __holder --adopt-*`.
#[derive(Clone, Debug)]
pub struct AdoptConfig {
    pub master_fd: RawFd,
    pub child_pid: u32,
    pub seed_fd: Option<RawFd>,
}

/// Arguments passed to `tyttyy __holder`.
#[derive(Clone, Debug)]
pub struct HolderConfig {
    pub id: String,
    pub state_dir: PathBuf,
    pub ready_fd: Option<RawFd>,
    pub name: Option<String>,
    pub cwd: Option<String>,
    pub size: PtySize,
    pub tags: Vec<(String, String)>,
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    pub adopt: Option<AdoptConfig>,
}

struct ClientQueue {
    msgs: VecDeque<(u64, HolderReply, bool)>,
    queued_bytes: usize,
    needs_resync: bool,
    closed: bool,
}

struct ClientHandle {
    attached: AtomicBool,
    subscribed: AtomicBool,
    queue: Mutex<ClientQueue>,
    cv: Condvar,
}

impl ClientHandle {
    fn new() -> Self {
        Self {
            attached: AtomicBool::new(false),
            subscribed: AtomicBool::new(false),
            queue: Mutex::new(ClientQueue {
                msgs: VecDeque::new(),
                queued_bytes: 0,
                needs_resync: false,
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn is_attached(&self) -> bool {
        self.attached.load(Ordering::Relaxed)
    }

    fn is_subscribed(&self) -> bool {
        self.subscribed.load(Ordering::Relaxed)
    }

    fn set_attached(&self, value: bool) {
        self.attached.store(value, Ordering::Relaxed);
    }

    fn set_subscribed(&self, value: bool) {
        self.subscribed.store(value, Ordering::Relaxed);
    }

    fn push_reply(&self, req_id: u64, reply: HolderReply) {
        self.push_reply_with_master(req_id, reply, false);
    }

    fn push_reply_with_master(&self, req_id: u64, reply: HolderReply, attach_master: bool) {
        let mut q = self.queue.lock();
        if q.closed {
            return;
        }
        q.msgs.push_back((req_id, reply, attach_master));
        self.cv.notify_one();
    }

    fn push_output(&self, offset: u64, input_ack: u64, echo_enabled: bool, data: Vec<u8>) -> bool {
        let mut q = self.queue.lock();
        if q.closed {
            return false;
        }
        if q.needs_resync {
            self.cv.notify_one();
            return true;
        }
        if q.queued_bytes.saturating_add(data.len()) > CLIENT_QUEUE_LIMIT {
            // Drop stale Output messages only; keep direct replies and events.
            q.msgs
                .retain(|(id, msg, _)| *id != 0 || !matches!(msg, HolderReply::Output { .. }));
            q.queued_bytes = 0;
            q.needs_resync = true;
            self.cv.notify_one();
            return true;
        }
        q.queued_bytes += data.len();
        q.msgs.push_back((
            0,
            HolderReply::Output {
                offset,
                input_ack,
                echo_enabled,
                data,
            },
            false,
        ));
        self.cv.notify_one();
        false
    }

    fn push_event(&self, event: SessionEvent) {
        let mut q = self.queue.lock();
        if q.closed {
            return;
        }
        q.msgs.push_back((0, HolderReply::Event(event), false));
        self.cv.notify_one();
    }

    fn close(&self) {
        let mut q = self.queue.lock();
        q.closed = true;
        self.cv.notify_all();
    }
}

struct HolderInner {
    vt: HolderVt,
    ring: OutputRing,
    sm: SessionStateMachine,
    size: PtySize,
    clients: HashMap<u64, Arc<ClientHandle>>,
    echo_enabled: bool,
    foreground_process: Option<String>,
    last_fg_poll: Instant,
}

struct HolderShared {
    id: String,
    name: Option<String>,
    command: Vec<String>,
    cwd: Option<String>,
    tags: Vec<(String, String)>,
    created_unix_ms: u64,
    retention: Duration,
    master: OwnedFd,
    child_pid: rustix::process::Pid,
    adopted: bool,
    reader_pause: Mutex<ReaderPause>,
    reader_cv: Condvar,
    wake_tx: OwnedFd,
    shutdown: AtomicBool,
    next_client_id: AtomicU64,
    inner: Mutex<HolderInner>,
}

#[derive(Default)]
struct ReaderPause {
    requester: Option<u64>,
    paused: bool,
}

impl HolderShared {
    // Keep ownership of the PTY until the whole handoff reply is on the socket.
    fn pause_for_handoff(&self) -> bool {
        let mut pause = self.reader_pause.lock();
        while pause.requester.is_some() && !self.shutdown.load(Ordering::Relaxed) {
            pause.paused = true;
            self.reader_cv.notify_all();
            self.reader_cv.wait(&mut pause);
        }
        pause.paused = false;
        self.shutdown.load(Ordering::Relaxed)
    }

    fn summary(&self, inner: &HolderInner) -> SessionSummary {
        let attached = inner.sm.attached();
        SessionSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            size: inner.size,
            tags: self.tags.clone(),
            created_unix_ms: self.created_unix_ms,
            state: inner.sm.lifecycle(),
            has_writer: !attached.writers.is_empty(),
            viewer_count: attached.viewers.len() as u32,
            status: inner.vt.status().cloned(),
            offset: inner.ring.end_offset(),
            title: inner.vt.title(),
            foreground_process: inner.foreground_process.clone(),
            echo_enabled: inner.echo_enabled,
        }
    }

    fn broadcast_event(&self, inner: &HolderInner, event: SessionEvent) {
        for client in inner.clients.values() {
            if client.is_subscribed() {
                client.push_event(event.clone());
            }
        }
    }

    fn broadcast_echo_ack(&self, inner: &HolderInner, input_ack: u64, echo_enabled: bool) {
        for client in inner.clients.values() {
            if client.is_attached() {
                client.push_reply(
                    0,
                    HolderReply::EchoAck {
                        input_ack,
                        echo_enabled,
                    },
                );
            }
        }
    }

    fn write_pty(&self, data: &[u8]) {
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
}

/// Entrypoint for `tyttyy __holder`.
pub fn run_holder(cfg: HolderConfig) -> io::Result<()> {
    // Ensure the inherited ready pipe is never leaked to busctl or the PTY child.
    if let Some(fd) = cfg.ready_fd {
        let _ = rustix::io::fcntl_setfd(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) },
            rustix::io::FdFlags::CLOEXEC,
        );
    }

    // Ignore SIGHUP so closing the launcher never kills the holder.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }

    let sessions_dir = match paths::ensure_state_dirs(&cfg.state_dir) {
        Ok(d) => d,
        Err(err) => {
            if let Some(fd) = cfg.ready_fd {
                pty::notify_ready(fd, &format!("state dir: {err}"));
            }
            return Err(err);
        }
    };
    let sock_path = sessions_dir.join(format!("{}.sock", cfg.id));
    let tmp_sock_path = sessions_dir.join(format!("{}.tmp", cfg.id));
    // Never replace a live or concurrently starting holder, even on an ID collision.
    if sock_path.try_exists()? {
        let err = io::Error::new(io::ErrorKind::AlreadyExists, "session ID already in use");
        if let Some(fd) = cfg.ready_fd {
            pty::notify_ready(fd, &err.to_string());
        }
        return Err(err);
    }

    let listener = match UnixListener::bind(&tmp_sock_path) {
        Ok(l) => l,
        Err(err) => {
            if let Some(fd) = cfg.ready_fd {
                pty::notify_ready(fd, &format!("bind: {err}"));
            }
            return Err(err);
        }
    };
    if let Err(err) = paths::set_private_socket(&tmp_sock_path) {
        let _ = std::fs::remove_file(&tmp_sock_path);
        if let Some(fd) = cfg.ready_fd {
            pty::notify_ready(fd, &format!("chmod: {err}"));
        }
        return Err(err);
    }
    if let Err(err) = listener.set_nonblocking(true) {
        let _ = std::fs::remove_file(&tmp_sock_path);
        if let Some(fd) = cfg.ready_fd {
            pty::notify_ready(fd, &format!("nonblock: {err}"));
        }
        return Err(err);
    }

    scope::enter_holder_scope(&cfg.id);

    let (spawned, adopted, seed) = if let Some(adopt) = cfg.adopt {
        if adopt.master_fd <= 2 {
            let _ = std::fs::remove_file(&tmp_sock_path);
            let err = io::Error::other(format!("invalid adopt master fd {}", adopt.master_fd));
            if let Some(fd) = cfg.ready_fd {
                pty::notify_ready(fd, &format!("adopt: {err}"));
            }
            return Err(err);
        }
        let master = unsafe { OwnedFd::from_raw_fd(adopt.master_fd) };
        if let Err(err) = rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC) {
            let _ = std::fs::remove_file(&tmp_sock_path);
            if let Some(fd) = cfg.ready_fd {
                pty::notify_ready(fd, &format!("adopt cloexec: {err}"));
            }
            return Err(err.into());
        }
        if !pty::is_tty(&master) {
            let _ = std::fs::remove_file(&tmp_sock_path);
            let err = io::Error::other("adopted descriptor is not a terminal");
            if let Some(fd) = cfg.ready_fd {
                pty::notify_ready(fd, &format!("adopt: {err}"));
            }
            return Err(err);
        }
        if let Err(err) = pty::set_nonblocking(&master) {
            let _ = std::fs::remove_file(&tmp_sock_path);
            if let Some(fd) = cfg.ready_fd {
                pty::notify_ready(fd, &format!("adopt nonblock: {err}"));
            }
            return Err(err);
        }
        let Some(pid) = i32::try_from(adopt.child_pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        else {
            let _ = std::fs::remove_file(&tmp_sock_path);
            let err = io::Error::other(format!("invalid adopt pid {}", adopt.child_pid));
            if let Some(fd) = cfg.ready_fd {
                pty::notify_ready(fd, &format!("adopt: {err}"));
            }
            return Err(err);
        };
        let mut seed_bytes = Vec::new();
        if let Some(sfd) = adopt.seed_fd {
            let mut f = unsafe { std::fs::File::from_raw_fd(sfd) };
            let _ = rustix::io::fcntl_setfd(f.as_fd(), rustix::io::FdFlags::CLOEXEC);
            let _ = f.seek(SeekFrom::Start(0));
            if let Err(err) = f.read_to_end(&mut seed_bytes) {
                let _ = std::fs::remove_file(&tmp_sock_path);
                if let Some(fd) = cfg.ready_fd {
                    pty::notify_ready(fd, &format!("adopt seed: {err}"));
                }
                return Err(err);
            }
        }
        let cmd = if cfg.command.is_empty() {
            vec!["sh".to_owned()]
        } else {
            cfg.command.clone()
        };
        (
            SpawnedPty {
                master,
                pid,
                command: cmd,
            },
            true,
            seed_bytes,
        )
    } else {
        let mut env = cfg.env.clone();
        env.push(("TYTTYY_SESSION".to_owned(), cfg.id.clone()));
        env.push((
            "TYTTYY_STATE_DIR".to_owned(),
            cfg.state_dir.to_string_lossy().into_owned(),
        ));
        let s = match pty::spawn_pty(&cfg.command, cfg.cwd.as_deref(), &env, cfg.size) {
            Ok(s) => s,
            Err(err) => {
                let _ = std::fs::remove_file(&tmp_sock_path);
                if let Some(fd) = cfg.ready_fd {
                    pty::notify_ready(fd, &format!("spawn: {err}"));
                }
                return Err(err);
            }
        };
        (s, false, Vec::new())
    };

    let init_size = if adopted && (cfg.size.rows == 0 || cfg.size.cols == 0) {
        pty::query_winsize(&spawned.master).unwrap_or_default()
    } else {
        cfg.size
    };

    let mut vt = match HolderVt::new(init_size) {
        Ok(v) => v,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_sock_path);
            if let Some(fd) = cfg.ready_fd {
                pty::notify_ready(fd, &err);
            }
            return Err(io::Error::other(err));
        }
    };
    let mut ring = OutputRing::new(paths::ring_bytes());
    if !seed.is_empty() {
        let _ = vt.feed(&seed);
        ring.push(&seed);
    }

    let (wake_rx, wake_tx) = match pty::wake_pipe() {
        Ok(pair) => pair,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_sock_path);
            if let Some(fd) = cfg.ready_fd {
                pty::notify_ready(fd, &format!("wake pipe: {err}"));
            }
            return Err(err);
        }
    };
    let echo = pty::echo_enabled(&spawned.master);
    let fg = pty::foreground_process(&spawned.master);

    let shared = Arc::new(HolderShared {
        id: cfg.id,
        name: cfg.name,
        command: spawned.command,
        cwd: cfg.cwd,
        tags: cfg.tags,
        created_unix_ms: paths::now_unix_ms(),
        retention: Duration::from_secs(paths::retention_secs()),
        master: spawned.master,
        child_pid: spawned.pid,
        adopted,
        reader_pause: Mutex::new(ReaderPause::default()),
        reader_cv: Condvar::new(),
        wake_tx,
        shutdown: AtomicBool::new(false),
        next_client_id: AtomicU64::new(1),
        inner: Mutex::new(HolderInner {
            vt,
            ring,
            sm: SessionStateMachine::new(),
            size: init_size,
            clients: HashMap::new(),
            echo_enabled: echo,
            foreground_process: fg,
            last_fg_poll: Instant::now(),
        }),
    });

    // Atomically publish the already-listening 0600 socket so watchers never see
    // a newly created `.sock` before `listen()` and permissions are ready.
    if let Err(err) = std::fs::hard_link(&tmp_sock_path, &sock_path) {
        let _ = std::fs::remove_file(&tmp_sock_path);
        if let Some(fd) = cfg.ready_fd {
            pty::notify_ready(fd, &format!("publish socket: {err}"));
        }
        return Err(err);
    }

    let _ = std::fs::remove_file(&tmp_sock_path);
    let reader_shared = shared.clone();
    let reader_handle =
        match thread::Builder::new().spawn(move || pty_reader_loop(reader_shared, wake_rx)) {
            Ok(handle) => handle,
            Err(err) => {
                let _ = std::fs::remove_file(&sock_path);
                if let Some(fd) = cfg.ready_fd {
                    pty::notify_ready(fd, &format!("PTY reader: {err}"));
                }
                return Err(err);
            }
        };
    if let Some(fd) = cfg.ready_fd {
        pty::notify_ready(fd, "ok");
    }

    accept_loop(shared.clone(), listener);
    let _ = reader_handle.join();
    let _ = std::fs::remove_file(&sock_path);
    Ok(())
}

fn pty_reader_loop(shared: Arc<HolderShared>, wake_rx: OwnedFd) {
    let mut buf = [0u8; 32 * 1024];
    let mut pty_open = true;

    loop {
        if shared.pause_for_handoff() {
            break;
        }

        let now = Instant::now();
        let timeout_ms = {
            let mut inner = shared.inner.lock();
            if let Some(seq) = inner.sm.poll_echo_ack(now) {
                let echo = inner.echo_enabled;
                shared.broadcast_echo_ack(&inner, seq, echo);
            }
            if !pty_open && inner.sm.should_exit(now, shared.retention) {
                shared.shutdown.store(true, Ordering::Relaxed);
                break;
            }
            // Refresh foreground process periodically while running.
            if pty_open
                && now.saturating_duration_since(inner.last_fg_poll) >= Duration::from_secs(2)
            {
                inner.last_fg_poll = now;
                inner.foreground_process = pty::foreground_process(&shared.master);
            }
            match inner.sm.next_echo_deadline(now) {
                Some(d) => d.as_millis().clamp(1, 200) as i32,
                None if pty_open => 100,
                None => 200,
            }
        };

        let mut pfds = [
            libc::pollfd {
                fd: if pty_open {
                    shared.master.as_raw_fd()
                } else {
                    -1
                },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_rx.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            continue;
        }

        if pfds[1].revents != 0 {
            pty::drain_wake(&wake_rx);
            if shared.pause_for_handoff() {
                return;
            }
        }

        if pty_open && (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            loop {
                match rustix::io::read(&shared.master, &mut buf) {
                    Ok(0) => {
                        pty_open = false;
                        break;
                    }
                    Ok(n) => {
                        let chunk = &buf[..n];
                        let echo = pty::echo_enabled(&shared.master);
                        let replies_to_send = {
                            let mut inner = shared.inner.lock();
                            let outcome = inner.vt.feed(chunk);
                            inner.ring.push(chunk);
                            inner.echo_enabled = echo;
                            let offset = inner.ring.end_offset();
                            let input_ack = inner.sm.last_input_ack();

                            if outcome.status_changed {
                                shared.broadcast_event(
                                    &inner,
                                    SessionEvent::StatusChanged {
                                        session: shared.id.clone(),
                                        status: outcome.status,
                                    },
                                );
                            }

                            let client_ids: Vec<(u64, Arc<ClientHandle>)> = inner
                                .clients
                                .iter()
                                .filter(|(_, c)| c.is_attached())
                                .map(|(&id, c)| (id, c.clone()))
                                .collect();
                            for (cid, handle) in client_ids {
                                let overflowed =
                                    handle.push_output(offset, input_ack, echo, chunk.to_vec());
                                if overflowed {
                                    inner.sm.mark_needs_resync(cid);
                                }
                            }

                            // Only answer VT queries when no writer is attached, avoiding
                            // duplicate replies while preventing detached programs from hanging.
                            if !inner.sm.has_writer() && !outcome.replies.is_empty() {
                                Some(outcome.replies)
                            } else {
                                None
                            }
                        };
                        if let Some(replies) = replies_to_send {
                            shared.write_pty(&replies);
                        }
                    }
                    Err(rustix::io::Errno::AGAIN) => break,
                    Err(rustix::io::Errno::INTR) => continue,
                    // Linux returns EIO when the PTY slave closes.
                    Err(rustix::io::Errno::IO) => {
                        pty_open = false;
                        break;
                    }
                    Err(_) => {
                        pty_open = false;
                        break;
                    }
                }
            }
        }

        // Check if child exited (whether or not PTY reported EOF yet).
        // Adopted holders are not the child's parent, so `waitpid` would return `ECHILD`
        // immediately; detect exit solely from PTY slave EOF/EIO in that case.
        if shared.adopted {
            if !pty_open {
                record_exit(
                    &shared,
                    ExitStatus {
                        code: None,
                        signal: None,
                    },
                );
            }
        } else if let Ok(Some(status)) = pty::try_wait(shared.child_pid) {
            record_exit(&shared, status);
            if !pty_open {
                let inner = shared.inner.lock();
                if inner.sm.should_exit(Instant::now(), shared.retention) {
                    shared.shutdown.store(true, Ordering::Relaxed);
                    break;
                }
            }
        } else if !pty_open {
            // Brief grace wait to reap child status after slave EOF.
            let deadline = Instant::now() + Duration::from_millis(500);
            let status = loop {
                if let Ok(Some(st)) = pty::try_wait(shared.child_pid) {
                    break st;
                }
                if Instant::now() >= deadline {
                    break ExitStatus::code(-1);
                }
                thread::sleep(Duration::from_millis(10));
            };
            record_exit(&shared, status);
        }
    }
}

fn record_exit(shared: &HolderShared, status: ExitStatus) {
    let mut inner = shared.inner.lock();
    if inner.sm.mark_exited(status, Instant::now()) {
        let ev = SessionEvent::Exited {
            session: shared.id.clone(),
            status,
        };
        for client in inner.clients.values() {
            if client.is_subscribed() || client.is_attached() {
                client.push_event(ev.clone());
            }
        }
    }
}

fn accept_loop(shared: Arc<HolderShared>, listener: UnixListener) {
    while !shared.shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if paths::check_peer_uid(&stream).is_err() {
                    continue;
                }
                if stream.set_nonblocking(false).is_err()
                    || stream.set_write_timeout(Some(HOLDER_TIMEOUT)).is_err()
                {
                    continue;
                }
                let client_id = shared.next_client_id.fetch_add(1, Ordering::Relaxed);
                let handle = Arc::new(ClientHandle::new());
                shared
                    .inner
                    .lock()
                    .clients
                    .insert(client_id, handle.clone());
                let s = shared.clone();
                // Hitting the thread limit must not take the session down with the client.
                if thread::Builder::new()
                    .spawn(move || serve_client(s, client_id, handle, stream))
                    .is_err()
                {
                    shared.inner.lock().clients.remove(&client_id);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                let mut pfd = libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe {
                    libc::poll(&mut pfd, 1, 100);
                }
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn serve_client(
    shared: Arc<HolderShared>,
    client_id: u64,
    handle: Arc<ClientHandle>,
    stream: UnixStream,
) {
    let Ok(write_stream) = stream.try_clone() else {
        cleanup_client(&shared, client_id, &handle);
        return;
    };

    let writer_shared = shared.clone();
    let writer_handle = handle.clone();
    let Ok(writer_thread) = thread::Builder::new().spawn(move || {
        let mut w = BufWriter::new(write_stream);
        loop {
            let next = {
                let mut q = writer_handle.queue.lock();
                while q.msgs.is_empty() && !q.needs_resync && !q.closed {
                    writer_handle.cv.wait(&mut q);
                }
                if let Some(item) = q.msgs.pop_front() {
                    if let HolderReply::Output { ref data, .. } = item.1 {
                        q.queued_bytes = q.queued_bytes.saturating_sub(data.len());
                    }
                    Some(Ok(item))
                } else if q.needs_resync && !q.closed {
                    q.needs_resync = false;
                    Some(Err(()))
                } else {
                    None
                }
            };

            match next {
                Some(Ok((req_id, reply, attach_master))) => {
                    let (tag, body) = reply.encode();
                    if attach_master {
                        if send_frame_with_fd(
                            w.get_ref(),
                            tag,
                            req_id,
                            &body,
                            Some(writer_shared.master.as_fd()),
                        )
                        .is_ok()
                        {
                            let _pause = writer_shared.reader_pause.lock();
                            writer_shared.shutdown.store(true, Ordering::Relaxed);
                            writer_shared.reader_cv.notify_all();
                        }
                        break;
                    } else if write_frame(&mut w, tag, req_id, &body).is_err() {
                        break;
                    }
                }
                Some(Err(())) => {
                    let resync = {
                        let mut inner = writer_shared.inner.lock();
                        let offset = inner.ring.end_offset();
                        let snapshot = inner.vt.snapshot_vt();
                        let echo_enabled = inner.echo_enabled;
                        let size = inner.size;
                        inner.sm.clear_resync(client_id, offset);
                        HolderReply::Resync {
                            offset,
                            snapshot,
                            echo_enabled,
                            size,
                        }
                    };
                    let (tag, body) = resync.encode();
                    if write_frame(&mut w, tag, 0, &body).is_err() {
                        break;
                    }
                }
                None => break,
            }
        }
        // A failed writer must also wake the reader so the client gets detached.
        let _ = w.get_ref().shutdown(std::net::Shutdown::Both);
    }) else {
        cleanup_client(&shared, client_id, &handle);
        return;
    };

    let mut r = BufReader::new(stream);
    while let Ok(Some(frame)) = read_frame(&mut r) {
        let req = match HolderRequest::decode(frame.tag, &frame.body) {
            Ok(Some(req)) => req,
            Ok(None) => {
                handle.push_reply(frame.req_id, HolderReply::Failed(UNKNOWN_REQUEST.into()));
                continue;
            }
            Err(err) => {
                handle.push_reply(frame.req_id, HolderReply::Failed(err.to_string()));
                continue;
            }
        };

        handle_holder_request(&shared, client_id, &handle, frame.req_id, req);
    }

    cleanup_client(&shared, client_id, &handle);
    let _ = writer_thread.join();
    // Also covers a writer that failed on an earlier frame with the handoff still queued.
    let mut pause = shared.reader_pause.lock();
    if pause.requester == Some(client_id) {
        pause.requester = None;
        shared.reader_cv.notify_all();
    }
}

/// Passes input on to the program, if that is the `decision`, and replies.
fn write_input(
    shared: &HolderShared,
    handle: &ClientHandle,
    req_id: u64,
    decision: InputDecision,
    data: &[u8],
) {
    if decision == InputDecision::Accept {
        shared.write_pty(data);
    }
    if matches!(decision, InputDecision::Accept | InputDecision::NotActive) {
        pty::ring_wake(&shared.wake_tx);
    }
    if req_id != 0 {
        handle.push_reply(
            req_id,
            match decision {
                InputDecision::NotWriter => HolderReply::Failed("not the session writer".into()),
                _ => HolderReply::Ok,
            },
        );
    }
}

fn handle_holder_request(
    shared: &HolderShared,
    client_id: u64,
    handle: &Arc<ClientHandle>,
    req_id: u64,
    req: HolderRequest,
) {
    match req {
        HolderRequest::Hello { major, .. } => {
            if major != PROTOCOL_MAJOR {
                handle.push_reply(
                    req_id,
                    HolderReply::Failed(format!(
                        "protocol major mismatch: client {major}, holder {PROTOCOL_MAJOR}"
                    )),
                );
                return;
            }
            handle.push_reply(
                req_id,
                HolderReply::Hello {
                    major: PROTOCOL_MAJOR,
                    minor: PROTOCOL_MINOR,
                    session_id: shared.id.clone(),
                },
            );
        }
        HolderRequest::Info => {
            let mut inner = shared.inner.lock();
            inner.foreground_process = pty::foreground_process(&shared.master);
            let summary = shared.summary(&inner);
            handle.push_reply(req_id, HolderReply::Info(summary));
        }
        HolderRequest::Attach {
            role,
            from_offset,
            force_writer,
            want_snapshot,
            client_key,
        } => {
            let (reply, event, already_exited) = {
                let mut inner = shared.inner.lock();
                let (effective, _demoted, changed) = inner.sm.attach(
                    client_id,
                    role,
                    from_offset,
                    force_writer,
                    Some(client_key).filter(|k| !k.is_empty()),
                );
                let end_offset = inner.ring.end_offset();
                let (snapshot, replay) = if from_offset > 0 {
                    match inner.ring.slice_from(from_offset) {
                        Some(delta) => (None, delta),
                        None => (Some(inner.vt.snapshot_vt()), Vec::new()),
                    }
                } else if want_snapshot {
                    (Some(inner.vt.snapshot_vt()), Vec::new())
                } else {
                    (None, inner.ring.slice_from(0).unwrap_or_default())
                };
                inner.sm.clear_resync(client_id, end_offset);
                let attached = inner.sm.attached();
                let event = changed.then(|| SessionEvent::AttachedChanged {
                    session: shared.id.clone(),
                    has_writer: !attached.writers.is_empty(),
                    viewer_count: attached.viewers.len() as u32,
                });
                let reply = HolderReply::Attached {
                    role: effective,
                    offset: end_offset,
                    snapshot,
                    replay,
                    echo_enabled: inner.echo_enabled,
                    size: inner.size,
                    last_input_ack: inner.sm.last_input_ack(),
                    child_pid: shared.child_pid.as_raw_pid().unsigned_abs(),
                };
                let already_exited = match inner.sm.lifecycle() {
                    SessionLifecycle::Exited(status) => Some(status),
                    SessionLifecycle::Running => None,
                };
                (reply, event, already_exited)
            };
            handle.set_attached(true);
            handle.push_reply(req_id, reply);
            if let Some(status) = already_exited {
                handle.push_event(SessionEvent::Exited {
                    session: shared.id.clone(),
                    status,
                });
            }
            if let Some(ev) = event {
                let inner = shared.inner.lock();
                shared.broadcast_event(&inner, ev);
            }
        }
        HolderRequest::Detach => {
            handle.set_attached(false);
            let event = {
                let mut inner = shared.inner.lock();
                let changed = inner.sm.detach(client_id);
                changed.then(|| {
                    let attached = inner.sm.attached();
                    SessionEvent::AttachedChanged {
                        session: shared.id.clone(),
                        has_writer: !attached.writers.is_empty(),
                        viewer_count: attached.viewers.len() as u32,
                    }
                })
            };
            if let Some(ev) = event {
                let inner = shared.inner.lock();
                shared.broadcast_event(&inner, ev);
            }
            handle.push_reply(req_id, HolderReply::Ok);
            pty::ring_wake(&shared.wake_tx);
        }
        HolderRequest::Input { seq, data } => {
            let decision = {
                let mut inner = shared.inner.lock();
                let d = inner.sm.accept_input(client_id, seq);
                if d == InputDecision::Accept && seq > 0 {
                    inner.sm.note_input_written(seq, Instant::now());
                }
                d
            };
            write_input(shared, handle, req_id, decision, &data);
        }
        HolderRequest::Answer { seq, data } => {
            let decision = {
                let mut inner = shared.inner.lock();
                let d = inner.sm.accept_answer(client_id, seq);
                // The client sends it again until it is acknowledged.
                if matches!(d, InputDecision::Accept | InputDecision::NotActive) {
                    inner.sm.note_input_written(seq, Instant::now());
                }
                d
            };
            write_input(shared, handle, req_id, decision, &data);
        }
        HolderRequest::Resize { seq, size } => {
            let decision = {
                let mut inner = shared.inner.lock();
                let d = inner.sm.accept_input(client_id, seq);
                if d == InputDecision::Accept {
                    inner.size = size;
                    inner.vt.resize(size);
                }
                d
            };
            match decision {
                InputDecision::Accept => {
                    let _ = pty::resize_pty(&shared.master, size);
                    if req_id != 0 {
                        handle.push_reply(req_id, HolderReply::Ok);
                    }
                }
                InputDecision::Duplicate | InputDecision::NotActive => {
                    if req_id != 0 {
                        handle.push_reply(req_id, HolderReply::Ok);
                    }
                }
                InputDecision::NotWriter => {
                    if req_id != 0 {
                        handle.push_reply(
                            req_id,
                            HolderReply::Failed("not the session writer".into()),
                        );
                    }
                }
            }
        }
        HolderRequest::Ack { offset } => {
            let mut inner = shared.inner.lock();
            inner.sm.ack_output(client_id, offset);
        }
        HolderRequest::Report { report } => {
            let mut inner = shared.inner.lock();
            let changed = inner.vt.apply_status(report.clone());
            if changed {
                let status = inner.vt.status().cloned();
                shared.broadcast_event(
                    &inner,
                    SessionEvent::StatusChanged {
                        session: shared.id.clone(),
                        status,
                    },
                );
            }
            handle.push_reply(req_id, HolderReply::Ok);
        }
        HolderRequest::History { vt } => {
            let data = {
                let inner = shared.inner.lock();
                if vt {
                    inner.vt.history_vt()
                } else {
                    inner.vt.history_plain()
                }
            };
            handle.push_reply(req_id, HolderReply::History(data));
        }
        HolderRequest::Kill { signal } => {
            let res = pty::kill_process_group(shared.child_pid, signal);
            match res {
                Ok(()) => handle.push_reply(req_id, HolderReply::Ok),
                Err(err) => handle.push_reply(req_id, HolderReply::Failed(err.to_string())),
            }
        }
        HolderRequest::Forget => {
            let ok = {
                let mut inner = shared.inner.lock();
                inner.sm.forget()
            };
            if ok {
                handle.push_reply(req_id, HolderReply::Ok);
                pty::ring_wake(&shared.wake_tx);
            } else {
                handle.push_reply(
                    req_id,
                    HolderReply::Failed("cannot forget a running session".into()),
                );
            }
        }
        HolderRequest::Subscribe { enabled } => {
            handle.set_subscribed(enabled);
            handle.push_reply(req_id, HolderReply::Ok);
        }
        HolderRequest::HandOff => {
            {
                let inner = shared.inner.lock();
                if matches!(inner.sm.lifecycle(), SessionLifecycle::Exited(_)) {
                    handle.push_reply(
                        req_id,
                        HolderReply::Failed("cannot hand off exited session".into()),
                    );
                    return;
                }
            }
            let paused = {
                let mut pause = shared.reader_pause.lock();
                if pause.requester.is_some() || shared.shutdown.load(Ordering::Relaxed) {
                    handle.push_reply(
                        req_id,
                        HolderReply::Failed("session already handed off".into()),
                    );
                    return;
                }
                pause.requester = Some(client_id);
                pty::ring_wake(&shared.wake_tx);
                let deadline = Instant::now() + Duration::from_secs(2);
                while !pause.paused {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    shared.reader_cv.wait_for(&mut pause, remaining);
                }
                let ok = pause.paused;
                if !ok {
                    pause.requester = None;
                }
                ok
            };
            if !paused {
                handle.push_reply(
                    req_id,
                    HolderReply::Failed("timed out pausing PTY reader for handoff".into()),
                );
                return;
            }
            let reply = {
                let inner = shared.inner.lock();
                let child_pid = shared.child_pid.as_raw_pid().unsigned_abs();
                let cwd = pty::process_cwd(child_pid)
                    .map(|p| p.to_string_lossy().into_owned())
                    .or_else(|| shared.cwd.clone());
                HolderReply::HandedOff {
                    child_pid,
                    size: inner.size,
                    snapshot: inner.vt.snapshot_vt(),
                    cwd,
                    command: shared.command.clone(),
                    name: shared.name.clone(),
                    tags: shared.tags.clone(),
                }
            };
            handle.push_reply_with_master(req_id, reply, true);
        }
        HolderRequest::ProcessInfo => {
            let child_pid = shared.child_pid.as_raw_pid().unsigned_abs();
            let fg = pty::foreground_info(&shared.master);
            let cwd = fg
                .as_ref()
                .and_then(|f| pty::process_cwd(f.pid))
                .or_else(|| pty::process_cwd(child_pid))
                .map(|p| p.to_string_lossy().into_owned())
                .or_else(|| shared.cwd.clone());
            {
                let mut inner = shared.inner.lock();
                inner.foreground_process = fg.as_ref().map(|f| f.name.clone());
            }
            handle.push_reply(
                req_id,
                HolderReply::ProcessInfo {
                    child_pid,
                    foreground_pid: fg.as_ref().map_or(0, |f| f.pid),
                    foreground_name: fg.as_ref().map(|f| f.name.clone()),
                    foreground_names: fg.map_or_else(Vec::new, |f| f.names),
                    cwd,
                },
            );
        }
    }
}

fn cleanup_client(shared: &HolderShared, client_id: u64, handle: &Arc<ClientHandle>) {
    handle.close();
    let event = {
        let mut inner = shared.inner.lock();
        inner.clients.remove(&client_id);
        let changed = inner.sm.detach(client_id);
        changed.then(|| {
            let attached = inner.sm.attached();
            SessionEvent::AttachedChanged {
                session: shared.id.clone(),
                has_writer: !attached.writers.is_empty(),
                viewer_count: attached.viewers.len() as u32,
            }
        })
    };
    if let Some(ev) = event {
        let inner = shared.inner.lock();
        shared.broadcast_event(&inner, ev);
    }
    pty::ring_wake(&shared.wake_tx);
}

pub(crate) const HOLDER_TIMEOUT: Duration = Duration::from_secs(10);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);

/// Bound the connect itself too: a stopped holder can have a full listen queue.
fn dial_holder(path: &Path) -> io::Result<UnixStream> {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, connect, socket};

    let fd = socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
    let stream = UnixStream::from(fd);
    stream.set_write_timeout(Some(DISCOVERY_TIMEOUT))?;
    connect(&stream, &SocketAddrUnix::new(path)?)?;
    Ok(stream)
}

/// Connect to an existing holder socket, verify peer UID, and perform the `Hello` handshake.
/// Returns the session and the minor version of the holder too.
pub fn connect_holder(path: &Path) -> io::Result<(UnixStream, String, u16)> {
    let stream = dial_holder(path)?;
    paths::check_peer_uid(&stream)?;
    stream.set_read_timeout(Some(DISCOVERY_TIMEOUT))?;
    let (tag, body) = HolderRequest::Hello {
        major: PROTOCOL_MAJOR,
        minor: PROTOCOL_MINOR,
    }
    .encode();
    let mut w = BufWriter::new(stream.try_clone()?);
    write_frame(&mut w, tag, 1, &body)?;
    let mut r = BufReader::new(stream.try_clone()?);
    let frame = read_frame(&mut r)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "holder closed on hello"))?;
    match HolderReply::decode(frame.tag, &frame.body)? {
        Some(HolderReply::Hello {
            major,
            minor,
            session_id,
        }) if major == PROTOCOL_MAJOR => {
            // An attached session can stay quiet indefinitely.
            stream.set_read_timeout(None)?;
            stream.set_write_timeout(Some(HOLDER_TIMEOUT))?;
            Ok((stream, session_id, minor))
        }
        Some(HolderReply::Failed(msg)) => Err(io::Error::other(msg)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected hello reply from holder",
        )),
    }
}

/// Query a holder's `SessionSummary` with a short one-shot connection.
pub fn query_holder_info(path: &Path) -> io::Result<SessionSummary> {
    let (stream, ..) = connect_holder(path)?;
    stream.set_read_timeout(Some(DISCOVERY_TIMEOUT))?;
    let mut w = BufWriter::new(stream.try_clone()?);
    let (tag, body) = HolderRequest::Info.encode();
    write_frame(&mut w, tag, 2, &body)?;
    let mut r = BufReader::new(stream);
    let frame = read_frame(&mut r)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "holder closed on info"))?;
    match HolderReply::decode(frame.tag, &frame.body)? {
        Some(HolderReply::Info(summary)) => Ok(summary),
        Some(HolderReply::Failed(msg)) => Err(io::Error::other(msg)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected info reply",
        )),
    }
}

/// Spawn a new detached holder process via `own_exe() __holder`.
pub fn spawn_holder_process(
    state_dir: &Path,
    name: Option<&str>,
    command: &[String],
    cwd: Option<&str>,
    env: &[(String, String)],
    size: PtySize,
    tags: &[(String, String)],
) -> io::Result<String> {
    let _ = paths::ensure_state_dirs(state_dir)?;
    let id = paths::generate_session_id();
    let exe = paths::own_exe()?;
    let log_path = state_dir.join("holder.log");

    let mut args = vec![
        "__holder".to_owned(),
        "--id".to_owned(),
        id.clone(),
        "--state-dir".to_owned(),
        state_dir.to_string_lossy().into_owned(),
        "--rows".to_owned(),
        size.rows.to_string(),
        "--cols".to_owned(),
        size.cols.to_string(),
        "--pixel-width".to_owned(),
        size.pixel_width.to_string(),
        "--pixel-height".to_owned(),
        size.pixel_height.to_string(),
    ];
    if let Some(n) = name {
        args.push("--name".to_owned());
        args.push(n.to_owned());
    }
    if let Some(c) = cwd {
        args.push("--cwd".to_owned());
        args.push(c.to_owned());
    }
    for (k, v) in tags {
        args.push("--tag".to_owned());
        args.push(format!("{k}={v}"));
    }
    for (k, v) in env {
        args.push("--env".to_owned());
        args.push(format!("{k}={v}"));
    }
    if !command.is_empty() {
        args.push("--".to_owned());
        args.extend(command.iter().cloned());
    }

    pty::spawn_detached_holder(&exe, &args, &log_path)?;
    Ok(id)
}

/// Spawn a new detached holder adopting an existing PTY master descriptor and child PID.
pub fn spawn_adopted_holder_process(
    state_dir: &Path,
    req: &AdoptRequest,
    master_fd: OwnedFd,
) -> io::Result<String> {
    use std::os::unix::fs::OpenOptionsExt;

    let _ = paths::ensure_state_dirs(state_dir)?;
    let id = paths::generate_session_id();
    let exe = paths::own_exe()?;
    let log_path = state_dir.join("holder.log");

    let seed_file = if !req.seed.is_empty() {
        let seed_path = state_dir.join(format!(".adopt-seed-{id}.tmp"));
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&seed_path)?;
        let _ = std::fs::remove_file(&seed_path);
        f.write_all(&req.seed)?;
        f.seek(SeekFrom::Start(0))?;
        Some(f)
    } else {
        None
    };

    let mut args = vec![
        "__holder".to_owned(),
        "--id".to_owned(),
        id.clone(),
        "--state-dir".to_owned(),
        state_dir.to_string_lossy().into_owned(),
        "--adopt-master-fd".to_owned(),
        master_fd.as_raw_fd().to_string(),
        "--adopt-pid".to_owned(),
        req.child_pid.to_string(),
        "--rows".to_owned(),
        req.size.rows.to_string(),
        "--cols".to_owned(),
        req.size.cols.to_string(),
        "--pixel-width".to_owned(),
        req.size.pixel_width.to_string(),
        "--pixel-height".to_owned(),
        req.size.pixel_height.to_string(),
    ];
    let mut inherit = vec![master_fd.as_raw_fd()];
    if let Some(ref f) = seed_file {
        args.push("--adopt-seed-fd".to_owned());
        args.push(f.as_raw_fd().to_string());
        inherit.push(f.as_raw_fd());
    }
    if let Some(ref n) = req.name {
        args.push("--name".to_owned());
        args.push(n.clone());
    }
    if let Some(ref c) = req.cwd {
        args.push("--cwd".to_owned());
        args.push(c.clone());
    }
    for (k, v) in &req.tags {
        args.push("--tag".to_owned());
        args.push(format!("{k}={v}"));
    }
    if !req.command.is_empty() {
        args.push("--".to_owned());
        args.extend(req.command.iter().cloned());
    }

    pty::spawn_detached_holder_with_fds(&exe, &args, &log_path, &inherit)?;
    drop(seed_file);
    drop(master_fd);
    Ok(id)
}

/// Request live handoff from an existing holder socket, returning `HolderReply::HandedOff`
/// and the transferred PTY master descriptor.
pub fn handoff_holder_socket(path: &Path) -> io::Result<(HolderReply, OwnedFd)> {
    let (stream, ..) = connect_holder(path)?;
    let (tag, body) = HolderRequest::HandOff.encode();
    let mut w = BufWriter::new(stream.try_clone()?);
    write_frame(&mut w, tag, 3, &body)?;
    loop {
        let Some((frame, fd)) = recv_frame_with_fd(&stream)? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "holder closed during handoff",
            ));
        };
        if frame.req_id != 3 {
            continue;
        }
        match HolderReply::decode(frame.tag, &frame.body)? {
            Some(reply @ HolderReply::HandedOff { .. }) => {
                let master = fd.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "holder handoff reply missing PTY master fd",
                    )
                })?;
                return Ok((reply, master));
            }
            Some(HolderReply::Failed(msg)) => return Err(io::Error::other(msg)),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected handoff reply from holder",
                ));
            }
        }
    }
}
