//! Binary wire framing for the holder protocol and the client protocol.
//!
//! Matches `pytty-pty`'s `remote` module:
//! `frame = u32_le(payload_len) | payload`
//! `payload = u8(tag) | u64_le(req_id, 0 when unsolicited) | fields...`
//!
//! Within a major version, trailing bytes after known fields are ignored, unknown
//! requests receive `Failed("unknown request")`, and unknown replies are dropped.

use std::io::{self, Read, Write};
#[cfg(unix)]
use std::io::{IoSlice, IoSliceMut};
#[cfg(unix)]
use std::mem::MaybeUninit;
#[cfg(unix)]
use std::os::fd::{BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

#[cfg(unix)]
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};

use crate::agent_log::{AgentLog, Certainty};
use crate::osc::{BlockedKind, ProgramState, ProgramStatusReport};

pub const PROTOCOL_MAJOR: u16 = 1;
pub const PROTOCOL_MINOR: u16 = 8;
/// The first minor version whose clients answer a ping.
pub const PING_MINOR: u64 = 3;
/// The first minor version with `Answer`, of fronts and of holders.
pub const ANSWER_MINOR: u16 = 4;

/// Maximum payload size of one frame (64 MiB).
pub const MAX_FRAME: usize = 64 << 20;

pub const UNKNOWN_REQUEST: &str = "unknown request";

/// Subscription event bitmask flags for `ClientRequest::Subscribe`.
pub const EVENT_CREATED: u32 = 1 << 0;
pub const EVENT_EXITED: u32 = 1 << 1;
pub const EVENT_STATUS_CHANGED: u32 = 1 << 2;
pub const EVENT_ATTACHED_CHANGED: u32 = 1 << 3;
pub const EVENT_ALL: u32 =
    EVENT_CREATED | EVENT_EXITED | EVENT_STATUS_CHANGED | EVENT_ATTACHED_CHANGED;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PtySize {
    pub rows: u16,
    pub cols: u16,
    pub pixel_width: u16,
    pub pixel_height: u16,
}

impl Default for PtySize {
    fn default() -> Self {
        Self {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitStatus {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl ExitStatus {
    pub fn code(code: i32) -> Self {
        Self {
            code: Some(code),
            signal: None,
        }
    }

    pub fn signal(sig: i32) -> Self {
        Self {
            code: None,
            signal: Some(sig),
        }
    }

    pub fn success(self) -> bool {
        self.code == Some(0) && self.signal.is_none()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionLifecycle {
    Running,
    Exited(ExitStatus),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Writer,
    Viewer,
}

impl Role {
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Writer => 0,
            Self::Viewer => 1,
        }
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Writer),
            1 => Some(Self::Viewer),
            _ => None,
        }
    }
}

/// Public session metadata. Never contains `env`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub name: Option<String>,
    pub command: Vec<String>,
    pub cwd: Option<String>,
    pub size: PtySize,
    pub tags: Vec<(String, String)>,
    pub created_unix_ms: u64,
    pub state: SessionLifecycle,
    pub has_writer: bool,
    pub viewer_count: u32,
    pub status: Option<ProgramStatusReport>,
    /// When the work that `status` tells of last began, ended or began to need the user
    /// (Unix time in ms). 0: not known, or a holder before 1.8.
    pub status_unix_ms: u64,
    pub offset: u64,
    pub title: String,
    pub foreground_process: Option<String>,
    pub echo_enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    Created(SessionSummary),
    Exited {
        session: String,
        status: ExitStatus,
    },
    StatusChanged {
        session: String,
        status: Option<ProgramStatusReport>,
        /// See [`SessionSummary::status_unix_ms`].
        status_unix_ms: u64,
    },
    AttachedChanged {
        session: String,
        has_writer: bool,
        viewer_count: u32,
    },
}

impl SessionEvent {
    pub fn bit(&self) -> u32 {
        match self {
            Self::Created(_) => EVENT_CREATED,
            Self::Exited { .. } => EVENT_EXITED,
            Self::StatusChanged { .. } => EVENT_STATUS_CHANGED,
            Self::AttachedChanged { .. } => EVENT_ATTACHED_CHANGED,
        }
    }

    pub fn session_id(&self) -> &str {
        match self {
            Self::Created(s) => &s.id,
            Self::Exited { session, .. }
            | Self::StatusChanged { session, .. }
            | Self::AttachedChanged { session, .. } => session,
        }
    }
}

/// A raw decoded frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawFrame {
    pub tag: u8,
    pub req_id: u64,
    pub body: Vec<u8>,
}

pub fn write_frame(w: &mut impl Write, tag: u8, req_id: u64, body: &[u8]) -> io::Result<()> {
    let payload_len = 1usize
        .checked_add(8)
        .and_then(|n| n.checked_add(body.len()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    if payload_len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame exceeds MAX_FRAME",
        ));
    }
    w.write_all(&(payload_len as u32).to_le_bytes())?;
    w.write_all(&[tag])?;
    w.write_all(&req_id.to_le_bytes())?;
    w.write_all(body)?;
    w.flush()
}

/// Read one frame; returns `Ok(None)` on clean EOF before the length header.
pub fn read_frame(r: &mut impl Read) -> io::Result<Option<RawFrame>> {
    let Some((mut frame, size)) = read_frame_header(r, MAX_FRAME)? else {
        return Ok(None);
    };
    frame.body.resize(size, 0);
    r.read_exact(&mut frame.body)?;
    Ok(Some(frame))
}

pub(crate) fn read_frame_header(
    r: &mut impl Read,
    limit: usize,
) -> io::Result<Option<(RawFrame, usize)>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let payload_len = u32::from_le_bytes(len_buf) as usize;
    if !(9..=limit).contains(&payload_len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame length {payload_len}"),
        ));
    }
    let mut header = [0; 9];
    r.read_exact(&mut header)?;
    let tag = header[0];
    let req_id = u64::from_le_bytes(header[1..].try_into().unwrap());
    Ok(Some((
        RawFrame {
            tag,
            req_id,
            body: Vec::new(),
        },
        payload_len - 9,
    )))
}

#[cfg(all(unix, not(target_vendor = "apple")))]
const SCM_SEND_FLAGS: SendFlags = SendFlags::NOSIGNAL;
#[cfg(target_vendor = "apple")]
const SCM_SEND_FLAGS: SendFlags = SendFlags::empty();

#[cfg(all(unix, not(target_vendor = "apple")))]
const SCM_RECV_FLAGS: RecvFlags = RecvFlags::CMSG_CLOEXEC;
#[cfg(target_vendor = "apple")]
const SCM_RECV_FLAGS: RecvFlags = RecvFlags::empty();

