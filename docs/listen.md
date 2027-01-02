# Sessions for the tailnet

`tyttyy listen` lets the other devices of the same [Tailscale](https://tailscale.com) user use the sessions
of this machine, without ssh. `pytty` connects with the transport `["tcp", "<machine>:9092"]`.

## Setup

1. Create `~/.config/tyttyy/devices` (or `$XDG_CONFIG_HOME/tyttyy/devices`) in a directory
   only you can change. List one device per line. Prefer stable IDs.

   ```
   # Devices allowed to open a shell
   nAbCdEf123CNTRL    # phone
   laptop
   ```

2. Run `tyttyy listen`. **On macOS, connections from other local users cannot be distinguished.**
   Anyone on the Mac can supply a false PROXY header for a listed device. Use the listener
   only if you trust every local user.

   On Linux you can run it as a systemd user service:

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
A running listener still applies its original policy. Each open connection keeps its
original list path and command-line entries. Fronts predating list monitoring cannot
enforce removals until the client reconnects.
New fronts and holders use the replacement executable. Existing holders keep their PTYs.
Do not restart holders or remove their sockets during an upgrade.

A unit of your own needs `KillMode=process`. Without it, a restart of the unit ends each session that has no
systemd scope of its own, such as all of them in a container.

## Who gets in

The listener is on `127.0.0.1` only. By default, each connection starts with a PROXY protocol v2 header, in which
`tailscale serve` says the address of the other device. The listener asks `tailscaled` whose device
that is. The connection closes without a reason when

- there is no header within 5 seconds, or it is not one of a TCP connection
- the device is not of the owner, or it has tags (then it has no user)
- the list is unavailable or invalid, or the device is absent from the combined list
- Tailscale fails, returns an inconsistent identity or takes over 5 seconds for the checks
- the local sender disconnects during the check
- on Linux, the sender changes or cannot be verified

The LocalAPI socket peer must run as root or as the listener user. On Linux the same
restriction applies to the TCP proxy. The listener checks the established reverse socket
in `/proc/self/net/tcp` and rejects the kernel's overflow UID. Protect the socket path
and do not forward the listener through another local proxy.

On macOS, if no socket is configured or found, the listener runs the program in
`/Applications/Tailscale.app` for `whois` and `status`. All calls of a check share the
5 second deadline, including process exit. Each answer is limited to 4 MiB. The listener checks
the header, device, owner, list and connection state on both platforms.

The listener checks the local Tailscale account again for each connection. A change of
account or a switch to or from a tagged host requires a restart. For an untagged host
both user ID and login must match. Tailscale before 1.100.0 does not give the login in
`status` without peers. The listener then asks `whois` for the first address of this device,
and refuses an answer with a different user ID. The address must be in the peer's own host addresses.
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
- The file is read again for each new connection, and every 5 seconds for each open one, so no restart is
  necessary. A device that leaves the list loses its connections within about 6 seconds, also those from
  before a restart of the listener. Its sessions and what it started go on: look at them with
  `tyttyy list`.
- The file must be a readable regular UTF-8 file of at most 256 KiB. Replace it atomically.
  An invalid entry, missing file or read error denies everyone, including command-line entries.
  An empty file grants no access of its own. Open connections get one retry after a second
  in case an editor is replacing the file.
- There is no UDP transport through the listener: it would go on without the connection.
- The list never lets in a device of another user or one with tags.

## Options

| Option | Default | What |
|---|---|---|
| `--port` | `9092` | The port on `127.0.0.1` |
| `--owner` | the user of this device | Required on a tagged host. On an untagged host it must match the local user |
| `--trust-host` | off | For a rootless container that uses the `tailscaled` of its host. Host users have no number of their own in the container, so root of the host looks the same as any other user there. With this option all of them are trusted, and a user of the container with the overflow number (`nobody`) too |
| `--device` | none | A name or an id that gets in, in addition to the file. More than one is possible |
| `--devices` | `~/.config/tyttyy/devices` | Another file with the list. It must exist, else nobody gets in. `pytty` does not read it |
| `--tailscaled` | the usual places | The Unix socket of `tailscaled` |
| `--no-identity-check` | off | For local tests only. Skips the PROXY header, Tailscale and device list. Incompatible with `--owner`, `--device` and `--devices` |

**Never forward a test listener.** With `--no-identity-check`, anyone who can reach the
loopback port can start a shell. The listener logs a warning. The protocol `Hello` and
the prohibition on UDP still apply.

The state directory is the one of the [other commands](../README.md#state-directory). A listener of
another user, or with another `TYTTYY_STATE_DIR`, shows other sessions.
