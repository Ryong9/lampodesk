<#
.SYNOPSIS
    Installs lampodesk for the current user. No administrator rights needed.

.DESCRIPTION
    Copies the release binaries to %LOCALAPPDATA%\Programs\lampodesk.

    Nothing else is changed unless asked for:
      -AddToPath   adds the install directory to the user PATH
      -Autostart   starts a debug host at login (debug builds only)
      -Uninstall   removes the binaries, the PATH entry and the autostart entry
                   (the configuration in %APPDATA%\lampodesk is kept)

    Autostart is opt-in on purpose: a host that starts with the session is a standing way into
    this machine, and that should be a decision, not a side effect of installing.

.EXAMPLE
    scripts\install.ps1
    scripts\install.ps1 -AddToPath
    scripts\install.ps1 -Uninstall
#>
[CmdletBinding()]
param(
    [switch]$AddToPath,
    [switch]$Autostart,
    [switch]$Uninstall,
    [ValidateSet('release', 'debug')]
    [string]$Profile = 'release'
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$source = Join-Path $repo "target\$Profile"
$dest = Join-Path $env:LOCALAPPDATA 'Programs\lampodesk'
$binaries = 'lampodesk.exe', 'lampodesk-agent.exe', 'lampodesk-host.exe', 'lampodesk-viewer.exe', 'lampodesk-signal.exe'
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$runName = 'lampodesk-host'

function Stop-Installed {
    # Only processes running from the install directory; a development build stays untouched.
    Get-Process -Name 'lampodesk', 'lampodesk-agent', 'lampodesk-host', 'lampodesk-viewer', 'lampodesk-signal' -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and [IO.Path]::GetDirectoryName($_.Path) -eq $dest } |
        ForEach-Object {
            Write-Host "stopping $($_.ProcessName) (pid $($_.Id))"
            Stop-Process -Id $_.Id -Force -Confirm:$false
        }
}

function Get-UserPathEntries {
    $current = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ([string]::IsNullOrEmpty($current)) { return @() }
    return @($current -split ';' | Where-Object { $_ -ne '' })
}

function Remove-FromUserPath {
    $entries = Get-UserPathEntries
    $kept = @($entries | Where-Object { $_.TrimEnd('\') -ne $dest.TrimEnd('\') })
    if ($kept.Count -ne $entries.Count) {
        [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')
        Write-Host "removed $dest from the user PATH"
    }
}

if ($Uninstall) {
    Stop-Installed
    if (Get-ItemProperty -Path $runKey -Name $runName -ErrorAction SilentlyContinue) {
        Remove-ItemProperty -Path $runKey -Name $runName
        Write-Host 'removed the autostart entry'
    }
    Remove-FromUserPath
    if (Test-Path $dest) {
        Remove-Item -Recurse -Force -Confirm:$false $dest
        Write-Host "removed $dest"
    }
    Write-Host "Uninstalled. Configuration is kept in $(Join-Path $env:APPDATA 'lampodesk')."
    return
}

if ($Profile -eq 'release' -and $Autostart) {
    throw 'To receive connections, open lampodesk.exe and choose Enable auto-start. The login option is for debug builds only.'
}

foreach ($name in $binaries) {
    if (-not (Test-Path (Join-Path $source $name))) {
        throw "$name was not found in $source. Build first: cargo build --$Profile"
    }
}

Stop-Installed
New-Item -ItemType Directory -Force $dest | Out-Null
foreach ($name in $binaries) {
    Copy-Item -Force (Join-Path $source $name) (Join-Path $dest $name)
    $size = [math]::Round((Get-Item (Join-Path $dest $name)).Length / 1MB, 1)
    Write-Host "installed $name ($size MB)"
}

if ($AddToPath) {
    $entries = Get-UserPathEntries
    if (-not ($entries | Where-Object { $_.TrimEnd('\') -eq $dest.TrimEnd('\') })) {
        [Environment]::SetEnvironmentVariable('Path', (($entries + $dest) -join ';'), 'User')
        Write-Host "added $dest to the user PATH (open a new terminal to pick it up)"
    }
}

if ($Autostart) {
    $log = Join-Path $env:LOCALAPPDATA 'lampodesk\logs\host.log'
    $command = '"{0}" --log-file "{1}" run' -f (Join-Path $dest 'lampodesk-host.exe'), $log
    Set-ItemProperty -Path $runKey -Name $runName -Value $command
    Write-Host "the host will start at login (log: $log)"
}

Write-Host ''
Write-Host "Installed to $dest"
if ($Profile -eq 'release') {
    Write-Host 'Open lampodesk.exe. Choose Enable auto-start to install the Windows service, or Later to decide in Settings > Agent.'
    return
}
Write-Host 'Next steps:'
Write-Host "  1. Set signal_url in $(Join-Path $env:APPDATA 'lampodesk\config.toml') to your signaling server."
Write-Host "  2. Show this machine's ID and password:  `"$dest\lampodesk-host.exe`" info"
Write-Host "  3. Share this machine:                   `"$dest\lampodesk-host.exe`""
Write-Host "  4. Connect from another machine:         lampodesk-viewer connect <ID>"
