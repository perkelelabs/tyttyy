# tyttyy

`tyttyy` owns persistent terminal sessions and the programs running inside them on each
machine, so that any client (starting with `pytty`) can start a program on any machine and
attach to it later.

## Architecture

`tyttyy` is a single binary with two tiers:

- **Holder** (`tyttyy __holder`, launched by `tyttyy spawn` or `tyttyy serve`): one
  detached process per session. Owns the PTY master, child process, headless
  `libghostty-vt` screen state, 4 MiB output ring, last OSC 7501 status report, and a
  per-session Unix domain socket (`0600` inside a `0700` state directory). Holders are
  never upgraded in place: installing a new `tyttyy` binary applies only to new holders.
- **Front** (`tyttyy serve`): one process per client connection, speaking the client
  protocol over stdin/stdout (locally or over `ssh <host> tyttyy serve`). Discovers all
  holders in the state directory, spawns new ones, relays byte streams and events, and
  serves clients across holder versions.
- **Listener** (`tyttyy listen`): brings sessions on Linux, macOS and Windows to listed devices of
  the same Tailscale user. It starts a front for each connection ([setup](docs/listen.md), [Windows](docs/windows.md)).

## State directory

Resolution order:

1. `TYTTYY_STATE_DIR`
2. `$XDG_STATE_HOME/tyttyy`
3. `$HOME/.local/state/tyttyy`

On Windows the state directory is `%LOCALAPPDATA%\tyttyy`.

Holder sockets live under `<state_dir>/sessions/<id>.sock`.

A holder stays for 24 hours after its program ends, so that `tyttyy history` and `tyttyy wait` still
work and a client still gets the exit status. `tyttyy forget <id-or-name>` ends it at once. While a
client is attached, the holder stays longer. `TYTTYY_RETENTION_SECS` sets another time in seconds for
the holders that start with this variable. On Windows, Task Manager shows such a holder as
`tyttyy.exe`.

## CLI verbs

Syntax: `tyttyy [HOST] <command> [args...]` (omitting `HOST` or passing `localhost` targets
the local machine; remote hosts default to encrypted ChaCha20-Poly1305 UDP with automatic
SSH stdio fallback).

- `tyttyy localhost list`
- `tyttyy user@server spawn --name dev --attach`
- `tyttyy user@server list`
- `tyttyy user@server attach dev` (or `tyttyy attach user@server/dev`)
- `tyttyy spawn [--name NAME] [--cwd DIR] [--tag K=V]... [--rows N] [--cols N] [--attach|-a] [-- COMMAND [ARGS...]]`
- `tyttyy serve`
- `tyttyy listen [--port 9092] [--owner LOGIN] [--tailscaled SOCKET]`
- `tyttyy list [--json]`
- `tyttyy attach <id-or-name> [--viewer|--readonly] [--detach-keys ctrl-p,ctrl-q|ctrl-]|none]` (multi-write by default, detach: `Ctrl+P, Ctrl+Q`)
- `tyttyy kill [--signal SIG] [--forget] <id-or-name>`
- `tyttyy forget <id-or-name>`
- `tyttyy send <id-or-name> [--enter] <text...>`
- `tyttyy wait <id-or-name> [--state done|idle|blocked|error|exited] [--timeout SECS]`
- `tyttyy history <id-or-name> [--vt]`
- `tyttyy tail <id-or-name> [--follow|-f] [--bytes N]`
- `tyttyy report [--session ID] --state <state> [--kind <kind>] [--progress N] [--app NAME] [--title TEXT] [--msg TEXT]`

## Versioning and compatibility

`tyttyy` uses two independent version numbers:

- **Release version** (`vX.Y.Z`, git tags): tracks releases of the `tyttyy` binary.
- **Wire protocol version** (`major.minor`): negotiated on every `Hello` handshake and
  printed by `tyttyy --version` (for example, `tyttyy 0.1.0 (protocol 1.7)`).

Clients and servers with the same `major` protocol version stay wire-compatible. New
features raise `minor` (`1.0` base, `1.1` live `adopt`/`handoff`, `1.2` `ProcessInfo`,
`1.3` streams and `listen`, `1.4` one answer to a program with several clients, `1.5` the log of an agent, `1.7` a line for its program),
and clients check `minor` to enable optional capabilities. Breaking wire changes raise
`major`.

## Building and testing

All build, test, lint and install tasks run through [just](https://github.com/casey/just).
Run `just` with no arguments to list every recipe and platform module (`linux`, `macos`,
`windows`). Linux recipes run inside Podman using cached volumes; macOS recipes build
natively; Windows recipes cross-build with `cargo-xwin`.

| Target | What it does |
|---|---|
| `just build` | Build the debug binary for this host |
| `just release` | Build the release binary for this host |
| `just test` | Run the test suite for this host |
| `just lint` | Run all lint checks (`scripts`, `fmt`, `clippy`) |
| `just clippy` | Run clippy with warnings as errors |
| `just fmt` | Format Rust sources |
| `just fmt-check` | List Rust files that formatting would change |
| `just install` | Build release, install `tyttyy` for daily use, restart `tyttyy-listen` if active on Linux, and show status. In WSL: the same as `just windows install` |
| `just linux install` | The same as `just install` on Linux. In WSL: install the Linux version in WSL itself |
| `just macos install` | The same as `just install` on macOS |
| `just windows install` | In WSL: cross-build `tyttyy.exe`, install it in Windows, and show status |
| `just install-static` | Build and install the static `x86_64` musl binary on Linux |
| `just check` | Show `HEAD`, installed binary and version, running holders, and listener state |
| `just uninstall` | Remove the installed `tyttyy` binary (keeps config, state and running holders) |
| `just listen-install` | Install and start the `tyttyy-listen` systemd user service on Linux |
| `just listen-uninstall` | Remove the `tyttyy-listen` systemd user service on Linux |
| `just linux static` | Build the static `x86_64` musl binary in Podman |
| `just linux cargo` | Run any cargo subcommand in Podman |
| `just windows` | Cross-build `tyttyy.exe` (release) with `cargo-xwin` |
| `just windows clippy` | Type-check and lint the Windows host build with `cargo-xwin` |
| `just windows test` | In WSL: build the Windows tests and run them in Windows |
| `just windows check` | In WSL: show `HEAD`, the installed `tyttyy.exe`, running holders and listeners in Windows |
| `just windows uninstall` | In WSL: remove the installed `tyttyy.exe` and its ConPTY (keeps config, state and running holders) |
| `just windows setup` | Install the Rust MSVC target and `cargo-xwin` |
| `just clean` | Remove local build artifacts |

The tests of `tests/listen.rs` that need an older version take its binary from
`TYTTYY_OLD_BINARY` (passed to `just test`) and test nothing without it.

## Documentation

- [PLAN.md](PLAN.md): design plan and phases
- [docs/protocol.md](docs/protocol.md): holder and client wire protocols
- [docs/listen.md](docs/listen.md): the sessions for the other devices of the tailnet
- [docs/windows.md](docs/windows.md): hosting sessions on Windows
- [docs/adr/](docs/adr/): architecture decision records

## License

GPL-2.0-or-later. See [LICENSE](LICENSE).

On Windows, `tyttyy.exe` comes with `conpty.dll` and `OpenConsole.exe` of Microsoft Corporation, which
have the [MIT license](third_party/conpty/LICENSE.txt).
