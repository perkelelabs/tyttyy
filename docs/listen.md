# Sessions for the tailnet

`tyttyy listen` lets the other devices of the same [Tailscale](https://tailscale.com) user use the sessions
of this machine, without ssh. `pytty` connects with the transport `["tcp", "<machine>:9092"]`.

## Setup

1. Start the listener. With systemd, as a user:

   ```sh
   cp contrib/systemd/tyttyy-listen.service ~/.config/systemd/user/
   systemctl --user daemon-reload
   systemctl --user enable --now tyttyy-listen
   loginctl enable-linger    # also when nobody is logged in
   ```

2. Bring its port to the tailnet, once. `tyttyy` does not do this itself:

   ```sh
   tailscale serve --bg --tcp=9092 --proxy-protocol=2 tcp://127.0.0.1:9092
   ```

After an update of `tyttyy`, restart the unit. No session and no connection ends. Without a restart, new
connections and sessions already use the new version, only the listener itself is the old one.

A unit of your own needs `KillMode=process`. Without it, a restart of the unit ends each session that has no
systemd scope of its own, such as all of them in a container.

## Who gets in

The listener is on `127.0.0.1` only. Each connection starts with a PROXY protocol v2 header, in which
`tailscale serve` says the address of the other device. The listener asks `tailscaled` whose device
that is. The connection closes without a reason when

- there is no header within 5 seconds, or it is not one of a TCP connection
- the device is not of the owner, or it has tags (then it has no user)
- `tailscaled` does not answer
- on Linux, the sender is another user of this machine: he could write any address in the header. The sender
  must be root, the user of `tailscaled` or the user of the listener

At most 32 connections can wait for this check and 256 can be open. The reason of a refusal is in the log
(`journalctl --user -u tyttyy-listen`). Tailscale encrypts the connection, so there is no TLS here.

Whoever gets in can start programs, read files and reach the TCP ports of the loopback, as with ssh.

On macOS the listener cannot know the local sender: do not use it on a Mac that has users you do not
trust.

## Options

| Option | Default | What |
|---|---|---|
| `--port` | `9092` | The port on `127.0.0.1` |
| `--owner` | the user of this device | The login that gets in. A device with tags has no user and needs it |
| `--tailscaled` | the usual places | The socket of `tailscaled`. On macOS without a socket, the Tailscale app is asked |
| `--no-identity-check` | off | Whoever connects gets in, and there is no header. For a virtual machine or a test, where something else already checked who it is. Never on a network |
| `--address` | `127.0.0.1` | Another address to listen on, only with `--no-identity-check` |

The state directory is the one of the [other commands](../README.md#state-directory). A listener of
another user, or with another `TYTTYY_STATE_DIR`, shows other sessions.
