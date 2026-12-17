[CmdletBinding()]
param([switch]$NoLaunch)

$ErrorActionPreference = 'Stop'
$source = Join-Path $PSScriptRoot 'target\release'
$exe = Join-Path $source 'clipmini.exe'
if (-not (Test-Path $exe)) {
    throw "Build the release binary first: cargo build --release"
}

$destination = Join-Path $env:LOCALAPPDATA 'Programs\Clipmini'
. (Join-Path $PSScriptRoot 'uninstall.ps1')
$installedExe = Join-Path $destination 'clipmini.exe'
$stage = Join-Path $env:LOCALAPPDATA ('Programs\Clipmini.install-' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $stage -Force | Out-Null
try {
    & (Join-Path $PSScriptRoot 'installer\stage.ps1') -Source $source -Stage $stage
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'uninstall.ps1') -Destination $stage
    $manifest = [string[]]@(Get-Inventory $stage)
    [IO.File]::WriteAllLines((Join-Path $stage '.clipmini-install-v2'), $manifest, [Text.UTF8Encoding]::new($false))
    $paths = @($manifest | ForEach-Object { ($_ -split ' ', 2)[1] })
    if (Test-Path -LiteralPath $destination) { Assert-InstallDirectory $destination $paths }
    Get-Process -Name clipmini -ErrorAction SilentlyContinue | Where-Object {
        $_.Path -eq $installedExe
    } | ForEach-Object {
        if (-not $_.HasExited) {
            $_.Kill()
            if (-not $_.WaitForExit(5000)) { throw "Cannot stop $installedExe" }
        }
    }
    $backup = $stage + '.previous'
    if (Test-Path -LiteralPath $destination) { [IO.Directory]::Move($destination, $backup) }
    try { [IO.Directory]::Move($stage, $destination) }
    catch {
        if (Test-Path -LiteralPath $backup) { [IO.Directory]::Move($backup, $destination) }
        throw
    }
    if (Test-Path -LiteralPath $backup) {
        Remove-Installation $backup $paths
    }
} finally {
    if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
}

$startMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
New-Item -ItemType Directory -Force -Path $startMenu | Out-Null
$shortcutPath = Join-Path $startMenu 'Clipmini.lnk'
$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($shortcutPath)
$shortcut.TargetPath = $installedExe
$shortcut.WorkingDirectory = $destination
$shortcut.IconLocation = "$destination\Clipmini.ico,0"
$shortcut.Description = 'Clipmini clipboard history'
$shortcut.Save()

$cargoToml = Get-Content (Join-Path $PSScriptRoot 'Cargo.toml') -Raw
$version = if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') { $Matches[1] } else { '0.5.10' }

$uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Clipmini'
New-Item -Path $uninstallKey -Force | Out-Null
Set-ItemProperty $uninstallKey DisplayName 'Clipmini'
Set-ItemProperty $uninstallKey DisplayVersion $version
Set-ItemProperty $uninstallKey Publisher 'UnsplashZ'
Set-ItemProperty $uninstallKey InstallLocation $destination
Set-ItemProperty $uninstallKey DisplayIcon "$destination\Clipmini.ico,0"
Set-ItemProperty $uninstallKey UninstallString "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$destination\uninstall.ps1`""

if (-not $NoLaunch) {
    Start-Process -FilePath $installedExe -WorkingDirectory $destination
}
"Installed Clipmini to $destination"
