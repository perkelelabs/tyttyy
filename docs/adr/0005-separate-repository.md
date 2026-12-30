# tyttyy lives in its own repository

Status: accepted.

`tyttyy` runs on remote servers, virtual machines, and headless hosts that do not
install `pytty`. `tyttyy` lives in its own repository and releases static binaries
outside the `pytty` repository. This split keeps the dependency tree minimal and the
attack surface small, enforces wire-protocol compatibility across versions, and keeps
a host daemon separate from multi-platform UI releases.

## Decision

- `tyttyy` has its own Git repository, Cargo workspace, `Cargo.lock`, issue tracker,
  and release cycle.
- `pytty` talks to `tyttyy` only over the versioned wire protocol, `protocol
  major.minor`, and does not link `tyttyy` crates.
- `pytty` bundles or installs `tyttyy` as a standalone release binary with a SHA-256
  checksum instead of compiling `tyttyy` inside the `pytty` workspace.

## Considered Options

- **Place `tyttyy` in the `pytty` monorepo as a Cargo workspace member.** Rejected. A
  monorepo makes atomic protocol changes, integration tests with
  `CARGO_BIN_EXE_tyttyy`, bundling, and maintaining one copy of
  `third_party/libghostty-vt-sys` simpler. It weakens four properties that a
  network-facing host daemon needs:
  1. **Minimal dependency tree and small attack surface.** `tyttyy` spawns user shells
     on remote hosts and accepts Tailscale connections through `tyttyy listen`. Today
     it depends only on `libghostty-vt`, `base64`, `memchr`, `parking_lot`, and OS
     bindings. It has no async runtime, serialization framework, HTTP stack, or GUI
     libraries. A shared `Cargo.lock` with hundreds of desktop, mobile, and web crates
     lets developers add workspace crates to `tyttyy` without adding a new lockfile
     entry. Each extra crate grows the attack surface of a shell-spawning daemon and
     adds code that reviewers must audit.
  2. **Wire-protocol compatibility across versions.** In production, `pytty` connects
     to older or newer `tyttyy` binaries on remote servers and to long-lived holders
     that never upgrade in place, as specified in ADR 0001. Sharing a protocol crate
     in one repository lets one pull request change both sides together. The compiler
     passes while backward- or forward-compatibility breaks go unnoticed.
  3. **Independent release cycle and repository size.** `tyttyy` is host
     infrastructure, like `tmux` or `mosh-server`, with conservative releases, a
     small Rust-only codebase, and fast headless CI. `pytty` changes with UI releases
     across macOS, iOS, Linux, Windows, and web frontends, with Swift, GTK,
     WebAssembly, and golden image assets.
  4. **Independent use without `pytty`.** `tyttyy` provides a standalone CLI for
     headless hosts, virtual machine images, and other clients. Administrators and
     other tools can inspect, package, and install a narrow session manager without
     pulling a multi-platform terminal emulator repository.

## Consequences

- Protocol changes require coordinated pull requests in two repositories, and
  `git bisect` across a protocol change must track two commits.
- Code that both repositories need locally, including `third_party/libghostty-vt-sys`,
  `~/.config/tyttyy/devices` parsing, and the Linux systemd scope launcher, stays in
  sync through tests and review instead of a Cargo path dependency.
- Until `pytty` packages and CI bundle a pinned `tyttyy` release binary, `pytty` keeps
  its fallback `pytty-ptyd` daemon for local persistence, and `pytty`'s `tyttyy`
  integration tests remain opt-in through `PYTTY_TYTTYY`.
