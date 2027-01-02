# tyttyy plan

tyttyy owns terminals and the programs in them on each machine, so that any client can
start a program on any machine and attach to it later. pytty is its first client, not a
part of it. All machines are in one tailnet and reach each other with ssh.

Status: draft, 2026-12-19. Read from pytty commit 827d247.

## Decisions

These are settled. Each one that is hard to reverse needs an ADR (see "ADRs to write").

1. **Separate software.** tyttyy has its own repository and one static binary, `tyttyy`.
   pytty bundles the same binary. tyttyy runs on every machine, pytty only on the user's
   own machine.
2. **Two tiers.** A *holder* per session owns one PTY and one program. A *front* per
   client connection speaks the client protocol and joins the holders of the machine into
   one connection. The holder is small and changes seldom. All code that changes fast
   (network, UDP, events) is in the front, which may crash or be replaced at any time.
3. **Verbs, one command.** `tyttyy spawn` starts a holder and its program. `tyttyy serve`
   is the front. The other verbs are the command line: `list`, `attach`, `kill`, `send`,
   `wait`, `history`, `tail`, `report`. There is no second binary.
4. **One data path.** The holder always reads the PTY, and every client gets a byte
   stream, the pytty of the same machine too. The handoff of the PTY master descriptor
   (`SCM_RIGHTS`) goes away, because a client that holds the descriptor is the only one
   that sees the output, and then no other machine can attach.
5. **Local is not a special case.** pytty starts `tyttyy serve` on its own machine without
   ssh. A remote machine is the same command behind a transport command, by default
   `ssh <host> tyttyy serve`. The transport command is a setting.
6. **Like mosh, not mosh.** mosh runs its own emulator on the remote side and syncs only
   the visible screen, so scrollback, images, shell integration and status reports would
   not arrive. tyttyy sends the byte stream and hides latency with three mechanisms:
   predictive echo in the client, resync with a snapshot when a client is behind, and a
   UDP transport.
7. **The snapshot is terminal output.** On attach and on resync the holder writes the
   screen as escape sequences, then the state that the screen does not carry (title,
   directory, colours, modes, keyboard flags, last status report). Any terminal reads it,
   and the engine versions of holder and client may differ.
8. **Multi attach.** Multi-write by default: any number of writers may attach from the
   same or other machines simultaneously, with optional read-only viewers.
9. **Layout belongs to the client.** tyttyy knows sessions only. Spaces, tabs, panes and
   their order are state of each client and are not shared. Each client chooses the
   sessions that it attaches to.
10. **No upgrade in place.** A new binary applies to new holders. Old holders run their
    old code until their program ends. The front must speak to older holders.
11. **Status comes from reports.** The holder keeps the last OSC 7501 report of its
    session and sends changes as events. tyttyy does not read the screen and does not
    install hooks into other programs.
12. **No user management.** Locally the Unix user is the boundary (socket 0600 in a 0700
    directory, peer check). Remotely access to tyttyy is exactly ssh access to the
    machine. Tailnet ACLs limit who reaches what.
13. **Platforms.** Linux and macOS. Windows can host sessions (`serve` and `listen`), but
    the other commands do not run there yet ([docs/windows.md](docs/windows.md)).
    Graphical programs are out of scope.

## Parts

| Part | Where | Task |
|---|---|---|
| Holder (`tyttyy spawn`) | each machine, one per session | Owns the PTY and the program. Keeps screen state in libghostty-vt, a ring of recent output, the last status report. Listens on its own Unix socket. |
| Front (`tyttyy serve`) | each machine, one per client connection | Lists sessions, starts holders, relays streams and events, owns the remote transport. |
| pytty | the user's machine | Windows, spaces, tabs, panes. A pane is a session on some machine. |
| Management server | optional | An ordinary client: joins the sessions and states of all machines, schedules, serves a web view. |

No service is installed. A holder starts with its session and exits when its program has
ended and a client has acknowledged the result. A front starts when a client connects.
On a systemd host the holder moves into its own scope, as `pytty-ptyd` does today.
Machines that nobody logs in to need `loginctl enable-linger`.

## Session

