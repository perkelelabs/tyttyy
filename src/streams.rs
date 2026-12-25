//! Streams inside the connection of a client: to a TCP port on loopback, or a part of the log of
//! an agent. Each side sends only as much as the other one allowed.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, Weak};
use std::thread;
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

use crate::agent_log::AgentLog;
use crate::outbox::{Flow, Outbox};
use crate::proto::ClientReply;

/// The most data in one frame: a terminal waits for one frame at most.
const CHUNK: usize = 16 << 10;
/// What a client can send before the program at the port took it.
pub(crate) const WINDOW: u32 = 256 << 10;
const MAX_STREAMS: usize = 256;
const CONNECT_WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct State {
    /// What the client can take.
    credit: u64,
    inbox: VecDeque<u8>,
    closed: bool,
}

struct Stream {
    id: u32,
    req_id: u64,
    socket: OnceLock<TcpStream>,
    state: Mutex<State>,
    changed: Condvar,
    flow: Arc<Flow>,
}

impl Stream {
    fn new(req_id: u64, id: u32, window: u32) -> Self {
        Self {
            id,
            req_id,
            socket: OnceLock::new(),
            state: Mutex::new(State {
                credit: u64::from(window),
                ..State::default()
            }),
            changed: Condvar::new(),
            flow: Arc::default(),
        }
    }

    fn close(&self) {
        self.state.lock().closed = true;
        self.changed.notify_all();
        if let Some(socket) = self.socket.get() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

#[derive(Default)]
struct Registry {
    open: HashMap<u32, Arc<Stream>>,
    // Cancelled connects and workers flushing the last writes still cost threads.
    live: Vec<Weak<Stream>>,
}

impl Registry {
    fn insert(&mut self, stream: &Arc<Stream>) -> Result<(), &'static str> {
        self.live.retain(|entry| entry.strong_count() != 0);
        if self.live.len() >= MAX_STREAMS {
            return Err("too many streams");
        }
        if self
            .open
            .get(&stream.id)
            .is_some_and(|old| !old.flow.ended())
        {
            return Err("the stream is open already");
        }
        self.live.push(Arc::downgrade(stream));
        self.open.insert(stream.id, stream.clone());
        Ok(())
    }
}

/// The open streams of one client.
pub struct Streams {
    out: Arc<Outbox>,
    registry: Mutex<Registry>,
}

impl Streams {
    pub fn new(out: Arc<Outbox>) -> Arc<Self> {
        Arc::new(Self {
            out,
            registry: Mutex::default(),
        })
    }

    /// Opens a stream on a thread of its own, which also sends the reply.
    pub fn open_port(self: &Arc<Self>, req_id: u64, id: u32, window: u32, port: u16) {
        let stream = Arc::new(Stream::new(req_id, id, window));
        self.start(stream, move |streams, stream| streams.port(stream, port));
    }

    /// `None`: the client asks for a log that the session does not have now.
    pub fn open_log(
        self: &Arc<Self>,
        req_id: u64,
        id: u32,
        window: u32,
        log: Option<AgentLog>,
        from: u64,
        len: u64,
    ) {
        let stream = Arc::new(Stream::new(req_id, id, window));
        // The client writes nothing.
        stream.flow.input_ended.store(true, Ordering::SeqCst);
        self.start(stream, move |streams, stream| {
            let log = log.ok_or_else(|| io::Error::other("the log is another file now"))?;
            let mut file = log.open()?;
            file.seek(SeekFrom::Start(from))?;
            streams.send(stream, file.take(len))
        });
    }

    fn start(
        self: &Arc<Self>,
        stream: Arc<Stream>,
        run: impl FnOnce(&Arc<Self>, &Arc<Stream>) -> io::Result<()> + Send + 'static,
    ) {
        let inserted = self.registry.lock().insert(&stream);
        if let Err(why) = inserted {
            return self
                .out
                .push(stream.req_id, ClientReply::Failed(why.into()));
        }
        let (streams, worker) = (self.clone(), stream.clone());
        let started = thread::Builder::new()
            .name("tyttyy-stream".into())
            .spawn(move || {
                if let Err(err) = run(&streams, &worker) {
                    streams.abort(&worker, Some(&err.to_string()));
                }
            });
        if started.is_err() {
            self.abort(&stream, Some("no thread for the stream"));
        }
    }

