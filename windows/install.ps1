[CmdletBinding()]
param([switch]$NoLaunch)

$ErrorActionPreference = 'Stop'
$source = Join-Path $PSScriptRoot 'target\release'
$exe = Join-Path $source 'clipmini.exe'
if (-not (Test-Path $exe)) {
    throw "Build the release binary first: cargo build --release"
}

$destination = Join-Path $env:LOCALAPPDATA 'Programs\Clipmini'
Get-Process clipmini -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 350
New-Item -ItemType Directory -Force -Path $destination | Out-Null

$excluded = @(
    '.fingerprint', 'build', 'deps', 'examples', 'incremental', '.cargo-artifact-lock',
    '.cargo-build-lock', '.cargo-lock', '.windows-reactor-setup.lock',
    'clipmini.d', 'clipmini.pdb', 'clipmini.lib', 'clipmini.exp'
)
Get-ChildItem -LiteralPath $source | Where-Object {
    $excluded -notcontains $_.Name -and
    $_.Extension -notin @('.pdb', '.rlib', '.rmeta', '.d', '.lib', '.exp') -and
    -not $_.Name.StartsWith('clipmini-')
} | ForEach-Object {
    Copy-Item -LiteralPath $_.FullName -Destination $destination -Recurse -Force
}

Copy-Item (Join-Path $PSScriptRoot 'assets\Clipmini.ico') $destination -Force
Copy-Item (Join-Path $PSScriptRoot 'uninstall.ps1') $destination -Force

$installedExe = Join-Path $destination 'clipmini.exe'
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
$version = if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') { $Matches[1] } else { '0.5.3' }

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
