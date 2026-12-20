//! Authenticated encrypted UDP transport with anti-replay, fragmentation, and peer roaming.
//!
//! Datagram layout:
//!   header (14 bytes, AAD): version: u8 (1) | kind: u8 | nonce: u64 LE | channel: u32 LE
//!   body: ChaCha20-Poly1305(key, [dir, 0, 0, 0] || nonce_le, header, payload)
//!
//! Frame payloads carry an 8-byte fragment header:
//!   msg_id: u32 LE | frag_idx: u16 LE | frag_count: u16 LE | bytes...
//! Per-channel reassembly prevents a large snapshot on one session from blocking another.

use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::crypto;

pub const UDP_VERSION: u8 = 1;
pub const HEADER_LEN: usize = 14;
pub const FRAG_HEADER_LEN: usize = 8;
/// Conservative payload fragment size to avoid IP fragmentation on typical MTUs.
pub const MAX_FRAG_PAYLOAD: usize = 1150;
pub const MAX_REASSEMBLY_MESSAGES: usize = 32;

pub const DIR_CLIENT_TO_SERVER: u8 = 0x00;
pub const DIR_SERVER_TO_CLIENT: u8 = 0x01;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatagramKind {
    Ping = 1,
    Pong = 2,
    ClientFrame = 3,
    ServerFrame = 4,
    Close = 5,
}

impl DatagramKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Ping),
            2 => Some(Self::Pong),
            3 => Some(Self::ClientFrame),
            4 => Some(Self::ServerFrame),
            5 => Some(Self::Close),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedDatagram {
    pub kind: DatagramKind,
    pub nonce: u64,
    pub channel: u32,
    pub payload: Vec<u8>,
}

fn make_nonce(dir: u8, counter: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[0] = dir;
    n[4..12].copy_from_slice(&counter.to_le_bytes());
    n
}

pub fn encode_datagram(
    key: &[u8; 32],
    dir: u8,
    kind: DatagramKind,
    nonce: u64,
    channel: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut header = [0u8; HEADER_LEN];
    header[0] = UDP_VERSION;
    header[1] = kind as u8;
    header[2..10].copy_from_slice(&nonce.to_le_bytes());
    header[10..14].copy_from_slice(&channel.to_le_bytes());

    let sealed = crypto::seal(key, &make_nonce(dir, nonce), &header, payload);
    let mut pkt = Vec::with_capacity(HEADER_LEN + sealed.len());
    pkt.extend_from_slice(&header);
    pkt.extend_from_slice(&sealed);
    pkt
}

pub fn decode_datagram(key: &[u8; 32], dir: u8, packet: &[u8]) -> Option<DecodedDatagram> {
    if packet.len() < HEADER_LEN + 16 {
        return None;
    }
    let (header, sealed) = packet.split_at(HEADER_LEN);
    if header[0] != UDP_VERSION {
        return None;
    }
    let kind = DatagramKind::from_u8(header[1])?;
    let nonce = u64::from_le_bytes(header[2..10].try_into().unwrap());
    let channel = u32::from_le_bytes(header[10..14].try_into().unwrap());
    let payload = crypto::open(key, &make_nonce(dir, nonce), header, sealed)?;
    Some(DecodedDatagram {
        kind,
        nonce,
        channel,
        payload,
    })
}

/// 64-packet sliding anti-replay window.
#[derive(Clone, Debug, Default)]
pub struct ReplayWindow {
    highest: u64,
    bitmap: u64,
    initialized: bool,
}

impl ReplayWindow {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if `nonce` has not been seen before and records it.
    pub fn accept(&mut self, nonce: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.highest = nonce;
            self.bitmap = 1;
            return true;
        }
        if nonce > self.highest {
            let shift = nonce - self.highest;
            self.bitmap = if shift >= 64 {
                1
            } else {
                (self.bitmap << shift) | 1
            };
            self.highest = nonce;
            return true;
        }
        let diff = self.highest - nonce;
        if diff >= 64 {
            return false;
        }
        let bit = 1u64 << diff;
        if (self.bitmap & bit) != 0 {
            return false;
        }
        self.bitmap |= bit;
        true
    }
}

/// Per-channel message fragment reassembler.
#[derive(Default)]
pub struct Reassembler {
    channels: HashMap<(u32, u32), PendingMessage>,
}

struct PendingMessage {
    received: usize,
    parts: Vec<Option<Vec<u8>>>,
}

