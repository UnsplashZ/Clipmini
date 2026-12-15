[CmdletBinding()]
param([switch]$KeepData)

$ErrorActionPreference = 'Stop'
$destination = Join-Path $env:LOCALAPPDATA 'Programs\Clipmini'
$data = Join-Path $env:LOCALAPPDATA 'Clipmini'

$installedExe = Join-Path $destination 'clipmini.exe'
Get-Process -Name clipmini -ErrorAction SilentlyContinue | Where-Object {
    $_.Path -eq $installedExe
} | ForEach-Object {
    if (-not $_.HasExited) {
        $_.Kill()
        if (-not $_.WaitForExit(5000)) { throw "Cannot stop $installedExe" }
    }
}

function Remove-Checked([string]$Path) {
    if (Test-Path -LiteralPath $Path) { Remove-Item -LiteralPath $Path -Recurse -Force }
    if (Test-Path -LiteralPath $Path) { throw "Cannot remove $Path" }
}

if (Test-Path -LiteralPath $destination) {
    $marker = Join-Path $destination '.clipmini-install-v1'
    if (((Get-Item -LiteralPath $destination -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        -not (Test-Path -LiteralPath $marker -PathType Leaf)) { throw "Cannot verify installation. Remove manually: $destination" }
    $manifest = [IO.File]::ReadAllLines($marker)
    foreach ($entry in Get-ChildItem -LiteralPath $destination -Force -Recurse) {
        if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Unexpected link: $entry" }
        if ($entry.FullName -eq $marker) { continue }
        $name = $entry.FullName.Substring($destination.Length + 1).Replace('\', '/')
        $prefix = if ($entry.PSIsContainer) { 'dir' } else { (Get-FileHash -LiteralPath $entry.FullName -Algorithm SHA256).Hash.ToLowerInvariant() }
        if ($manifest -cnotcontains "$prefix $name") { throw "Move unexpected files before uninstalling: $name" }
    }
    Set-Location $env:TEMP
    [Environment]::CurrentDirectory = $env:TEMP
    Remove-Checked $destination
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
