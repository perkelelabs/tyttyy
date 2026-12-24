# 0005. Clients share documents that tyttyy does not read

Status: accepted.

## Context

The user sees the same machine from several clients: pytty on the laptop, a browser, a phone.
Each client had its own order and names of the sessions, so the same machine looked different
in each of them. The order must live where the sessions live.

## Decision

- tyttyy keeps documents by name (`<state_dir>/documents/<name>`) and tells every client when
  one changes. It does not read them: the format is a matter of the clients.
- A write names the version that it replaces. When another client was first, the writer gets
  the new document and applies its change again.
- There is no process that keeps the documents. Each front reads the files and watches the
  directory, so a front can still end or be replaced at any time.

## Considered options

- Spaces and tabs as messages of the protocol. Rejected: each change of the user interface
  would need a new tyttyy on every machine.
- Tags of the sessions. Rejected: a tag belongs to one session and cannot change, and an order
  or a split belongs to several.
- A service that joins the machines. Rejected: a machine must work alone and without a network.
