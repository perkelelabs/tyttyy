# Wire Protocol

`tyttyy` uses two framed binary protocols that share the same framing convention as
`pytty-pty`'s `remote` module:

```
frame = length: u32 (LE) | payload: [u8; length]
payload = tag: u8 | req_id: u64 (LE, 0 when unsolicited) | fields...
```

Integers are little-endian. Byte slices and UTF-8 strings are prefixed with a `u32` LE
byte length. Optional values are prefixed with a `u8` (`0` = none, `1` = some).
Maximum frame payload is `64 MiB`.

## Versioning and forward compatibility

- Connections start with `Hello { major: u16, minor: u16 }`.
- Current version: `major = 1`, `minor = 8`.
- Mismatched major version is rejected with `Failed`.
- Within a major version:
  - Unknown request tags return `Failed("unknown request")`.
  - Unknown reply/event tags are dropped by the receiver.
  - Trailing bytes after known fields are ignored so messages can grow in minor versions.

### Minor version history

| Minor | Changes |
|---|---|
| `1.0` | Base holder/client protocol, OSC 7501 status reports, UDP transport |
| `1.1` | Live session migration: holder `HandOff` (tag 13) / `HandedOff` (tag 7, `SCM_RIGHTS`) and `adopt`/`handoff` handshake |
| `1.2` | `ProcessInfo` (holder tags 14/8, client tags 15/9) and trailing `child_pid: u32` on `Attached` |
| `1.3` | Streams to a TCP port of the machine (client tags 20 to 23, replies 20 and 110 to 112), `Ping` and `Pong` over a network socket. The holder protocol did not change |
| `1.4` | `Answer` (holder tag 15, client tag 18): only the terminal of the active client answers the program |
| `1.5` | `AgentLog` and `ReadLog` (client tags 28 and 29, reply 22): the log that a coding agent writes of its conversation. The holder protocol did not change |
| `1.6` | Kept for client tag 30, which is not finished |
| `1.7` | `Control` (client tag 31, reply 23): one line for the control socket of the program in a session. The holder protocol did not change |
| `1.8` | Trailing `status_unix_ms: u64` on the messages that carry a `SessionSummary` or a `StatusChanged` event |

A holder says the version of the program that started it. A front must work with each older holder
of the same major version, because an update leaves the running holders as they are.
Discovery skips unreachable holders and never removes their sockets. A holder refuses to
overwrite an existing session socket. A failed transfer of the PTY master resumes the reader
in the original holder. A successful send still requires the receiving process to keep the fd.

## Holder protocol (Unix socket, one session)

Path: `<state_dir>/sessions/<id>.sock` (mode `0600` in a `0700` directory, peer UID check).

Requests (client -> holder):

| Tag | Name | Fields |
|---|---|---|
| 1 | `Hello` | `major: u16, minor: u16` |
| 2 | `Info` | (empty) |
| 3 | `Attach` | `role: u8, from_offset: u64, force_writer: bool, want_snapshot: bool, client_key: str` (trailing `client_key` optional on decode for older clients) |
| 4 | `Detach` | (empty) |
| 5 | `Input` | `seq: u64, data: bytes` |
| 6 | `Resize` | `seq: u64, size: PtySize` |
| 7 | `Ack` | `offset: u64` |
| 8 | `Report` | `report: StatusReport` |
| 9 | `History` | `vt: bool` |
| 10 | `Kill` | `signal: i32` |
| 11 | `Forget` | (empty) |
| 12 | `Subscribe` | `enabled: bool` |
| 13 | `HandOff` | (empty) |
| 14 | `ProcessInfo` | (empty) |
| 15 | `Answer` | `seq: u64, data: bytes` |

Replies and unsolicited messages (holder -> client):

