//! Remote client (`tyttyy --host <host> ...`) with encrypted ChaCha20-Poly1305 UDP transport.
//!
//! Opens `ssh <host> tyttyy serve` (or `TYTTYY_TRANSPORT` for tests), negotiates an ephemeral
//! UDP port and 256-bit in-memory key via `OpenUdp`, probes with `Ping`/`Pong`, and runs the
//! client protocol directly over authenticated encrypted UDP (falling back transparently to
//! SSH stdio if UDP does not pass).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, BufReader, BufWriter};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::proto::{
    ANSWER_MINOR, ClientReply, ClientRequest, PROTOCOL_MAJOR, PROTOCOL_MINOR, read_frame,
    write_frame,
};
use crate::udp::{
    self, DIR_CLIENT_TO_SERVER, DIR_SERVER_TO_CLIENT, DatagramKind, Reassembler, ReplayWindow,
    UdpSender,
};

const UDP_PROBE_TIMEOUT: Duration = Duration::from_millis(600);
const UDP_PROBE_RETRY: Duration = Duration::from_millis(200);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const RETRANSMIT_INTERVAL: Duration = Duration::from_millis(200);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// The transport command of the bridge, 0 without one ([`end_transport`]).
static BRIDGE_TRANSPORT: AtomicI32 = AtomicI32::new(0);

