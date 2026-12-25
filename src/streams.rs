//! Streams inside the connection of a client: a TCP port on the loopback
//! of this machine. Each side
//! sends only as much as the other one allowed (credit), so a slow reader holds no memory and a
//! fast one does not fill the connection.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

use crate::outbox::Outbox;
use crate::proto::ClientReply;

/// The most data in one frame: a terminal waits for one frame at most.
const CHUNK: usize = 16 << 10;
/// What a client can send before the program at the port took it.
const WINDOW: u32 = 256 << 10;
const MAX_STREAMS: usize = 256;
const CONNECT_WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct State {
    /// What the client can take.
    credit: u64,
    inbox: VecDeque<Vec<u8>>,
    inbox_bytes: usize,
    input_ended: bool,
    output_ended: bool,
    closed: bool,
}

struct Stream {
    id: u32,
    socket: OnceLock<TcpStream>,
    state: Mutex<State>,
    changed: Condvar,
}

impl Stream {
    /// Waits until the client can take something: how much, at most a chunk. `None` when the
    /// stream is closed.
    fn credit(&self) -> Option<usize> {
        let mut state = self.state.lock();
        while state.credit == 0 && !state.closed {
            self.changed.wait(&mut state);
        }
        (!state.closed).then(|| state.credit.min(CHUNK as u64) as usize)
    }

