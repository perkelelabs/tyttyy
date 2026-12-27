//! Front server (`tyttyy serve`) and machine-wide session discovery helpers.
//!
//! Each client connection gets its own front process. The front discovers holders under
//! `<state_dir>/sessions/*.sock`, spawns new holders via `own_exe() __holder`, and
//! multiplexes client requests, byte streams, resync snapshots, and session events.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, UdpSocket};
#[cfg(unix)]
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex as StdMutex};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::agent_log::{self, AgentLog, Certainty, Finder};
use crate::crypto;
use crate::devices::{Device, Devices};
use crate::holder;
use crate::outbox::Outbox;
use crate::paths;
use crate::proto::{
    ANSWER_MINOR, ClientReply, ClientRequest, EVENT_ALL, HolderReply, HolderRequest, PING_MINOR,
    PROTOCOL_MAJOR, PROTOCOL_MINOR, SessionEvent, SessionSummary, UNKNOWN_REQUEST, read_frame,
    write_frame,
};
use crate::sock::UnixStream;
use crate::streams::Streams;
use crate::udp::{
    self, DIR_CLIENT_TO_SERVER, DIR_SERVER_TO_CLIENT, DatagramKind, Reassembler, ReplayWindow,
    UdpSender,
};

/// Discovery is read-only. Another holder can publish a socket between a probe and unlink.
pub fn list_sessions(state_dir: &Path) -> io::Result<Vec<SessionSummary>> {
    let dir = paths::sessions_dir(state_dir);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("sock") {
            continue;
        }
        if let Ok(summary) = holder::query_holder_info(&path) {
            out.push(summary);
        }
    }
    out.sort_by_key(|s| (s.created_unix_ms, s.id.clone()));
    Ok(out)
}

/// Resolve a session ID, unique name, or unique prefix to `(session_id, socket_path)`.
pub fn resolve_session_socket(state_dir: &Path, query: &str) -> Result<(String, PathBuf), String> {
    let direct = paths::socket_path(state_dir, query);
    if paths::valid_session_id(query) && direct.exists() {
        return Ok((query.to_owned(), direct));
    }
    let sessions = list_sessions(state_dir).map_err(|e| e.to_string())?;
    let found = paths::resolve_session_id(&sessions, query)?;
    let path = paths::socket_path(state_dir, &found.id);
    Ok((found.id.clone(), path))
}

/// Run the client protocol server on stdin/stdout (`tyttyy serve`). With `socket` they are one
/// network connection, whose other end can go away without a word.
pub fn run_serve(state_dir: PathBuf, socket: bool) -> io::Result<()> {
    #[cfg(windows)]
    if socket {
        return Err(io::Error::other("--socket is not possible on Windows yet"));
    }
    #[cfg(unix)]
    if socket {
        let tcp = TcpStream::from(io::stdin().as_fd().try_clone_to_owned()?);
        return serve_stream(state_dir, tcp.try_clone()?, tcp.try_clone()?, Some(tcp));
    }
    serve_stream(state_dir, io::stdin().lock(), io::stdout(), None)
}

/// `tyttyy serve` of this machine, with the flags that `tyttyy listen` gives: how the
/// connection comes in and whose it is.
pub fn serve_from_args(args: Vec<String>) -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let (mut socket, mut relayed, mut peer) = (false, false, None);
    let mut ids_only = false;
    let (mut listed, mut file) = (Vec::new(), None);
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("missing value for {flag}"));
        match flag.as_str() {
            "--socket" => socket = true,
            "--relayed" => relayed = true,
            "--ids-only" => ids_only = true,
            "--peer-name" => peer.get_or_insert_with(Device::default).name = value()?,
            "--peer-id" => peer.get_or_insert_with(Device::default).id = value()?,
            "--device" => listed.push(value()?),
            "--devices" => file = Some(value()?.into()),
            _ => {}
        }
    }
    if let Some(device) = peer {
        let mut devices = Devices::new(listed, file, paths::devices_file());
        if ids_only {
            devices = devices.only_ids();
        }
        watch_device(devices, device).map_err(|e| e.to_string())?;
    }
    if relayed {
        run_relayed(dir)
    } else {
        run_serve(dir, socket)
    }
    .map_err(|e| e.to_string())
}

/// `serve` for a network connection that another process passes on through stdin and stdout.
/// It asks the client for a sign of life and ends the process when none comes.
fn run_relayed(state_dir: PathBuf) -> io::Result<()> {
    let silent: Silent = Box::new(|| std::process::exit(0));
    serve_connection(state_dir, io::stdin(), io::stdout(), None, Some(silent))
}

/// Ends a connection whose other end says nothing any more.
type Silent = Box<dyn FnOnce() + Send>;

/// How often an open connection looks at the list of devices.
const DEVICE_CHECK: Duration = Duration::from_secs(5);

/// Ends this process when the device at the other end leaves the list. The whole process: that
/// ends each stream too, and not the sessions. The listener can be gone by then.
pub fn watch_device(devices: Devices, device: Device) -> io::Result<()> {
    // The list may have changed between admission and exec. Check before reading requests.
    devices.check(&device)?;
    thread::Builder::new().spawn(move || {
        loop {
            thread::sleep(DEVICE_CHECK);
            if let Err(why) = devices.check_again(&device) {
                // A full stderr pipe must not keep a revoked connection alive.
                let (done, logged) = mpsc::channel();
                let _ = thread::Builder::new().spawn(move || {
                    let name = device.name.trim_end_matches('.');
                    let _ = writeln!(
                        io::stderr(),
                        "tyttyy: closed the connection of {name} (id {}): {why}",
                        device.id
                    );
                    let _ = done.send(());
                });
                let _ = logged.recv_timeout(Duration::from_millis(100));
                std::process::exit(0);
            }
        }
    })?;
    Ok(())
}

/// The time between two pings of a network connection. No answer to three of them is its end.
const DEFAULT_PING_SECS: u64 = 20;

/// What is known of the other end of a network connection.
struct Peer {
    heard: Mutex<Instant>,
    /// Version 1.0 is a valid legacy client, distinct from a missing Hello.
    minor: Mutex<Option<u16>>,
}

