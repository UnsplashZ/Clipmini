[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Source,
    [Parameter(Mandatory)][string]$Stage
)

$ErrorActionPreference = 'Stop'
$windowsDir = Split-Path -Parent $PSScriptRoot
# Use the runtime allowlist from the exact locked build dependency.
$metadata = & cargo metadata --locked --offline --manifest-path (Join-Path $windowsDir 'Cargo.toml') --format-version 1 --filter-platform x86_64-pc-windows-msvc
if ($LASTEXITCODE -ne 0) { throw 'Cannot resolve the Windows runtime package' }
$setup = ($metadata | ConvertFrom-Json).packages | Where-Object { $_.name -eq 'windows-reactor-setup' }
$runtimeList = Join-Path (Split-Path -Parent $setup.manifest_path) 'assets\runtime.txt'
$allowed = @(Get-Content -LiteralPath $runtimeList) + @('clipmini.exe', 'Microsoft.Web.WebView2.Core.dll')
foreach ($item in Get-ChildItem -LiteralPath $Source -Force) {
    if ($item.Name -notin $allowed) { continue }
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Unexpected link: $item" }
    Copy-Item -LiteralPath $item.FullName -Destination $Stage -Recurse
}
foreach ($name in 'clipmini.exe', 'Microsoft.UI.Xaml.dll', 'Microsoft.WindowsAppRuntime.dll', 'Microsoft.Web.WebView2.Core.dll') {
    if (-not (Test-Path -LiteralPath (Join-Path $Stage $name) -PathType Leaf)) {
        throw "Incomplete self-contained build. Missing $name"
    }
}
Copy-Item -LiteralPath (Join-Path $windowsDir 'assets\Clipmini.ico') -Destination $Stage
