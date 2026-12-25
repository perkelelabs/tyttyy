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
- Current version: `major = 1`, `minor = 4`.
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
| `1.4` | Streams of files (`OpenFile`), `Find` and `OpenFiles` (client tags 25 to 27, reply 21), trailing `size: u64` on `Opened` |

A holder says the version of the program that started it. A front must work with each older holder
of the same major version, because an update leaves the running holders as they are.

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
| 20 | `OpenPort` | `stream: u32, window: u32, port: u16` |
| 21 | `StreamData` | `stream: u32, data: bytes` |
| 22 | `StreamCredit` | `stream: u32, bytes: u32` |
| 23 | `StreamEnd` | `stream: u32, error: Option<str>` |
| 24 | `Pong` | (empty) |
| 25 | `OpenFile` | `stream: u32, window: u32, path: str, from: u64, len: u64, follow: bool` |
| 26 | `Find` | `patterns: Vec<str>` |
| 27 | `OpenFiles` | `pid: u32` |

The tags 16 and 17, and the replies 10 and 104, were in builds that were never released. Do not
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
| 20 | `Opened` | no | `window: u32, size: u64` (trailing `size` optional for 1.3) |
| 21 | `Files` | no | `files: Vec<{ path: str, is_dir: bool, size: u64, modified_ms: u64 }>` |
| 100 | `Output` | yes | `session: str, offset: u64, input_ack: u64, echo_enabled: bool, data: bytes` |
| 101 | `EchoAck` | yes | `session: str, input_ack: u64, echo_enabled: bool` |
| 102 | `Resync` | yes | `session: str, offset: u64, snapshot: bytes, echo_enabled: bool, size: PtySize` |
| 103 | `Event` | yes | `event: SessionEvent` |
| 110 | `StreamData` | yes | `stream: u32, data: bytes` |
| 111 | `StreamCredit` | yes | `stream: u32, bytes: u32` |
| 112 | `StreamEnd` | yes | `stream: u32, error: Option<str>` |
| 113 | `Ping` | yes | (empty) |

`SessionSummary` never contains `env`.

## Streams

A client can open streams inside its connection. `OpenPort` connects to a TCP port on `127.0.0.1`,
else `::1`, of the machine, for example for the web server of a program in a session.
`OpenFile` gives `len` bytes of a regular file from the byte `from`, or what there is. With `follow`, what
is added later comes too.

- The client chooses the number of the stream. It can use a number again when both sides ended it.
- The reply is `Opened` or `Failed`. `window` is how many bytes the client can send at first
  (0 for a file), `size` is the size of the file. `window` in the request is the same for the front.
- **Flow control:** each side sends only what the other one allowed, and `StreamCredit` allows more
  after the data was used. A front ends a stream that got more than it allowed (256 KiB).
- **Terminals first:** the front writes what is for a terminal before the data of streams, at most 16 KiB
  in one frame. What is already on the way is the sum of the windows, so a client keeps that
  small: `pytty` allows 256 KiB for a stream and about 512 KiB for all.
- `StreamEnd` without an error: that side sends nothing more, the other one still can. With an error the
  whole stream is over. A followed file that got shorter or that another file replaced ends with one.
- A path starts with `/`, with `~` (the home directory) or with `$NAME` (a variable of the front).
  `Find` gives the files and folders that match, at most 4096: `*` is any part of one name.
  `OpenFiles` gives the regular files that a process has open.
- Streams need a transport that loses nothing. Over UDP the reply is `Failed("unknown request")`. They end
  with the connection.

## Network sockets

`tyttyy listen` ([setup](listen.md)) speaks the same protocol on a TCP connection, which can be gone without
an end. The front sends `Ping` every 20 seconds to a client of version 1.3 or later, and the client answers
with `Pong`. The front ends a connection when nothing at all came for 60 seconds, and a client can do
the same.

## UDP transport (Phase 6)

After `Hello`, a client may send `OpenUdp { bind_ip }`. The front binds an ephemeral UDP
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
roaming without a new ssh connection.