/// Notes when something came from the client.
struct Heard<R>(R, Arc<Peer>);

impl<R: Read> Read for Heard<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        *self.1.heard.lock() = Instant::now();
        Ok(n)
    }
}

fn ping_interval() -> Duration {
    let secs = std::env::var("TYTTYY_PING_SECS").ok();
    let secs = secs.and_then(|v| v.parse().ok()).filter(|secs| *secs > 0);
    Duration::from_secs(secs.unwrap_or(DEFAULT_PING_SECS))
}

/// TCP keepalive behind `tailscale serve` only checks the local proxy. Ask the client itself.
/// Clients before 1.3 cannot answer.
fn watch_peer(shared: Arc<FrontShared>, silent: Silent, every: Duration) {
    let started = Instant::now();
    let mut asked = started;
    while !shared.stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(100));
        let minor = *shared.peer.minor.lock();
        if minor.is_some_and(|m| u64::from(m) < PING_MINOR) {
            continue;
        }
        let idle = if minor.is_none() {
            started.elapsed()
        } else {
            shared.peer.heard.lock().elapsed()
        };
        if idle >= every.saturating_mul(3) {
            // Both the reader and the writer can be blocked on a silent peer.
            silent();
            return;
        }
        if minor.is_some() && asked.elapsed() >= every {
            asked = Instant::now();
            shared.out.try_ping();
        }
    }
}

struct HolderLink {
    session_id: String,
    minor: u16,
    stream: UnixStream,
    writer: Mutex<BufWriter<UnixStream>>,
    next_req: AtomicU64,
    pending: Mutex<HashMap<u64, Sender<HolderReply>>>,
    dead: AtomicBool,
}

impl HolderLink {
    fn disconnect(&self) {
        self.dead.store(true, Ordering::Relaxed);
        self.pending.lock().clear();
        // Another thread may be blocked in write_frame with the writer lock.
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn send(&self, req_id: u64, req: HolderRequest) -> io::Result<()> {
        let (tag, body) = req.encode();
        let mut w = self.writer.lock();
        let result = write_frame(&mut *w, tag, req_id, &body);
        drop(w);
        if result.is_err() {
            // A partial frame cannot be followed by another request.
            self.disconnect();
        }
        result
    }

    fn send_no_wait(&self, req: HolderRequest) -> io::Result<()> {
        self.send(0, req)
    }

    fn call(&self, req: HolderRequest) -> io::Result<HolderReply> {
        let mut pending = self.pending.lock();
        if self.dead.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "holder disconnected",
            ));
        }
        let req_id = self.next_req.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        pending.insert(req_id, tx);
        drop(pending);
        if let Err(err) = self.send(req_id, req) {
            self.pending.lock().remove(&req_id);
            return Err(err);
        }
        match rx.recv_timeout(holder::HOLDER_TIMEOUT) {
            Ok(reply) => Ok(reply),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "holder disconnected",
            )),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().remove(&req_id);
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "holder request timed out",
                ))
            }
        }
    }
}

const DEFAULT_UDP_IDLE_SECS: u64 = 600;

struct UdpState {
    sender: UdpSender,
    peer: Mutex<Option<SocketAddr>>,
    last_rx: Mutex<Instant>,
}

