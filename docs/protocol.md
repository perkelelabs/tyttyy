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
- Current version: `major = 1`, `minor = 3`.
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
| `1.3` | Documents: `GetDocument` / `PutDocument` (client tags 16/17), `Document` (10) and `DocumentChanged` (104) |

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
| 9 | `Subscribe` | `events: u32` (bitmask: 1 Created, 2 Exited, 4 StatusChanged, 8 AttachedChanged, 16 DocumentChanged) |
| 10 | `Report` | `session: str, report: StatusReport` |
| 11 | `History` | `session: str, vt: bool` |
| 12 | `Kill` | `session: str, signal: i32` |
| 13 | `Forget` | `session: str` |
| 14 | `OpenUdp` | `bind_ip: Option<str>` |
| 15 | `ProcessInfo` | `session: str` |
| 16 | `GetDocument` | `name: str` |
| 17 | `PutDocument` | `name: str, base: u64, data: bytes` (`Ok`: the version is `base + 1` now; `Document`: another client wrote this version, and nothing changed) |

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
| 10 | `Document` | no | `name: str, version: u64, data: bytes` (version 0: no such document) |
| 100 | `Output` | yes | `session: str, offset: u64, input_ack: u64, echo_enabled: bool, data: bytes` |
| 101 | `EchoAck` | yes | `session: str, input_ack: u64, echo_enabled: bool` |
| 102 | `Resync` | yes | `session: str, offset: u64, snapshot: bytes, echo_enabled: bool, size: PtySize` |
| 103 | `Event` | yes | `event: SessionEvent` |
| 104 | `DocumentChanged` | yes | `name: str, version: u64, data: bytes` |

`SessionSummary` never contains `env`.

### Documents

What the clients of a machine share and tyttyy does not understand, such as the order and the
names of its sessions in pytty. A document is a file in `<state_dir>/documents` with its version
in the first line (ADR 0005). A client reads it, and gets each change as `DocumentChanged` when it
subscribed to that event, also its own changes. `version` can start again from 1 when somebody
removed the file: compare it with `!=`, not with `>`.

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

