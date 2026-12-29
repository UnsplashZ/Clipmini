[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Source,
    [Parameter(Mandatory)][string]$Stage
)

$ErrorActionPreference = 'Stop'
# Map an RVA only to bytes backed by the file, never a section's zero-filled tail.
function Get-PeOffset($Sections, [long]$Rva, [int]$Size) {
    foreach ($section in $Sections) {
        $delta = $Rva - $section.Address
        if ($delta -ge 0 -and $delta + $Size -le $section.Size) {
            return $section.Offset + $delta
        }
    }
    throw "Invalid PE RVA $Rva"
}

function Get-PeImports([string]$Path) {
    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Path))
    try {
        $stream = $reader.BaseStream
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw 'Missing DOS header' }
        $stream.Position = 0x3c
        $stream.Position = $reader.ReadUInt32()
        if ($reader.ReadUInt32() -ne 0x4550) { throw 'Missing PE signature' }
        $stream.Position += 2
        $count = $reader.ReadUInt16()
        $stream.Position += 12
        $optionalSize = $reader.ReadUInt16()
        $optional = $stream.Position + 2
        $stream.Position = $optional
        $directories = switch ($reader.ReadUInt16()) {
            0x10b { 96 }   # PE32
            0x20b { 112 }  # PE32+
            default { throw 'Invalid optional header' }
        }
        if ($optionalSize -lt $directories -or !$count -or $count -gt 96) { throw 'Invalid PE headers' }
        $stream.Position = $optional + $directories - 4
        if ($reader.ReadUInt32() -lt 2) { return }
        if ($optionalSize -lt $directories + 16) { throw 'Truncated import directory' }
        $stream.Position += 8
        $imports = $reader.ReadUInt32()
        $size = $reader.ReadUInt32()
        if (!$imports -and !$size) { return }

        $sections = for ($i = 0; $i -lt $count; $i++) {
            $stream.Position = $optional + $optionalSize + 40 * $i + 12
            [pscustomobject]@{
                Address = [long]$reader.ReadUInt32()
                Size = [long]$reader.ReadUInt32()
                Offset = [long]$reader.ReadUInt32()
            }
        }
        for ($i = 0; $i + 20 -le $size; $i += 20) {
            $stream.Position = Get-PeOffset $sections ($imports + $i) 20
            $fields = $reader.ReadUInt32() -bor $reader.ReadUInt32() -bor $reader.ReadUInt32()
            $name = $reader.ReadUInt32()
            $fields = $fields -bor $reader.ReadUInt32()
            if (!$name -and !$fields) { return }
            $stream.Position = Get-PeOffset $sections $name 1
            $bytes = $reader.ReadBytes(260)
            $end = [array]::IndexOf($bytes, [byte]0)
            if ($end -le 0) { throw 'Invalid DLL name' }
            [Text.Encoding]::ASCII.GetString($bytes, 0, $end)
        }
        throw 'Unterminated import table'
    } catch {
        throw "Cannot inspect $Path - $_"
    } finally {
        $reader.Dispose()
    }
}

function Assert-PackageImports([string]$Root) {
    $main = Join-Path $Root 'clipmini.exe'
    $dlls = @(Get-ChildItem -LiteralPath $Root -Filter '*.dll' -File -Force -Recurse)
    foreach ($path in @($main) + @($dlls.FullName)) {
        if (!$path) { continue }
        foreach ($import in Get-PeImports $path) {
            if ($import -match '^(VCRUNTIME|MSVCP|CONCRT|VCOMP|VCCORLIB)' -and
                ($path -eq $main -or !(Test-Path -LiteralPath (Join-Path $Root $import) -PathType Leaf))) {
                throw "Disallowed VC runtime dependency: $path imports $import"
            }
        }
    }
}

if ($MyInvocation.InvocationName -eq '.') { return }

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
Copy-Item -LiteralPath (Join-Path (Split-Path -Parent $windowsDir) 'LICENSE') -Destination $Stage
Assert-PackageImports $Stage