/// Send one framed message over a Unix socket, optionally attaching a file descriptor via
/// `SCM_RIGHTS`.
#[cfg(unix)]
pub fn send_frame_with_fd(
    stream: &UnixStream,
    tag: u8,
    req_id: u64,
    body: &[u8],
    fd: Option<BorrowedFd<'_>>,
) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    rustix::net::sockopt::set_socket_nosigpipe(stream, true)?;

    let payload_len = 1usize
        .checked_add(8)
        .and_then(|n| n.checked_add(body.len()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    if payload_len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame exceeds MAX_FRAME",
        ));
    }

    let mut frame = Vec::with_capacity(4 + payload_len);
    frame.extend_from_slice(&(payload_len as u32).to_le_bytes());
    frame.push(tag);
    frame.extend_from_slice(&req_id.to_le_bytes());
    frame.extend_from_slice(body);

    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    let fds;
    if let Some(fd) = fd {
        fds = [fd];
        ancillary.push(SendAncillaryMessage::ScmRights(&fds));
    }
    let mut sent = loop {
        match rustix::net::sendmsg(
            stream,
            &[IoSlice::new(&frame)],
            &mut ancillary,
            SCM_SEND_FLAGS,
        ) {
            Err(rustix::io::Errno::INTR) => continue,
            other => break other?,
        }
    };
    while sent < frame.len() {
        match rustix::net::send(stream, &frame[sent..], SCM_SEND_FLAGS) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short write on unix socket",
                ));
            }
            Ok(n) => sent += n,
            Err(rustix::io::Errno::INTR) => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// Receive one framed message over a Unix socket, returning the first ancillary fd if any.
/// Returns `Ok(None)` on clean EOF before the length header.
#[cfg(unix)]
pub fn recv_frame_with_fd(stream: &UnixStream) -> io::Result<Option<(RawFrame, Option<OwnedFd>)>> {
    let mut received_fds: Vec<OwnedFd> = Vec::new();
    let recv_exact = |stream: &UnixStream,
                      dst: &mut [u8],
                      fds: &mut Vec<OwnedFd>,
                      allow_eof: bool|
     -> io::Result<bool> {
        let mut offset = 0usize;
        while offset < dst.len() {
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
            let mut ancillary = RecvAncillaryBuffer::new(&mut space);
            let res = match rustix::net::recvmsg(
                stream,
                &mut [IoSliceMut::new(&mut dst[offset..])],
                &mut ancillary,
                SCM_RECV_FLAGS,
            ) {
                Err(rustix::io::Errno::INTR) => continue,
                other => other?,
            };
            for msg in ancillary.drain() {
                if let RecvAncillaryMessage::ScmRights(iter) = msg {
                    for fd in iter {
                        #[cfg(target_vendor = "apple")]
                        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
                        fds.push(fd);
                    }
                }
            }
            if res.bytes == 0 {
                if allow_eof && offset == 0 {
                    return Ok(false);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF reading unix socket frame",
                ));
            }
            offset += res.bytes;
        }
        Ok(true)
    };

    let mut len_buf = [0u8; 4];
    if !recv_exact(stream, &mut len_buf, &mut received_fds, true)? {
        return Ok(None);
    }
    let payload_len = u32::from_le_bytes(len_buf) as usize;
    if !(9..=MAX_FRAME).contains(&payload_len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame length {payload_len}"),
        ));
    }
    let mut payload = vec![0u8; payload_len];
    recv_exact(stream, &mut payload, &mut received_fds, false)?;
    let tag = payload[0];
    let req_id = u64::from_le_bytes(payload[1..9].try_into().unwrap());
    let body = payload[9..].to_vec();
    let fd = received_fds.into_iter().next();
    Ok(Some((RawFrame { tag, req_id, body }, fd)))
}

// ---- Encoding / decoding helpers --------------------------------------------------------

struct Enc(Vec<u8>);

impl Enc {
    fn new() -> Self {
        Self(Vec::new())
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn opt_str(&mut self, s: &Option<String>) {
        match s {
            None => self.u8(0),
            Some(s) => {
                self.u8(1);
                self.str(s);
            }
        }
    }
    fn opt_bytes(&mut self, b: &Option<Vec<u8>>) {
        match b {
            None => self.u8(0),
            Some(b) => {
                self.u8(1);
                self.bytes(b);
            }
        }
    }
    fn opt_i32(&mut self, v: Option<i32>) {
        match v {
            None => self.u8(0),
            Some(v) => {
                self.u8(1);
                self.i32(v);
            }
        }
    }
    fn opt_u8(&mut self, v: Option<u8>) {
        match v {
            None => self.u8(0),
            Some(v) => {
                self.u8(1);
                self.u8(v);
            }
        }
    }
    fn size(&mut self, s: PtySize) {
        self.u16(s.rows);
        self.u16(s.cols);
        self.u16(s.pixel_width);
        self.u16(s.pixel_height);
    }
    fn exit_status(&mut self, s: ExitStatus) {
        self.opt_i32(s.code);
        self.opt_i32(s.signal);
    }
    fn lifecycle(&mut self, l: SessionLifecycle) {
        match l {
            SessionLifecycle::Running => self.u8(0),
            SessionLifecycle::Exited(st) => {
                self.u8(1);
                self.exit_status(st);
            }
        }
    }
    fn status_report(&mut self, r: &ProgramStatusReport) {
        self.opt_str(&r.id);
        self.u8(r.state.to_u8());
        self.opt_u8(r.kind.map(BlockedKind::to_u8));
        self.opt_u8(r.progress);
        self.opt_str(&r.app);
        self.opt_str(&r.title);
        self.opt_str(&r.msg);
    }
    fn opt_status(&mut self, r: &Option<ProgramStatusReport>) {
        match r {
            None => self.u8(0),
            Some(r) => {
                self.u8(1);
                self.status_report(r);
            }
        }
    }
    fn str_vec(&mut self, items: &[String]) {
        self.u32(items.len() as u32);
        for item in items {
            self.str(item);
        }
    }
    fn kv_vec(&mut self, items: &[(String, String)]) {
        self.u32(items.len() as u32);
        for (k, v) in items {
            self.str(k);
            self.str(v);
        }
    }
    /// Without `status_unix_ms`: a client before 1.8 reads the summaries of a list one
    /// after the other, so the message has the times at its end.
    fn summary(&mut self, s: &SessionSummary) {
        self.str(&s.id);
        self.opt_str(&s.name);
        self.str_vec(&s.command);
        self.opt_str(&s.cwd);
        self.size(s.size);
        self.kv_vec(&s.tags);
        self.u64(s.created_unix_ms);
        self.lifecycle(s.state);
        self.bool(s.has_writer);
        self.u32(s.viewer_count);
        self.opt_status(&s.status);
        self.u64(s.offset);
        self.str(&s.title);
        self.opt_str(&s.foreground_process);
        self.bool(s.echo_enabled);
    }
    fn event(&mut self, e: &SessionEvent) {
        match e {
            SessionEvent::Created(s) => {
                self.u8(1);
                self.summary(s);
                self.u64(s.status_unix_ms);
            }
            SessionEvent::Exited { session, status } => {
                self.u8(2);
                self.str(session);
                self.exit_status(*status);
            }
            SessionEvent::StatusChanged {
                session,
                status,
                status_unix_ms,
            } => {
                self.u8(3);
                self.str(session);
                self.opt_status(status);
                self.u64(*status_unix_ms);
            }
            SessionEvent::AttachedChanged {
                session,
                has_writer,
                viewer_count,
            } => {
                self.u8(4);
                self.str(session);
                self.bool(*has_writer);
                self.u32(*viewer_count);
            }
        }
    }
    fn finish(self) -> Vec<u8> {
        self.0
    }
}

struct Dec<'a>(&'a [u8]);

