# 0003. The holder parses output with a headless VT engine

Status: accepted.

## Context

Previously, `pytty-ptyd` avoided embedding a VT parser because it would parse output
twice while a client was attached. Without a VT state in the holder, however, a client
attaching after a crash, from a second machine, or after falling behind the output ring
cannot reconstruct the visible screen.

## Decision

Each holder embeds a headless `libghostty-vt` terminal instance and feeds all PTY output
through it (plus a lightweight OSC 7501 sniffer).

## Consequences

- Attach and resync always have an authoritative screen state, even if no client was
  attached earlier or the client fell behind the ring buffer.
- `tyttyy history` and `tyttyy wait` work when no UI client is attached.
- Every output byte is parsed in the holder as well as in attached graphical clients.
- While no writer is attached, the holder answers VT queries itself so programs do not
  block; while a writer is attached, only the writer answers to avoid duplicate replies.