fn udp_idle_timeout() -> Duration {
    let secs = std::env::var("TYTTYY_UDP_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_UDP_IDLE_SECS);
    Duration::from_secs(secs)
}

struct FrontShared {
    state_dir: PathBuf,
    out: Arc<Outbox>,
    streams: Arc<Streams>,
    peer: Arc<Peer>,
    holders: Mutex<HashMap<String, Arc<HolderLink>>>,
    subscribed_mask: AtomicU64,
    known_sessions: Mutex<HashSet<String>>,
    udp: Mutex<Option<Arc<UdpState>>>,
    /// The last answer for each session, for the streams that read it.
    logs: Mutex<HashMap<String, AgentLog>>,
    log_waits: AtomicU64,
    stop: AtomicBool,
}

impl FrontShared {
    fn send_client(&self, req_id: u64, reply: ClientReply) {
        // Route unsolicited traffic and UDP-originated replies over UDP once a peer is active.
        let udp = self.udp.lock().clone();
        let peer = udp.as_ref().and_then(|state| *state.peer.lock());
        if let (Some(udp_state), Some(peer)) = (udp, peer) {
            let channel = match &reply {
                ClientReply::Output { session, .. }
                | ClientReply::EchoAck { session, .. }
                | ClientReply::Resync { session, .. }
                | ClientReply::Attached { session, .. }
                | ClientReply::History { session, .. }
                | ClientReply::ProcessInfo { session, .. } => udp::channel_for_session(session),
                ClientReply::Event(ev) => udp::channel_for_session(ev.session_id()),
                _ => 0,
            };
            let (tag, body) = reply.encode();
            let mut framed = Vec::with_capacity(9 + body.len());
            framed.push(tag);
            framed.extend_from_slice(&req_id.to_le_bytes());
            framed.extend_from_slice(&body);
            if udp_state
                .sender
                .send_frame(peer, DatagramKind::ServerFrame, channel, &framed)
                .is_ok()
            {
                return;
            }
        }
        self.out.push(req_id, reply);
    }

    fn send_stdio_only(&self, req_id: u64, reply: ClientReply) {
        self.out.push(req_id, reply);
    }

    fn event_enabled(&self, ev: &SessionEvent) -> bool {
        let mask = self.subscribed_mask.load(Ordering::Relaxed) as u32;
        (mask & ev.bit()) != 0
    }

    fn get_or_connect(self: &Arc<Self>, session_query: &str) -> Result<Arc<HolderLink>, String> {
        // Fast path: exact match already connected and alive.
        {
            let map = self.holders.lock();
            if let Some(link) = map.get(session_query)
                && !link.dead.load(Ordering::Relaxed)
            {
                return Ok(link.clone());
            }
        }

        let (session_id, sock_path) = resolve_session_socket(&self.state_dir, session_query)?;
        {
            let map = self.holders.lock();
            if let Some(link) = map.get(&session_id)
                && !link.dead.load(Ordering::Relaxed)
            {
                return Ok(link.clone());
            }
        }

        self.connect_socket(&sock_path)
            .map_err(|e| format!("connect {session_id}: {e}"))
    }

    fn ensure_connected(
        self: &Arc<Self>,
        session_id: &str,
        sock_path: &Path,
    ) -> io::Result<Arc<HolderLink>> {
        {
            let map = self.holders.lock();
            if let Some(link) = map.get(session_id)
                && !link.dead.load(Ordering::Relaxed)
            {
                return Ok(link.clone());
            }
        }
        self.connect_socket(sock_path)
    }

    fn connect_socket(self: &Arc<Self>, sock_path: &Path) -> io::Result<Arc<HolderLink>> {
        let (stream, session_id, minor) = holder::connect_holder(sock_path)?;
        let link = Arc::new(HolderLink {
            session_id: session_id.clone(),
            minor,
            stream: stream.try_clone()?,
            writer: Mutex::new(BufWriter::new(stream)),
            next_req: AtomicU64::new(10),
            pending: Mutex::new(HashMap::new()),
            dead: AtomicBool::new(false),
        });

        let mut map = self.holders.lock();
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("front is closing"));
        }
        if let Some(existing) = map.get(&session_id)
            && !existing.dead.load(Ordering::Relaxed)
        {
            return Ok(existing.clone());
        }

        let shared = self.clone();
        let reader_link = link.clone();
        thread::Builder::new().spawn(move || {
            let mut r = BufReader::new(&reader_link.stream);
            while let Ok(Some(frame)) = read_frame(&mut r) {
                let decoded = match HolderReply::decode(frame.tag, &frame.body) {
                    Ok(Some(msg)) => msg,
                    Ok(None) => continue,
                    Err(_) => break,
                };
                if frame.req_id != 0 {
                    if let Some(tx) = reader_link.pending.lock().remove(&frame.req_id) {
                        let _ = tx.send(decoded);
                    }
                    continue;
                }
                match decoded {
                    HolderReply::Output {
                        offset,
                        input_ack,
                        echo_enabled,
                        data,
                    } => {
                        shared.send_client(
                            0,
                            ClientReply::Output {
                                session: reader_link.session_id.clone(),
                                offset,
                                input_ack,
                                echo_enabled,
                                data,
                            },
                        );
                    }
                    HolderReply::EchoAck {
                        input_ack,
                        echo_enabled,
                    } => {
                        shared.send_client(
                            0,
                            ClientReply::EchoAck {
                                session: reader_link.session_id.clone(),
                                input_ack,
                                echo_enabled,
                            },
                        );
                    }
                    HolderReply::Resync {
                        offset,
                        snapshot,
                        echo_enabled,
                        size,
                    } => {
                        shared.send_client(
                            0,
                            ClientReply::Resync {
                                session: reader_link.session_id.clone(),
                                offset,
                                snapshot,
                                echo_enabled,
                                size,
                            },
                        );
                    }
                    HolderReply::Event(ev) if shared.event_enabled(&ev) => {
                        shared.send_client(0, ClientReply::Event(ev));
                    }
                    _ => {}
                }
            }
            reader_link.disconnect();
            let mut map = shared.holders.lock();
            if map
                .get(&reader_link.session_id)
                .is_some_and(|cur| Arc::ptr_eq(cur, &reader_link))
            {
                map.remove(&reader_link.session_id);
            }
        })?;
        let previous = map.insert(session_id, link.clone());
        drop(map);
        if let Some(prev) = previous {
            prev.disconnect();
        }

        if self.subscribed_mask.load(Ordering::Relaxed) != 0 {
            let _ = link.send_no_wait(HolderRequest::Subscribe { enabled: true });
        }

        Ok(link)
    }

    fn sync_holders_for_subscribe(self: &Arc<Self>, emit_created: bool) {
        let dir = paths::sessions_dir(&self.state_dir);
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        let mut live_ids = HashSet::new();
        for entry in entries.flatten() {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("sock") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            live_ids.insert(id.clone());

            // Skip re-querying holders that are already connected and subscribed.
            let already_live = {
                let map = self.holders.lock();
                map.get(&id)
                    .is_some_and(|l| !l.dead.load(Ordering::Relaxed))
            };
            if already_live {
                self.known_sessions.lock().insert(id);
                continue;
            }

            let is_new = self.known_sessions.lock().insert(id.clone());
            match self.connect_socket(&path) {
                Ok(link) => {
                    let _ = link.send_no_wait(HolderRequest::Subscribe { enabled: true });
                    if is_new
                        && emit_created
                        && let Ok(summary) = holder::query_holder_info(&path)
                    {
                        let ev = SessionEvent::Created(summary);
                        if self.event_enabled(&ev) {
                            self.send_client(0, ClientReply::Event(ev));
                        }
                    }
                }
                Err(_) => {
                    live_ids.remove(&id);
                }
            }
        }
        self.known_sessions
            .lock()
            .retain(|id| live_ids.contains(id));
    }
}

/// For a network connection, pass a clone of the TCP socket for timeouts and shutdown.
pub fn serve_stream<R: Read, W: Write + Send + 'static>(
    state_dir: PathBuf,
    reader: R,
    writer: W,
    socket: Option<TcpStream>,
) -> io::Result<()> {
    let socket = socket.map(Arc::new);
    let silent = socket.clone().map(|socket| -> Silent {
        Box::new(move || {
            let _ = socket.shutdown(Shutdown::Both);
        })
    });
    serve_connection(state_dir, reader, writer, socket, silent)
}