impl<'a> Dec<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self(buf)
    }
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated frame",
            ));
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn bool(&mut self) -> io::Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid bool {v}"),
            )),
        }
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn i32(&mut self) -> io::Result<i32> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> io::Result<Vec<u8>> {
        let len = self.u32()? as usize;
        if len > MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "field exceeds MAX_FRAME",
            ));
        }
        Ok(self.take(len)?.to_vec())
    }
    fn str(&mut self) -> io::Result<String> {
        String::from_utf8(self.bytes()?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf-8"))
    }
    fn remaining(&self) -> usize {
        self.0.len()
    }
    fn opt_str(&mut self) -> io::Result<Option<String>> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.str()?)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid option")),
        }
    }
    fn opt_bytes(&mut self) -> io::Result<Option<Vec<u8>>> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.bytes()?)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid option")),
        }
    }
    fn opt_i32(&mut self) -> io::Result<Option<i32>> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.i32()?)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid option")),
        }
    }
    fn opt_u8(&mut self) -> io::Result<Option<u8>> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.u8()?)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid option")),
        }
    }
    fn role(&mut self) -> io::Result<Role> {
        Role::from_u8(self.u8()?)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid role"))
    }
    fn size(&mut self) -> io::Result<PtySize> {
        Ok(PtySize {
            rows: self.u16()?,
            cols: self.u16()?,
            pixel_width: self.u16()?,
            pixel_height: self.u16()?,
        })
    }
    fn exit_status(&mut self) -> io::Result<ExitStatus> {
        Ok(ExitStatus {
            code: self.opt_i32()?,
            signal: self.opt_i32()?,
        })
    }
    fn lifecycle(&mut self) -> io::Result<SessionLifecycle> {
        match self.u8()? {
            0 => Ok(SessionLifecycle::Running),
            1 => Ok(SessionLifecycle::Exited(self.exit_status()?)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid lifecycle",
            )),
        }
    }
    fn status_report(&mut self) -> io::Result<ProgramStatusReport> {
        let id = self.opt_str()?;
        let state = ProgramState::from_u8(self.u8()?)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid program state"))?;
        let kind = match self.opt_u8()? {
            None => None,
            Some(v) => Some(BlockedKind::from_u8(v).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid blocked kind")
            })?),
        };
        let progress = self.opt_u8()?;
        let app = self.opt_str()?;
        let title = self.opt_str()?;
        let msg = self.opt_str()?;
        Ok(ProgramStatusReport {
            id,
            state,
            kind,
            progress,
            app,
            title,
            msg,
        })
    }
    fn opt_status(&mut self) -> io::Result<Option<ProgramStatusReport>> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.status_report()?)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid option")),
        }
    }
    fn str_vec(&mut self) -> io::Result<Vec<String>> {
        let count = self.u32()? as usize;
        let mut out = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            out.push(self.str()?);
        }
        Ok(out)
    }
    fn kv_vec(&mut self) -> io::Result<Vec<(String, String)>> {
        let count = self.u32()? as usize;
        let mut out = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            out.push((self.str()?, self.str()?));
        }
        Ok(out)
    }
    /// The time at the end of a message, which a peer before 1.8 does not send.
    fn status_time(&mut self) -> io::Result<u64> {
        if self.remaining() >= 8 {
            self.u64()
        } else {
            Ok(0)
        }
    }
    /// A summary with its time directly after it.
    fn timed_summary(&mut self) -> io::Result<SessionSummary> {
        let mut summary = self.summary()?;
        summary.status_unix_ms = self.status_time()?;
        Ok(summary)
    }
    fn summary(&mut self) -> io::Result<SessionSummary> {
        Ok(SessionSummary {
            id: self.str()?,
            name: self.opt_str()?,
            command: self.str_vec()?,
            cwd: self.opt_str()?,
            size: self.size()?,
            tags: self.kv_vec()?,
            created_unix_ms: self.u64()?,
            state: self.lifecycle()?,
            has_writer: self.bool()?,
            viewer_count: self.u32()?,
            status: self.opt_status()?,
            status_unix_ms: 0,
            offset: self.u64()?,
            title: self.str()?,
            foreground_process: self.opt_str()?,
            echo_enabled: self.bool()?,
        })
    }
    fn event(&mut self) -> io::Result<SessionEvent> {
        match self.u8()? {
            1 => Ok(SessionEvent::Created(self.timed_summary()?)),
            2 => Ok(SessionEvent::Exited {
                session: self.str()?,
                status: self.exit_status()?,
            }),
            3 => Ok(SessionEvent::StatusChanged {
                session: self.str()?,
                status: self.opt_status()?,
                status_unix_ms: self.status_time()?,
            }),
            4 => Ok(SessionEvent::AttachedChanged {
                session: self.str()?,
                has_writer: self.bool()?,
                viewer_count: self.u32()?,
            }),
            v => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown event kind {v}"),
            )),
        }
    }
}

// ---- Holder Protocol --------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HolderRequest {
    Hello {
        major: u16,
        minor: u16,
    },
    Info,
    Attach {
        role: Role,
        from_offset: u64,
        force_writer: bool,
        want_snapshot: bool,
        client_key: String,
    },
    Detach,
    Input {
        seq: u64,
        data: Vec<u8>,
    },
    Resize {
        seq: u64,
        size: PtySize,
    },
    Ack {
        offset: u64,
    },
    Report {
        report: ProgramStatusReport,
    },
    History {
        vt: bool,
    },
    Kill {
        signal: i32,
    },
    Forget,
    Subscribe {
        enabled: bool,
    },
    HandOff,
    ProcessInfo,
    /// Like `Input`, for bytes that the terminal of the client made and not its user.
    Answer {
        seq: u64,
        data: Vec<u8>,
    },
}

impl HolderRequest {
    pub fn encode(&self) -> (u8, Vec<u8>) {
        let mut e = Enc::new();
        let tag = match self {
            Self::Hello { major, minor } => {
                e.u16(*major);
                e.u16(*minor);
                1
            }
            Self::Info => 2,
            Self::Attach {
                role,
                from_offset,
                force_writer,
                want_snapshot,
                client_key,
            } => {
                e.u8(role.to_u8());
                e.u64(*from_offset);
                e.bool(*force_writer);
                e.bool(*want_snapshot);
                e.str(client_key);
                3
            }
            Self::Detach => 4,
            Self::Input { seq, data } => {
                e.u64(*seq);
                e.bytes(data);
                5
            }
            Self::Resize { seq, size } => {
                e.u64(*seq);
                e.size(*size);
                6
            }
            Self::Ack { offset } => {
                e.u64(*offset);
                7
            }
            Self::Report { report } => {
                e.status_report(report);
                8
            }
            Self::History { vt } => {
                e.bool(*vt);
                9
            }
            Self::Kill { signal } => {
                e.i32(*signal);
                10
            }
            Self::Forget => 11,
            Self::Subscribe { enabled } => {
                e.bool(*enabled);
                12
            }
            Self::HandOff => 13,
            Self::ProcessInfo => 14,
            Self::Answer { seq, data } => {
                e.u64(*seq);
                e.bytes(data);
                15
            }
        };
        (tag, e.finish())
    }

