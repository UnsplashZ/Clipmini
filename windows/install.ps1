[CmdletBinding()]
param([switch]$NoLaunch)

$ErrorActionPreference = 'Stop'
$source = Join-Path $PSScriptRoot 'target\release'
$exe = Join-Path $source 'clipmini.exe'
if (-not (Test-Path $exe)) {
    throw "Build the release binary first: cargo build --release"
}

$destination = Join-Path $env:LOCALAPPDATA 'Programs\Clipmini'
function Get-Inventory([string]$Root) {
    foreach ($file in Get-ChildItem -LiteralPath $Root -Recurse -Force) {
        if ($file.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Unexpected link: $file" }
        $name = $file.FullName.Substring($Root.Length + 1).Replace('\', '/')
        if ($file.PSIsContainer) { "dir $name" }
        elseif ($name -ne '.clipmini-install-v1') {
            $digest = (Get-FileHash -Algorithm SHA256 -LiteralPath $file.FullName).Hash.ToLowerInvariant()
            "$digest $name"
        }
    }
}

$marker = Join-Path $destination '.clipmini-install-v1'
if (Test-Path -LiteralPath $destination) {
    if ((Get-Item -LiteralPath $destination -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Choose a dedicated directory instead of a link: $destination"
    }
    $inventory = @(Get-Inventory $destination)
    if ($inventory.Count -or (Test-Path -LiteralPath $marker)) {
        if (-not (Test-Path -LiteralPath $marker -PathType Leaf)) { throw "Move the existing folder aside before installing: $destination" }
        $previous = [IO.File]::ReadAllLines($marker)
        if (-not ($previous -match '^[0-9a-f]{64} clipmini\.exe$') -or (Compare-Object $previous $inventory -CaseSensitive)) {
            throw "Installation contains unexpected files. Move it aside before installing: $destination"
        }
    }
}
$installedExe = Join-Path $destination 'clipmini.exe'
Get-Process -Name clipmini -ErrorAction SilentlyContinue | Where-Object {
    $_.Path -eq $installedExe
} | ForEach-Object {
    if (-not $_.HasExited) {
        $_.Kill()
        if (-not $_.WaitForExit(5000)) { throw "Cannot stop $installedExe" }
    }
}
$stage = Join-Path $env:LOCALAPPDATA ('Programs\Clipmini.install-' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $stage -Force | Out-Null
try {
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
        Copy-Item -LiteralPath $_.FullName -Destination $stage -Recurse -Force
    }

    Copy-Item (Join-Path $PSScriptRoot 'assets\Clipmini.ico') $stage -Force
    Copy-Item (Join-Path $PSScriptRoot 'uninstall.ps1') $stage -Force

    if (-not (Test-Path -LiteralPath (Join-Path $stage 'clipmini.exe') -PathType Leaf)) { throw 'Missing staged executable' }
    $manifest = [string[]]@(Get-Inventory $stage)
    [IO.File]::WriteAllLines((Join-Path $stage '.clipmini-install-v1'), $manifest, [Text.UTF8Encoding]::new($false))
    $backup = $stage + '.previous'
    if (Test-Path -LiteralPath $destination) { [IO.Directory]::Move($destination, $backup) }
    try { [IO.Directory]::Move($stage, $destination) }
    catch {
        if (Test-Path -LiteralPath $backup) { [IO.Directory]::Move($backup, $destination) }
        throw
    }
    if (Test-Path -LiteralPath $backup) {
        if (Compare-Object $inventory @(Get-Inventory $backup) -CaseSensitive) { throw "Previous files changed and remain at $backup" }
        Remove-Item -LiteralPath $backup -Recurse -Force
        if (Test-Path -LiteralPath $backup) { throw "Cannot remove $backup" }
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
$version = if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') { $Matches[1] } else { '0.5.5' }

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
