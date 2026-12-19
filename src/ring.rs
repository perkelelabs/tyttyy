//! Fixed-capacity byte ring buffer with monotonic `u64` output offsets.

/// Default ring buffer capacity per session (4 MiB).
pub const DEFAULT_RING_BYTES: usize = 4 << 20;

/// Keeps the most recent `capacity` bytes of a session's output stream and indexes them
/// by monotonic byte offsets starting at `0`.
#[derive(Debug)]
pub struct OutputRing {
    buf: Vec<u8>,
    capacity: usize,
    /// Write cursor inside `buf` (`0..capacity`), valid once `buf.len() == capacity`.
    head: usize,
    /// Total bytes ever pushed into this ring (exclusive end offset).
    end_offset: u64,
}

impl OutputRing {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "ring capacity must be non-zero");
        Self {
            buf: Vec::new(),
            capacity,
            head: 0,
            end_offset: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of bytes currently retained.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Exclusive end offset (total bytes pushed so far).
    pub fn end_offset(&self) -> u64 {
        self.end_offset
    }

    /// Inclusive start offset of the oldest retained byte.
    pub fn start_offset(&self) -> u64 {
        self.end_offset.saturating_sub(self.buf.len() as u64)
    }

    /// Append bytes to the ring, evicting the oldest bytes if capacity is exceeded.
    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.end_offset = self.end_offset.saturating_add(data.len() as u64);

        if data.len() >= self.capacity {
            let tail = &data[data.len() - self.capacity..];
            self.buf.clear();
            self.buf.extend_from_slice(tail);
            self.head = 0;
            return;
        }

        if self.buf.len() < self.capacity {
            let free = self.capacity - self.buf.len();
            if data.len() <= free {
                self.buf.extend_from_slice(data);
                if self.buf.len() == self.capacity {
                    self.head = 0;
                }
                return;
            }
            self.buf.extend_from_slice(&data[..free]);
            self.head = 0;
            let rest = &data[free..];
            self.buf[..rest.len()].copy_from_slice(rest);
            self.head = rest.len();
            return;
        }

        let first = (self.capacity - self.head).min(data.len());
        self.buf[self.head..self.head + first].copy_from_slice(&data[..first]);
        let rem = data.len() - first;
        if rem > 0 {
            self.buf[..rem].copy_from_slice(&data[first..]);
        }
        self.head = (self.head + data.len()) % self.capacity;
    }

    /// Whether `offset` can be replayed contiguously from this ring without a resync.
    pub fn contains_offset(&self, offset: u64) -> bool {
        offset >= self.start_offset() && offset <= self.end_offset
    }

    /// Return all bytes from `from_offset` to `end_offset`, or `None` if `from_offset`
    /// has been evicted or is in the future.
    pub fn slice_from(&self, from_offset: u64) -> Option<Vec<u8>> {
        if !self.contains_offset(from_offset) {
            return None;
        }
        let count = (self.end_offset - from_offset) as usize;
        if count == 0 {
            return Some(Vec::new());
        }
        let mut out = Vec::with_capacity(count);
        if self.buf.len() < self.capacity {
            let start = self.buf.len() - count;
            out.extend_from_slice(&self.buf[start..]);
        } else {
            let start = (self.head + self.capacity - count) % self.capacity;
            let first = (self.capacity - start).min(count);
            out.extend_from_slice(&self.buf[start..start + first]);
            let rem = count - first;
            if rem > 0 {
                out.extend_from_slice(&self.buf[..rem]);
            }
        }
        Some(out)
    }

    /// Return up to the last `max_bytes` retained bytes.
    pub fn tail_bytes(&self, max_bytes: usize) -> Vec<u8> {
        let take = max_bytes.min(self.buf.len()) as u64;
        self.slice_from(self.end_offset - take).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_ring() {
        let ring = OutputRing::new(8);
        assert_eq!(ring.start_offset(), 0);
        assert_eq!(ring.end_offset(), 0);
        assert!(ring.is_empty());
        assert_eq!(ring.slice_from(0), Some(vec![]));
        assert_eq!(ring.slice_from(1), None);
        assert_eq!(ring.tail_bytes(4), vec![]);
    }

    #[test]
    fn partial_fill_and_slice() {
        let mut ring = OutputRing::new(8);
        ring.push(b"abc");
        ring.push(b"de");
        assert_eq!(ring.start_offset(), 0);
        assert_eq!(ring.end_offset(), 5);
        assert_eq!(ring.slice_from(0), Some(b"abcde".to_vec()));
        assert_eq!(ring.slice_from(2), Some(b"cde".to_vec()));
        assert_eq!(ring.slice_from(5), Some(vec![]));
        assert_eq!(ring.slice_from(6), None);
    }

    #[test]
    fn exact_fill_and_wraparound() {
        let mut ring = OutputRing::new(5);
        ring.push(b"12345");
        assert_eq!(ring.start_offset(), 0);
        assert_eq!(ring.end_offset(), 5);
        assert_eq!(ring.slice_from(0), Some(b"12345".to_vec()));

        ring.push(b"67");
        assert_eq!(ring.start_offset(), 2);
        assert_eq!(ring.end_offset(), 7);
        assert_eq!(ring.slice_from(0), None);
        assert_eq!(ring.slice_from(1), None);
        assert_eq!(ring.slice_from(2), Some(b"34567".to_vec()));
        assert_eq!(ring.slice_from(4), Some(b"567".to_vec()));
        assert_eq!(ring.slice_from(7), Some(vec![]));

        ring.push(b"89AB");
        assert_eq!(ring.start_offset(), 6);
        assert_eq!(ring.end_offset(), 11);
        assert_eq!(ring.slice_from(6), Some(b"789AB".to_vec()));
        assert_eq!(ring.tail_bytes(3), b"9AB".to_vec());
        assert_eq!(ring.tail_bytes(100), b"789AB".to_vec());
    }

    #[test]
    fn crossing_capacity_from_partial() {
        let mut ring = OutputRing::new(5);
        ring.push(b"ab");
        ring.push(b"cdefg");
        assert_eq!(ring.start_offset(), 2);
        assert_eq!(ring.end_offset(), 7);
        assert_eq!(ring.slice_from(2), Some(b"cdefg".to_vec()));
        ring.push(b"hi");
        assert_eq!(ring.start_offset(), 4);
        assert_eq!(ring.slice_from(4), Some(b"efghi".to_vec()));
    }

    #[test]
    fn oversized_chunk_keeps_tail() {
        let mut ring = OutputRing::new(4);
        ring.push(b"xy");
        ring.push(b"0123456789");
        assert_eq!(ring.start_offset(), 8);
        assert_eq!(ring.end_offset(), 12);
        assert_eq!(ring.slice_from(7), None);
        assert_eq!(ring.slice_from(8), Some(b"6789".to_vec()));
    }
}