| Tag | Name | Unsolicited | Fields |
|---|---|---|---|
| 1 | `Hello` | no | `major: u16, minor: u16, session_id: str` |
| 2 | `Ok` | no | (empty) |
| 3 | `Failed` | no | `message: str` |
| 4 | `Info` | no | `summary: SessionSummary` |
| 5 | `Attached` | no | `role: u8, offset: u64, snapshot: Option<bytes>, replay: bytes, echo_enabled: bool, size: PtySize, last_input_ack: u64, child_pid: u32` (trailing `child_pid` optional for 1.1 and earlier) |
| 6 | `History` | no | `data: bytes` |
| 7 | `HandedOff` | no | `child_pid: u32, size: PtySize, snapshot: bytes, cwd: Option<str>, command: Vec<str>, name: Option<str>, tags: Vec<(str, str)>` (PTY master fd via `SCM_RIGHTS`) |
| 8 | `ProcessInfo` | no | `child_pid: u32, foreground_pid: u32, foreground_name: Option<str>, foreground_names: Vec<str>, cwd: Option<str>` |
| 100 | `Output` | yes | `offset: u64, input_ack: u64, echo_enabled: bool, data: bytes` |
| 101 | `EchoAck` | yes | `input_ack: u64, echo_enabled: bool` |
| 102 | `Resync` | yes | `offset: u64, snapshot: bytes, echo_enabled: bool, size: PtySize` |
| 103 | `Event` | yes | `event: SessionEvent` |

## Client protocol (stdio or transport stream, whole machine)

Requests (client -> front):

| Tag | Name | Fields |
|---|---|---|
| 1 | `Hello` | `major: u16, minor: u16` |
| 2 | `Spawn` | `name: Option<str>, command: Vec<str>, cwd: Option<str>, env: Vec<(str, str)>, size: PtySize, tags: Vec<(str, str)>` |
| 3 | `Sessions` | (empty) |
| 4 | `Attach` | `session: str, role: u8, from_offset: u64, force_writer: bool, want_snapshot: bool, client_key: str` |
| 5 | `Detach` | `session: str` |
| 6 | `Input` | `session: str, seq: u64, data: bytes` |
| 7 | `Resize` | `session: str, seq: u64, size: PtySize` |
| 8 | `Ack` | `session: str, offset: u64` |
| 9 | `Subscribe` | `events: u32` (bitmask: 1 Created, 2 Exited, 4 StatusChanged, 8 AttachedChanged) |
| 10 | `Report` | `session: str, report: StatusReport` |
| 11 | `History` | `session: str, vt: bool` |
| 12 | `Kill` | `session: str, signal: i32` |
| 13 | `Forget` | `session: str` |
| 14 | `OpenUdp` | `bind_ip: Option<str>` |
| 15 | `ProcessInfo` | `session: str` |
| 18 | `Answer` | `session: str, seq: u64, data: bytes` |
| 20 | `OpenPort` | `stream: u32, window: u32, port: u16` |
| 21 | `StreamData` | `stream: u32, data: bytes` |
| 22 | `StreamCredit` | `stream: u32, bytes: u32` |
| 23 | `StreamEnd` | `stream: u32, error: Option<str>` |
| 24 | `Pong` | (empty) |
| 28 | `AgentLog` | `session: str, hint: str, file: str, size: u64, status: str, wait_ms: u32` |
| 29 | `ReadLog` | `stream: u32, window: u32, session: str, file: str, from: u64, len: u64` |
| 31 | `Control` | `session: str, text: str` |

The tags 16, 17 and 25 to 27, and the replies 10, 21 and 104, were in builds that were never released. Do not
use them again.

Replies and unsolicited messages (front -> client):

| Tag | Name | Unsolicited | Fields |
|---|---|---|---|
| 1 | `Hello` | no | `major: u16, minor: u16` |
| 2 | `Ok` | no | (empty) |
| 3 | `Failed` | no | `message: str` |
| 4 | `Spawned` | no | `summary: SessionSummary` |
| 5 | `Sessions` | no | `sessions: Vec<SessionSummary>` |
| 6 | `Attached` | no | `session: str, role: u8, offset: u64, snapshot: Option<bytes>, replay: bytes, echo_enabled: bool, size: PtySize, last_input_ack: u64, child_pid: u32` (trailing `child_pid` optional for 1.1 and earlier) |
| 7 | `History` | no | `session: str, data: bytes` |
| 8 | `UdpReady` | no | `port: u16, key: [u8; 32]` |
| 9 | `ProcessInfo` | no | `session: str, child_pid: u32, foreground_pid: u32, foreground_name: Option<str>, foreground_names: Vec<str>, cwd: Option<str>` |
| 20 | `Opened` | no | `window: u32` |
| 22 | `AgentLog` | no | `certainty: u8, agent: str, conversation: str, file: str, size: u64, status: str` |
| 23 | `Control` | no | `text: str` |
| 100 | `Output` | yes | `session: str, offset: u64, input_ack: u64, echo_enabled: bool, data: bytes` |
| 101 | `EchoAck` | yes | `session: str, input_ack: u64, echo_enabled: bool` |
| 102 | `Resync` | yes | `session: str, offset: u64, snapshot: bytes, echo_enabled: bool, size: PtySize` |
| 103 | `Event` | yes | `event: SessionEvent` |
| 110 | `StreamData` | yes | `stream: u32, data: bytes` |
| 111 | `StreamCredit` | yes | `stream: u32, bytes: u32` |
| 112 | `StreamEnd` | yes | `stream: u32, error: Option<str>` |
| 113 | `Ping` | yes | (empty) |

