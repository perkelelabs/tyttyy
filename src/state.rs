//! Pure hardware-free session state machine.
//!
//! Manages session lifecycle, writer/viewer roles, input sequence deduplication,
//! per-client output acknowledgements, resync detection, and the 50 ms `EchoAck` timer.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use crate::osc::ProgramStatusReport;
use crate::proto::{ExitStatus, Role, SessionLifecycle};

/// Delay after writing input before emitting `EchoAck` for predictive echo clients.
pub const ECHO_ACK_DELAY: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputDecision {
    Accept,
    Duplicate,
    NotWriter,
    /// An answer of a writer that is not the active one.
    NotActive,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientState {
    pub role: Role,
    pub ack_offset: u64,
    /// Last input sequence accepted from this client (when writer).
    pub last_input_seq: u64,
    /// Persistent client key for cross-reconnect `seq` deduplication.
    pub client_key: Option<String>,
    /// Set when the client fell behind the ring or its outbound queue overflowed.
    pub needs_resync: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachedSnapshot {
    pub writers: Vec<u64>,
    pub viewers: Vec<u64>,
}

#[derive(Debug)]
pub struct SessionStateMachine {
    lifecycle: SessionLifecycle,
    writers: BTreeSet<u64>,
    /// The writers, the last one that the user used at the end: the active one.
    by_use: Vec<u64>,
    viewers: BTreeSet<u64>,
    clients: BTreeMap<u64, ClientState>,
    last_seq_by_key: BTreeMap<String, u64>,
    last_input_ack: u64,
    echo_ack_sent: u64,
    pending_echo: VecDeque<(u64, Instant)>,
    status: Option<ProgramStatusReport>,
    forgotten: bool,
    exited_at: Option<Instant>,
}

impl Default for SessionStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionStateMachine {
    pub fn new() -> Self {
        Self {
            lifecycle: SessionLifecycle::Running,
            writers: BTreeSet::new(),
            by_use: Vec::new(),
            viewers: BTreeSet::new(),
            clients: BTreeMap::new(),
            last_seq_by_key: BTreeMap::new(),
            last_input_ack: 0,
            echo_ack_sent: 0,
            pending_echo: VecDeque::new(),
            status: None,
            forgotten: false,
            exited_at: None,
        }
    }

    pub fn lifecycle(&self) -> SessionLifecycle {
        self.lifecycle
    }

    pub fn is_running(&self) -> bool {
        matches!(self.lifecycle, SessionLifecycle::Running)
    }

    pub fn writers(&self) -> Vec<u64> {
        self.writers.iter().copied().collect()
    }

    pub fn viewers(&self) -> Vec<u64> {
        self.viewers.iter().copied().collect()
    }

    pub fn attached(&self) -> AttachedSnapshot {
        AttachedSnapshot {
            writers: self.writers(),
            viewers: self.viewers(),
        }
    }

    pub fn has_writer(&self) -> bool {
        !self.writers.is_empty()
    }

    pub fn has_clients(&self) -> bool {
        !self.clients.is_empty()
    }

    pub fn last_input_ack(&self) -> u64 {
        self.last_input_ack
    }

    pub fn status(&self) -> Option<&ProgramStatusReport> {
        self.status.as_ref()
    }

    pub fn is_forgotten(&self) -> bool {
        self.forgotten
    }

    pub fn client(&self, client_id: u64) -> Option<&ClientState> {
        self.clients.get(&client_id)
    }

    /// Attach or update a client's role. Returns `(effective_role, demoted_writer, changed)`.
    ///
    /// Multi-write is the default: any number of clients may attach as `Role::Writer`
    /// simultaneously without demoting existing writers. Only clients that explicitly
    /// request `Role::Viewer` are read-only.
    pub fn attach(
        &mut self,
        client_id: u64,
        requested: Role,
        from_offset: u64,
        _force_writer: bool,
        client_key: Option<String>,
    ) -> (Role, Option<u64>, bool) {
        let mut changed = false;
        let prev_role = self.clients.get(&client_id).map(|c| c.role);
        let client_key = client_key.filter(|k| !k.is_empty());

        match requested {
            Role::Writer => {
                if self.viewers.remove(&client_id) {
                    changed = true;
                }
                if self.writers.insert(client_id) {
                    // Last in line: the one that answers stays the same. But a client that
                    // connected again goes before its old connection, whose end can be
                    // unnoticed so far.
                    let same = |id| client_key.is_some() && self.key_of(id) == client_key.as_ref();
                    let old = self.by_use.iter().rposition(same);
                    self.by_use.insert(old.map_or(0, |at| at + 1), client_id);
                    changed = true;
                }
            }
            Role::Viewer => {
                if self.remove_writer(client_id) {
                    changed = true;
                }
                if self.viewers.insert(client_id) {
                    changed = true;
                }
            }
        }

        let prev_seq = client_key
            .as_ref()
            .and_then(|k| self.last_seq_by_key.get(k).copied())
            .or_else(|| self.clients.get(&client_id).map(|s| s.last_input_seq))
            .unwrap_or(0);
        let entry = ClientState {
            role: requested,
            ack_offset: from_offset,
            last_input_seq: prev_seq,
            client_key,
            needs_resync: false,
        };
        if self.clients.insert(client_id, entry).is_none() || prev_role != Some(requested) {
            changed = true;
        }

        (requested, None, changed)
    }

    /// Detach a client. Returns `true` if attachment state changed.
    pub fn detach(&mut self, client_id: u64) -> bool {
        let removed_client = self.clients.remove(&client_id).is_some();
        let removed_writer = self.remove_writer(client_id);
        let removed_viewer = self.viewers.remove(&client_id);
        removed_client || removed_writer || removed_viewer
    }

    fn key_of(&self, client_id: &u64) -> Option<&String> {
        self.clients.get(client_id)?.client_key.as_ref()
    }

    fn remove_writer(&mut self, client_id: u64) -> bool {
        self.by_use.retain(|&id| id != client_id);
        self.writers.remove(&client_id)
    }

    /// The writer whose terminal answers the program: the last one that sent input or a size,
    /// else the one that is attached for the longest time.
    pub fn active_writer(&self) -> Option<u64> {
        self.by_use.last().copied()
    }

    /// Input of the user or a size. It makes the client the active writer.
    pub fn accept_input(&mut self, client_id: u64, seq: u64) -> InputDecision {
        let decision = self.accept_seq(client_id, seq);
        if decision == InputDecision::Accept && self.active_writer() != Some(client_id) {
            self.by_use.retain(|&id| id != client_id);
            self.by_use.push(client_id);
        }
        decision
    }

    /// Bytes that the terminal of a client made. Those of a writer that is not active count
    /// as received, but do not go to the program.
    pub fn accept_answer(&mut self, client_id: u64, seq: u64) -> InputDecision {
        match self.accept_seq(client_id, seq) {
            InputDecision::Accept if self.active_writer() != Some(client_id) => {
                InputDecision::NotActive
            }
            decision => decision,
        }
    }

    /// Validate and deduplicate an input/resize sequence number from `client_id`.
    /// `seq == 0` is treated as unsequenced (always accepted for writers).
    fn accept_seq(&mut self, client_id: u64, seq: u64) -> InputDecision {
        if !self.writers.contains(&client_id) {
            return InputDecision::NotWriter;
        }
        let Some(state) = self.clients.get_mut(&client_id) else {
            return InputDecision::NotWriter;
        };
        if seq == 0 {
            return InputDecision::Accept;
        }
        if seq <= state.last_input_seq {
            return InputDecision::Duplicate;
        }
        state.last_input_seq = seq;
        if let Some(key) = state.client_key.clone() {
            self.last_seq_by_key.insert(key, seq);
        }
        if seq > self.last_input_ack {
            self.last_input_ack = seq;
        }
        InputDecision::Accept
    }

    /// Record that input up to `seq` has been written to the PTY at `now`.
    pub fn note_input_written(&mut self, seq: u64, now: Instant) {
        if seq == 0 || seq <= self.echo_ack_sent {
            return;
        }
        if let Some((last_seq, last_time)) = self.pending_echo.back_mut()
            && *last_seq == seq
        {
            *last_time = now;
            return;
        }
        self.pending_echo.push_back((seq, now));
    }

    /// Return the next `EchoAck` sequence if it has settled for at least `ECHO_ACK_DELAY`.
    pub fn poll_echo_ack(&mut self, now: Instant) -> Option<u64> {
        let mut ready = None;
        while let Some(&(seq, written_at)) = self.pending_echo.front() {
            if now.saturating_duration_since(written_at) >= ECHO_ACK_DELAY {
                self.pending_echo.pop_front();
                if seq > self.echo_ack_sent {
                    self.echo_ack_sent = seq;
                    ready = Some(seq);
                }
            } else {
                break;
            }
        }
        ready
    }

    /// Duration until the next pending `EchoAck` becomes due, if any.
    pub fn next_echo_deadline(&self, now: Instant) -> Option<Duration> {
        let &(_, written_at) = self.pending_echo.front()?;
        let elapsed = now.saturating_duration_since(written_at);
        Some(ECHO_ACK_DELAY.saturating_sub(elapsed))
    }

    /// Update the output offset acknowledged by `client_id`.
    pub fn ack_output(&mut self, client_id: u64, offset: u64) {
        if let Some(state) = self.clients.get_mut(&client_id)
            && offset > state.ack_offset
        {
            state.ack_offset = offset;
        }
    }

    /// Mark a client as needing a `Resync` snapshot.
    pub fn mark_needs_resync(&mut self, client_id: u64) {
        if let Some(state) = self.clients.get_mut(&client_id) {
            state.needs_resync = true;
        }
    }

    /// Clear `needs_resync` after a snapshot is queued at `offset`.
    pub fn clear_resync(&mut self, client_id: u64, offset: u64) {
        if let Some(state) = self.clients.get_mut(&client_id) {
            state.needs_resync = false;
            state.ack_offset = offset;
        }
    }

    /// Check whether `client_id` has fallen behind `ring_start_offset`.
    pub fn needs_resync(&self, client_id: u64, ring_start_offset: u64) -> bool {
        self.clients
            .get(&client_id)
            .is_some_and(|s| s.needs_resync || s.ack_offset < ring_start_offset)
    }

    /// Apply a status report. Returns `true` if the stored status changed.
    pub fn set_status(&mut self, report: ProgramStatusReport) -> bool {
        let next = if matches!(report.state, crate::osc::ProgramState::Clear) {
            None
        } else {
            Some(report)
        };
        if self.status == next {
            return false;
        }
        self.status = next;
        true
    }

    /// Record child exit. Returns `true` on the transition from `Running` to `Exited`.
    pub fn mark_exited(&mut self, status: ExitStatus, now: Instant) -> bool {
        if !matches!(self.lifecycle, SessionLifecycle::Running) {
            return false;
        }
        self.lifecycle = SessionLifecycle::Exited(status);
        self.exited_at = Some(now);
        true
    }

    /// Mark the exited session as acknowledged (`Forget`).
    pub fn forget(&mut self) -> bool {
        if matches!(self.lifecycle, SessionLifecycle::Running) {
            return false;
        }
        self.forgotten = true;
        true
    }

    /// As [`Self::forget`], for a program that has ended while its last output is still on the
    /// way: the holder may exit as soon as it records the exit.
    #[cfg(windows)]
    pub fn forget_at_exit(&mut self) {
        self.forgotten = true;
    }

    /// Whether the holder process may exit now.
    pub fn should_exit(&self, now: Instant, retention: Duration) -> bool {
        if matches!(self.lifecycle, SessionLifecycle::Running) || self.has_clients() {
            return false;
        }
        if self.forgotten {
            return true;
        }
        self.exited_at
            .is_some_and(|t| now.saturating_duration_since(t) >= retention)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc::ProgramState;

    #[test]
    fn multi_attach_allows_multiple_writers() {
        let mut sm = SessionStateMachine::new();
        let (r1, d1, c1) = sm.attach(1, Role::Writer, 0, false, None);
        assert_eq!((r1, d1, c1), (Role::Writer, None, true));

        // Second writer joins as a writer without demoting the first.
        let (r2, d2, c2) = sm.attach(2, Role::Writer, 0, false, None);
        assert_eq!((r2, d2, c2), (Role::Writer, None, true));
        assert_eq!(sm.writers(), vec![1, 2]);
        assert!(sm.viewers().is_empty());

        // Explicit viewer is read-only.
        let (r3, d3, c3) = sm.attach(3, Role::Viewer, 0, false, None);
        assert_eq!((r3, d3, c3), (Role::Viewer, None, true));
        assert_eq!(sm.writers(), vec![1, 2]);
        assert_eq!(sm.viewers(), vec![3]);

        // Both writers can write; viewer cannot.
        assert_eq!(sm.accept_input(1, 1), InputDecision::Accept);
        assert_eq!(sm.accept_input(2, 1), InputDecision::Accept);
        assert_eq!(sm.accept_input(3, 1), InputDecision::NotWriter);

        // Detaching one writer leaves the other writer active.
        assert!(sm.detach(1));
        assert_eq!(sm.writers(), vec![2]);
        assert!(sm.has_writer());
    }

    #[test]
    fn input_seq_deduplication_and_role_check() {
        let mut sm = SessionStateMachine::new();
        sm.attach(1, Role::Writer, 0, false, None);
        sm.attach(2, Role::Viewer, 0, false, None);

        assert_eq!(sm.accept_input(2, 1), InputDecision::NotWriter);
        assert_eq!(sm.accept_input(1, 0), InputDecision::Accept);
        assert_eq!(sm.accept_input(1, 1), InputDecision::Accept);
        assert_eq!(sm.accept_input(1, 1), InputDecision::Duplicate);
        assert_eq!(sm.accept_input(1, 5), InputDecision::Accept);
        assert_eq!(sm.accept_input(1, 3), InputDecision::Duplicate);
        assert_eq!(sm.last_input_ack(), 5);
    }

    #[test]
    fn reconnect_with_persistent_client_key_deduplicates_seq() {
        let mut sm = SessionStateMachine::new();
        sm.attach(10, Role::Writer, 0, false, Some("laptop-1".into()));
        assert_eq!(sm.accept_input(10, 1), InputDecision::Accept);
        assert_eq!(sm.accept_input(10, 2), InputDecision::Accept);
        sm.detach(10);

        // Reconnect with a new numeric client_id but the same persistent client_key.
        sm.attach(20, Role::Writer, 0, false, Some("laptop-1".into()));
        assert_eq!(sm.accept_input(20, 2), InputDecision::Duplicate);
        assert_eq!(sm.accept_input(20, 1), InputDecision::Duplicate);
        assert_eq!(sm.accept_input(20, 3), InputDecision::Accept);
        assert_eq!(sm.last_input_ack(), 3);
    }

    #[test]
    fn only_the_active_writer_answers() {
        use InputDecision::{Accept, Duplicate, NotActive, NotWriter};
        let mut sm = SessionStateMachine::new();
        assert_eq!(sm.accept_answer(1, 0), NotWriter);
        for id in [1, 2, 3] {
            sm.attach(id, Role::Writer, 0, false, Some(format!("client-{id}")));
        }
        sm.attach(4, Role::Viewer, 0, false, None);

        // Nobody typed yet: the first one, also after others came.
        assert_eq!(sm.accept_answer(1, 1), Accept);
        assert_eq!(sm.accept_answer(2, 1), NotActive);
        assert_eq!(sm.accept_answer(4, 1), NotWriter);
        // What is not passed on is received: it does not come again.
        assert_eq!(sm.accept_answer(2, 1), Duplicate);
        assert_eq!(sm.last_input_ack(), 1);

        // Input and sizes move it, answers and repeated input do not.
        assert_eq!(sm.accept_input(2, 2), Accept);
        assert_eq!(sm.accept_answer(1, 2), NotActive);
        assert_eq!(sm.accept_input(1, 2), Duplicate);
        assert_eq!(sm.accept_answer(2, 3), Accept);
        assert_eq!(sm.accept_input(3, 1), Accept);
        assert_eq!(sm.accept_answer(2, 4), NotActive);
        assert_eq!(sm.accept_answer(3, 2), Accept);

        // The one before it takes over, and one that comes back waits for its user.
        assert!(sm.detach(3));
        assert_eq!(sm.active_writer(), Some(2));
        sm.attach(5, Role::Writer, 0, false, Some("client-3".into()));
        assert_eq!(sm.accept_answer(5, 3), NotActive);
        sm.attach(2, Role::Viewer, 0, false, None);
        assert_eq!(sm.active_writer(), Some(1));
        sm.detach(1);
        assert_eq!(sm.active_writer(), Some(5));
        // It connects again before the end of its old connection is noticed.
        sm.attach(6, Role::Writer, 0, false, Some("client-1".into()));
        sm.attach(7, Role::Writer, 0, false, Some("client-3".into()));
        assert_eq!(sm.active_writer(), Some(7));
        assert!(sm.detach(5));
        assert_eq!(sm.active_writer(), Some(7));
        sm.detach(7);
        sm.detach(6);
        assert_eq!(sm.active_writer(), None);
    }

    #[test]
    fn echo_ack_waits_50ms() {
        let mut sm = SessionStateMachine::new();
        let t0 = Instant::now();
        sm.note_input_written(1, t0);
        sm.note_input_written(2, t0 + Duration::from_millis(20));

        assert_eq!(sm.poll_echo_ack(t0 + Duration::from_millis(49)), None);
        assert_eq!(
            sm.next_echo_deadline(t0 + Duration::from_millis(40)),
            Some(Duration::from_millis(10))
        );
        assert_eq!(sm.poll_echo_ack(t0 + Duration::from_millis(50)), Some(1));
        assert_eq!(sm.poll_echo_ack(t0 + Duration::from_millis(69)), None);
        assert_eq!(sm.poll_echo_ack(t0 + Duration::from_millis(70)), Some(2));
        assert_eq!(sm.poll_echo_ack(t0 + Duration::from_millis(100)), None);
    }

    #[test]
    fn resync_and_ack_tracking() {
        let mut sm = SessionStateMachine::new();
        sm.attach(1, Role::Writer, 100, false, None);
        assert!(!sm.needs_resync(1, 100));
        assert!(sm.needs_resync(1, 101));

        sm.ack_output(1, 200);
        assert!(!sm.needs_resync(1, 150));

        sm.mark_needs_resync(1);
        assert!(sm.needs_resync(1, 0));

        sm.clear_resync(1, 300);
        assert!(!sm.needs_resync(1, 300));
    }

    #[test]
    fn status_and_exit_retention() {
        let mut sm = SessionStateMachine::new();
        let done = ProgramStatusReport::new(None, ProgramState::Done, None, None, None, None, None)
            .unwrap();
        assert!(sm.set_status(done.clone()));
        assert!(!sm.set_status(done));

        let clear =
            ProgramStatusReport::new(None, ProgramState::Clear, None, None, None, None, None)
                .unwrap();
        assert!(sm.set_status(clear));
        assert_eq!(sm.status(), None);

        let t0 = Instant::now();
        assert!(!sm.forget());
        assert!(sm.mark_exited(ExitStatus::code(0), t0));
        assert!(!sm.mark_exited(ExitStatus::code(1), t0));
        assert!(!sm.should_exit(t0, Duration::from_secs(60)));
        assert!(sm.should_exit(t0 + Duration::from_secs(60), Duration::from_secs(60)));

        sm.attach(1, Role::Viewer, 0, false, None);
        assert!(sm.forget());
        // Still waits while a client is attached.
        assert!(!sm.should_exit(t0, Duration::from_secs(60)));
        sm.detach(1);
        assert!(sm.should_exit(t0, Duration::from_secs(60)));
    }
}