    /// Returns `Ok(None)` for unknown request tags (forward compatibility).
    pub fn decode(tag: u8, body: &[u8]) -> io::Result<Option<Self>> {
        let mut d = Dec::new(body);
        let req = match tag {
            1 => Self::Hello {
                major: d.u16()?,
                minor: d.u16()?,
            },
            2 => Self::Info,
            3 => Self::Attach {
                role: d.role()?,
                from_offset: d.u64()?,
                force_writer: d.bool()?,
                want_snapshot: d.bool()?,
                client_key: if d.remaining() > 0 {
                    d.str()?
                } else {
                    String::new()
                },
            },
            4 => Self::Detach,
            5 => Self::Input {
                seq: d.u64()?,
                data: d.bytes()?,
            },
            6 => Self::Resize {
                seq: d.u64()?,
                size: d.size()?,
            },
            7 => Self::Ack { offset: d.u64()? },
            8 => Self::Report {
                report: d.status_report()?,
            },
            9 => Self::History { vt: d.bool()? },
            10 => Self::Kill { signal: d.i32()? },
            11 => Self::Forget,
            12 => Self::Subscribe { enabled: d.bool()? },
            13 => Self::HandOff,
            14 => Self::ProcessInfo,
            15 => Self::Answer {
                seq: d.u64()?,
                data: d.bytes()?,
            },
            _ => return Ok(None),
        };
        Ok(Some(req))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HolderReply {
    Hello {
        major: u16,
        minor: u16,
        session_id: String,
    },
    Ok,
    Failed(String),
    Info(SessionSummary),
    Attached {
        role: Role,
        offset: u64,
        snapshot: Option<Vec<u8>>,
        replay: Vec<u8>,
        echo_enabled: bool,
        size: PtySize,
        last_input_ack: u64,
        child_pid: u32,
    },
    History(Vec<u8>),
    /// Sent with the PTY master fd attached via `SCM_RIGHTS`.
    HandedOff {
        child_pid: u32,
        size: PtySize,
        snapshot: Vec<u8>,
        cwd: Option<String>,
        command: Vec<String>,
        name: Option<String>,
        tags: Vec<(String, String)>,
    },
    ProcessInfo {
        child_pid: u32,
        foreground_pid: u32,
        foreground_name: Option<String>,
        foreground_names: Vec<String>,
        cwd: Option<String>,
    },
    Output {
        offset: u64,
        input_ack: u64,
        echo_enabled: bool,
        data: Vec<u8>,
    },
    EchoAck {
        input_ack: u64,
        echo_enabled: bool,
    },
    Resync {
        offset: u64,
        snapshot: Vec<u8>,
        echo_enabled: bool,
        size: PtySize,
    },
    Event(SessionEvent),
}

impl HolderReply {
    pub fn encode(&self) -> (u8, Vec<u8>) {
        let mut e = Enc::new();
        let tag = match self {
            Self::Hello {
                major,
                minor,
                session_id,
            } => {
                e.u16(*major);
                e.u16(*minor);
                e.str(session_id);
                1
            }
            Self::Ok => 2,
            Self::Failed(msg) => {
                e.str(msg);
                3
            }
            Self::Info(summary) => {
                e.summary(summary);
                e.u64(summary.status_unix_ms);
                4
            }
            Self::Attached {
                role,
                offset,
                snapshot,
                replay,
                echo_enabled,
                size,
                last_input_ack,
                child_pid,
            } => {
                e.u8(role.to_u8());
                e.u64(*offset);
                e.opt_bytes(snapshot);
                e.bytes(replay);
                e.bool(*echo_enabled);
                e.size(*size);
                e.u64(*last_input_ack);
                e.u32(*child_pid);
                5
            }
            Self::History(data) => {
                e.bytes(data);
                6
            }
            Self::HandedOff {
                child_pid,
                size,
                snapshot,
                cwd,
                command,
                name,
                tags,
            } => {
                e.u32(*child_pid);
                e.size(*size);
                e.bytes(snapshot);
                e.opt_str(cwd);
                e.str_vec(command);
                e.opt_str(name);
                e.kv_vec(tags);
                7
            }
            Self::ProcessInfo {
                child_pid,
                foreground_pid,
                foreground_name,
                foreground_names,
                cwd,
            } => {
                e.u32(*child_pid);
                e.u32(*foreground_pid);
                e.opt_str(foreground_name);
                e.str_vec(foreground_names);
                e.opt_str(cwd);
                8
            }
            Self::Output {
                offset,
                input_ack,
                echo_enabled,
                data,
            } => {
                e.u64(*offset);
                e.u64(*input_ack);
                e.bool(*echo_enabled);
                e.bytes(data);
                100
            }
            Self::EchoAck {
                input_ack,
                echo_enabled,
            } => {
                e.u64(*input_ack);
                e.bool(*echo_enabled);
                101
            }
            Self::Resync {
                offset,
                snapshot,
                echo_enabled,
                size,
            } => {
                e.u64(*offset);
                e.bytes(snapshot);
                e.bool(*echo_enabled);
                e.size(*size);
                102
            }
            Self::Event(event) => {
                e.event(event);
                103
            }
        };
        (tag, e.finish())
    }

    /// Returns `Ok(None)` for unknown reply/event tags (forward compatibility).
    pub fn decode(tag: u8, body: &[u8]) -> io::Result<Option<Self>> {
        let mut d = Dec::new(body);
        let reply = match tag {
            1 => Self::Hello {
                major: d.u16()?,
                minor: d.u16()?,
                session_id: d.str()?,
            },
            2 => Self::Ok,
            3 => Self::Failed(d.str()?),
            4 => Self::Info(d.timed_summary()?),
            5 => Self::Attached {
                role: d.role()?,
                offset: d.u64()?,
                snapshot: d.opt_bytes()?,
                replay: d.bytes()?,
                echo_enabled: d.bool()?,
                size: d.size()?,
                last_input_ack: d.u64()?,
                child_pid: if d.remaining() >= 4 { d.u32()? } else { 0 },
            },
            6 => Self::History(d.bytes()?),
            7 => Self::HandedOff {
                child_pid: d.u32()?,
                size: d.size()?,
                snapshot: d.bytes()?,
                cwd: d.opt_str()?,
                command: d.str_vec()?,
                name: d.opt_str()?,
                tags: d.kv_vec()?,
            },
            8 => Self::ProcessInfo {
                child_pid: d.u32()?,
                foreground_pid: d.u32()?,
                foreground_name: d.opt_str()?,
                foreground_names: d.str_vec()?,
                cwd: d.opt_str()?,
            },
            100 => Self::Output {
                offset: d.u64()?,
                input_ack: d.u64()?,
                echo_enabled: d.bool()?,
                data: d.bytes()?,
            },
            101 => Self::EchoAck {
                input_ack: d.u64()?,
                echo_enabled: d.bool()?,
            },
            102 => Self::Resync {
                offset: d.u64()?,
                snapshot: d.bytes()?,
                echo_enabled: d.bool()?,
                size: d.size()?,
            },
            103 => Self::Event(d.event()?),
            _ => return Ok(None),
        };
        Ok(Some(reply))
    }
}

// ---- Adopt Handshake Protocol (1-shot Unix socketpair) --------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdoptRequest {
    pub child_pid: u32,
    pub size: PtySize,
    pub name: Option<String>,
    pub cwd: Option<String>,
    pub command: Vec<String>,
    pub tags: Vec<(String, String)>,
    pub seed: Vec<u8>,
}

impl AdoptRequest {
    pub fn encode(&self) -> (u8, Vec<u8>) {
        let mut e = Enc::new();
        e.u32(self.child_pid);
        e.size(self.size);
        e.opt_str(&self.name);
        e.opt_str(&self.cwd);
        e.str_vec(&self.command);
        e.kv_vec(&self.tags);
        e.bytes(&self.seed);
        (1, e.finish())
    }