/// `silent` is there for a network connection.
fn serve_connection<R: Read, W: Write + Send + 'static>(
    state_dir: PathBuf,
    reader: R,
    writer: W,
    socket: Option<Arc<TcpStream>>,
    silent: Option<Silent>,
) -> io::Result<()> {
    let _ = paths::ensure_state_dirs(&state_dir);
    let out = Arc::new(Outbox::default());
    let written = out.clone();
    let every = ping_interval();
    if let Some(tcp) = &socket {
        // Even a peer that writes (or a legacy client) can stop reading.
        tcp.set_write_timeout(Some(every.saturating_mul(3)))?;
    }
    let writer_socket = socket.clone();

    let writer_handle = thread::spawn(move || {
        let mut w = BufWriter::new(writer);
        while let Some((req_id, reply)) = written.next() {
            let (tag, body) = reply.encode();
            if write_frame(&mut w, tag, req_id, &body).is_err() {
                if let Some(tcp) = &writer_socket {
                    let _ = tcp.shutdown(Shutdown::Both);
                }
                break;
            }
        }
        // A stream must not wait for a client that takes nothing more.
        written.close();
    });

    let shared = Arc::new(FrontShared {
        state_dir,
        streams: Streams::new(out.clone()),
        out: out.clone(),
        peer: Arc::new(Peer {
            heard: Mutex::new(Instant::now()),
            minor: Mutex::new(None),
        }),
        holders: Mutex::new(HashMap::new()),
        subscribed_mask: AtomicU64::new(0),
        known_sessions: Mutex::new(HashSet::new()),
        udp: Mutex::new(None),
        logs: Mutex::default(),
        log_waits: AtomicU64::new(0),
        stop: AtomicBool::new(false),
    });

    let watcher_shared = shared.clone();
    let watcher_handle = thread::spawn(move || watch_sessions_dir(watcher_shared));

    let network = silent.is_some();
    if let Some(silent) = silent {
        let shared = shared.clone();
        thread::spawn(move || watch_peer(shared, silent, every));
    }

    let mut r = BufReader::new(Heard(reader, shared.peer.clone()));
    let mut need_hello = network;
    loop {
        let limit = if need_hello {
            4096
        } else {
            crate::proto::MAX_FRAME
        };
        let Ok(Some((mut frame, size))) = crate::proto::read_frame_header(&mut r, limit) else {
            break;
        };
        match read_request_body(&mut r, &mut frame, size) {
            Ok(Some(id)) => {
                shared.streams.excess(id);
                continue;
            }
            Ok(None) => {}
            Err(_) => break,
        }
        let req = match ClientRequest::decode(frame.tag, &frame.body) {
            Ok(Some(req)) => req,
            Ok(None) => {
                shared.send_client(frame.req_id, ClientReply::Failed(UNKNOWN_REQUEST.into()));
                continue;
            }
            Err(err) => {
                shared.send_client(frame.req_id, ClientReply::Failed(err.to_string()));
                continue;
            }
        };
        if network {
            match &req {
                ClientRequest::Hello { major, .. } if need_hello && *major == PROTOCOL_MAJOR => {
                    need_hello = false;
                }
                ClientRequest::Hello { .. } => {
                    shared
                        .send_stdio_only(frame.req_id, ClientReply::Failed("invalid Hello".into()));
                    continue;
                }
                _ if need_hello => {
                    shared.send_stdio_only(
                        frame.req_id,
                        ClientReply::Failed("expected Hello".into()),
                    );
                    continue;
                }
                // UDP roaming belongs to the SSH transport. Keep listen tied to this TCP peer.
                ClientRequest::OpenUdp { .. } => {
                    shared
                        .send_stdio_only(frame.req_id, ClientReply::Failed(UNKNOWN_REQUEST.into()));
                    continue;
                }
                _ => {}
            }
        }
        if let Some(req) = handle_stream_request(&shared, frame.req_id, req) {
            handle_client_request(&shared, frame.req_id, req);
        }
    }
    shared.streams.close_all();

    // If an authenticated UDP peer is active, keep serving over UDP even after SSH stdio closes.
    let idle_timeout = udp_idle_timeout();
    while !shared.stop.load(Ordering::Relaxed) {
        let Some(udp_state) = shared.udp.lock().clone() else {
            break;
        };
        if udp_state.peer.lock().is_none() {
            break;
        }
        let elapsed = udp_state.last_rx.lock().elapsed();
        if elapsed >= idle_timeout {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    shared.stop.store(true, Ordering::Relaxed);
    // Ends the reader thread of each attached session.
    let links = std::mem::take(&mut *shared.holders.lock());
    for link in links.into_values() {
        link.disconnect();
    }
    out.close();
    let _ = watcher_handle.join();
    let _ = writer_handle.join();
    Ok(())
}

/// Return the stream ID on excess data. Discard the rest without allocating a frame
/// larger than the receive window. Trailing fields on a valid request are still allowed.
fn read_request_body(
    r: &mut impl Read,
    frame: &mut crate::proto::RawFrame,
    size: usize,
) -> io::Result<Option<u32>> {
    let mut keep = size;
    let mut prefix = 0;
    let mut excess = None;
    if frame.tag == 21 && size >= 8 {
        frame.body.resize(8, 0);
        r.read_exact(&mut frame.body)?;
        prefix = 8;
        let len = u32::from_le_bytes(frame.body[4..8].try_into().unwrap());
        if len as usize > size - 8 {
            // Let the regular decoder return Failed for a truncated field.
            keep = 8;
        } else if len > crate::streams::WINDOW {
            excess = Some(u32::from_le_bytes(frame.body[..4].try_into().unwrap()));
            keep = 8;
        } else {
            keep = 8 + len as usize;
        }
    }
    frame.body.resize(keep, 0);
    r.read_exact(&mut frame.body[prefix..])?;
    if keep < size {
        let skip = (size - keep) as u64;
        if io::copy(&mut r.take(skip), &mut io::sink())? != skip {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(excess)
}

/// The requests for streams, which need a transport that loses nothing: not UDP. Returns any
/// other request.
fn handle_stream_request(
    shared: &Arc<FrontShared>,
    req_id: u64,
    req: ClientRequest,
) -> Option<ClientRequest> {
    match req {
        ClientRequest::OpenPort {
            stream,
            window,
            port,
        } => shared.streams.open_port(req_id, stream, window, port),
        ClientRequest::ReadLog {
            stream,
            window,
            session,
            file,
            from,
            len,
        } => {
            let log = shared.logs.lock().get(&session).cloned();
            let log = log.filter(|log| log.file == file && !file.is_empty());
            (shared.streams).open_log(req_id, stream, window, log, from, len);
        }
        ClientRequest::StreamData { stream, data } => shared.streams.data(stream, data),
        ClientRequest::StreamCredit { stream, bytes } => shared.streams.credit(stream, bytes),
        ClientRequest::StreamEnd { stream, error } => shared.streams.end(stream, error.is_some()),
        ClientRequest::Pong => {}
        other => return Some(other),
    }
    None
}

/// Sends input or an answer to the holder of a session. It waits only when the client wants
/// a reply.
fn pass_input(
    shared: &Arc<FrontShared>,
    req_id: u64,
    session: &str,
    request: impl FnOnce(&HolderLink) -> HolderRequest,
) {
    let link = match shared.get_or_connect(session) {
        Ok(link) => link,
        Err(msg) => {
            if req_id != 0 {
                shared.send_client(req_id, ClientReply::Failed(msg));
            }
            return;
        }
    };
    if req_id == 0 {
        let _ = link.send_no_wait(request(&link));
        return;
    }
    let reply = match link.call(request(&link)) {
        Ok(HolderReply::Failed(msg)) => ClientReply::Failed(msg),
        Ok(_) => ClientReply::Ok,
        Err(err) => ClientReply::Failed(err.to_string()),
    };
    shared.send_client(req_id, reply);
}

fn handle_client_request(shared: &Arc<FrontShared>, req_id: u64, req: ClientRequest) {
    match req {
        ClientRequest::Hello { major, minor } => {
            if major != PROTOCOL_MAJOR {
                shared.send_client(
                    req_id,
                    ClientReply::Failed(format!(
                        "protocol major mismatch: client {major}, front {PROTOCOL_MAJOR}"
                    )),
                );
                return;
            }
            *shared.peer.minor.lock() = Some(minor);
            shared.send_client(
                req_id,
                ClientReply::Hello {
                    major: PROTOCOL_MAJOR,
                    minor: PROTOCOL_MINOR,
                },
            );
        }
        ClientRequest::Spawn {
            name,
            command,
            cwd,
            env,
            size,
            tags,
        } => {
            match holder::spawn_holder_process(
                &shared.state_dir,
                name.as_deref(),
                &command,
                cwd.as_deref(),
                &env,
                size,
                &tags,
            ) {
                Ok(id) => {
                    let path = paths::socket_path(&shared.state_dir, &id);
                    let mut summary = Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "holder socket not queried",
                    ));
                    for attempt in 0..5 {
                        summary = holder::query_holder_info(&path);
                        if summary.is_ok() {
                            break;
                        }
                        if attempt < 4 {
                            thread::sleep(Duration::from_millis(25));
                        }
                    }
                    match summary {
                        Ok(summary) => {
                            let is_new = shared.known_sessions.lock().insert(summary.id.clone());
                            if shared.subscribed_mask.load(Ordering::Relaxed) != 0 {
                                let _ = shared.ensure_connected(&summary.id, &path);
                                if is_new {
                                    let ev = SessionEvent::Created(summary.clone());
                                    if shared.event_enabled(&ev) {
                                        shared.send_client(0, ClientReply::Event(ev));
                                    }
                                }
                            }
                            shared.send_client(req_id, ClientReply::Spawned(summary));
                        }
                        Err(err) => {
                            shared.send_client(
                                req_id,
                                ClientReply::Failed(format!(
                                    "spawned holder did not answer info: {err}"
                                )),
                            );
                        }
                    }
                }
                Err(err) => shared.send_client(req_id, ClientReply::Failed(err.to_string())),
            }
        }
        ClientRequest::Sessions => match list_sessions(&shared.state_dir) {
            Ok(sessions) => shared.send_client(req_id, ClientReply::Sessions(sessions)),
            Err(err) => shared.send_client(req_id, ClientReply::Failed(err.to_string())),
        },
        ClientRequest::Attach {
            session,
            role,
            from_offset,
            force_writer,
            want_snapshot,
            client_key,
        } => match shared.get_or_connect(&session) {
            Ok(link) => match link.call(HolderRequest::Attach {
                role,
                from_offset,
                force_writer,
                want_snapshot,
                client_key,
            }) {
                Ok(HolderReply::Attached {
                    role,
                    offset,
                    snapshot,
                    replay,
                    echo_enabled,
                    size,
                    last_input_ack,
                    child_pid,
                }) => shared.send_client(
                    req_id,
                    ClientReply::Attached {
                        session: link.session_id.clone(),
                        role,
                        offset,
                        snapshot,
                        replay,
                        echo_enabled,
                        size,
                        last_input_ack,
                        child_pid,
                    },
                ),
                Ok(HolderReply::Failed(msg)) => {
                    shared.send_client(req_id, ClientReply::Failed(msg))
                }
                Ok(_) => shared.send_client(
                    req_id,
                    ClientReply::Failed("unexpected attach reply".into()),
                ),
                Err(err) => shared.send_client(req_id, ClientReply::Failed(err.to_string())),
            },
            Err(msg) => shared.send_client(req_id, ClientReply::Failed(msg)),
        },
        ClientRequest::Detach { session } => match shared.get_or_connect(&session) {
            Ok(link) => match link.call(HolderRequest::Detach) {
                Ok(HolderReply::Ok) => shared.send_client(req_id, ClientReply::Ok),
                Ok(HolderReply::Failed(msg)) => {
                    shared.send_client(req_id, ClientReply::Failed(msg))
                }
                Ok(_) => shared.send_client(req_id, ClientReply::Ok),
                Err(err) => shared.send_client(req_id, ClientReply::Failed(err.to_string())),
            },
            Err(msg) => shared.send_client(req_id, ClientReply::Failed(msg)),
        },
        ClientRequest::Input { session, seq, data } => {
            pass_input(shared, req_id, &session, |_| HolderRequest::Input {
                seq,
                data,
            });
        }
        ClientRequest::Answer { session, seq, data } => {
            pass_input(shared, req_id, &session, |link| {
                if link.minor >= ANSWER_MINOR {
                    HolderRequest::Answer { seq, data }
                } else {
                    HolderRequest::Input { seq, data }
                }
            });
        }
        ClientRequest::Resize { session, seq, size } => match shared.get_or_connect(&session) {
            Ok(link) => {
                if req_id == 0 {
                    let _ = link.send_no_wait(HolderRequest::Resize { seq, size });
                } else {
                    match link.call(HolderRequest::Resize { seq, size }) {
                        Ok(HolderReply::Ok) => shared.send_client(req_id, ClientReply::Ok),
                        Ok(HolderReply::Failed(msg)) => {
                            shared.send_client(req_id, ClientReply::Failed(msg))
                        }
                        Ok(_) => shared.send_client(req_id, ClientReply::Ok),
                        Err(err) => {
                            shared.send_client(req_id, ClientReply::Failed(err.to_string()))
                        }
                    }
                }
            }
            Err(msg) => {
                if req_id != 0 {
                    shared.send_client(req_id, ClientReply::Failed(msg));
                }
            }
        },
        ClientRequest::Ack { session, offset } => {
            if let Ok(link) = shared.get_or_connect(&session) {
                let _ = link.send_no_wait(HolderRequest::Ack { offset });
            }
            if req_id != 0 {
                shared.send_client(req_id, ClientReply::Ok);
            }
        }
        ClientRequest::Subscribe { events } => {
            let masked = events & EVENT_ALL;
            shared
                .subscribed_mask
                .store(u64::from(masked), Ordering::Relaxed);
            if masked != 0 {
                shared.sync_holders_for_subscribe(false);
            } else {
                let links: Vec<_> = shared.holders.lock().values().cloned().collect();
                for link in links {
                    let _ = link.send_no_wait(HolderRequest::Subscribe { enabled: false });
                }
            }
            shared.send_client(req_id, ClientReply::Ok);
        }
        ClientRequest::Report { session, report } => match shared.get_or_connect(&session) {
            Ok(link) => match link.call(HolderRequest::Report { report }) {
                Ok(HolderReply::Ok) => shared.send_client(req_id, ClientReply::Ok),
                Ok(HolderReply::Failed(msg)) => {
                    shared.send_client(req_id, ClientReply::Failed(msg))
                }
                Ok(_) => shared.send_client(req_id, ClientReply::Ok),
                Err(err) => shared.send_client(req_id, ClientReply::Failed(err.to_string())),
            },
            Err(msg) => shared.send_client(req_id, ClientReply::Failed(msg)),
        },
        ClientRequest::History { session, vt } => match shared.get_or_connect(&session) {
            Ok(link) => match link.call(HolderRequest::History { vt }) {
                Ok(HolderReply::History(data)) => shared.send_client(
                    req_id,
                    ClientReply::History {
                        session: link.session_id.clone(),
                        data,
                    },
                ),
                Ok(HolderReply::Failed(msg)) => {
                    shared.send_client(req_id, ClientReply::Failed(msg))
                }
                Ok(_) => shared.send_client(
                    req_id,
                    ClientReply::Failed("unexpected history reply".into()),
                ),
                Err(err) => shared.send_client(req_id, ClientReply::Failed(err.to_string())),
            },
            Err(msg) => shared.send_client(req_id, ClientReply::Failed(msg)),
        },
        ClientRequest::Kill { session, signal } => match shared.get_or_connect(&session) {
            Ok(link) => match link.call(HolderRequest::Kill { signal }) {
                Ok(HolderReply::Ok) => shared.send_client(req_id, ClientReply::Ok),
                Ok(HolderReply::Failed(msg)) => {
                    shared.send_client(req_id, ClientReply::Failed(msg))
                }
                Ok(_) => shared.send_client(req_id, ClientReply::Ok),
                Err(err) => shared.send_client(req_id, ClientReply::Failed(err.to_string())),
            },
            Err(msg) => shared.send_client(req_id, ClientReply::Failed(msg)),
        },
        ClientRequest::Forget { session } => match shared.get_or_connect(&session) {
            Ok(link) => match link.call(HolderRequest::Forget) {
                Ok(HolderReply::Ok) => shared.send_client(req_id, ClientReply::Ok),
                Ok(HolderReply::Failed(msg)) => {
                    shared.send_client(req_id, ClientReply::Failed(msg))
                }
                Ok(_) => shared.send_client(req_id, ClientReply::Ok),
                Err(err) => shared.send_client(req_id, ClientReply::Failed(err.to_string())),
            },
            Err(msg) => shared.send_client(req_id, ClientReply::Failed(msg)),
        },
        ClientRequest::OpenUdp { bind_ip } => {
            match open_udp_transport(shared, bind_ip.as_deref()) {
                Ok((port, key)) => {
                    shared.send_stdio_only(req_id, ClientReply::UdpReady { port, key });
                }
                Err(err) => shared.send_stdio_only(req_id, ClientReply::Failed(err.to_string())),
            }
        }
        ClientRequest::ProcessInfo { session } => match shared.get_or_connect(&session) {
            Ok(link) => match link.call(HolderRequest::ProcessInfo) {
                Ok(HolderReply::ProcessInfo {
                    child_pid,
                    foreground_pid,
                    foreground_name,
                    foreground_names,
                    cwd,
                }) => shared.send_client(
                    req_id,
                    ClientReply::ProcessInfo {
                        session: link.session_id.clone(),
                        child_pid,
                        foreground_pid,
                        foreground_name,
                        foreground_names,
                        cwd,
                    },
                ),
                Ok(HolderReply::Failed(msg)) => {
                    shared.send_client(req_id, ClientReply::Failed(msg))
                }
                Ok(_) => shared.send_client(
                    req_id,
                    ClientReply::Failed("unexpected process info reply".into()),
                ),
                Err(err) => shared.send_client(req_id, ClientReply::Failed(err.to_string())),
            },
            Err(msg) => shared.send_client(req_id, ClientReply::Failed(msg)),
        },
        ClientRequest::AgentLog {
            session,
            hint,
            file,
            size,
            status,
            wait_ms,
        } => {
            if shared.log_waits.fetch_add(1, Ordering::Relaxed) >= MAX_LOG_WAITS {
                shared.log_waits.fetch_sub(1, Ordering::Relaxed);
                shared.send_client(req_id, ClientReply::Failed("too many logs".into()));
                return;
            }
            let shared = shared.clone();
            thread::spawn(move || {
                let wait = Duration::from_millis(wait_ms.into()).min(MAX_LOG_WAIT);
                let known =
                    |log: &AgentLog| log.file == file && log.size == size && log.status == status;
                let reply = match wait_log(&shared, &session, &hint, wait, known) {
                    Ok(log) => ClientReply::AgentLog(log),
                    Err(msg) => ClientReply::Failed(msg),
                };
                shared.log_waits.fetch_sub(1, Ordering::Relaxed);
                shared.send_client(req_id, reply);
            });
        }
        ClientRequest::Control { session, text } => {
            if shared.log_waits.fetch_add(1, Ordering::Relaxed) >= MAX_LOG_WAITS {
                shared.log_waits.fetch_sub(1, Ordering::Relaxed);
                shared.send_client(req_id, ClientReply::Failed("too many requests".into()));
                return;
            }
            let shared = shared.clone();
            thread::spawn(move || {
                let reply = match control(&shared, &session, &text) {
                    Ok(text) => ClientReply::Control(text),
                    Err(msg) => ClientReply::Failed(msg),
                };
                shared.log_waits.fetch_sub(1, Ordering::Relaxed);
                shared.send_client(req_id, reply);
            });
        }
        // Only over a transport without streams.
        ClientRequest::OpenPort { .. } | ClientRequest::ReadLog { .. } => {
            shared.send_client(req_id, ClientReply::Failed(UNKNOWN_REQUEST.into()));
        }
        ClientRequest::StreamData { .. }
        | ClientRequest::StreamCredit { .. }
        | ClientRequest::StreamEnd { .. }
        | ClientRequest::Pong => {}
    }
}

const MAX_LOG_WAITS: u64 = 128;
const MAX_LOG_WAIT: Duration = Duration::from_secs(20);
/// How often the size of a log is read, and how often the agent is asked which log it has.
const LOG_LOOK: Duration = Duration::from_millis(100);
const LOG_FIND: Duration = Duration::from_millis(1500);

/// Longer than a program waits for its news.
const CONTROL_WAIT: Duration = Duration::from_secs(25);
const MAX_CONTROL: u64 = 256 << 10;

fn control(shared: &Arc<FrontShared>, session: &str, text: &str) -> Result<String, String> {
    let link = shared.get_or_connect(session)?;
    let info = link.call(HolderRequest::ProcessInfo);
    let HolderReply::ProcessInfo { foreground_pid, .. } = info.map_err(|err| err.to_string())?
    else {
        return Err("unexpected process info reply".into());
    };
    let Some(path) = agent_log::control(foreground_pid) else {
        return Ok(String::new());
    };
    let ask = || {
        let mut stream = UnixStream::connect(&path)?;
        stream.set_read_timeout(Some(CONTROL_WAIT))?;
        stream.set_write_timeout(Some(CONTROL_WAIT))?;
        stream.write_all(format!("{}\n", text.replace('\n', " ")).as_bytes())?;
        let mut answer = String::new();
        BufReader::new(stream.take(MAX_CONTROL)).read_line(&mut answer)?;
        io::Result::Ok(answer.trim_end().to_owned())
    };
    ask().map_err(|err| format!("the program does not answer: {err}"))
}

/// The log of the agent in a session, when it is not `known` any more or after `wait`.
fn wait_log(
    shared: &Arc<FrontShared>,
    session: &str,
    hint: &str,
    wait: Duration,
    known: impl Fn(&AgentLog) -> bool,
) -> Result<AgentLog, String> {
    let until = Instant::now() + wait;
    let mut finder = Finder::default();
    loop {
        let link = shared.get_or_connect(session)?;
        let info = link.call(HolderRequest::ProcessInfo);
        let leader = match info.map_err(|err| err.to_string())? {
            HolderReply::ProcessInfo { foreground_pid, .. } => foreground_pid,
            HolderReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected process info reply".into()),
        };
        let mut log = finder.find(leader, hint);
        shared.logs.lock().insert(session.to_owned(), log.clone());
        let found = Instant::now();
        loop {
            // A log that is not there is no news either.
            let news = !known(&log);
            if news || Instant::now() >= until || shared.stop.load(Ordering::Relaxed) {
                return Ok(log);
            }
            thread::sleep(LOG_LOOK);
            let gone = log.certainty != Certainty::Empty && !log.file.is_empty() && !log.refresh();
            if gone || found.elapsed() >= LOG_FIND {
                break;
            }
        }
    }
}

fn open_udp_transport(
    shared: &Arc<FrontShared>,
    bind_ip: Option<&str>,
) -> io::Result<(u16, [u8; 32])> {
    let ip: IpAddr = match bind_ip {
        Some(s) if !s.is_empty() => s
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid bind_ip"))?,
        _ => "0.0.0.0".parse().unwrap(),
    };
    let socket = UdpSocket::bind(SocketAddr::new(ip, 0))?;
    let port = socket.local_addr()?.port();
    socket.set_read_timeout(Some(Duration::from_millis(150)))?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    let key = crypto::random_key()?;

    let rx_socket = socket.try_clone()?;
    let udp_state = Arc::new(UdpState {
        sender: UdpSender::new(socket, key, DIR_SERVER_TO_CLIENT),
        peer: Mutex::new(None),
        last_rx: Mutex::new(Instant::now()),
    });
    let mut transport = shared.udp.lock();
    if transport.is_some() {
        return Err(io::Error::other("UDP already open"));
    }
    *transport = Some(udp_state.clone());
    drop(transport);

    let rx_shared = shared.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let mut replay = ReplayWindow::new();
        let mut reassembler = Reassembler::new();
        while !rx_shared.stop.load(Ordering::Relaxed) {
            let Ok((n, src)) = rx_socket.recv_from(&mut buf) else {
                continue;
            };
            let Some(dgram) = udp::decode_datagram(&key, DIR_CLIENT_TO_SERVER, &buf[..n]) else {
                continue;
            };
            if !replay.accept(dgram.nonce) {
                continue;
            }
            // Roaming: any authenticated packet updates the peer address without a new ssh.
            *udp_state.peer.lock() = Some(src);
            *udp_state.last_rx.lock() = Instant::now();
            match dgram.kind {
                DatagramKind::Ping => {
                    let _ = udp_state.sender.send_kind(
                        src,
                        DatagramKind::Pong,
                        dgram.channel,
                        &dgram.payload,
                    );
                }
                DatagramKind::Close => {
                    rx_shared.stop.store(true, Ordering::Relaxed);
                    break;
                }
                DatagramKind::ClientFrame => {
                    let Some(frame) = reassembler.push(dgram.channel, &dgram.payload) else {
                        continue;
                    };
                    if frame.len() < 9 {
                        continue;
                    }
                    let tag = frame[0];
                    let req_id = u64::from_le_bytes(frame[1..9].try_into().unwrap());
                    let body = &frame[9..];
                    match ClientRequest::decode(tag, body) {
                        Ok(Some(req)) => handle_client_request(&rx_shared, req_id, req),
                        Ok(None) => {
                            rx_shared
                                .send_client(req_id, ClientReply::Failed(UNKNOWN_REQUEST.into()));
                        }
                        Err(err) => {
                            rx_shared.send_client(req_id, ClientReply::Failed(err.to_string()));
                        }
                    }
                }
                _ => {}
            }
        }
    });

    Ok((port, key))
}