`SessionSummary` never contains `env`.

### Time of the status

`status_unix_ms` (1.8) is the Unix time in ms at which the work of a program last began, ended or began to
need the user. The holder sets it, so all clients get the same order of the agents by time, also for work that
ended while no client was connected.

- A change to `working`, `blocked`, `done` or `error`, or to another `kind`, sets the time. `idle` and `clear`
  set it only after `working`. A client reports `idle` or `clear` for a result that the user saw, and that
  keeps the time of the result. A change of only `progress`, `title` or `msg` does not set the time.
- A report with an `id` is of work in the background. It sets the time only when it changes to `blocked`.
- It comes after the last field of `Info`, `Spawned`, and the events `Created` and `StatusChanged`. In
  `Sessions` it comes after the last summary: one `u64` for each session, in the order of the list.
- 0 means not known: the holder is older than 1.8, no program reported work, or the session was adopted and
  its program did not report work since then. The client then measures the time itself.
- `tyttyy list --json` has it as `status_unix_ms`, `null` when it is not known.
- The time is from the clock of the machine of the session.

## Input and answers

`Input` is for what the user does: keys, pastes, mouse reports. `Answer` is for bytes that the
terminal emulator of the client makes by itself: the replies to queries (cursor position, device
attributes, colors, version), focus reports, the clipboard for OSC 52. The terminal of each
attached client sees the query and answers it, but the program must get one answer: it takes a
second one as keys.

- The holder passes on an `Answer` only from the **active writer**: the one that sent the last `Input`
  or `Resize`. When it detaches or its connection ends, the one that was active before it takes over. A
  writer that never sent either comes last, the newest one after the older ones. A client that
  attaches again with the same `client_key` takes the place of its old connection.
- `Answer` and `Input` share one sequence of `seq`, so their order stays, and both are acknowledged,
  repeated and deduplicated in the same way. An answer that is not passed on is acknowledged too, and
  its reply is `Ok`.
- An `Answer` does not make a client active. A focus report does not either: send a `Resize` before it
  when the view gets the focus.
- While no writer is attached, the holder answers.

**Older versions:** a client sends `Answer` only to a front of version 1.4, else `Input`. The front
does the same with an older holder, so the client does not need to know the version of the holder.
An `Input` always goes to the program. Thus these behave as before 1.4:

- A session whose holder is older: its program gets the answers of all clients until the
  session ends. An update never replaces a running holder.
- A client before 1.4, and `tyttyy attach`, which cannot tell the answers of its terminal from the
  keys: what it sends always goes to the program and makes it the active writer.

**Limit:** the holder does not know which query an answer is for. When another client becomes active
while an answer is on the way, the program can get no answer to that query, or two. An active client
that is gone without a word answers nothing until its connection ends (60 seconds without a `Pong` over
a network socket) or the user types in another one.

## Streams

A client can open streams inside its connection. `OpenPort` connects to a TCP port on `127.0.0.1`,
else `::1`, of the machine, for example for the web server of a program in a session.

- The client chooses the number of the stream. It can use a number again when both sides ended it.
- Wait for `Opened` before sending data. A cancelled pending open receives `Failed`. `window` is how many bytes the client can send at first,
  and `window` in the request is the same for the front.
- **Flow control:** each side sends only what the other one allowed, and `StreamCredit` allows more
  after the data was used. A front ends a stream that got more than it allowed (256 KiB).
  The receiver discards oversized data without buffering it. Empty data consumes no space. Bytes drained locally do not replenish credit until the
  writer takes a grant for transmission. EOF needs no credit, including at a window boundary.
- Each connection permits up to 256 streams including workers still connecting or draining.
  Port writes time out after 60 seconds without progress. The front orders stream replies in
  one queue across ID reuse. It discards pending messages on cancellation.