    pub fn decode(tag: u8, body: &[u8]) -> io::Result<Self> {
        if tag != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected adopt request tag {tag}"),
            ));
        }
        let mut d = Dec::new(body);
        Ok(Self {
            child_pid: d.u32()?,
            size: d.size()?,
            name: d.opt_str()?,
            cwd: d.opt_str()?,
            command: d.str_vec()?,
            tags: d.kv_vec()?,
            seed: d.bytes()?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdoptReply {
    Adopted { session_id: String },
    Failed(String),
}

impl AdoptReply {
    pub fn encode(&self) -> (u8, Vec<u8>) {
        let mut e = Enc::new();
        let tag = match self {
            Self::Adopted { session_id } => {
                e.str(session_id);
                1
            }
            Self::Failed(msg) => {
                e.str(msg);
                2
            }
        };
        (tag, e.finish())
    }

    pub fn decode(tag: u8, body: &[u8]) -> io::Result<Self> {
        let mut d = Dec::new(body);
        match tag {
            1 => Ok(Self::Adopted {
                session_id: d.str()?,
            }),
            2 => Ok(Self::Failed(d.str()?)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected adopt reply tag {tag}"),
            )),
        }
    }
}

// ---- Client Protocol --------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientRequest {
    Hello {
        major: u16,
        minor: u16,
    },
    Spawn {
        name: Option<String>,
        command: Vec<String>,
        cwd: Option<String>,
        env: Vec<(String, String)>,
        size: PtySize,
        tags: Vec<(String, String)>,
    },
    Sessions,
    Attach {
        session: String,
        role: Role,
        from_offset: u64,
        force_writer: bool,
        want_snapshot: bool,
        client_key: String,
    },
    Detach {
        session: String,
    },
    Input {
        session: String,
        seq: u64,
        data: Vec<u8>,
    },
    /// Like `Input`, for bytes that the terminal of the client made and not its user.
    Answer {
        session: String,
        seq: u64,
        data: Vec<u8>,
    },
    Resize {
        session: String,
        seq: u64,
        size: PtySize,
    },
    Ack {
        session: String,
        offset: u64,
    },
    Subscribe {
        events: u32,
    },
    Report {
        session: String,
        report: ProgramStatusReport,
    },
    History {
        session: String,
        vt: bool,
    },
    Kill {
        session: String,
        signal: i32,
    },
    Forget {
        session: String,
    },
    OpenUdp {
        bind_ip: Option<String>,
    },
    ProcessInfo {
        session: String,
    },
    /// A stream to a TCP port on the loopback of the machine. The client chooses the number of
    /// the stream. `window`: how much it takes at first.
    OpenPort {
        stream: u32,
        window: u32,
        port: u16,
    },
    /// Which log the agent in the session writes. The reply comes when it is not the `file` with
    /// `size` and `status` any more, or after `wait_ms`.
    AgentLog {
        session: String,
        hint: String,
        file: String,
        size: u64,
        status: String,
        wait_ms: u32,
    },
    /// One line for the control socket of the program in the foreground of the session, which it
    /// names in `TYTTYY_CONTROL`. The reply comes when the program answers.
    Control {
        session: String,
        text: String,
    },
    /// A stream with up to `len` bytes of that log from the byte `from`.
    ReadLog {
        stream: u32,
        window: u32,
        session: String,
        file: String,
        from: u64,
        len: u64,
    },
    StreamData {
        stream: u32,
        data: Vec<u8>,
    },
    StreamCredit {
        stream: u32,
        bytes: u32,
    },
    StreamEnd {
        stream: u32,
        error: Option<String>,
    },
    /// The answer to [`ClientReply::Ping`].
    Pong,
}

impl ClientRequest {
    pub fn encode(&self) -> (u8, Vec<u8>) {
        let mut e = Enc::new();
        let tag = match self {
            Self::Hello { major, minor } => {
                e.u16(*major);
                e.u16(*minor);
                1
            }
            Self::Spawn {
                name,
                command,
                cwd,
                env,
                size,
                tags,
            } => {
                e.opt_str(name);
                e.str_vec(command);
                e.opt_str(cwd);
                e.kv_vec(env);
                e.size(*size);
                e.kv_vec(tags);
                2
            }
            Self::Sessions => 3,
            Self::Attach {
                session,
                role,
                from_offset,
                force_writer,
                want_snapshot,
                client_key,
            } => {
                e.str(session);
                e.u8(role.to_u8());
                e.u64(*from_offset);
                e.bool(*force_writer);
                e.bool(*want_snapshot);
                e.str(client_key);
                4
            }
            Self::Detach { session } => {
                e.str(session);
                5
            }
            Self::Input { session, seq, data } => {
                e.str(session);
                e.u64(*seq);
                e.bytes(data);
                6
            }
            Self::Answer { session, seq, data } => {
                e.str(session);
                e.u64(*seq);
                e.bytes(data);
                18
            }
            Self::Resize { session, seq, size } => {
                e.str(session);
                e.u64(*seq);
                e.size(*size);
                7
            }
            Self::Ack { session, offset } => {
                e.str(session);
                e.u64(*offset);
                8
            }
            Self::Subscribe { events } => {
                e.u32(*events);
                9
            }
            Self::Report { session, report } => {
                e.str(session);
                e.status_report(report);
                10
            }
            Self::History { session, vt } => {
                e.str(session);
                e.bool(*vt);
                11
            }
            Self::Kill { session, signal } => {
                e.str(session);
                e.i32(*signal);
                12
            }
            Self::Forget { session } => {
                e.str(session);
                13
            }
            Self::OpenUdp { bind_ip } => {
                e.opt_str(bind_ip);
                14
            }
            Self::ProcessInfo { session } => {
                e.str(session);
                15
            }
            Self::AgentLog {
                session,
                hint,
                file,
                size,
                status,
                wait_ms,
            } => {
                e.str(session);
                e.str(hint);
                e.str(file);
                e.u64(*size);
                e.str(status);
                e.u32(*wait_ms);
                28
            }
            Self::Control { session, text } => {
                e.str(session);
                e.str(text);
                31
            }
            Self::ReadLog {
                stream,
                window,
                session,
                file,
                from,
                len,
            } => {
                e.u32(*stream);
                e.u32(*window);
                e.str(session);
                e.str(file);
                e.u64(*from);
                e.u64(*len);
                29
            }
            Self::OpenPort {
                stream,
                window,
                port,
            } => {
                e.u32(*stream);
                e.u32(*window);
                e.u16(*port);
                20
            }
            Self::StreamData { stream, data } => {
                e.u32(*stream);
                e.bytes(data);
                21
            }
            Self::StreamCredit { stream, bytes } => {
                e.u32(*stream);
                e.u32(*bytes);
                22
            }
            Self::StreamEnd { stream, error } => {
                e.u32(*stream);
                e.opt_str(error);
                23
            }
            Self::Pong => 24,
        };
        (tag, e.finish())
    }