#[cfg(target_os = "linux")]
fn watch_sessions_dir(shared: Arc<FrontShared>) {
    let dir = paths::sessions_dir(&shared.state_dir);
    let Ok(dir_c) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return;
    };
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        // Fallback if inotify is unavailable.
        while !shared.stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(200));
            if shared.subscribed_mask.load(Ordering::Relaxed) != 0 {
                shared.sync_holders_for_subscribe(true);
            }
        }
        return;
    }
    let mask = libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_DELETE;
    let _wd = unsafe { libc::inotify_add_watch(fd, dir_c.as_ptr(), mask) };
    let mut buf = [0u8; 4096];
    while !shared.stop.load(Ordering::Relaxed) {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 150) };
        if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
            while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
            if shared.subscribed_mask.load(Ordering::Relaxed) != 0 {
                shared.sync_holders_for_subscribe(true);
            }
        }
    }
    unsafe {
        libc::close(fd);
    }
}

#[cfg(not(target_os = "linux"))]
fn watch_sessions_dir(shared: Arc<FrontShared>) {
    while !shared.stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(200));
        if shared.subscribed_mask.load(Ordering::Relaxed) != 0 {
            shared.sync_holders_for_subscribe(true);
        }
    }
}

/// Convenience helper for one-shot holder RPC calls from the CLI.
pub fn call_holder(path: &Path, req: HolderRequest) -> io::Result<HolderReply> {
    let (stream, ..) = holder::connect_holder(path)?;
    stream.set_read_timeout(Some(holder::HOLDER_TIMEOUT))?;
    let mut w = BufWriter::new(stream.try_clone()?);
    let (tag, body) = req.encode();
    write_frame(&mut w, tag, 2, &body)?;
    let mut r = BufReader::new(stream);
    loop {
        let frame = read_frame(&mut r)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "holder closed"))?;
        if frame.req_id != 2 {
            continue;
        }
        return HolderReply::decode(frame.tag, &frame.body)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown holder reply"));
    }
}

