//! What a front has to write to its client. Terminals go before streams, so that a download
//! does not stop what the user types.

use std::collections::VecDeque;

use parking_lot::{Condvar, Mutex};

use crate::proto::ClientReply;

/// Bytes of the streams that wait here; then the streams stop to read.
const MAX_BULK: usize = 256 << 10;
/// Replies of terminals in a row before a waiting stream gets a turn.
const MAX_AHEAD: u32 = 32;

#[derive(Default)]
struct State {
    first: VecDeque<(u64, ClientReply)>,
    bulk: VecDeque<ClientReply>,
    bulk_bytes: usize,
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
        _ => 0,
    }
}

impl Outbox {
    pub fn push(&self, req_id: u64, reply: ClientReply) {
        let mut state = self.state.lock();
        if !state.closed {
            state.first.push_back((req_id, reply));
            self.changed.notify_all();
        }
    }

    /// Data or the end of a stream. Waits while too much waits already.
    pub fn push_bulk(&self, reply: ClientReply) {
        let mut state = self.state.lock();
        while state.bulk_bytes >= MAX_BULK && !state.closed {
            self.changed.wait(&mut state);
        }
        if !state.closed {
            state.bulk_bytes += size(&reply);
            state.bulk.push_back(reply);
            self.changed.notify_all();
        }
    }

    /// The next reply to write; `None` after [`Self::close`], when all is written.
    pub fn next(&self) -> Option<(u64, ClientReply)> {
        let mut state = self.state.lock();
        loop {
            if (state.bulk.is_empty() || state.ahead < MAX_AHEAD)
                && let Some(next) = state.first.pop_front()
            {
                let waits = !state.bulk.is_empty();
                state.ahead = if waits { state.ahead + 1 } else { 0 };
                return Some(next);
            }
            state.ahead = 0;
            if let Some(reply) = state.bulk.pop_front() {
                state.bulk_bytes -= size(&reply);
                self.changed.notify_all();
                return Some((0, reply));
            }
            if state.closed {
                return None;
            }
            self.changed.wait(&mut state);
        }
    }

    /// Takes nothing more. What is here is still written.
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
