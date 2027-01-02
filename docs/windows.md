# Windows

A Windows machine can host sessions: the holder, `tyttyy serve` and `tyttyy listen` run
there natively, with ConPTY and Unix domain sockets. It needs Windows 10 1809 or later.

The other commands, such as `list` and `attach`, do not run on Windows yet: use them from
another machine.

## Build and install

In WSL on the same machine, with Zig 0.16 and the tools of `just windows setup`:

```sh
just windows install
```

It installs `%USERPROFILE%\.local\bin\tyttyy.exe`. Set `TYTTYY_WINDOWS_INSTALL_DIR` to a path
of WSL, such as `/mnt/c/tools`, for another folder. Programs that run continue with the old
version, which stays as `tyttyy.exe.old.*` until a later install can delete it. In WSL,
`just install` installs the Linux version in WSL itself.

`just windows check` shows what is installed and runs. `just windows uninstall` removes the
program.

In Windows, with Rust (MSVC), Zig and the Visual Studio build tools:

```powershell
cargo build --release
copy target\release\tyttyy.exe $env:USERPROFILE\.local\bin\
```

## Use from pytty on the same machine

`pytty` on Windows runs its own tabs in `tyttyy` when it finds `tyttyy.exe` in
`%USERPROFILE%\.local\bin` or on `PATH`. It needs no setting. Start `pytty` again after the first
install. The setting `[restore] processes = false` turns it off. A `pytty` with administrator
rights does not use `tyttyy`.

An older `pytty` needs the machine as a host in `%APPDATA%\pytty\config.toml`. Remove this entry
when you update `pytty`, because it shows the same sessions a second time:

```toml
[[hosts]]
name = "windows"
transport = ['C:\Users\me\.local\bin\tyttyy.exe', "serve"]
```

## Listen

The list of devices is `%APPDATA%\tyttyy\devices`, as in [listen.md](listen.md). Then:

```powershell
tailscale serve --bg --tcp=9092 --proxy-protocol=2 tcp://127.0.0.1:9092
tyttyy listen
```

A connection gets in only from the process of the Tailscale service.

To start it at logon, without a window and not elevated:

```powershell
New-Item -ItemType Directory -Force $env:LOCALAPPDATA\tyttyy | Out-Null
# Relative paths: conhost drops quotes, which a user name with a space would need.
$action = New-ScheduledTaskAction -Execute conhost.exe -WorkingDirectory $env:USERPROFILE `
  -Argument '--headless cmd.exe /c .local\bin\tyttyy.exe listen 2>>AppData\Local\tyttyy\listen.log'
$who = [Security.Principal.WindowsIdentity]::GetCurrent().Name
Register-ScheduledTask -TaskName tyttyy-listen -Action $action `
  -Trigger (New-ScheduledTaskTrigger -AtLogOn -User $who) `
  -Principal (New-ScheduledTaskPrincipal -UserId $who -LogonType Interactive) `
  -Settings (New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries)
Start-ScheduledTask -TaskName tyttyy-listen
```

After a restart of the machine it runs once the user has logged on.

## Administrator rights

A `tyttyy` with administrator rights, such as `ssh <host> tyttyy serve` of an administrator,
has sessions of its own, in `%ProgramData%\tyttyy-<hash of the user>`. Only administrators get
in there, so no ordinary program can reach those sessions and get the rights without UAC.
The devices of `listen` do not see them, and `listen` itself refuses to run with the rights.

So to use them from another machine, connect over SSH: the keys of administrators are in
`%ProgramData%\ssh\administrators_authorized_keys`, which is set up once at the machine.
The program that SSH starts must be one that ordinary programs cannot replace, such as
`C:\Program Files\tyttyy\tyttyy.exe`.

Such a `tyttyy` drops the environment that it gets, which ordinary programs can change for
the user. Its sessions have the variables of the machine, so `PATH` has no folders that
only the user added. The shell is Windows PowerShell without a profile and without the
modules in the documents of the user. PowerShell 7 always looks for modules there: if you
start `pwsh` in such a session, a program of the user can have put code there.

## Administrator sessions for devices without SSH

`tyttyy listen --admin` serves sessions with administrator rights at port 9093, for a
device such as a phone. It is installed once at the machine, from a PowerShell that was
started as administrator, with the Tailscale id of each device that gets these rights:

```powershell
contrib\windows\install-admin.ps1 -Device nAbc123CNTRL -Exe target\release\tyttyy.exe
```

The PyTTY app of a phone is a device of its own in the tailnet: use its id, not that of the
phone. `listen-admin.log` in the folder of the program names the id of each refused device.

In `pytty` such a machine is a host of its own, for example `esperanza-admin` with
`transport = ["tcp", "<machine>:9093"]`.

The listener does not use `tailscale serve`, which an ordinary program can set up: it
takes the address of a device from the connection. The list is
`C:\Program Files\tyttyy\admin-devices` and holds ids only. The script sets the Tailscale
policy `LoginURL`, so that no program can move Tailscale to another control server.
`install-admin.ps1 -Remove` takes all of it away, the policy only if the script set it.

List only devices that nobody can log in to from this machine, such as a phone. Otherwise
an ordinary program of this machine can go through a listed device, for example with your
SSH key, and come back with administrator rights.

UAC is not a security boundary of Windows: a program of the user may still find ways to
those rights, for example through settings that an administrator's tools read. Install
this only when the devices need it.

## Differences from Linux and macOS

- A session starts `pwsh`, `powershell` or `cmd`, in the home folder.
- A session through `listen` has the normal rights of the user. One started over SSH
  has the rights of the SSH session, which for an administrator are elevated.
- Clients are told that the terminal does not echo, so that they never predict it.
- The foreground program, its folder and the log of an agent are not known.
- There is no `handoff` or `adopt`.
- The directory of the state protects the sockets: there is no check of the peer.
