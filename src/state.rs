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
    pub writer: Option<u64>,
    pub viewers: Vec<u64>,
}

#[derive(Debug)]
pub struct SessionStateMachine {
    lifecycle: SessionLifecycle,
    writer: Option<u64>,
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
            writer: None,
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

    pub fn writer(&self) -> Option<u64> {
        self.writer
    }

    pub fn viewers(&self) -> Vec<u64> {
        self.viewers.iter().copied().collect()
    }

    pub fn attached(&self) -> AttachedSnapshot {
        AttachedSnapshot {
            writer: self.writer,
            viewers: self.viewers(),
        }
    }

    pub fn has_writer(&self) -> bool {
        self.writer.is_some()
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
    /// - Requesting `Role::Writer` when no writer exists promotes this client to writer.
    /// - Requesting `Role::Writer` when another writer exists either demotes the existing
    ///   writer (if `force_writer` is true) or attaches this client as a viewer instead.
    pub fn attach(
        &mut self,
        client_id: u64,
        requested: Role,
        from_offset: u64,
        force_writer: bool,
        client_key: Option<String>,
    ) -> (Role, Option<u64>, bool) {
        let mut demoted = None;
        let mut changed = false;

        // Clear any previous membership for this client before assigning the new role.
        if self.writer == Some(client_id) {
            self.writer = None;
            changed = true;
        }
        if self.viewers.remove(&client_id) {
            changed = true;
        }

        let effective = match requested {
            Role::Writer => match self.writer {
                None => {
                    self.writer = Some(client_id);
                    Role::Writer
                }
                Some(prev) if force_writer => {
                    self.writer = Some(client_id);
                    self.viewers.insert(prev);
                    if let Some(prev_state) = self.clients.get_mut(&prev) {
                        prev_state.role = Role::Viewer;
                    }
                    demoted = Some(prev);
                    changed = true;
                    Role::Writer
                }
                Some(_) => {
                    self.viewers.insert(client_id);
                    Role::Viewer
                }
            },
            Role::Viewer => {
                self.viewers.insert(client_id);
                Role::Viewer
            }
        };

        let client_key = client_key.filter(|k| !k.is_empty());
        let prev_seq = client_key
            .as_ref()
            .and_then(|k| self.last_seq_by_key.get(k).copied())
            .or_else(|| self.clients.get(&client_id).map(|s| s.last_input_seq))
            .unwrap_or(0);
        let entry = ClientState {
            role: effective,
            ack_offset: from_offset,
            last_input_seq: prev_seq,
            client_key,
            needs_resync: false,
        };
        if self.clients.insert(client_id, entry).is_none() {
            changed = true;
        }
        if let Some(w) = self.writer
            && w == client_id
            && demoted.is_none()
        {
            changed = true;
        }

        (effective, demoted, changed)
    }

    /// Detach a client. Returns `true` if attachment state changed.
    pub fn detach(&mut self, client_id: u64) -> bool {
        let removed_client = self.clients.remove(&client_id).is_some();
        let removed_writer = if self.writer == Some(client_id) {
            self.writer = None;
            true
        } else {
            false
        };
        let removed_viewer = self.viewers.remove(&client_id);
        removed_client || removed_writer || removed_viewer
    }

    /// Validate and deduplicate an input/resize sequence number from `client_id`.
    /// `seq == 0` is treated as unsequenced (always accepted for the writer).
    pub fn accept_input(&mut self, client_id: u64, seq: u64) -> InputDecision {
        if self.writer != Some(client_id) {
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
    fn multi_attach_and_writer_takeover() {
        let mut sm = SessionStateMachine::new();
        let (r1, d1, c1) = sm.attach(1, Role::Writer, 0, false, None);
        assert_eq!((r1, d1, c1), (Role::Writer, None, true));

        // Second writer without force becomes viewer.
        let (r2, d2, c2) = sm.attach(2, Role::Writer, 0, false, None);
        assert_eq!((r2, d2, c2), (Role::Viewer, None, true));
        assert_eq!(sm.writer(), Some(1));
        assert_eq!(sm.viewers(), vec![2]);

        // Third client asks for writer with force_writer: demotes 1 to viewer.
        let (r3, d3, c3) = sm.attach(3, Role::Writer, 0, true, None);
        assert_eq!((r3, d3, c3), (Role::Writer, Some(1), true));
        assert_eq!(sm.writer(), Some(3));
        assert_eq!(sm.viewers(), vec![1, 2]);
        assert_eq!(sm.client(1).unwrap().role, Role::Viewer);

        // Detach writer leaves no writer.
        assert!(sm.detach(3));
        assert_eq!(sm.writer(), None);
        assert_eq!(sm.viewers(), vec![1, 2]);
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
