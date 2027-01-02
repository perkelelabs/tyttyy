# Installs `tyttyy listen --admin`, or takes it away. Run once at the machine, from a
# PowerShell that was started as administrator. See docs/windows.md.
#Requires -RunAsAdministrator
[CmdletBinding(DefaultParameterSetName = 'Install')]
param(
    # The Tailscale ids of the devices that get administrator rights.
    [Parameter(Mandatory, ParameterSetName = 'Install')] [string[]] $Device,
    [Parameter(Mandatory, ParameterSetName = 'Install')] [string] $Exe,
    [Parameter(ParameterSetName = 'Remove')] [switch] $Remove
)
$ErrorActionPreference = 'Stop'
$task = 'tyttyy-listen-admin'
$folder = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'tyttyy'
$program = Join-Path $folder 'tyttyy.exe'
$list = Join-Path $folder 'admin-devices'
$policy = 'HKLM:\SOFTWARE\Policies\Tailscale'
$system = [Environment]::SystemDirectory
$tailscale = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'Tailscale\tailscale.exe'

Stop-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue
Get-CimInstance Win32_Process -Filter "Name = 'tyttyy.exe'" |
    Where-Object { $_.CommandLine -like '* listen --admin*' } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force }

if ($Remove) {
    Unregister-ScheduledTask -TaskName $task -Confirm:$false -ErrorAction SilentlyContinue
    Remove-NetFirewallRule -DisplayName $task -ErrorAction SilentlyContinue
    Remove-Item $list -ErrorAction SilentlyContinue
    if ((Get-ItemProperty $policy -ErrorAction SilentlyContinue).SetByTyttyy) {
        Remove-ItemProperty $policy -Name LoginURL, SetByTyttyy
        & $tailscale syspolicy reload | Out-Null
    }
    Write-Output 'Removed.'
    return
}

foreach ($id in $Device) {
    if ($id -notmatch '^[A-Za-z0-9]+$') { throw "not a Tailscale id: $id" }
}

# The control server stays the one that is in use. A policy that is there is left as it is.
if (-not (Get-ItemProperty $policy -ErrorAction SilentlyContinue).LoginURL) {
    $url = (& $tailscale debug prefs | ConvertFrom-Json).ControlURL
    if ($url -ne 'https://controlplane.tailscale.com') {
        throw "Tailscale uses $url. Set the policy LoginURL yourself if that is right."
    }
    New-Item $policy -Force | Out-Null
    Set-ItemProperty $policy -Name LoginURL -Value $url
    Set-ItemProperty $policy -Name SetByTyttyy -Value 1
    & $tailscale syspolicy reload | Out-Null
}

New-Item -ItemType Directory -Force $folder | Out-Null
# The ConPTY first, so that the new program never runs without it. Sessions that run can use
# the folder of a version, so a folder with other files gets another name.
$source = Join-Path (Split-Path (Resolve-Path $Exe).Path) 'tyttyy-conpty'
$conpty = Join-Path $folder 'tyttyy-conpty'
if ($source -ne $conpty) {
    $versions = @(Get-ChildItem $source -Directory -ErrorAction SilentlyContinue |
        Where-Object { Test-Path (Join-Path $_.FullName 'conpty.dll') })
    if (-not $versions) { Write-Warning "There is no $source. Sessions use the ConPTY of Windows." }
    foreach ($version in $versions) {
        $target = Join-Path $conpty $version.Name
        $same = (Test-Path $target) -and -not (Get-ChildItem $version.FullName -File | Where-Object {
            $file = Join-Path $target $_.Name
            -not (Test-Path $file) -or (Get-FileHash $file).Hash -ne (Get-FileHash $_.FullName).Hash
        })
        if ($same) { continue }
        New-Item -ItemType Directory -Force $conpty | Out-Null
        $new = Join-Path $conpty ".tmp.$PID"
        Copy-Item $version.FullName $new -Recurse
        if (Test-Path $target) { Rename-Item $target "$($version.Name).old.$(Get-Date -Format yyyyMMddHHmmss)" }
        Rename-Item $new $version.Name
    }
}
if ((Resolve-Path $Exe).Path -ne $program) { Copy-Item $Exe $program -Force }
Set-Content -Path $list -Value $Device -Encoding ASCII

Remove-NetFirewallRule -DisplayName $task -ErrorAction SilentlyContinue
New-NetFirewallRule -DisplayName $task -Direction Inbound -Action Allow -Protocol TCP `
    -LocalPort 9093 -Program $program -RemoteAddress '100.64.0.0/10', 'fd7a:115c:a1e0::/48' |
    Out-Null

$log = Join-Path $folder 'listen-admin.log'
# Relative names: conhost drops the quotes that the space in "Program Files" needs. Only
# administrators can write to this folder.
$action = New-ScheduledTaskAction -Execute "$system\conhost.exe" -WorkingDirectory $folder `
    -Argument "--headless $system\cmd.exe /d /c .\tyttyy.exe listen --admin 2>>listen-admin.log"
$who = [Security.Principal.WindowsIdentity]::GetCurrent().Name
Register-ScheduledTask -TaskName $task -Action $action -Force `
    -Trigger (New-ScheduledTaskTrigger -AtLogOn -User $who) `
    -Principal (New-ScheduledTaskPrincipal -UserId $who -LogonType Interactive -RunLevel Highest) `
    -Settings (New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) `
        -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries) | Out-Null
Start-ScheduledTask -TaskName $task
Start-Sleep 3
if (-not (Test-Path $log)) { throw "The listener did not start: there is no $log" }
Get-Content $log -Tail 4
if (-not (Get-NetTCPConnection -LocalPort 9093 -State Listen -ErrorAction SilentlyContinue)) {
    throw 'Nothing listens at port 9093: see the log above.'
}
