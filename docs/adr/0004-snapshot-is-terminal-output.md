# 0004. The snapshot is terminal output

Status: accepted.

## Context

Using `libghostty-vt`'s opaque binary snapshot format couples the holder and client to
the exact same engine version and prevents plain terminals from attaching directly.

## Decision

On attach (when requesting a snapshot) and on resync, the holder serializes its screen
state and non-screen metadata (title, pwd, palette, modes, keyboard flags, last OSC 7501
status report) as standard VT escape sequences.

## Consequences

- Any terminal emulator (including `tyttyy attach` in a plain terminal) can display a
  snapshot directly.
- Holder and client may run different engine versions without breaking attach or resync.
- Engine-internal metadata that has no VT escape representation (such as line timestamps)
  is not carried in the snapshot.
