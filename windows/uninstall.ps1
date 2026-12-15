[CmdletBinding()]
param([switch]$KeepData)

$ErrorActionPreference = 'Stop'
$destination = Join-Path $env:LOCALAPPDATA 'Programs\Clipmini'
$data = Join-Path $env:LOCALAPPDATA 'Clipmini'

Get-Process clipmini -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 350

Remove-Item 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Clipmini' -Recurse -Force -ErrorAction SilentlyContinue
Remove-ItemProperty -Path 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name 'Clipmini' -Force -ErrorAction SilentlyContinue
Remove-Item (Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Clipmini.lnk') -Force -ErrorAction SilentlyContinue
if ((Get-Location).Path.StartsWith($destination, [System.StringComparison]::OrdinalIgnoreCase)) {
    Set-Location $env:TEMP
}
Remove-Item $destination -Recurse -Force -ErrorAction SilentlyContinue
if (-not $KeepData) {
    Remove-Item $data -Recurse -Force -ErrorAction SilentlyContinue
}
'Clipmini was removed.'