    /// Returns `Ok(None)` for unknown request tags (forward compatibility).
    pub fn decode(tag: u8, body: &[u8]) -> io::Result<Option<Self>> {
        let mut d = Dec::new(body);
        let req = match tag {
            1 => Self::Hello {
                major: d.u16()?,
                minor: d.u16()?,
            },
            2 => Self::Spawn {
                name: d.opt_str()?,
                command: d.str_vec()?,
                cwd: d.opt_str()?,
                env: d.kv_vec()?,
                size: d.size()?,
                tags: d.kv_vec()?,
            },
            3 => Self::Sessions,
            4 => Self::Attach {
                session: d.str()?,
                role: d.role()?,
                from_offset: d.u64()?,
                force_writer: d.bool()?,
                want_snapshot: d.bool()?,
                client_key: if d.remaining() > 0 {
                    d.str()?
                } else {
                    String::new()
                },
            },
            5 => Self::Detach { session: d.str()? },
            6 => Self::Input {
                session: d.str()?,
                seq: d.u64()?,
                data: d.bytes()?,
            },
            7 => Self::Resize {
                session: d.str()?,
                seq: d.u64()?,
                size: d.size()?,
            },
            8 => Self::Ack {
                session: d.str()?,
                offset: d.u64()?,
            },
            9 => Self::Subscribe { events: d.u32()? },
            10 => Self::Report {
                session: d.str()?,
                report: d.status_report()?,
            },
            11 => Self::History {
                session: d.str()?,
                vt: d.bool()?,
            },
            12 => Self::Kill {
                session: d.str()?,
                signal: d.i32()?,
            },
            13 => Self::Forget { session: d.str()? },
            14 => Self::OpenUdp {
                bind_ip: d.opt_str()?,
            },
            15 => Self::ProcessInfo { session: d.str()? },
            18 => Self::Answer {
                session: d.str()?,
                seq: d.u64()?,
                data: d.bytes()?,
            },
            28 => Self::AgentLog {
                session: d.str()?,
                hint: d.str()?,
                file: d.str()?,
                size: d.u64()?,
                status: d.str()?,
                wait_ms: d.u32()?,
            },
            31 => Self::Control {
                session: d.str()?,
                text: d.str()?,
            },
            29 => Self::ReadLog {
                stream: d.u32()?,
                window: d.u32()?,
                session: d.str()?,
                file: d.str()?,
                from: d.u64()?,
                len: d.u64()?,
            },
            20 => Self::OpenPort {
                stream: d.u32()?,
                window: d.u32()?,
                port: d.u16()?,
            },
            21 => Self::StreamData {
                stream: d.u32()?,
                data: d.bytes()?,
            },
            22 => Self::StreamCredit {
                stream: d.u32()?,
                bytes: d.u32()?,
            },
            23 => Self::StreamEnd {
                stream: d.u32()?,
                error: d.opt_str()?,
            },
            24 => Self::Pong,
            _ => return Ok(None),
        };
        Ok(Some(req))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientReply {
    Hello {
        major: u16,
        minor: u16,
    },
    Ok,
    Failed(String),
    Spawned(SessionSummary),
    Sessions(Vec<SessionSummary>),
    Attached {
        session: String,
        role: Role,
        offset: u64,
        snapshot: Option<Vec<u8>>,
        replay: Vec<u8>,
        echo_enabled: bool,
        size: PtySize,
        last_input_ack: u64,
        child_pid: u32,
    },
    History {
        session: String,
        data: Vec<u8>,
    },
    UdpReady {
        port: u16,
        key: [u8; 32],
    },
    ProcessInfo {
        session: String,
        child_pid: u32,
        foreground_pid: u32,
        foreground_name: Option<String>,
        foreground_names: Vec<String>,
        cwd: Option<String>,
    },
    Output {
        session: String,
        offset: u64,
        input_ack: u64,
        echo_enabled: bool,
        data: Vec<u8>,
    },
    EchoAck {
        session: String,
        input_ack: u64,
        echo_enabled: bool,
    },
    Resync {
        session: String,
        offset: u64,
        snapshot: Vec<u8>,
        echo_enabled: bool,
        size: PtySize,
    },
    Event(SessionEvent),
    /// `window`: how much the client can send at first.
    Opened {
        window: u32,
    },
    /// Without the path: the client does not need it.
    AgentLog(AgentLog),
    /// The answer of the program: one line. Empty without a control socket.
    Control(String),
    StreamData {
        stream: u32,
        data: Vec<u8>,
    },
    StreamCredit {
        stream: u32,
        bytes: u32,
    },
    StreamEnd {
        stream: u32,
        error: Option<String>,
    },
    /// Only over a network socket: the client must answer.
    Ping,
}

impl ClientReply {
    pub fn encode(&self) -> (u8, Vec<u8>) {
        let mut e = Enc::new();
        let tag = match self {
            Self::Hello { major, minor } => {
                e.u16(*major);
                e.u16(*minor);
                1
            }
            Self::Ok => 2,
            Self::Failed(msg) => {
                e.str(msg);
                3
            }
            Self::Spawned(summary) => {
                e.summary(summary);
                e.u64(summary.status_unix_ms);
                4
            }
            Self::Sessions(sessions) => {
                e.u32(sessions.len() as u32);
                for s in sessions {
                    e.summary(s);
                }
                for s in sessions {
                    e.u64(s.status_unix_ms);
                }
                5
            }
            Self::Attached {
                session,
                role,
                offset,
                snapshot,
                replay,
                echo_enabled,
                size,
                last_input_ack,
                child_pid,
            } => {
                e.str(session);
                e.u8(role.to_u8());
                e.u64(*offset);
                e.opt_bytes(snapshot);
                e.bytes(replay);
                e.bool(*echo_enabled);
                e.size(*size);
                e.u64(*last_input_ack);
                e.u32(*child_pid);
                6
            }
            Self::History { session, data } => {
                e.str(session);
                e.bytes(data);
                7
            }
            Self::UdpReady { port, key } => {
                e.u16(*port);
                e.0.extend_from_slice(key);
                8
            }
            Self::ProcessInfo {
                session,
                child_pid,
                foreground_pid,
                foreground_name,
                foreground_names,
                cwd,
            } => {
                e.str(session);
                e.u32(*child_pid);
                e.u32(*foreground_pid);
                e.opt_str(foreground_name);
                e.str_vec(foreground_names);
                e.opt_str(cwd);
                9
            }
            Self::Output {
                session,
                offset,
                input_ack,
                echo_enabled,
                data,
            } => {
                e.str(session);
                e.u64(*offset);
                e.u64(*input_ack);
                e.bool(*echo_enabled);
                e.bytes(data);
                100
            }
            Self::EchoAck {
                session,
                input_ack,
                echo_enabled,
            } => {
                e.str(session);
                e.u64(*input_ack);
                e.bool(*echo_enabled);
                101
            }
            Self::Resync {
                session,
                offset,
                snapshot,
                echo_enabled,
                size,
            } => {
                e.str(session);
                e.u64(*offset);
                e.bytes(snapshot);
                e.bool(*echo_enabled);
                e.size(*size);
                102
            }
            Self::Event(event) => {
                e.event(event);
                103
            }
            Self::AgentLog(log) => {
                e.u8(log.certainty as u8);
                e.str(&log.agent);
                e.str(&log.conversation);
                e.str(&log.file);
                e.u64(log.size);
                e.str(&log.status);
                22
            }
            Self::Control(text) => {
                e.str(text);
                23
            }
            Self::Opened { window } => {
                e.u32(*window);
                20
            }
            Self::StreamData { stream, data } => {
                e.u32(*stream);
                e.bytes(data);
                110
            }
            Self::StreamCredit { stream, bytes } => {
                e.u32(*stream);
                e.u32(*bytes);
                111
            }
            Self::StreamEnd { stream, error } => {
                e.u32(*stream);
                e.opt_str(error);
                112
            }
            Self::Ping => 113,
        };
        (tag, e.finish())
    }

    /// Returns `Ok(None)` for unknown reply/event tags (forward compatibility).
    pub fn decode(tag: u8, body: &[u8]) -> io::Result<Option<Self>> {
        let mut d = Dec::new(body);
        let reply = match tag {
            1 => Self::Hello {
                major: d.u16()?,
                minor: d.u16()?,
            },
            2 => Self::Ok,
            3 => Self::Failed(d.str()?),
            4 => Self::Spawned(d.timed_summary()?),
            5 => {
                let count = d.u32()? as usize;
                let mut sessions = Vec::with_capacity(count.min(1024));
                for _ in 0..count {
                    sessions.push(d.summary()?);
                }
                for session in &mut sessions {
                    session.status_unix_ms = d.status_time()?;
                }
                Self::Sessions(sessions)
            }
            6 => Self::Attached {
                session: d.str()?,
                role: d.role()?,
                offset: d.u64()?,
                snapshot: d.opt_bytes()?,
                replay: d.bytes()?,
                echo_enabled: d.bool()?,
                size: d.size()?,
                last_input_ack: d.u64()?,
                child_pid: if d.remaining() >= 4 { d.u32()? } else { 0 },
            },
            7 => Self::History {
                session: d.str()?,
                data: d.bytes()?,
            },
            8 => {
                let port = d.u16()?;
                let key_slice = d.take(32)?;
                let mut key = [0u8; 32];
                key.copy_from_slice(key_slice);
                Self::UdpReady { port, key }
            }
            9 => Self::ProcessInfo {
                session: d.str()?,
                child_pid: d.u32()?,
                foreground_pid: d.u32()?,
                foreground_name: d.opt_str()?,
                foreground_names: d.str_vec()?,
                cwd: d.opt_str()?,
            },
            100 => Self::Output {
                session: d.str()?,
                offset: d.u64()?,
                input_ack: d.u64()?,
                echo_enabled: d.bool()?,
                data: d.bytes()?,
            },
            101 => Self::EchoAck {
                session: d.str()?,
                input_ack: d.u64()?,
                echo_enabled: d.bool()?,
            },
            102 => Self::Resync {
                session: d.str()?,
                offset: d.u64()?,
                snapshot: d.bytes()?,
                echo_enabled: d.bool()?,
                size: d.size()?,
            },
            103 => Self::Event(d.event()?),
            20 => Self::Opened { window: d.u32()? },
            23 => Self::Control(d.str()?),
            22 => Self::AgentLog(AgentLog {
                certainty: Certainty::from_u8(d.u8()?),
                agent: d.str()?,
                conversation: d.str()?,
                file: d.str()?,
                size: d.u64()?,
                status: d.str()?,
                path: std::path::PathBuf::new(),
            }),
            110 => Self::StreamData {
                stream: d.u32()?,
                data: d.bytes()?,
            },
            111 => Self::StreamCredit {
                stream: d.u32()?,
                bytes: d.u32()?,
            },
            112 => Self::StreamEnd {
                stream: d.u32()?,
                error: d.opt_str()?,
            },
            113 => Self::Ping,
            _ => return Ok(None),
        };
        Ok(Some(reply))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample_summary() -> SessionSummary {
        SessionSummary {
            id: "0123456789abcdef".into(),
            name: Some("dev".into()),
            command: vec!["/bin/zsh".into(), "-l".into()],
            cwd: Some("/home/user".into()),
            size: PtySize {
                rows: 40,
                cols: 120,
                pixel_width: 960,
                pixel_height: 640,
            },
            tags: vec![("project".into(), "tyttyy".into())],
            created_unix_ms: 1_766_000_000_000,
            state: SessionLifecycle::Running,
            has_writer: true,
            viewer_count: 2,
            status: Some(
                ProgramStatusReport::new(
                    None,
                    ProgramState::Working,
                    None,
                    Some(75),
                    Some("cargo"),
                    Some("build"),
                    Some("compiling"),
                )
                .unwrap(),
            ),
            status_unix_ms: 1_766_000_123_456,
            offset: 4096,
            title: "tyttyy".into(),
            foreground_process: Some("cargo".into()),
            echo_enabled: true,
        }
    }

    #[test]
    fn holder_and_client_roundtrips() {
        let mut buf = Vec::new();
        let hreq = HolderRequest::Attach {
            role: Role::Writer,
            from_offset: 123,
            force_writer: true,
            want_snapshot: true,
            client_key: "client-abc".into(),
        };
        let (tag, body) = hreq.encode();
        write_frame(&mut buf, tag, 42, &body).unwrap();
        let frame = read_frame(&mut Cursor::new(&buf)).unwrap().unwrap();
        assert_eq!(frame.req_id, 42);
        assert_eq!(
            HolderRequest::decode(frame.tag, &frame.body).unwrap(),
            Some(hreq)
        );

        let creply = ClientReply::Sessions(vec![sample_summary()]);
        let (tag, mut body) = creply.encode();
        // Forward compatibility: trailing bytes must be ignored.
        body.extend_from_slice(b"extra-future-field");
        assert_eq!(ClientReply::decode(tag, &body).unwrap(), Some(creply));
    }

    /// A peer before 1.8 ends these messages without the time.
    #[test]
    fn messages_without_the_status_time_decode() {
        let old = |s: SessionSummary| SessionSummary {
            status_unix_ms: 0,
            ..s
        };
        let two = vec![sample_summary(), sample_summary()];
        let (tag, body) = ClientReply::Sessions(two.clone()).encode();
        assert_eq!(
            ClientReply::decode(tag, &body).unwrap(),
            Some(ClientReply::Sessions(two.clone()))
        );
        assert_eq!(
            ClientReply::decode(tag, &body[..body.len() - 16]).unwrap(),
            Some(ClientReply::Sessions(two.into_iter().map(old).collect()))
        );

        let (tag, body) = HolderReply::Info(sample_summary()).encode();
        assert_eq!(
            HolderReply::decode(tag, &body[..body.len() - 8]).unwrap(),
            Some(HolderReply::Info(old(sample_summary())))
        );

        let event = |status_unix_ms| {
            ClientReply::Event(SessionEvent::StatusChanged {
                session: "s".into(),
                status: sample_summary().status,
                status_unix_ms,
            })
        };
        let (tag, body) = event(5).encode();
        assert_eq!(ClientReply::decode(tag, &body).unwrap(), Some(event(5)));
        assert_eq!(
            ClientReply::decode(tag, &body[..body.len() - 8]).unwrap(),
            Some(event(0))
        );
    }

    #[test]
    fn stream_messages_roundtrip() {
        let (stream, window) = (7, 1 << 18);
        let error = Some("gone".to_owned());
        for request in [
            ClientRequest::OpenPort {
                stream,
                window,
                port: 8094,
            },
            ClientRequest::AgentLog {
                session: "a".into(),
                hint: "b".into(),
                file: "1-2".into(),
                size: u64::MAX,
                status: "busy".into(),
                wait_ms: 9,
            },
            ClientRequest::Control {
                session: "a".into(),
                text: "{}".into(),
            },
            ClientRequest::ReadLog {
                stream,
                window,
                session: "a".into(),
                file: "1-2".into(),
                from: 5,
                len: 6,
            },
            ClientRequest::StreamData {
                stream,
                data: b"x".to_vec(),
            },
            ClientRequest::StreamCredit { stream, bytes: 9 },
            ClientRequest::StreamEnd {
                stream,
                error: error.clone(),
            },
            ClientRequest::Pong,
        ] {
            let (tag, body) = request.encode();
            assert_eq!(ClientRequest::decode(tag, &body).unwrap(), Some(request));
        }
        for reply in [
            ClientReply::Opened { window },
            ClientReply::AgentLog(AgentLog {
                certainty: Certainty::Likely,
                agent: "codex".into(),
                conversation: "c".into(),
                file: "1-2".into(),
                size: 7,
                status: String::new(),
                path: std::path::PathBuf::new(),
            }),
            ClientReply::StreamData {
                stream,
                data: b"x".to_vec(),
            },
            ClientReply::Control("{}".into()),
            ClientReply::StreamCredit { stream, bytes: 9 },
            ClientReply::StreamEnd { stream, error },
            ClientReply::Ping,
        ] {
            let (tag, body) = reply.encode();
            assert_eq!(ClientReply::decode(tag, &body).unwrap(), Some(reply));
        }
    }

    #[test]
    fn unknown_tags_are_tolerated() {
        assert_eq!(HolderRequest::decode(250, b"xyz").unwrap(), None);
        assert_eq!(HolderReply::decode(250, b"xyz").unwrap(), None);
        assert_eq!(ClientRequest::decode(250, b"xyz").unwrap(), None);
        assert_eq!(ClientReply::decode(250, b"xyz").unwrap(), None);
    }

    #[test]
    fn rejects_bad_frame_length() {
        let bad = 3u32.to_le_bytes();
        assert!(read_frame(&mut Cursor::new(bad)).is_err());
        let huge = (MAX_FRAME as u32 + 1).to_le_bytes();
        assert!(read_frame(&mut Cursor::new(huge)).is_err());
        assert_eq!(read_frame(&mut Cursor::new([])).unwrap(), None);
    }

    #[test]
    fn handoff_and_adopt_roundtrip() {
        let (tag, body) = HolderRequest::HandOff.encode();
        assert_eq!(
            HolderRequest::decode(tag, &body).unwrap(),
            Some(HolderRequest::HandOff)
        );

        let handed = HolderReply::HandedOff {
            child_pid: 4242,
            size: PtySize {
                rows: 30,
                cols: 100,
                pixel_width: 800,
                pixel_height: 480,
            },
            snapshot: b"\x1b[2Jhello".to_vec(),
            cwd: Some("/tmp".into()),
            command: vec!["/bin/sh".into()],
            name: Some("work".into()),
            tags: vec![("k".into(), "v".into())],
        };
        let (tag, mut body) = handed.encode();
        body.extend_from_slice(b"trailing");
        assert_eq!(HolderReply::decode(tag, &body).unwrap(), Some(handed));

        let areq = AdoptRequest {
            child_pid: 99,
            size: PtySize::default(),
            name: Some("mig".into()),
            cwd: Some("/tmp".into()),
            command: vec!["/bin/bash".into()],
            tags: vec![("from".into(), "ptyd".into())],
            seed: b"seed bytes".to_vec(),
        };
        let (tag, mut body) = areq.encode();
        body.extend_from_slice(b"extra");
        assert_eq!(AdoptRequest::decode(tag, &body).unwrap(), areq);

        let areply = AdoptReply::Adopted {
            session_id: "0123456789abcdef".into(),
        };
        let (tag, body) = areply.encode();
        assert_eq!(AdoptReply::decode(tag, &body).unwrap(), areply);
    }

    #[cfg(unix)]
    #[test]
    fn scm_rights_frame_roundtrip() {
        use std::os::fd::AsFd;
        let (a, b) = UnixStream::pair().unwrap();
        let (pr, pw) = rustix::pipe::pipe().unwrap();
        rustix::io::write(&pw, b"fd-ok").unwrap();
        drop(pw);

        let (tag, body) = HolderReply::HandedOff {
            child_pid: 7,
            size: PtySize::default(),
            snapshot: vec![1, 2, 3],
            cwd: None,
            command: vec!["sh".into()],
            name: None,
            tags: vec![],
        }
        .encode();
        send_frame_with_fd(&a, tag, 55, &body, Some(pr.as_fd())).unwrap();
        drop(pr);

        let (frame, fd) = recv_frame_with_fd(&b).unwrap().unwrap();
        assert_eq!(frame.req_id, 55);
        assert_eq!(frame.tag, tag);
        let fd = fd.expect("expected passed fd");
        let mut buf = [0u8; 8];
        let n = rustix::io::read(&fd, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"fd-ok");
    }

    #[test]
    fn attached_child_pid_and_process_info_roundtrip() {
        let h_att = HolderReply::Attached {
            role: Role::Writer,
            offset: 12,
            snapshot: Some(b"snap".to_vec()),
            replay: b"rep".to_vec(),
            echo_enabled: true,
            size: PtySize::default(),
            last_input_ack: 3,
            child_pid: 4321,
        };
        let (tag, body) = h_att.encode();
        assert_eq!(HolderReply::decode(tag, &body).unwrap(), Some(h_att));
        // Backward compatibility: older v1.1 frame without trailing child_pid decodes as 0.
        let mut old_holder = HolderReply::Attached {
            role: Role::Writer,
            offset: 12,
            snapshot: Some(b"snap".to_vec()),
            replay: b"rep".to_vec(),
            echo_enabled: true,
            size: PtySize::default(),
            last_input_ack: 3,
            child_pid: 0,
        };
        let (old_tag, old_body) = old_holder.encode();
        let old_body = &old_body[..old_body.len() - 4];
        if let HolderReply::Attached { child_pid, .. } = &mut old_holder {
            *child_pid = 0;
        }
        assert_eq!(
            HolderReply::decode(old_tag, old_body).unwrap(),
            Some(old_holder)
        );

        let c_att = ClientReply::Attached {
            session: "0123456789abcdef".into(),
            role: Role::Viewer,
            offset: 9,
            snapshot: None,
            replay: vec![],
            echo_enabled: false,
            size: PtySize::default(),
            last_input_ack: 0,
            child_pid: 9876,
        };
        let (tag, body) = c_att.encode();
        assert_eq!(ClientReply::decode(tag, &body).unwrap(), Some(c_att));
        let old_c_body = &body[..body.len() - 4];
        match ClientReply::decode(tag, old_c_body).unwrap() {
            Some(ClientReply::Attached { child_pid, .. }) => assert_eq!(child_pid, 0),
            other => panic!("unexpected decoded reply: {other:?}"),
        }

        let (tag, body) = HolderRequest::ProcessInfo.encode();
        assert_eq!(
            HolderRequest::decode(tag, &body).unwrap(),
            Some(HolderRequest::ProcessInfo)
        );
        let h_info = HolderReply::ProcessInfo {
            child_pid: 100,
            foreground_pid: 200,
            foreground_name: Some("tokenhub".into()),
            foreground_names: vec!["tokenhub".into(), "agy".into()],
            cwd: Some("/tmp".into()),
        };
        let (tag, mut body) = h_info.encode();
        body.extend_from_slice(b"future");
        assert_eq!(HolderReply::decode(tag, &body).unwrap(), Some(h_info));

        let c_req = ClientRequest::ProcessInfo {
            session: "0123456789abcdef".into(),
        };
        let (tag, body) = c_req.encode();
        assert_eq!(ClientRequest::decode(tag, &body).unwrap(), Some(c_req));
        let c_info = ClientReply::ProcessInfo {
            session: "0123456789abcdef".into(),
            child_pid: 100,
            foreground_pid: 200,
            foreground_name: Some("tokenhub".into()),
            foreground_names: vec!["tokenhub".into(), "agy".into()],
            cwd: Some("/tmp".into()),
        };
        let (tag, mut body) = c_info.encode();
        body.extend_from_slice(b"future");
        assert_eq!(ClientReply::decode(tag, &body).unwrap(), Some(c_info));
    }
}