    /// Sends what `from` has, and the end.
    fn send(&self, stream: &Arc<Stream>, mut from: impl Read) -> io::Result<()> {
        let opened = ClientReply::Opened { window: 0 };
        if !self.out.push_stream(&stream.flow, stream.req_id, opened) {
            return Ok(());
        }
        let mut buf = vec![0; CHUNK];
        loop {
            let n = from.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let mut sent = 0;
            while sent < n {
                let mut state = stream.state.lock();
                while state.credit == 0 && !state.closed {
                    stream.changed.wait(&mut state);
                }
                if state.closed {
                    return Ok(());
                }
                let part = ((n - sent) as u64).min(state.credit) as usize;
                state.credit -= part as u64;
                drop(state);
                let reply = ClientReply::StreamData {
                    stream: stream.id,
                    data: buf[sent..sent + part].to_vec(),
                };
                if !self.out.push_stream(&stream.flow, 0, reply) {
                    return Ok(());
                }
                sent += part;
            }
        }
        let end = ClientReply::StreamEnd {
            stream: stream.id,
            error: None,
        };
        // With the input ended this end is the last thing of the stream.
        self.out.push_stream(&stream.flow, 0, end);
        self.remove(stream);
        Ok(())
    }

    fn get(&self, id: u32) -> Option<Arc<Stream>> {
        self.registry.lock().open.get(&id).cloned()
    }

    fn remove(&self, stream: &Arc<Stream>) {
        let mut registry = self.registry.lock();
        // The client can use the number again.
        if registry
            .open
            .get(&stream.id)
            .is_some_and(|now| Arc::ptr_eq(now, stream))
        {
            registry.open.remove(&stream.id);
        }
    }

    /// Data that the client sent. Only credit already issued counts, even when
    /// the port has consumed part of the window and a grant is pending.
    pub fn data(&self, id: u32, data: Vec<u8>) {
        let Some(stream) = self.get(id) else {
            return;
        };
        let mut state = stream.state.lock();
        if data.is_empty() || state.closed || stream.flow.input_ended.load(Ordering::Relaxed) {
            return;
        }
        if !stream.flow.take(data.len()) {
            drop(state);
            self.abort(&stream, Some("more data than allowed"));
            return;
        }
        state.inbox.extend(data);
        stream.changed.notify_all();
    }

    pub(crate) fn excess(&self, id: u32) {
        if let Some(stream) = self.get(id) {
            self.abort(&stream, Some("more data than allowed"));
        }
    }

    pub fn credit(&self, id: u32, bytes: u32) {
        if let Some(stream) = self.get(id) {
            let mut state = stream.state.lock();
            state.credit = state.credit.saturating_add(u64::from(bytes));
            stream.changed.notify_all();
        }
    }

    /// The client sends nothing more, or with abort it wants nothing more either.
    pub fn end(&self, id: u32, abort: bool) {
        let Some(stream) = self.get(id) else {
            return;
        };
        if abort {
            self.abort(&stream, None);
            return;
        }
        {
            let _state = stream.state.lock();
            stream.flow.input_ended.store(true, Ordering::SeqCst);
            stream.changed.notify_all();
        }
        if stream.flow.ended() {
            self.remove(&stream);
        }
    }

    /// The client is gone.
    pub fn close_all(&self) {
        let registry = std::mem::take(&mut *self.registry.lock());
        for stream in registry.live.iter().filter_map(Weak::upgrade) {
            self.out.cancel(&stream.flow);
            stream.close();
        }
    }

    fn abort(&self, stream: &Arc<Stream>, why: Option<&str>) {
        let Some(opened) = self.out.cancel(&stream.flow) else {
            return;
        };
        stream.close();
        self.remove(stream);
        if !opened {
            self.out.push(
                stream.req_id,
                ClientReply::Failed(why.unwrap_or("stream cancelled").into()),
            );
        } else if let Some(why) = why {
            self.out.push_bulk(ClientReply::StreamEnd {
                stream: stream.id,
                error: Some(why.into()),
            });
        }
    }

    /// At the exact window boundary the next read might be EOF. Peek before
    /// waiting for credit so the peer can wait for the end without granting more.
    fn read(stream: &Stream, mut from: &TcpStream, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = stream.state.lock();
        if state.credit == 0 && !state.closed {
            drop(state);
            if from.peek(&mut buf[..1])? == 0 {
                return Ok(0);
            }
            state = stream.state.lock();
            while state.credit == 0 && !state.closed {
                stream.changed.wait(&mut state);
            }
        }
        if state.closed {
            return Ok(0);
        }
        let most = state.credit.min(CHUNK as u64) as usize;
        drop(state);
        let n = from.read(&mut buf[..most])?;
        stream.state.lock().credit -= n as u64;
        Ok(n)
    }