impl Reassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push one encrypted frame payload; returns the complete reassembled bytes when ready.
    pub fn push(&mut self, channel: u32, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.len() < FRAG_HEADER_LEN {
            return None;
        }
        let msg_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
        let frag_idx = u16::from_le_bytes(payload[4..6].try_into().unwrap()) as usize;
        let frag_count = u16::from_le_bytes(payload[6..8].try_into().unwrap()) as usize;
        let data = &payload[FRAG_HEADER_LEN..];

        if frag_count == 0 || frag_idx >= frag_count {
            return None;
        }
        if frag_count == 1 {
            return Some(data.to_vec());
        }

        if self.channels.len() >= MAX_REASSEMBLY_MESSAGES
            && !self.channels.contains_key(&(channel, msg_id))
            && let Some(evict) = self.channels.keys().next().copied()
        {
            self.channels.remove(&evict);
        }

        let entry = self
            .channels
            .entry((channel, msg_id))
            .or_insert_with(|| PendingMessage {
                received: 0,
                parts: vec![None; frag_count],
            });
        if entry.parts.len() != frag_count {
            self.channels.remove(&(channel, msg_id));
            return None;
        }
        if entry.parts[frag_idx].is_none() {
            entry.parts[frag_idx] = Some(data.to_vec());
            entry.received += 1;
        }
        if entry.received == frag_count {
            let done = self.channels.remove(&(channel, msg_id)).unwrap();
            let total: usize = done
                .parts
                .iter()
                .filter_map(|p| p.as_ref())
                .map(Vec::len)
                .sum();
            let mut out = Vec::with_capacity(total);
            for part in done.parts.into_iter().flatten() {
                out.extend_from_slice(&part);
            }
            return Some(out);
        }
        None
    }
}

/// Split an arbitrary frame into encrypted UDP datagram fragments for `channel`.
pub fn fragment_message(msg_id: u32, bytes: &[u8]) -> Vec<Vec<u8>> {
    let chunks: Vec<&[u8]> = if bytes.is_empty() {
        vec![&[]]
    } else {
        bytes.chunks(MAX_FRAG_PAYLOAD).collect()
    };
    let count = chunks.len() as u16;
    chunks
        .into_iter()
        .enumerate()
        .map(|(idx, chunk)| {
            let mut out = Vec::with_capacity(FRAG_HEADER_LEN + chunk.len());
            out.extend_from_slice(&msg_id.to_le_bytes());
            out.extend_from_slice(&(idx as u16).to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            out.extend_from_slice(chunk);
            out
        })
        .collect()
}

/// Thin sender helper holding shared nonce/msg counters.
pub struct UdpSender {
    socket: UdpSocket,
    key: [u8; 32],
    dir: u8,
    nonce: AtomicU64,
    msg_id: AtomicU32,
}

impl UdpSender {
    pub fn new(socket: UdpSocket, key: [u8; 32], dir: u8) -> Self {
        Self::with_nonce_start(socket, key, dir, 1)
    }

    pub fn with_nonce_start(socket: UdpSocket, key: [u8; 32], dir: u8, start_nonce: u64) -> Self {
        Self {
            socket,
            key,
            dir,
            nonce: AtomicU64::new(start_nonce),
            msg_id: AtomicU32::new(start_nonce as u32),
        }
    }

    pub fn next_nonce(&self) -> u64 {
        self.nonce.load(Ordering::Relaxed)
    }

    pub fn send_kind(
        &self,
        to: SocketAddr,
        kind: DatagramKind,
        channel: u32,
        payload: &[u8],
    ) -> io::Result<()> {
        let nonce = self.nonce.fetch_add(1, Ordering::Relaxed);
        let pkt = encode_datagram(&self.key, self.dir, kind, nonce, channel, payload);
        self.socket.send_to(&pkt, to)?;
        Ok(())
    }

    pub fn send_frame(
        &self,
        to: SocketAddr,
        kind: DatagramKind,
        channel: u32,
        frame_bytes: &[u8],
    ) -> io::Result<()> {
        let msg_id = self.msg_id.fetch_add(1, Ordering::Relaxed);
        for frag in fragment_message(msg_id, frame_bytes) {
            self.send_kind(to, kind, channel, &frag)?;
        }
        Ok(())
    }
}

/// Stable small channel ID derived from a session ID string.
pub fn channel_for_session(session: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in session.bytes() {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_window_accepts_out_of_order_and_rejects_dups() {
        let mut w = ReplayWindow::new();
        assert!(w.accept(10));
        assert!(!w.accept(10));
        assert!(w.accept(8));
        assert!(!w.accept(8));
        assert!(w.accept(100));
        assert!(!w.accept(10)); // fell out of 64-slot window
        assert!(w.accept(99));
        assert!(!w.accept(99));
    }

    #[test]
    fn fragment_and_reassemble_out_of_order() {
        let data: Vec<u8> = (0..5000).map(|i| (i % 251) as u8).collect();
        let frags = fragment_message(7, &data);
        assert!(frags.len() > 1);
        let mut re = Reassembler::new();
        let mut out = None;
        for frag in frags.into_iter().rev() {
            if let Some(done) = re.push(42, &frag) {
                out = Some(done);
            }
        }
        assert_eq!(out.unwrap(), data);
    }

    #[test]
    fn datagram_direction_prevents_reflection() {
        let key = crypto::random_key().unwrap();
        let pkt = encode_datagram(&key, DIR_CLIENT_TO_SERVER, DatagramKind::Ping, 1, 0, b"hi");
        assert!(decode_datagram(&key, DIR_CLIENT_TO_SERVER, &pkt).is_some());
        assert!(decode_datagram(&key, DIR_SERVER_TO_CLIENT, &pkt).is_none());
    }
}