- **Terminals first:** the front writes what is for a terminal before the data of streams, at most 16 KiB
  in one frame. What is already on the way is the sum of the windows, so a client keeps that
  small. The stream queue holds up to 256 KiB, the terminal queue 8 MiB or one larger reply.
  Both have a 4096 message cap. A waiting stream gets a turn after 32 terminal replies.
- `StreamEnd` without an error: that side sends nothing more, the other one still can. With an error the
  whole stream is over.
- Streams need a transport that loses nothing. Over UDP the reply is `Failed("unknown request")`. They end
  with the connection.

## The log of an agent

Claude Code, Codex and Antigravity write each conversation to a file while they work. A client can
show it in a better form than the terminal does. It names only the session: the front finds the file
of the agent that runs in the foreground there, and reads no other one.

`AgentLog` gives the file that the agent uses now. With `file`, `size` and `status` of the last reply it
waits until one of them changes, or for `wait_ms` (20 seconds at most), so a client follows a log with one
request after the other. `/clear`, a compaction or a resume can give another `file`: read that one
from its start. The same `file` with a smaller `size` was written again.

| `certainty` | |
|---|---|
| 0 | Sure: the process names the conversation (the state file of Claude Code for its process id, the lock that Antigravity has open, for Codex the `hint` of the client) |
| 1 | Likely: the only conversation that fits. Compare it with the screen before showing it |
| 2 | The conversation has no file yet |
| 3 | Unknown: several fit, or none |
| 4 | No agent is in the foreground |

- `agent` is `claude`, `codex` or `agy`. `status` is what the agent says of itself (Claude Code: `busy`, `idle`,
  `waiting`), else empty.
- `file` says which file it is and has no path in it.
- `hint` is the id of the conversation that the client reads in the status line of Codex, else empty.
  It must be one that the process continued with `resume`, or one of its directory, or one that changed since
  the process started.

`Control` is for a program that runs an agent and has something to ask or to change, such as one that keeps it in a
container. The program has `TYTTYY_CONTROL=<path of a Unix socket>` in its environment. The front connects to it, writes
`text` as one line, and gives back the one line that comes, within 25 seconds and up to 256 KiB. `tyttyy` does not read
either. The reply is empty when the program names no socket. Only on Linux.

`ReadLog` opens a stream with up to `len` bytes of the `file` of the last `AgentLog` reply for the same
`session` text. The client writes nothing to it, and `window` of its `Opened` is 0. `Failed`: the session has
another log now, so ask again. Over UDP there is no `ReadLog`.

## Network sockets

`tyttyy listen` ([setup](listen.md)) speaks the same protocol on a TCP connection, which can be gone without
an end. The first valid `Hello` must arrive within 60 seconds. Until then the maximum frame
payload is 4096 bytes and no other operation can run. A second `Hello` fails.
The front sends `Ping` every 20 seconds to clients of version 1.3 or later and the client
answers with `Pong`. After 60 seconds without incoming bytes the front closes that connection.
Legacy clients (1.0 through 1.2) have no ping or idle read timeout. All socket writes have a
60 second timeout without progress. The TCP listener rejects `OpenUdp`. UDP roaming is for
the stdio transport only.

## UDP transport (Phase 6)

After `Hello` on stdio, a client may send `OpenUdp { bind_ip }`. The front binds an ephemeral UDP
port, generates a 256-bit key kept in memory only, and replies with `UdpReady { port, key }`
over stdio. Datagrams are authenticated and encrypted with RFC 8439 ChaCha20-Poly1305:

```
header (14 bytes, AAD) = version: u8 (1) | kind: u8 | nonce: u64 LE | channel: u32 LE
body = ChaCha20-Poly1305(key, [dir, 0, 0, 0] || nonce_le, header, payload)
```

`kind` is `1` (`Ping`), `2` (`Pong`), `3` (`ClientFrame`), or `4` (`ServerFrame`).
`dir` is `0x00` client-to-front and `0x01` front-to-client. Frame payloads carry an
8-byte fragment header (`msg_id: u32 LE | frag_idx: u16 LE | frag_count: u16 LE`) and
are reassembled per channel so heavy traffic on one session does not stall another.
Any valid authenticated datagram updates the front's peer address, allowing seamless
roaming without a new ssh connection. The CLI does not repeat Spawn, Kill or Forget on
a lost UDP reply. Check session state after a timeout because the operation may have succeeded.