/// Simple synchronous wrapper around a connected `ClientRequest` stream (for tests/clients).
pub struct FrontClient {
    writer: StdMutex<BufWriter<Box<dyn Write + Send>>>,
    reader: StdMutex<BufReader<Box<dyn Read + Send>>>,
    next_id: AtomicU64,
}

impl FrontClient {
    pub fn new(reader: Box<dyn Read + Send>, writer: Box<dyn Write + Send>) -> Self {
        Self {
            writer: StdMutex::new(BufWriter::new(writer)),
            reader: StdMutex::new(BufReader::new(reader)),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn send(&self, req: ClientRequest) -> io::Result<u64> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tag, body) = req.encode();
        write_frame(&mut *self.writer.lock().unwrap(), tag, id, &body)?;
        Ok(id)
    }

    pub fn recv(&self) -> io::Result<Option<(u64, ClientReply)>> {
        let mut r = self.reader.lock().unwrap();
        loop {
            let Some(frame) = read_frame(&mut *r)? else {
                return Ok(None);
            };
            if let Some(reply) = ClientReply::decode(frame.tag, &frame.body)? {
                return Ok(Some((frame.req_id, reply)));
            }
        }
    }

    pub fn call(&self, req: ClientRequest) -> io::Result<ClientReply> {
        let id = self.send(req)?;
        loop {
            let Some((rid, reply)) = self.recv()? else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "front closed connection",
                ));
            };
            if rid == id {
                return Ok(reply);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn oversized_stream_data_is_discarded_without_losing_framing() {
        let data = vec![1; crate::streams::WINDOW as usize + 1];
        let (tag, body) = ClientRequest::StreamData { stream: 7, data }.encode();
        let mut bytes = Vec::new();
        write_frame(&mut bytes, tag, 1, &body).unwrap();
        write_frame(&mut bytes, 3, 2, &[]).unwrap();
        let mut r = bytes.as_slice();
        let (mut frame, size) = crate::proto::read_frame_header(&mut r, crate::proto::MAX_FRAME)
            .unwrap()
            .unwrap();
        assert_eq!(
            read_request_body(&mut r, &mut frame, size).unwrap(),
            Some(7)
        );
        assert_eq!(frame.body.len(), 8);
        assert_eq!(read_frame(&mut r).unwrap().unwrap().req_id, 2);
    }

    #[test]
    fn disconnect_wakes_pending_calls_without_the_writer_lock() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let link = Arc::new(HolderLink {
            session_id: "old".into(),
            minor: PROTOCOL_MINOR,
            stream: stream.try_clone().unwrap(),
            writer: Mutex::new(BufWriter::new(stream)),
            next_req: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            dead: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::channel();
        link.pending.lock().insert(1, tx);
        let writer = link.writer.lock();
        let other = link.clone();
        let worker = thread::spawn(move || other.disconnect());
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(writer);
        assert!(matches!(result, Err(mpsc::RecvTimeoutError::Disconnected)));
        worker.join().unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert!(link.call(HolderRequest::Info).is_err());
    }
}
