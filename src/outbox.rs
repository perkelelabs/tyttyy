//! What a front has to write to its client. Terminals go before streams, so that a download
//! does not stop what the user types.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use parking_lot::{Condvar, Mutex};

use crate::proto::ClientReply;

const MAX_BULK: usize = 256 << 10;
const MAX_FIRST: usize = 8 << 20;
const MAX_MESSAGES: usize = 4096;
/// Replies of terminals in a row before a waiting stream gets a turn.
const MAX_AHEAD: u32 = 32;

/// One incarnation of a stream number. Only the writer grants credit, when taking a
/// reply from the queue. A grant still waiting behind other replies cannot be spent.
#[derive(Default)]
pub(crate) struct Flow {
    allowed: AtomicU32,
    opened: AtomicBool,
    stopped: AtomicBool,
    pub input_ended: AtomicBool,
    output_ended: AtomicBool,
}

impl Flow {
    pub fn ended(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
            || (self.input_ended.load(Ordering::SeqCst) && self.output_ended.load(Ordering::SeqCst))
    }

    pub fn take(&self, n: usize) -> bool {
        let Ok(n) = u32::try_from(n) else {
            return false;
        };
        self.allowed
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(n)
            })
            .is_ok()
    }
}

struct Message {
    id: u64,
    reply: ClientReply,
    bytes: usize,
    flow: Option<Arc<Flow>>,
}

#[derive(Default)]
struct Queue {
    messages: VecDeque<Message>,
    bytes: usize,
}

impl Queue {
    // One large terminal reply (such as a history) can go through on its own.
    fn full(&self, bytes: usize, limit: usize) -> bool {
        !self.messages.is_empty()
            && (self.messages.len() >= MAX_MESSAGES || self.bytes.saturating_add(bytes) > limit)
    }

    fn push(&mut self, message: Message) {
        self.bytes += message.bytes;
        self.messages.push_back(message);
    }

    fn pop(&mut self) -> Option<(u64, ClientReply)> {
        let message = self.messages.pop_front()?;
        self.bytes -= message.bytes;
        if let Some(flow) = message.flow {
            match &message.reply {
                ClientReply::Opened { window } => {
                    flow.allowed.store(*window, Ordering::Relaxed);
                    flow.opened.store(true, Ordering::Relaxed);
                }
                ClientReply::StreamCredit { bytes, .. } => {
                    flow.allowed.fetch_add(*bytes, Ordering::Relaxed);
                }
                _ => {}
            }
        }
        Some((message.id, message.reply))
    }
}

#[derive(Default)]
struct State {
    first: Queue,
    bulk: Queue,
    ahead: u32,
    closed: bool,
}

#[derive(Default)]
pub struct Outbox {
    state: Mutex<State>,
    changed: Condvar,
}

fn size(reply: &ClientReply) -> usize {
    match reply {
        ClientReply::StreamData { data, .. } => data.len(),
        ClientReply::Output { session, data, .. } | ClientReply::History { session, data } => {
            session.len() + data.len()
        }
        ClientReply::Resync {
            session, snapshot, ..
        } => session.len() + snapshot.len(),
        ClientReply::Attached {
            session,
            snapshot,
            replay,
            ..
        } => session.len() + snapshot.as_ref().map_or(0, Vec::len) + replay.len(),
        ClientReply::StreamCredit { .. } | ClientReply::Opened { .. } | ClientReply::Ok => 0,
        _ => reply.encode().1.len(),
    }
}

impl Outbox {
    pub fn push(&self, req_id: u64, reply: ClientReply) {
        let bytes = size(&reply);
        let mut state = self.state.lock();
        while state.first.full(bytes, MAX_FIRST) && !state.closed {
            self.changed.wait(&mut state);
        }
        if !state.closed {
            state.first.push(Message {
                id: req_id,
                reply,
                bytes,
                flow: None,
            });
            self.changed.notify_all();
        }
    }

    /// The peer watchdog must still check its deadline when the writer is stuck.
    pub fn try_ping(&self) {
        let mut state = self.state.lock();
        if !state.closed && !state.first.full(0, MAX_FIRST) {
            state.first.push(Message {
                id: 0,
                reply: ClientReply::Ping,
                bytes: 0,
                flow: None,
            });
            self.changed.notify_all();
        }
    }

    /// An error for an already cancelled stream must precede the next Opened.
    pub fn push_bulk(&self, reply: ClientReply) {
        self.push_stream(&Arc::default(), 0, reply);
    }

    /// Keep Opened, data and the end in one FIFO, including across number reuse.
    /// No stream lock is held while waiting for space.
    pub(crate) fn push_stream(&self, flow: &Arc<Flow>, id: u64, reply: ClientReply) -> bool {
        let bytes = size(&reply);
        let mut state = self.state.lock();
        loop {
            if state.closed || flow.stopped.load(Ordering::SeqCst) {
                return false;
            }
            if matches!(reply, ClientReply::StreamCredit { .. })
                && flow.input_ended.load(Ordering::SeqCst)
            {
                return true;
            }
            // A late port write error must not end a replacement stream.
            if matches!(reply, ClientReply::StreamEnd { .. }) && flow.ended() {
                return false;
            }
            if !state.bulk.full(bytes, MAX_BULK) {
                break;
            }
            self.changed.wait(&mut state);
        }
        if let ClientReply::StreamEnd { error, .. } = &reply {
            if error.is_some() {
                flow.stopped.store(true, Ordering::SeqCst);
            }
            flow.output_ended.store(true, Ordering::SeqCst);
        }
        state.bulk.push(Message {
            id,
            reply,
            bytes,
            flow: Some(flow.clone()),
        });
        self.changed.notify_all();
        true
    }

