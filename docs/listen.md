# Sessions for the tailnet

`tyttyy listen` lets the other devices of the same [Tailscale](https://tailscale.com) user use the sessions
of this machine, without ssh. `pytty` connects with the transport `["tcp", "<machine>:9092"]`.

## Setup on Linux

1. Create `~/.config/tyttyy/devices` (or `$XDG_CONFIG_HOME/tyttyy/devices`) in a directory
   only you can change. List one device per line. Prefer stable IDs.

   ```
   # Devices allowed to open a shell
   nAbCdEf123CNTRL    # phone
   laptop
   ```

2. Start the listener. With systemd, as a user:

   ```sh
   cp contrib/systemd/tyttyy-listen.service ~/.config/systemd/user/
   systemctl --user daemon-reload
   systemctl --user enable --now tyttyy-listen
   loginctl enable-linger    # also when nobody is logged in
   ```

3. Bring its port to the tailnet, once. `tyttyy` does not do this itself:

   ```sh
   tailscale serve --bg --tcp=9092 --proxy-protocol=2 tcp://127.0.0.1:9092
   ```

Restart the listener after replacing the executable, especially for access policy updates.
A running listener still applies its original policy and existing connections stay open.
New fronts and holders use the replacement executable. Existing holders keep their PTYs.
Do not restart holders or remove their sockets during an upgrade.

A unit of your own needs `KillMode=process`. Without it, a restart of the unit ends each session that has no
systemd scope of its own, such as all of them in a container.

## Who gets in

The listener is on `127.0.0.1` only. Each connection starts with a PROXY protocol v2 header, in which
`tailscale serve` says the address of the other device. The listener asks `tailscaled` whose device
that is. The connection closes without a reason when

- there is no header within 5 seconds, or it is not one of a TCP connection
- the device is not of the owner, or it has tags (then it has no user)
- the list is unavailable or invalid, or the device is absent from the combined list
- LocalAPI fails, returns an inconsistent identity, or takes over 5 seconds for the checks
- the local sender disappears, changes or cannot be verified

The local proxy and the LocalAPI socket peer must run as root or as the listener user.
Those local accounts are trusted. They can supply a header themselves and already have
access to the sessions. Protect the socket path and do not forward the listener through
another local proxy. Linux must expose the established reverse connection in
`/proc/self/net/tcp`. Other platforms refuse to start the listener.

The listener checks the local Tailscale account again for each connection. A change of
account or a switch to or from a tagged host requires a restart. For an untagged host
both user ID and login must match. The address must be in the peer's own host addresses.
LocalAPI replies must use HTTP/1.0 or HTTP/1.1 with connection close, at most 4 MiB,
and unambiguous UTF-8 JSON. The header body limit is 1024 bytes.

A listener process handles up to 256 connections in total, including at most 32 being
checked. See `journalctl --user -u tyttyy-listen` for refusals. Tailscale encrypts the
connection, so there is no TLS here.

Whoever gets in can start programs, read files and reach the TCP ports of the loopback, as with ssh.

### The list of devices

An entry is what Tailscale says about the device, never the host name that it reports itself:

- the stable id, such as `nAbCdEf123CNTRL`. It never changes. Entries of the form `n...CNTRL` are case-sensitive IDs and never match DNS labels
- the MagicDNS name, `laptop` or `laptop.<tailnet>.ts.net`. When a listed device gets another name or
  leaves the tailnet, another device of yours can take the name. A device can ask for a name itself

`tailscale status --json` shows both (`DNSName` and `ID`). The log also has them for each device that is
refused, so you can connect once and copy the id.

- `pytty` reads the same file for its own ports. One list for the machine is enough.
- The file is read again for each new connection, so no restart is necessary. A connection that is open
  stays open when its device leaves the list.
- The file must be a readable regular UTF-8 file of at most 256 KiB. Replace it atomically.
  An invalid entry, missing file or read error denies everyone, including command-line entries.
  An empty file grants no access of its own.
- The list never lets in a device of another user or one with tags.

## Options

| Option | Default | What |
|---|---|---|
| `--port` | `9092` | The port on `127.0.0.1` |
| `--owner` | the user of this device | Required on a tagged host. On an untagged host it must match the local user |
| `--device` | none | A name or an id that gets in, in addition to the file. More than one is possible |
| `--devices` | `~/.config/tyttyy/devices` | Another file with the list. It must exist, else nobody gets in. `pytty` does not read it |
| `--tailscaled` | the usual places | The Unix socket of `tailscaled` |

The state directory is the one of the [other commands](../README.md#state-directory). A listener of
another user, or with another `TYTTYY_STATE_DIR`, shows other sessions.