/// A signal ends the bridge: end its transport too. An ssh that still connects does not see
/// that its input ended, and would stay for minutes.
extern "C" fn end_transport(signal: libc::c_int) {
    // Only calls that are safe in a signal handler.
    let pid = BRIDGE_TRANSPORT.load(Ordering::Relaxed);
    unsafe {
        if pid > 0 {
            libc::kill(pid, libc::SIGTERM);
        }
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

struct UdpClient {
    server_addr: SocketAddr,
    key: [u8; 32],
    sender: Mutex<UdpSender>,
    socket: Mutex<UdpSocket>,
}

impl UdpClient {
    fn rebind(&self) -> io::Result<()> {
        let bind_addr = if self.server_addr.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let new_sock = UdpSocket::bind(bind_addr)?;
        new_sock.set_read_timeout(Some(Duration::from_millis(150)))?;
        let next_nonce = self.sender.lock().next_nonce();
        let new_sender = UdpSender::with_nonce_start(
            new_sock.try_clone()?,
            self.key,
            DIR_CLIENT_TO_SERVER,
            next_nonce,
        );
        *self.sender.lock() = new_sender;
        *self.socket.lock() = new_sock;
        Ok(())
    }

    fn send_kind(&self, kind: DatagramKind, channel: u32, payload: &[u8]) -> io::Result<()> {
        let res = self
            .sender
            .lock()
            .send_kind(self.server_addr, kind, channel, payload);
        if is_roam_error(&res) && self.rebind().is_ok() {
            return self
                .sender
                .lock()
                .send_kind(self.server_addr, kind, channel, payload);
        }
        res
    }

    fn send_frame(&self, channel: u32, req_id: u64, req: &ClientRequest) -> io::Result<()> {
        let (tag, body) = req.encode();
        let mut framed = Vec::with_capacity(9 + body.len());
        framed.push(tag);
        framed.extend_from_slice(&req_id.to_le_bytes());
        framed.extend_from_slice(&body);
        let res = self.sender.lock().send_frame(
            self.server_addr,
            DatagramKind::ClientFrame,
            channel,
            &framed,
        );
        if is_roam_error(&res) && self.rebind().is_ok() {
            return self.sender.lock().send_frame(
                self.server_addr,
                DatagramKind::ClientFrame,
                channel,
                &framed,
            );
        }
        res
    }
}

fn is_roam_error(res: &io::Result<()>) -> bool {
    let Err(err) = res else {
        return false;
    };
    matches!(
        err.raw_os_error(),
        Some(libc::ENETUNREACH)
            | Some(libc::EHOSTUNREACH)
            | Some(libc::EINVAL)
            | Some(libc::ENETDOWN)
    )
}

#[derive(Clone, Debug)]
struct UnackedInput {
    /// `Input` or `Answer`.
    request: ClientRequest,
    seq: u64,
    last_sent: Instant,
}

#[derive(Default)]
struct ReliabilityState {
    last_offset: BTreeMap<String, u64>,
    client_keys: BTreeMap<String, String>,
    unacked_inputs: BTreeMap<String, VecDeque<UnackedInput>>,
}

/// Connected remote `tyttyy serve` client using encrypted UDP (with SSH stdio fallback).
pub struct RemoteFront {
    host: String,
    client_key: String,
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<BufWriter<ChildStdin>>>,
    udp: Option<Arc<UdpClient>>,
    server_minor: u16,
    next_req: AtomicU64,
    pending: Arc<Mutex<HashMap<u64, Sender<ClientReply>>>>,
    events_rx: Mutex<Receiver<ClientReply>>,
    stop: Arc<AtomicBool>,
    reliability: Arc<Mutex<ReliabilityState>>,
    last_keepalive: Mutex<Instant>,
    rx_thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl RemoteFront {
    pub fn connect(host: &str, allow_udp: bool, verbose: bool) -> Result<Self, String> {
        let (front, _) = Self::connect_inner(host, allow_udp, verbose, None)?;
        Ok(front)
    }

    pub fn connect_bridge(
        host: &str,
        allow_udp: bool,
        verbose: bool,
    ) -> Result<(Self, Receiver<(u64, ClientReply)>), String> {
        let (tx, rx) = mpsc::channel();
        let (front, _) = Self::connect_inner(host, allow_udp, verbose, Some(tx))?;
        Ok((front, rx))
    }

    fn connect_inner(
        host: &str,
        allow_udp: bool,
        verbose: bool,
        bridge_tx: Option<Sender<(u64, ClientReply)>>,
    ) -> Result<(Self, ()), String> {
        let mut cmd = build_transport_command(host)?;
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to launch transport for '{host}': {e}"))?;
        BRIDGE_TRANSPORT.store(child.id().cast_signed(), Ordering::Relaxed);
        let stdin = child.stdin.take().ok_or("missing transport stdin")?;
        let stdout = child.stdout.take().ok_or("missing transport stdout")?;

        let mut writer = BufWriter::new(stdin);
        let mut reader = BufReader::new(stdout);

        // Hello handshake over stdio.
        let (tag, body) = ClientRequest::Hello {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
        }
        .encode();
        write_frame(&mut writer, tag, 1, &body).map_err(|e| format!("hello write: {e}"))?;
        let server_minor = match read_reply_for(&mut reader, 1)? {
            ClientReply::Hello { major, minor } if major == PROTOCOL_MAJOR => minor,
            ClientReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected hello reply from remote tyttyy".into()),
        };

        // Optional encrypted UDP upgrade.
        let udp = if allow_udp {
            match try_open_udp(host, &mut writer, &mut reader, verbose) {
                Ok(client) => Some(Arc::new(client)),
                Err(reason) => {
                    if verbose {
                        eprintln!("[tyttyy] udp unavailable ({reason}), using ssh stdio");
                    }
                    None
                }
            }
        } else {
            None
        };

        let pending: Arc<Mutex<HashMap<u64, Sender<ClientReply>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, events_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let reliability = Arc::new(Mutex::new(ReliabilityState::default()));

        let rx_thread = if let Some(udp_client) = udp.clone() {
            let p = pending.clone();
            let s = stop.clone();
            let rel = reliability.clone();
            thread::spawn(move || udp_rx_loop(udp_client, p, events_tx, bridge_tx, s, rel))
        } else {
            let p = pending.clone();
            let s = stop.clone();
            let rel = reliability.clone();
            thread::spawn(move || stdio_rx_loop(reader, p, events_tx, bridge_tx, s, rel))
        };

        let client_key = format!("cli-{}-{}", std::process::id(), crate::paths::now_unix_ms());

        Ok((
            Self {
                host: host.to_owned(),
                client_key,
                child: Mutex::new(Some(child)),
                stdin: Mutex::new(Some(writer)),
                udp,
                server_minor,
                next_req: AtomicU64::new(10),
                pending,
                events_rx: Mutex::new(events_rx),
                stop,
                reliability,
                last_keepalive: Mutex::new(Instant::now()),
                rx_thread: Mutex::new(Some(rx_thread)),
            },
            (),
        ))
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn client_key(&self) -> &str {
        &self.client_key
    }

    pub fn using_udp(&self) -> bool {
        self.udp.is_some()
    }

    pub fn send(&self, req: &ClientRequest) -> Result<(), String> {
        self.send_with_id(0, req)
    }

    fn send_with_id(&self, req_id: u64, req: &ClientRequest) -> Result<(), String> {
        if let Some(udp_client) = &self.udp {
            let channel = channel_for_request(req);
            udp_client
                .send_frame(channel, req_id, req)
                .map_err(|e| format!("udp send: {e}"))
        } else {
            let mut guard = self.stdin.lock();
            let Some(w) = guard.as_mut() else {
                return Err("transport closed".into());
            };
            let (tag, body) = req.encode();
            write_frame(w, tag, req_id, &body).map_err(|e| format!("stdio send: {e}"))
        }
    }

    pub fn call(&self, req: ClientRequest) -> Result<ClientReply, String> {
        let req_id = self.next_req.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().insert(req_id, tx);

        if let Err(err) = self.send_with_id(req_id, &req) {
            self.pending.lock().remove(&req_id);
            return Err(err);
        }

        // Older fronts do not cache replies by request ID.
        if self.udp.is_some() && retryable(&req) {
            let deadline = Instant::now() + REQUEST_TIMEOUT;
            let mut next_retry = Instant::now() + Duration::from_millis(300);
            loop {
                let wait = next_retry
                    .min(deadline)
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(10));
                match rx.recv_timeout(wait) {
                    Ok(reply) => return Ok(reply),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if Instant::now() >= deadline {
                            self.pending.lock().remove(&req_id);
                            return Err("remote request timed out".into());
                        }
                        if Instant::now() >= next_retry {
                            let _ = self.send_with_id(req_id, &req);
                            next_retry = Instant::now() + Duration::from_millis(500);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        self.pending.lock().remove(&req_id);
                        return Err("remote transport disconnected".into());
                    }
                }
            }
        }

        rx.recv_timeout(REQUEST_TIMEOUT).map_err(|_| {
            self.pending.lock().remove(&req_id);
            "remote request timed out".to_owned()
        })
    }

    /// Send input that is repeated over UDP until `input_ack` acknowledges it.
    pub fn send_reliable_input(
        &self,
        session: &str,
        seq: u64,
        data: Vec<u8>,
    ) -> Result<(), String> {
        let session = session.to_owned();
        self.send_reliable(0, seq, ClientRequest::Input { session, seq, data })
    }

    /// `request` is an `Input` or an `Answer` with the number `seq`.
    fn send_reliable(&self, req_id: u64, seq: u64, request: ClientRequest) -> Result<(), String> {
        let request = match request {
            ClientRequest::Answer { session, seq, data } if self.server_minor < ANSWER_MINOR => {
                ClientRequest::Input { session, seq, data }
            }
            request => request,
        };
        if self.udp.is_some()
            && let ClientRequest::Input { session, .. } | ClientRequest::Answer { session, .. } =
                &request
        {
            let mut rel = self.reliability.lock();
            rel.unacked_inputs
                .entry(session.clone())
                .or_default()
                .push_back(UnackedInput {
                    request: request.clone(),
                    seq,
                    last_sent: Instant::now(),
                });
        }
        self.send_with_id(req_id, &request)
    }

    /// Periodic maintenance for UDP: retransmit unacked inputs, request gap-fill if an
    /// `Output` offset jumped, and send keepalive pings.
    pub fn tick(&self) {
        let Some(udp_client) = &self.udp else {
            return;
        };
        let now = Instant::now();
        let to_retransmit: Vec<ClientRequest> = {
            let mut rel = self.reliability.lock();
            let mut out = Vec::new();
            for q in rel.unacked_inputs.values_mut() {
                for item in q.iter_mut() {
                    if now.saturating_duration_since(item.last_sent) >= RETRANSMIT_INTERVAL {
                        item.last_sent = now;
                        out.push(item.request.clone());
                    }
                }
            }
            out
        };
        for request in to_retransmit {
            let _ = self.send(&request);
        }

        let mut last = self.last_keepalive.lock();
        if now.saturating_duration_since(*last) >= KEEPALIVE_INTERVAL {
            *last = now;
            let _ = udp_client.send_kind(DatagramKind::Ping, 0, b"ka");
        }
    }

    pub fn recv_event_timeout(&self, timeout: Duration) -> Result<Option<ClientReply>, String> {
        match self.events_rx.lock().recv_timeout(timeout) {
            Ok(ev) => Ok(Some(ev)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("remote transport closed".into()),
        }
    }

    pub fn note_attach_offset(&self, session: &str, offset: u64) {
        self.reliability
            .lock()
            .last_offset
            .insert(session.to_owned(), offset);
    }

    pub fn note_client_key(&self, session: &str, client_key: &str) {
        if !client_key.is_empty() {
            self.reliability
                .lock()
                .client_keys
                .insert(session.to_owned(), client_key.to_owned());
        }
    }

    pub fn check_gap_fill(&self, session: &str, offset: u64, chunk_len: usize) {
        if self.udp.is_none() {
            return;
        }
        let expected_start = offset.saturating_sub(chunk_len as u64);
        let gap_fill = {
            let mut rel = self.reliability.lock();
            let prev = rel.last_offset.entry(session.to_owned()).or_insert(offset);
            if expected_start > *prev {
                let missing = *prev;
                *prev = offset;
                let client_key = rel
                    .client_keys
                    .get(session)
                    .cloned()
                    .unwrap_or_else(|| self.client_key.clone());
                Some((missing, client_key))
            } else {
                *prev = (*prev).max(offset);
                None
            }
        };
        if let Some((from_offset, client_key)) = gap_fill {
            let _ = self.send(&ClientRequest::Attach {
                session: session.to_owned(),
                role: crate::proto::Role::Writer,
                from_offset,
                force_writer: false,
                want_snapshot: false,
                client_key,
            });
        }
    }

    pub fn shutdown(&self) {
        if self.stop.swap(true, Ordering::Relaxed) {
            return;
        }
        if let Some(udp_client) = &self.udp {
            let _ = udp_client.send_kind(DatagramKind::Close, 0, b"bye");
        }
        drop(self.stdin.lock().take());
        if let Some(mut child) = self.child.lock().take() {
            // Over stdio it still sends what is on the way. A server before 1.3 can run on
            // although its input ended: do not wait for ever.
            let limit = if self.udp.is_some() { 250 } else { 3000 };
            let deadline = Instant::now() + Duration::from_millis(limit);
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(15));
            }
            let _ = child.kill();
            BRIDGE_TRANSPORT.store(0, Ordering::Relaxed);
            let _ = child.wait();
        }
        if let Some(handle) = self.rx_thread.lock().take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RemoteFront {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn retryable(req: &ClientRequest) -> bool {
    matches!(
        req,
        ClientRequest::Hello { .. }
            | ClientRequest::Sessions
            | ClientRequest::Attach { .. }
            | ClientRequest::Detach { .. }
            | ClientRequest::Ack { .. }
            | ClientRequest::Subscribe { .. }
            | ClientRequest::Report { .. }
            | ClientRequest::History { .. }
            | ClientRequest::ProcessInfo { .. }
            | ClientRequest::AgentLog { .. }
            | ClientRequest::Input { seq: 1.., .. }
            | ClientRequest::Answer { seq: 1.., .. }
            | ClientRequest::Resize { seq: 1.., .. }
    )
}

fn channel_for_request(req: &ClientRequest) -> u32 {
    match req {
        ClientRequest::Attach { session, .. }
        | ClientRequest::Detach { session }
        | ClientRequest::Input { session, .. }
        | ClientRequest::Answer { session, .. }
        | ClientRequest::Resize { session, .. }
        | ClientRequest::Ack { session, .. }
        | ClientRequest::Report { session, .. }
        | ClientRequest::History { session, .. }
        | ClientRequest::Kill { session, .. }
        | ClientRequest::Forget { session } => udp::channel_for_session(session),
        _ => 0,
    }
}

fn build_transport_command(host: &str) -> Result<Command, String> {
    if let Ok(custom) = std::env::var("TYTTYY_TRANSPORT") {
        let parts: Vec<&str> = custom.split_whitespace().collect();
        if let Some((prog, args)) = parts.split_first() {
            let mut cmd = Command::new(prog);
            cmd.args(args);
            return Ok(cmd);
        }
        return Err("TYTTYY_TRANSPORT is empty".into());
    }
    let mut cmd = Command::new("ssh");
    cmd.args(["-T", host, "tyttyy", "serve"]);
    Ok(cmd)
}

fn resolve_target_ip(host: &str) -> Result<IpAddr, String> {
    if let Ok(override_ip) = std::env::var("TYTTYY_UDP_HOST")
        && !override_ip.trim().is_empty()
    {
        return override_ip
            .trim()
            .parse::<IpAddr>()
            .map_err(|e| format!("invalid TYTTYY_UDP_HOST: {e}"));
    }
    let host_only = host.rsplit('@').next().unwrap_or(host);
    if let Ok(ip) = host_only.parse::<IpAddr>() {
        return Ok(ip);
    }
    let mut addrs = format!("{host_only}:0")
        .to_socket_addrs()
        .map_err(|e| format!("resolve {host_only}: {e}"))?;
    addrs
        .next()
        .map(|sa| sa.ip())
        .ok_or_else(|| format!("no address found for {host_only}"))
}

fn try_open_udp(
    host: &str,
    writer: &mut BufWriter<ChildStdin>,
    reader: &mut BufReader<ChildStdout>,
    verbose: bool,
) -> Result<UdpClient, String> {
    let target_ip = resolve_target_ip(host)?;
    let (tag, body) = ClientRequest::OpenUdp { bind_ip: None }.encode();
    write_frame(writer, tag, 2, &body).map_err(|e| format!("OpenUdp write: {e}"))?;
    let (port, key) = match read_reply_for(reader, 2)? {
        ClientReply::UdpReady { port, key } => (port, key),
        ClientReply::Failed(msg) => return Err(msg),
        _ => return Err("unexpected reply to OpenUdp".into()),
    };

    let server_addr = SocketAddr::new(target_ip, port);
    let bind_addr = if server_addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind_addr).map_err(|e| format!("udp bind: {e}"))?;
    sock.set_read_timeout(Some(UDP_PROBE_RETRY))
        .map_err(|e| format!("udp timeout: {e}"))?;
    let sender = UdpSender::new(
        sock.try_clone().map_err(|e| format!("udp clone: {e}"))?,
        key,
        DIR_CLIENT_TO_SERVER,
    );

    let start = Instant::now();
    let deadline = start + UDP_PROBE_TIMEOUT;
    let mut buf = [0u8; 2048];
    let mut sent = 0u32;
    loop {
        if sent < 2 {
            let _ = sender.send_kind(server_addr, DatagramKind::Ping, 0, b"probe");
            sent += 1;
        }
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some(dgram) = udp::decode_datagram(&key, DIR_SERVER_TO_CLIENT, &buf[..n])
                    && dgram.kind == DatagramKind::Pong
                {
                    let rtt = start.elapsed();
                    sock.set_read_timeout(Some(Duration::from_millis(150)))
                        .map_err(|e| format!("udp timeout: {e}"))?;
                    if verbose {
                        eprintln!(
                            "[tyttyy] udp connected to {server_addr} (rtt {:.1}ms)",
                            rtt.as_secs_f64() * 1000.0
                        );
                    }
                    return Ok(UdpClient {
                        server_addr,
                        key,
                        sender: Mutex::new(sender),
                        socket: Mutex::new(sock),
                    });
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    return Err(format!("no Pong from {server_addr}"));
                }
            }
            Err(err) => return Err(format!("udp probe error: {err}")),
        }
    }
}

fn read_reply_for(
    reader: &mut BufReader<ChildStdout>,
    target_req_id: u64,
) -> Result<ClientReply, String> {
    loop {
        let frame = read_frame(reader)
            .map_err(|e| format!("read: {e}"))?
            .ok_or("remote closed connection")?;
        if frame.req_id != target_req_id {
            continue;
        }
        if let Some(reply) =
            ClientReply::decode(frame.tag, &frame.body).map_err(|e| format!("decode: {e}"))?
        {
            return Ok(reply);
        }
    }
}

fn handle_incoming(
    req_id: u64,
    reply: ClientReply,
    pending: &Mutex<HashMap<u64, Sender<ClientReply>>>,
    events_tx: &Sender<ClientReply>,
    bridge_tx: Option<&Sender<(u64, ClientReply)>>,
    reliability: &Mutex<ReliabilityState>,
) {
    match &reply {
        ClientReply::Output {
            session, input_ack, ..
        }
        | ClientReply::EchoAck {
            session, input_ack, ..
        } => {
            if let Some(q) = reliability.lock().unacked_inputs.get_mut(session) {
                while q.front().is_some_and(|i| i.seq <= *input_ack) {
                    q.pop_front();
                }
            }
        }
        _ => {}
    }

    if let Some(tx) = bridge_tx {
        let _ = tx.send((req_id, reply));
        return;
    }

    if req_id != 0 {
        if let Some(tx) = pending.lock().remove(&req_id) {
            let _ = tx.send(reply);
        }
    } else {
        let _ = events_tx.send(reply);
    }
}

fn udp_rx_loop(
    udp_client: Arc<UdpClient>,
    pending: Arc<Mutex<HashMap<u64, Sender<ClientReply>>>>,
    events_tx: Sender<ClientReply>,
    bridge_tx: Option<Sender<(u64, ClientReply)>>,
    stop: Arc<AtomicBool>,
    reliability: Arc<Mutex<ReliabilityState>>,
) {
    let mut buf = [0u8; 2048];
    let mut replay = ReplayWindow::new();
    let mut reassembler = Reassembler::new();
    while !stop.load(Ordering::Relaxed) {
        let recv_res = {
            let sock = udp_client.socket.lock();
            sock.recv_from(&mut buf)
        };
        let Ok((n, _src)) = recv_res else {
            continue;
        };
        let Some(dgram) = udp::decode_datagram(&udp_client.key, DIR_SERVER_TO_CLIENT, &buf[..n])
        else {
            continue;
        };
        if !replay.accept(dgram.nonce) {
            continue;
        }
        match dgram.kind {
            DatagramKind::ServerFrame => {
                let Some(frame) = reassembler.push(dgram.channel, &dgram.payload) else {
                    continue;
                };
                if frame.len() < 9 {
                    continue;
                }
                let tag = frame[0];
                let req_id = u64::from_le_bytes(frame[1..9].try_into().unwrap());
                if let Ok(Some(reply)) = ClientReply::decode(tag, &frame[9..]) {
                    handle_incoming(
                        req_id,
                        reply,
                        &pending,
                        &events_tx,
                        bridge_tx.as_ref(),
                        &reliability,
                    );
                }
            }
            DatagramKind::Pong => {}
            _ => {}
        }
    }
}

fn stdio_rx_loop(
    mut reader: BufReader<ChildStdout>,
    pending: Arc<Mutex<HashMap<u64, Sender<ClientReply>>>>,
    events_tx: Sender<ClientReply>,
    bridge_tx: Option<Sender<(u64, ClientReply)>>,
    stop: Arc<AtomicBool>,
    reliability: Arc<Mutex<ReliabilityState>>,
) {
    while !stop.load(Ordering::Relaxed) {
        let Ok(Some(frame)) = read_frame(&mut reader) else {
            break;
        };
        if let Ok(Some(reply)) = ClientReply::decode(frame.tag, &frame.body) {
            handle_incoming(
                frame.req_id,
                reply,
                &pending,
                &events_tx,
                bridge_tx.as_ref(),
                &reliability,
            );
        }
    }
    pending.lock().clear();
}

/// Run a local stdio Client Protocol v1 bridge backed by a remote `tyttyy serve`
/// over encrypted UDP (with transparent SSH stdio fallback).
pub fn run_bridge_stdio(host: &str, allow_udp: bool, verbose: bool) -> Result<(), String> {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        unsafe {
            libc::signal(signal, end_transport as *const () as libc::sighandler_t);
        }
    }
    let (remote, bridge_rx) = RemoteFront::connect_bridge(host, allow_udp, verbose)?;
    let remote = Arc::new(remote);
    let stop = Arc::new(AtomicBool::new(false));
    let stdout = Arc::new(Mutex::new(BufWriter::new(io::stdout())));

    let out_remote = remote.clone();
    let out_stdout = stdout.clone();
    let out_stop = stop.clone();
    let stdout_thread = thread::spawn(move || {
        while let Ok((req_id, reply)) = bridge_rx.recv() {
            match &reply {
                ClientReply::Attached {
                    session, offset, ..
                } => {
                    out_remote.note_attach_offset(session, *offset);
                }
                ClientReply::Output {
                    session,
                    offset,
                    data,
                    ..
                } => {
                    out_remote.check_gap_fill(session, *offset, data.len());
                }
                _ => {}
            }
            let (tag, body) = reply.encode();
            let mut w = out_stdout.lock();
            if write_frame(&mut *w, tag, req_id, &body).is_err() {
                out_stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    });

    let tick_remote = remote.clone();
    let tick_stop = stop.clone();
    let ticker_thread = thread::spawn(move || {
        while !tick_stop.load(Ordering::Relaxed) {
            tick_remote.tick();
            thread::sleep(Duration::from_millis(100));
        }
    });

    let mut stdin = BufReader::new(io::stdin());
    let send_local_reply = |req_id: u64, reply: ClientReply| {
        let (tag, body) = reply.encode();
        let mut w = stdout.lock();
        write_frame(&mut *w, tag, req_id, &body)
    };

    while !stop.load(Ordering::Relaxed) {
        let frame = match read_frame(&mut stdin) {
            Ok(Some(f)) => f,
            Ok(None) | Err(_) => break,
        };
        let req = match ClientRequest::decode(frame.tag, &frame.body) {
            Ok(Some(r)) => r,
            Ok(None) => {
                if send_local_reply(frame.req_id, ClientReply::Failed("unknown request".into()))
                    .is_err()
                {
                    break;
                }
                continue;
            }
            Err(err) => {
                if send_local_reply(frame.req_id, ClientReply::Failed(err.to_string())).is_err() {
                    break;
                }
                continue;
            }
        };

        match req {
            ClientRequest::Hello { major, .. } => {
                if major != PROTOCOL_MAJOR {
                    let _ = send_local_reply(
                        frame.req_id,
                        ClientReply::Failed(format!("unsupported major version {major}")),
                    );
                    break;
                }
                if send_local_reply(
                    frame.req_id,
                    ClientReply::Hello {
                        major: PROTOCOL_MAJOR,
                        minor: PROTOCOL_MINOR,
                    },
                )
                .is_err()
                {
                    break;
                }
            }
            ClientRequest::OpenUdp { .. } => {
                if send_local_reply(
                    frame.req_id,
                    ClientReply::Failed("bridge already manages UDP".into()),
                )
                .is_err()
                {
                    break;
                }
            }
            ClientRequest::Attach {
                ref session,
                ref client_key,
                ..
            } => {
                remote.note_client_key(session, client_key);
                if remote.send_with_id(frame.req_id, &req).is_err() {
                    break;
                }
            }
            ClientRequest::Input { seq, .. } | ClientRequest::Answer { seq, .. } => {
                if remote.send_reliable(frame.req_id, seq, req).is_err() {
                    break;
                }
            }
            other => {
                if remote.send_with_id(frame.req_id, &other).is_err() {
                    break;
                }
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    remote.shutdown();
    let _ = ticker_thread.join();
    let _ = stdout_thread.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_udp_reply_cannot_repeat_a_spawn_or_signal() {
        assert!(!retryable(&ClientRequest::Spawn {
            name: None,
            command: vec!["cat".into()],
            cwd: None,
            env: vec![],
            size: Default::default(),
            tags: vec![],
        }));
        assert!(!retryable(&ClientRequest::Kill {
            session: "test".into(),
            signal: 15
        }));
        assert!(!retryable(&ClientRequest::Forget {
            session: "test".into()
        }));
        assert!(retryable(&ClientRequest::Sessions));
    }
}
