# 0001. Holders per session replace the single daemon

Status: accepted. Supersedes pytty ADR 0023.

## Context

In `pytty-ptyd`, one daemon owns every PTY session on a machine. Because that process
holds every child PID, updating the binary requires an in-place `exec` replacement with a
serialized state format, freeze window, and `--resume-check` handshake (pytty ADR 0023).
A single bug or panic during upgrade or runtime can affect all sessions at once.

## Decision

Split `tyttyy` into two tiers in one binary:

- One **holder** process per session (`tyttyy __holder`), which owns the PTY, child
  process, headless VT state, output ring, and a small per-session Unix socket.
- One **front** process per client connection (`tyttyy serve`), which discovers holders,
  spawns new holders, multiplexes streams/events, and owns remote transports.

Holders are never upgraded in place. A newly installed `tyttyy` binary applies only to
new holders; existing holders continue running until their program exits and is
acknowledged (or retention expires).

## Consequences

- No state serialization format, freeze window, or `exec` upgrade machinery is needed.
- A crash in a front or in one holder does not take down other sessions.
- The front must remain wire-compatible with older holders within the same protocol major
  version, and the holder protocol must stay small and stable.
- Memory overhead scales with the number of active sessions (one holder + VT state per
  session).
