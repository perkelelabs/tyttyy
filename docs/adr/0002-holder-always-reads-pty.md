# 0002. The holder always reads the PTY; no descriptor handoff

Status: accepted.

## Context

Previously, `pytty-ptyd` passed the PTY master file descriptor to the attached local
client via `SCM_RIGHTS`. While a local client held the descriptor, only that client saw
the output stream, so no other machine or viewer could attach simultaneously.

## Decision

The holder always owns and reads the PTY master descriptor. Every client, including a
local `pytty` instance, receives the terminal byte stream through the protocol (via a
front or directly from the holder socket). There is no `SCM_RIGHTS` handoff.

## Consequences

- Local and remote connections use the exact same code path.
- Multi-attach (multi-write by default, plus optional read-only viewers across machines)
  works naturally.
- Every byte crosses a Unix socket copy between holder and client. Throughput and echo
  latency must be measured and kept low.
- Slow clients must never stall PTY reads; the holder marks lagging clients for resync
  instead of blocking the PTY reader thread.