    fn close(&self) {
        self.state.lock().closed = true;
        self.changed.notify_all();
        if let Some(socket) = self.socket.get() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

/// The open streams of one client.
pub struct Streams {
    out: Arc<Outbox>,
    open: Mutex<HashMap<u32, Arc<Stream>>>,
}

impl Streams {
    pub fn new(out: Arc<Outbox>) -> Arc<Self> {
        Arc::new(Self {
            out,
            open: Mutex::default(),
        })
    }

    /// Opens a stream on a thread of its own, which also sends the reply.
    pub fn open_port(self: &Arc<Self>, req_id: u64, id: u32, window: u32, port: u16) {
        let refuse = |why: &str| self.out.push(req_id, ClientReply::Failed(why.to_owned()));
        let stream = Arc::new(Stream {
            id,
            socket: OnceLock::new(),
            state: Mutex::new(State {
                credit: u64::from(window),
                ..State::default()
            }),
            changed: Condvar::new(),
        });
        {
            let mut open = self.open.lock();
            if open.len() >= MAX_STREAMS {
                return refuse("too many streams");
            }
            if open.contains_key(&id) {
                return refuse("the stream is open already");
            }
            open.insert(id, stream.clone());
        }
        let streams = self.clone();
        let started = thread::Builder::new()
            .name("tyttyy-stream".into())
            .spawn(move || {
                if let Err(err) = streams.port(req_id, &stream, port) {
                    streams.remove(&stream);
                    streams
                        .out
                        .push(req_id, ClientReply::Failed(err.to_string()));
                }
            });
        if started.is_err() {
            self.open.lock().remove(&id);
            refuse("no thread for the stream");
        }
    }

    fn remove(&self, stream: &Arc<Stream>) {
        let mut open = self.open.lock();
        // The client can use the number again.
        if (open.get(&stream.id)).is_some_and(|now| Arc::ptr_eq(now, stream)) {
            open.remove(&stream.id);
        }
    }

    /// Data that the client sent. It does not wait: this is the thread that also brings the
    /// input of the terminals.
    pub fn data(&self, id: u32, data: Vec<u8>) {
        // The rest of a stream that ended here comes until the client knows.
        let Some(stream) = self.open.lock().get(&id).cloned() else {
            return;
        };
        let mut state = stream.state.lock();
        if state.input_ended {
            return;
        }
        state.inbox_bytes += data.len();
        let too_much = state.inbox_bytes > WINDOW as usize;
        state.inbox.push_back(data);
        stream.changed.notify_all();
        drop(state);
        if too_much {
            self.fail(&stream, "more data than allowed");
        }
    }

    pub fn credit(&self, id: u32, bytes: u32) {
        if let Some(stream) = self.open.lock().get(&id) {
            let mut state = stream.state.lock();
            state.credit = state.credit.saturating_add(u64::from(bytes));
            stream.changed.notify_all();
        }
    }

    /// The client sends nothing more, or with `abort` it wants nothing more either.
    pub fn end(&self, id: u32, abort: bool) {
        let Some(stream) = self.open.lock().get(&id).cloned() else {
            return;
        };
        if abort {
            stream.close();
            self.remove(&stream);
            return;
        }
        stream.state.lock().input_ended = true;
        stream.changed.notify_all();
        self.remove_ended(&stream);
    }

    /// The client is gone.
    pub fn close_all(&self) {
        let streams = std::mem::take(&mut *self.open.lock());
        for stream in streams.values() {
            stream.close();
        }
    }

    fn fail(&self, stream: &Arc<Stream>, why: &str) {
        let was_closed = std::mem::replace(&mut stream.state.lock().closed, true);
        stream.close();
        self.remove(stream);
        if !was_closed {
            // Never waits long: this can be the thread that reads from the client.
            self.out.push(
                0,
                ClientReply::StreamEnd {
                    stream: stream.id,
                    error: Some(why.to_owned()),
                },
            );
        }
    }

    fn remove_ended(&self, stream: &Arc<Stream>) {
        let state = stream.state.lock();
        let ended = state.input_ended && state.output_ended && state.inbox.is_empty();
        drop(state);
        if ended {
            self.remove(stream);
        }
    }

    /// Sends what comes from the port until its end. An error ends the stream.
    fn output(&self, stream: &Arc<Stream>, mut from: TcpStream) {
        let mut buf = vec![0; CHUNK];
        while let Some(most) = stream.credit() {
            match from.read(&mut buf[..most]) {
                Ok(0) => {
                    stream.state.lock().output_ended = true;
                    self.out.push_bulk(ClientReply::StreamEnd {
                        stream: stream.id,
                        error: None,
                    });
                    self.remove_ended(stream);
                    return;
                }
                Ok(n) => {
                    let mut state = stream.state.lock();
                    if state.closed {
                        return;
                    }
                    state.credit -= n as u64;
                    drop(state);
                    self.out.push_bulk(ClientReply::StreamData {
                        stream: stream.id,
                        data: buf[..n].to_vec(),
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => {
                    let was_closed = std::mem::replace(&mut stream.state.lock().closed, true);
                    stream.close();
                    self.remove(stream);
                    if !was_closed {
                        // After the data that waits.
                        self.out.push_bulk(ClientReply::StreamEnd {
                            stream: stream.id,
                            error: Some(err.to_string()),
                        });
                    }
                    return;
                }
            }
        }
    }

    fn port(self: &Arc<Self>, req_id: u64, stream: &Arc<Stream>, port: u16) -> io::Result<()> {
        let connect =
            |ip: IpAddr| TcpStream::connect_timeout(&SocketAddr::new(ip, port), CONNECT_WAIT);
        let socket = connect(Ipv4Addr::LOCALHOST.into())
            .or_else(|err| connect(Ipv6Addr::LOCALHOST.into()).map_err(|_| err))?;
        socket.set_nodelay(true)?;
        let (from, to) = (socket.try_clone()?, socket.try_clone()?);
        let _ = stream.socket.set(socket);
        if stream.state.lock().closed {
            // The client did not wait for the port.
            stream.close();
        }
        let (streams, input) = (self.clone(), stream.clone());
        thread::Builder::new()
            .name("tyttyy-stream-in".into())
            .spawn(move || streams.input(&input, to))?;
        self.out
            .push(req_id, ClientReply::Opened { window: WINDOW });
        self.output(stream, from);
        Ok(())
    }

    /// Writes what the client sent to the port.
    fn input(&self, stream: &Arc<Stream>, mut to: TcpStream) {
        let mut works = true;
        let mut taken = 0;
        loop {
            let mut state = stream.state.lock();
            while state.inbox.is_empty() && !state.input_ended && !state.closed {
                stream.changed.wait(&mut state);
            }
            if state.closed {
                return;
            }
            let Some(data) = state.inbox.pop_front() else {
                break;
            };
            drop(state);
            // A program can answer and close before it read everything: its answer still counts,
            // so an error here ends nothing.
            works = works && to.write_all(&data).is_ok();
            stream.state.lock().inbox_bytes -= data.len();
            taken += data.len() as u32;
            if taken >= WINDOW / 4 {
                self.out.push(
                    0,
                    ClientReply::StreamCredit {
                        stream: stream.id,
                        bytes: taken,
                    },
                );
                taken = 0;
            }
        }
        let _ = to.shutdown(Shutdown::Write);
        self.remove_ended(stream);
    }
}
