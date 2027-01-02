# tyttyy

- Persistent headless terminal session manager: single static Rust binary, two tiers (holder + front) plus a tailnet listener. On Windows, two files of Microsoft come with it (`conpty.dll` and `OpenConsole.exe`, ADR 0006)
- Detail lives in `docs/`: [plan](PLAN.md), [protocol](docs/protocol.md), [listen](docs/listen.md), [Windows](docs/windows.md), [ADRs](docs/adr/)
- Two tiers in one binary: one **holder** per session (`tyttyy __holder`, ADR 0001) and one **front** per client connection (`tyttyy serve`); `tyttyy listen` starts a front per tailnet connection. Keep the holder small and stable; put fast-changing transport and orchestration logic in the front
- `src/proto.rs` is the holder and client wire contract ([protocol](docs/protocol.md)). Raise `PROTOCOL_MINOR` for additive fields or tags and ignore trailing bytes on decode; only breaking wire changes raise `PROTOCOL_MAJOR`
- Platforms: Linux (Podman build and static `x86_64-unknown-linux-musl`), macOS (native), and Windows host (ConPTY + Unix domain sockets; `serve`, `listen`, and `__holder` only — CLI verbs in `src/cli.rs` are Unix-only)
- Several agents may share one working tree: keep it compiling at every save
- No async runtime: use standard threads and blocking or polled I/O. Never block a holder's PTY reader on a slow client; mark lagging clients for resync instead (ADR 0002)
- Only `fork()` while single-threaded: the holder spawns its PTY child before starting threads (`src/pty.rs`)
- Never upgrade holders in place (ADR 0001): a new binary applies only to new holders. Fronts must stay wire-compatible with older holders of the same major protocol version; discovery skips unreachable holders and never removes their sockets
- The holder always reads the PTY master (no `SCM_RIGHTS` handoff to attached clients, ADR 0002; `SCM_RIGHTS` is used only for explicit `adopt`/`handoff` migration), parses output with headless `libghostty-vt` (ADR 0003), and serializes snapshots as standard VT escape sequences (ADR 0004)
- Keep layout in clients (tyttyy tracks sessions only), program status from OSC 7501 reports (no screen scraping or foreign program hooks), and access bound to the Unix user or Tailscale device allowlist (no built-in user accounts)
- Static musl builds use `dlmalloc` as global allocator (`src/lib.rs`): Zig 0.16's `SmpAllocator` retains per-thread memory and leaks on short-lived connection threads
- On Windows, elevated `tyttyy` processes clean their environment before running any verb and isolate state in `%ProgramData%\tyttyy-<hash>` ([Windows](docs/windows.md)); keep unprivileged processes out of elevated sessions
- Pin `libghostty-vt` (Ghostty commit) in `Cargo.toml` and vendor its `-sys` crate in `third_party/libghostty-vt-sys/` (MSVC cross-build patch, see its README); wrap it in `src/vt.rs` and touch it nowhere else
- Verify every platform before calling work done: Linux via `just linux` (including static musl), Windows cross-build via `just windows`, and macOS natively when on a Mac
- Keep `README.md` and `docs/` accurate when behaviour, protocol versions, or recipes change. Keep `README.md` free of raw build or dev commands; point to `just` targets instead
- Run tasks with `just` recipes (`just` lists them), not with the commands behind them. If a task you do more than once has no recipe, add one to the `justfile`. A new recipe for one platform goes to the module of that platform (`linux.just`, `macos.just`, `windows.just`)
- All Rust code uses the default rustfmt style (no `rustfmt.toml`). Run `just fmt` before each commit, and verify with `just lint` or `just fmt-check`
- Use conventional commits, because the release changelog is generated from them. Types: `feat`, `fix`, `docs`, `chore`. After the type, start with a capitalized verb in present tense (`feat: Remove X from Y`, `fix: Prevent X from doing Y`). Title at most 72 characters, body lines at most 80. A commit that changes only tests is `chore`. For a breaking change, use `feat!` or `fix!` and start the body with `BREAKING CHANGE: <what breaks and why>`
- Keep the human who submits the change as the author of commits and pull requests. Do not add AI attribution (`Co-Authored-By: Claude`, "Generated with ...", or similar)

## Writing style

- Write all documentation, commit messages and plan files using ASD-STE100 Simplified Technical English
- Do not use em dashes, en dashes or semicolons in prose
- Use literal words and specific facts: no metaphors, inflated words ("robust", "leverage") or filler
- Refer to a SHA, version, path or issue number, not to "the current head" or "the latest release"

## Architecture decision records

`docs/adr/` records the decisions that later agents must know, with the reason for each. Read the ADRs before you change the architecture.

Write an ADR only when the decision has all three properties:

1. It is hard to reverse.
2. A reader of the code finds it surprising without the context.
3. It is the result of a real trade-off between alternatives.

A decision that a later change can easily reverse does not get an ADR.

### Format

File name: `docs/adr/NNNN-slug.md`. `NNNN` is the highest number in `docs/adr/` plus one.

```md
# Short title of the decision

Status: accepted.

One to three sentences: the context, the decision and the reason.
```

Add these sections only when they give the reader information that the code does not give:

- `## Decision`: a list, when the decision has several parts.
- `## Considered Options`: the rejected alternatives and the reason for each rejection.
- `## Consequences`: effects of the decision that are not obvious.

### Change a decision

Write a new ADR. Do not change the decision text of the old ADR. Write the relation in the `Status` line of the two ADRs:

- New ADR: `Status: accepted. Supersedes ADR-0001 for the upgrade model.` Use `Extends` or `Changes` when the old decision stays partly true.
- Old ADR: `Status: superseded by ADR-0005 for the upgrade model.` Or, when the old decision stays true: `Status: accepted. ADR 0005 adds live handoff between holders.`

When a README or code comment depends on a decision, refer to it as `ADR NNNN`.