    /// Revoke pending messages and wake blocked senders. Only the first cancellation
    /// owes a reply, either to OpenPort or to the already opened stream.
    pub(crate) fn cancel(&self, flow: &Arc<Flow>) -> Option<bool> {
        let mut state = self.state.lock();
        if flow.stopped.swap(true, Ordering::Relaxed) {
            return None;
        }
        let Queue { messages, bytes } = &mut state.bulk;
        messages.retain(|message| {
            if message.flow.as_ref().is_some_and(|f| Arc::ptr_eq(flow, f)) {
                *bytes -= message.bytes;
                false
            } else {
                true
            }
        });
        self.changed.notify_all();
        Some(flow.opened.load(Ordering::Relaxed))
    }

    /// The next reply to write, or None after close when all is written.
    pub fn next(&self) -> Option<(u64, ClientReply)> {
        let mut state = self.state.lock();
        loop {
            if (state.bulk.messages.is_empty() || state.ahead < MAX_AHEAD)
                && let Some(next) = state.first.pop()
            {
                let waits = !state.bulk.messages.is_empty();
                state.ahead = if waits { state.ahead + 1 } else { 0 };
                self.changed.notify_all();
                return Some(next);
            }
            state.ahead = 0;
            if let Some(next) = state.bulk.pop() {
                self.changed.notify_all();
                return Some(next);
            }
            if state.closed {
                return None;
            }
            self.changed.wait(&mut state);
        }
    }

    pub fn close(&self) {
        self.state.lock().closed = true;
        self.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(stream: u32) -> ClientReply {
        ClientReply::StreamData {
            stream,
            data: vec![0; 10],
        }
    }

    #[test]
    fn cancellation_discards_only_its_own_messages_and_wakes_senders() {
        let out = Arc::new(Outbox::default());
        let old = Arc::new(Flow::default());
        out.push_bulk(data(1));
        out.push_stream(
            &old,
            0,
            ClientReply::StreamData {
                stream: 2,
                data: vec![0; MAX_BULK - 10],
            },
        );
        let blocked = {
            let (out, old) = (out.clone(), old.clone());
            std::thread::spawn(move || out.push_stream(&old, 0, data(2)))
        };
        assert_eq!(out.cancel(&old), Some(false));
        assert!(!blocked.join().unwrap());
        assert_eq!(out.state.lock().bulk.bytes, 10);
        out.close();
        assert!(matches!(
            out.next(),
            Some((0, ClientReply::StreamData { stream: 1, .. }))
        ));
        assert!(out.next().is_none());
    }

    #[test]
    fn both_message_count_and_bytes_limit_the_queue() {
        let out = Outbox::default();
        for id in 0..MAX_MESSAGES {
            out.push(id as u64, ClientReply::Ok);
        }
        out.try_ping();
        assert_eq!(out.state.lock().first.messages.len(), MAX_MESSAGES);
        assert!(out.state.lock().first.full(0, MAX_FIRST));
        out.next();
        assert!(!out.state.lock().first.full(0, MAX_FIRST));
        assert!(out.state.lock().first.full(MAX_FIRST + 1, MAX_FIRST));
    }

    #[test]
    fn queued_open_cannot_be_overtaken_by_data() {
        let out = Outbox::default();
        let flow = Arc::new(Flow::default());
        for i in 0..MAX_AHEAD + 1 {
            out.push(u64::from(i), ClientReply::Ok);
        }
        out.push_stream(&flow, 42, ClientReply::Opened { window: 10 });
        out.push_stream(&flow, 0, data(1));
        out.push_stream(
            &flow,
            0,
            ClientReply::StreamCredit {
                stream: 1,
                bytes: 5,
            },
        );
        out.close();
        for _ in 0..MAX_AHEAD {
            assert!(matches!(out.next(), Some((_, ClientReply::Ok))));
        }
        assert!(matches!(out.next(), Some((42, ClientReply::Opened { .. }))));
        assert!(flow.take(10));
        assert!(!flow.take(1));
        assert!(matches!(out.next(), Some((_, ClientReply::Ok))));
        assert!(matches!(
            out.next(),
            Some((0, ClientReply::StreamData { .. }))
        ));
        assert!(matches!(
            out.next(),
            Some((0, ClientReply::StreamCredit { .. }))
        ));
        assert!(flow.take(5));
        assert!(!flow.take(1));
    }

    #[test]
    fn terminals_go_first_and_streams_still_move() {
        let out = Outbox::default();
        out.push_bulk(data(1));
        out.push_bulk(data(2));
        for id in 1..=40 {
            out.push(id, ClientReply::Ok);
        }
        out.close();
        out.push(99, ClientReply::Ok);
        let order: Vec<u64> = std::iter::from_fn(|| out.next())
            .map(|(id, _)| id)
            .collect();
        assert_eq!(order.len(), 42);
        assert_eq!(order[0], 1);
        assert_eq!(order.iter().position(|id| *id == 0), Some(32));
        assert_eq!(order[41], 0);
    }
}
