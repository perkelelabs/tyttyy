# Windows

A Windows machine can host sessions: the holder, `tyttyy serve` and `tyttyy listen` run
there natively, with ConPTY and Unix domain sockets. It needs Windows 10 1809 or later.

The other commands, such as `list` and `attach`, do not run on Windows yet: use them from
another machine.

## Build and install

With Rust (MSVC), Zig and the Visual Studio build tools:

```powershell
cargo build --release
copy target\release\tyttyy.exe $env:USERPROFILE\.local\bin\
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

## Differences from Linux and macOS

- A session starts `pwsh`, `powershell` or `cmd`, in the home folder.
- A session through `listen` has the normal rights of the user. One started over SSH
  has the rights of the SSH session, which for an administrator are elevated.
- Clients are told that the terminal does not echo, so that they never predict it.
- The foreground program, its folder and the log of an agent are not known.
- There is no `handoff` or `adopt`.
- The directory of the state protects the sockets: there is no check of the peer.
