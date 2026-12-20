# pyttyd

`pyttyd` owns persistent terminal sessions and the programs running inside them on each
machine, so that any client (starting with `pytty`) can start a program on any machine and
attach to it later.

## Architecture

`pyttyd` is a single binary with two tiers:

- **Holder** (`pyttyd __holder`, launched by `pyttyd spawn` or `pyttyd serve`): one
  detached process per session. Owns the PTY master, child process, headless
  `libghostty-vt` screen state, 4 MiB output ring, last OSC 7501 status report, and a
  per-session Unix domain socket (`0600` inside a `0700` state directory). Holders are
  never upgraded in place: installing a new `pyttyd` binary applies only to new holders.
- **Front** (`pyttyd serve`): one process per client connection, speaking the client
  protocol over stdin/stdout (locally or over `ssh <host> pyttyd serve`). Discovers all
  holders in the state directory, spawns new ones, relays byte streams and events, and
  serves clients across holder versions.

## State directory

Resolution order:

1. `PYTTYD_STATE_DIR`
2. `$XDG_STATE_HOME/pyttyd`
3. `$HOME/.local/state/pyttyd`

Holder sockets live under `<state_dir>/sessions/<id>.sock`.

## CLI verbs

Syntax: `pyttyd [HOST] <command> [args...]` (omitting `HOST` or passing `localhost` targets
the local machine; remote hosts default to encrypted ChaCha20-Poly1305 UDP with automatic
SSH stdio fallback).

- `pyttyd localhost list`
- `pyttyd user@server spawn --name dev --attach`
- `pyttyd user@server list`
- `pyttyd user@server attach dev` (or `pyttyd attach user@server/dev`)
- `pyttyd spawn [--name NAME] [--cwd DIR] [--tag K=V]... [--rows N] [--cols N] [--attach|-a] [-- COMMAND [ARGS...]]`
- `pyttyd serve`
- `pyttyd list [--json]`
- `pyttyd attach <id-or-name> [--viewer|--readonly] [--detach-keys ctrl-p,ctrl-q|ctrl-]|none]` (multi-write by default, detach: `Ctrl+P, Ctrl+Q`)
- `pyttyd kill [--signal SIG] [--forget] <id-or-name>`
- `pyttyd forget <id-or-name>`
- `pyttyd send <id-or-name> [--enter] <text...>`
- `pyttyd wait <id-or-name> [--state done|idle|blocked|error|exited] [--timeout SECS]`
- `pyttyd history <id-or-name> [--vt]`
- `pyttyd tail <id-or-name> [--follow|-f] [--bytes N]`
- `pyttyd report [--session ID] --state <state> [--kind <kind>] [--progress N] [--app NAME] [--title TEXT] [--msg TEXT]`

## Building and devng

All builds and tests run inside Podman using cached volumes:

```sh
./scripts/build.sh test
./scripts/build.sh clippy
./scripts/build.sh fmt --check
./scripts/build.sh install
```

## Documentation

- [PLAN.md](PLAN.md): design plan and phases
- [docs/protocol.md](docs/protocol.md): holder and client wire protocols
- [docs/adr/](docs/adr/): architecture decision records

## License

GPL-2.0-or-later. See [LICENSE](LICENSE).
