[CmdletBinding()]
param([switch]$KeepData)

$ErrorActionPreference = 'Stop'
function Get-Inventory([string]$Root, [string]$Relative = '') {
    $directory = if ($Relative) { Join-Path $Root $Relative } else { $Root }
    $item = Get-Item -LiteralPath $directory -Force
    if (-not $item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Choose a dedicated directory instead of a link: $directory"
    }
    foreach ($entry in Get-ChildItem -LiteralPath $directory -Force) {
        if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Unexpected link: $entry" }
        $name = if ($Relative) { "$Relative/$($entry.Name)" } else { $entry.Name }
        if ($entry.PSIsContainer) {
            "dir $name"
            Get-Inventory $Root $name
        } elseif ($name -cnotin @('.clipmini-install-v1', '.clipmini-install-v2')) {
            $digest = (Get-FileHash -LiteralPath $entry.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
            "$digest $name"
        }
    }
}

function Assert-InstallDirectory([string]$Root, [string[]]$PackagePaths, [switch]$PassThru) {
    $errorText = "Cannot verify ownership. Keep this folder and move it aside manually: $Root"
    $inventory = @(Get-Inventory $Root)
    $marker = Join-Path $Root '.clipmini-install-v2'
    $legacy = Join-Path $Root '.clipmini-install-v1'
    if (Test-Path -LiteralPath $legacy) {
        if (-not $PackagePaths -or (Test-Path -LiteralPath $marker)) { throw $errorText }
        foreach ($line in $inventory) {
            if (($line -split ' ', 2)[1] -cnotin $PackagePaths) { throw $errorText }
        }
        $marker = $legacy
    } elseif ($PackagePaths -and !$inventory.Count -and !(Test-Path -LiteralPath $marker)) {
        return
    }
    if (-not (Test-Path -LiteralPath $marker -PathType Leaf) -or
        -not ($inventory -cmatch '^[0-9a-f]{64} clipmini\.exe$') -or
        -not ($inventory -cmatch '^[0-9a-f]{64} uninstall\.ps1$')) { throw $errorText }
    $expected = [IO.File]::ReadAllLines($marker)
    if (Compare-Object $expected $inventory -CaseSensitive) { throw $errorText }
    if ($PassThru) { $inventory }
}

function Remove-Installation([string]$Root, [string[]]$PackagePaths) {
    # Remove only checked paths. A concurrent addition keeps its parent directory alive.
    $entries = @(Assert-InstallDirectory $Root $PackagePaths -PassThru)
    [array]::Reverse($entries)
    foreach ($line in $entries) {
        $kind, $name = $line -split ' ', 2
        $path = Join-Path $Root $name
        if ($kind -eq 'dir') { [IO.Directory]::Delete($path) }
        else { [IO.File]::Delete($path) }
    }
    foreach ($marker in '.clipmini-install-v1', '.clipmini-install-v2') {
        [IO.File]::Delete((Join-Path $Root $marker))
    }
    [IO.Directory]::Delete($Root)
}

function Remove-Checked([string]$Path) {
    if (Test-Path -LiteralPath $Path) { Remove-Item -LiteralPath $Path -Recurse -Force }
    if (Test-Path -LiteralPath $Path) { throw "Cannot remove $Path" }
}

if ($MyInvocation.InvocationName -eq '.') { return }

$destination = Join-Path $env:LOCALAPPDATA 'Programs\Clipmini'
$data = Join-Path $env:LOCALAPPDATA 'Clipmini'

if (Test-Path -LiteralPath $destination) { Assert-InstallDirectory $destination }
$installedExe = Join-Path $destination 'clipmini.exe'
Get-Process -Name clipmini -ErrorAction SilentlyContinue | Where-Object {
    $_.Path -eq $installedExe
} | ForEach-Object {
    if (-not $_.HasExited) {
        $_.Kill()
        if (-not $_.WaitForExit(5000)) { throw "Cannot stop $installedExe" }
    }
}

if (Test-Path -LiteralPath $destination) {
    Set-Location $env:TEMP
    [Environment]::CurrentDirectory = $env:TEMP
    Remove-Installation $destination
}
if (-not $KeepData) { Remove-Checked $data }
Remove-Checked (Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Clipmini.lnk')
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
if ((Test-Path $runKey) -and ((Get-Item $runKey).Property -contains 'Clipmini')) {
    Remove-ItemProperty -Path $runKey -Name 'Clipmini' -Force
    if ((Get-Item $runKey).Property -contains 'Clipmini') { throw 'Cannot clear startup entry' }
}
Remove-Checked 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Clipmini'
'Clipmini was removed.'