| Field | Content |
|---|---|
| `id` | unique in the machine; the full name is `host/id` |
| `name` | optional, for people |
| `command`, `cwd`, `env` | as started; `env` is never returned by a list |
| `size` | rows, columns, pixels; the writer sets it |
| `tags` | key-value pairs for clients; tyttyy gives them no meaning |
| `created`, `state` | `running` or `exited` with code or signal |
| `attached` | the writer and the viewers |
| `status` | last program status report |
| `offset` | bytes of output so far |

An exited session stays in the list until a client acknowledges it or a retention time
passes, so that an exit status is not lost when nobody was attached.

## Protocols

Both use the framing of `pytty-pty`'s `remote` module: a `u32` length, then a tag (`u8`),
a request number (`u64`, 0 when unsolicited) and fields, little-endian. A connection
starts with `Hello` (major, minor). Within a major version an unknown request gets
`Failed`, an unknown reply is dropped, trailing bytes are ignored.

- **Holder protocol:** Unix socket, one session: attach, detach, input, output, resize,
  snapshot, status, hang-up. Keep it small. A holder can live for weeks, and a newer front
  must still speak to it.
- **Client protocol:** between client and front, for the whole machine.

Client protocol, messages that are new or change (the rest of today's protocol moves over
unchanged; `Upgrade` goes away):

| Message | Direction | Content |
|---|---|---|
| `Spawn` | client to front | adds `name`, `tags` |
| `Attach` | client to front | adds role (`writer`, `viewer`) and `from_offset` |
| `Sessions` | client to front | all sessions with their fields, attached ones too |
| `Input`, `Resize` | client to front | `session`, `seq`, bytes or size |
| `Output` | front to client | `session`, `offset`, `input_ack`, bytes |
| `EchoAck` | front to client | input up to `input_ack` has been with the program for 50 ms |
| `Ack` | client to front | `offset` that the client has processed |
| `Resync` | front to client | snapshot and the `offset` where the stream goes on |
| `Subscribe` | client to front | events: `Created`, `Exited`, `StatusChanged`, `AttachedChanged` |
| `Report` | client to front | a status report from a hook (`tyttyy report`) |
| `Forget` | client to front | acknowledge an exited session |

Two counters carry the remote path. `seq` numbers the input of a client: after a
reconnect the client sends what was not acknowledged, and the holder drops what it has
seen. `offset` counts the output of a session: on attach the client says what it has, and
the front sends the rest from the ring or a `Resync`.

## Phases

Each phase is usable alone. `seq` and `offset` are in the protocol from phase 1, so that
later phases do not break it. Every phase ends with all supported platforms building and
verified, as the pytty roadmap requires.

### Phase 0: use what exists (one week, no code)

`pytty new-tab -- ssh -t <host> zmx attach <name>` gives persistent remote sessions
today. Use it daily and write down what is missing. The expected gaps are the content of
this plan: latency, status while nobody is attached, one list for all machines.

Done when: a written list of gaps, and a decision whether the plan below still holds.

### Phase 1: holder and front, local

- `tyttyy spawn` and `tyttyy serve` without a network: session, socket, engine, snapshot
  on attach, `Input`, `Output`, `Ack`.
- Verbs `list`, `attach`, `kill`.
- pytty runs its local panes through `tyttyy serve`.

### Phase 2: remote panes over ssh

- The transport command, `[[hosts]]` in the pytty config, `pytty new-tab --host <host>`.
- Reconnect with `seq` and `offset` inside the ring.

### Phase 3: predictive echo

- `EchoAck` in the front, an overlay in pytty, a latency threshold setting.

### Phase 4: status and events

- The holder extracts OSC 7501, `Subscribe`, `Report`.
- Verbs `send`, `wait`, `history`, `tail`, `report`.

### Phase 5: resync and multi attach

- `Resync` for a client that is behind, viewers, change of the writer.

### Phase 6: UDP transport

- ssh opens the connection and gives a port and a key, data goes over UDP on the tailnet
  address. The key stays in the memory of client and front for the life of the
  connection, so a reconnect needs no new ssh. The same protocol runs over the stdio of
  the transport command when UDP does not pass.

## ADRs to write

- Holders per session replace the one daemon (supersedes pytty ADR 0023).
- The owner always reads the PTY; no descriptor handoff.
- The owner parses the output (a VT engine in the holder).
- The snapshot is terminal output, not the engine's own format.
