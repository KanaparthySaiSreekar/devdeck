<#
.SYNOPSIS
  Builds DevDeck, installs it to %LOCALAPPDATA%\Programs\DevDeck and adds shortcuts.

.DESCRIPTION
  Shortcuts go on the Desktop, in the Start menu and in the Startup folder (so the widget is
  on the desktop after every sign-in; pass -NoStartup to skip that one). Re-run after changing
  the code to update the installed copy. A running DevDeck is closed first, which also stops
  the servers it started.

  The installed exe still reads projects.json from this folder (the path is built in), so
  edits here apply to the installed widget right away.

.EXAMPLE
  pwsh -File install.ps1
  pwsh -File install.ps1 -NoStartup
  pwsh -File install.ps1 -Uninstall
#>
param([switch]$NoStartup, [switch]$Uninstall)
$ErrorActionPreference = 'Stop'

$src = $PSScriptRoot
$dest = Join-Path $env:LOCALAPPDATA 'Programs\DevDeck'
$links = @(
    (Join-Path ([Environment]::GetFolderPath('Desktop')) 'DevDeck.lnk'),
    (Join-Path ([Environment]::GetFolderPath('Programs')) 'DevDeck.lnk'),
    (Join-Path ([Environment]::GetFolderPath('Startup')) 'DevDeck.lnk')
)

$running = Get-Process devdeck -ErrorAction SilentlyContinue
if ($running) {
    Write-Host 'Closing the running DevDeck (servers it started stop with it)...'
    # ask it to quit, so it also ends servers that escaped their job (Store apps); kill only if it won't
    & $running[0].Path --quit
    if (-not $running[0].WaitForExit(6000)) { $running | Stop-Process -Force }
    Start-Sleep -Milliseconds 500
}

if ($Uninstall) {
    $links | Where-Object { Test-Path $_ } | ForEach-Object { Remove-Item $_; Write-Host "removed $_" }
    if (Test-Path $dest) { Remove-Item $dest -Recurse; Write-Host "removed $dest" }
    Write-Host "Settings and logs are kept in $env:LOCALAPPDATA\DevDeck (delete that folder too for a clean slate)."
    return
}

Write-Host 'Building (release)...'
cargo build --release --manifest-path (Join-Path $src 'Cargo.toml')
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

New-Item -ItemType Directory -Force $dest | Out-Null
Copy-Item (Join-Path $src 'target\release\devdeck.exe'), (Join-Path $src 'target\release\WebView2Loader.dll') $dest -Force
$exe = Join-Path $dest 'devdeck.exe'

$shell = New-Object -ComObject WScript.Shell
foreach ($path in $links) {
    if ($NoStartup -and $path -like '*\Startup\*') {
        if (Test-Path $path) { Remove-Item $path }
        continue
    }
    $l = $shell.CreateShortcut($path)
    $l.TargetPath = $exe
    # at sign-in it should settle on the desktop, not jump in front of what you're opening
    $l.Arguments = if ($path -like '*\Startup\*') { '--startup' } else { '' }
    $l.WorkingDirectory = $dest
    $l.IconLocation = "$exe,0"
    $l.Description = 'DevDeck: start and stop your dev servers'
    $l.Save()
    Write-Host "shortcut: $path"
}

Start-Process $exe -WorkingDirectory $dest
Write-Host "Installed to $dest and started."