    fn output(&self, stream: &Arc<Stream>, from: TcpStream) {
        let mut buf = vec![0; CHUNK];
        let error = loop {
            match Self::read(stream, &from, &mut buf) {
                Ok(0) => break None,
                Ok(n) => {
                    let reply = ClientReply::StreamData {
                        stream: stream.id,
                        data: buf[..n].to_vec(),
                    };
                    if !self.out.push_stream(&stream.flow, 0, reply) {
                        return;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => break Some(err.to_string()),
            }
        };
        let failed = error.is_some();
        let reply = ClientReply::StreamEnd {
            stream: stream.id,
            error,
        };
        if self.out.push_stream(&stream.flow, 0, reply) {
            if failed {
                stream.close();
            }
            if failed || stream.flow.ended() {
                self.remove(stream);
            }
        }
    }

    fn port(self: &Arc<Self>, stream: &Arc<Stream>, port: u16) -> io::Result<()> {
        let connect = |ip: IpAddr| {
            if stream.state.lock().closed {
                return Err(io::Error::other("stream cancelled"));
            }
            TcpStream::connect_timeout(&SocketAddr::new(ip, port), CONNECT_WAIT)
        };
        let socket = connect(Ipv4Addr::LOCALHOST.into())
            .or_else(|err| connect(Ipv6Addr::LOCALHOST.into()).map_err(|_| err))?;
        socket.set_nodelay(true)?;
        socket.set_write_timeout(Some(Duration::from_secs(60)))?;
        let (from, to) = (socket.try_clone()?, socket.try_clone()?);
        let _ = stream.socket.set(socket);
        if stream.state.lock().closed {
            return Ok(());
        }
        let (streams, input) = (self.clone(), stream.clone());
        thread::Builder::new()
            .name("tyttyy-stream-in".into())
            .spawn(move || streams.input(&input, to))?;
        let reply = ClientReply::Opened { window: WINDOW };
        if self.out.push_stream(&stream.flow, stream.req_id, reply) {
            self.output(stream, from);
        } else {
            stream.close();
            self.remove(stream);
        }
        Ok(())
    }

    /// Writes what the client sent to the port.
    fn input(&self, stream: &Arc<Stream>, mut to: TcpStream) {
        let mut taken = 0;
        let mut buf = Vec::with_capacity(CHUNK);
        loop {
            let mut state = stream.state.lock();
            while state.inbox.is_empty()
                && !stream.flow.input_ended.load(Ordering::Relaxed)
                && !state.closed
            {
                stream.changed.wait(&mut state);
            }
            if state.closed {
                return;
            }
            if state.inbox.is_empty() {
                break;
            }
            let n = CHUNK.min(state.inbox.len());
            buf.clear();
            buf.extend(state.inbox.drain(..n));
            drop(state);
            if let Err(err) = to.write_all(&buf) {
                // Preserve already queued replies, but never grant credit for discarded input.
                let reply = ClientReply::StreamEnd {
                    stream: stream.id,
                    error: Some(err.to_string()),
                };
                self.out.push_stream(&stream.flow, 0, reply);
                stream.close();
                self.remove(stream);
                return;
            }
            taken += n as u32;
            if taken >= WINDOW / 4 {
                let reply = ClientReply::StreamCredit {
                    stream: stream.id,
                    bytes: taken,
                };
                if !self.out.push_stream(&stream.flow, 0, reply) {
                    return;
                }
                taken = 0;
            }
        }
        let _ = to.shutdown(Shutdown::Write);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn register(streams: &Streams) -> Arc<Stream> {
        let stream = Arc::new(Stream::new(1, 7, 0));
        streams.registry.lock().insert(&stream).unwrap();
        stream
    }

    #[test]
    fn drained_bytes_do_not_count_as_credit_until_granted() {
        let out = Arc::new(Outbox::default());
        let streams = Streams::new(out.clone());
        let stream = register(&streams);
        out.push_stream(&stream.flow, 1, ClientReply::Opened { window: WINDOW });
        assert!(!stream.flow.take(1));
        assert!(matches!(out.next(), Some((1, ClientReply::Opened { .. }))));
        streams.data(7, vec![1; WINDOW as usize]);
        stream.state.lock().inbox.clear();
        out.push_stream(
            &stream.flow,
            0,
            ClientReply::StreamCredit {
                stream: 7,
                bytes: WINDOW,
            },
        );
        streams.data(7, vec![2]);
        assert!(stream.state.lock().inbox.is_empty());
        assert!(streams.get(7).is_none());
        out.close();
        assert!(matches!(
            out.next(),
            Some((
                0,
                ClientReply::StreamEnd {
                    stream: 7,
                    error: Some(_)
                }
            ))
        ));
        assert!(out.next().is_none());
    }

    #[test]
    fn abort_before_open_replies_once_and_cannot_affect_reuse() {
        let out = Arc::new(Outbox::default());
        let streams = Streams::new(out.clone());
        let old = register(&streams);
        streams.data(7, vec![]);
        assert!(old.state.lock().inbox.is_empty());
        out.push_stream(&old.flow, 1, ClientReply::Opened { window: WINDOW });
        streams.end(7, true);
        let new = register(&streams);
        streams.abort(&old, Some("late connect error"));
        streams.remove(&old);
        assert!(Arc::ptr_eq(&streams.get(7).unwrap(), &new));
        assert!(!out.push_stream(&old.flow, 1, ClientReply::Opened { window: WINDOW }));
        out.close();
        assert!(matches!(out.next(), Some((1, ClientReply::Failed(_)))));
        assert!(out.next().is_none());
    }

    #[test]
    fn a_reused_number_does_not_hide_workers_from_shutdown() {
        let out = Arc::new(Outbox::default());
        let streams = Streams::new(out.clone());
        let old = register(&streams);
        streams.end(7, false);
        assert!(streams.get(7).is_some());
        out.push_stream(
            &old.flow,
            0,
            ClientReply::StreamEnd {
                stream: 7,
                error: None,
            },
        );
        let new = register(&streams);
        assert!(!out.push_stream(
            &old.flow,
            0,
            ClientReply::StreamEnd {
                stream: 7,
                error: Some("late".into())
            },
        ));
        assert!(out.push_stream(
            &old.flow,
            0,
            ClientReply::StreamCredit {
                stream: 7,
                bytes: 42
            },
        ));
        out.close();
        assert!(matches!(
            out.next(),
            Some((0, ClientReply::StreamEnd { error: None, .. }))
        ));
        assert!(out.next().is_none());
        streams.close_all();
        assert!(old.state.lock().closed);
        assert!(new.state.lock().closed);
    }

    #[test]
    fn cancelled_workers_count_until_they_return() {
        let mut registry = Registry::default();
        let mut workers = Vec::new();
        for _ in 0..MAX_STREAMS {
            let stream = Arc::new(Stream::new(1, 7, 0));
            registry.insert(&stream).unwrap();
            registry.open.remove(&7);
            workers.push(stream);
        }
        let next = Arc::new(Stream::new(2, 7, 0));
        assert_eq!(registry.insert(&next), Err("too many streams"));
        workers.pop();
        registry.insert(&next).unwrap();
    }

    #[test]
    fn failed_port_writes_never_return_credit() {
        let out = Arc::new(Outbox::default());
        let streams = Streams::new(out.clone());
        let stream = register(&streams);
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let _peer = server.accept().unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        out.push_stream(&stream.flow, 1, ClientReply::Opened { window: WINDOW });
        assert!(out.next().is_some());
        streams.data(7, vec![1; WINDOW as usize]);
        streams.end(7, false);
        streams.input(&stream, client);
        out.close();
        assert!(matches!(
            out.next(),
            Some((0, ClientReply::StreamEnd { error: Some(_), .. }))
        ));
        assert!(out.next().is_none());
    }

    #[test]
    fn eof_at_the_window_boundary_still_allows_writes() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let (mut peer, _) = server.accept().unwrap();
        peer.write_all(b"a").unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        let stream = Stream::new(1, 7, 1);
        let mut buf = [0; CHUNK];
        assert_eq!(Streams::read(&stream, &client, &mut buf).unwrap(), 1);
        assert_eq!(Streams::read(&stream, &client, &mut buf).unwrap(), 0);
        client.write_all(b"b").unwrap();
        peer.read_exact(&mut buf[..1]).unwrap();
        assert_eq!(buf[0], b'b');
    }
}
