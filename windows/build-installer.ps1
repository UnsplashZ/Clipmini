[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [switch]$Release,
    [string]$OutputDir
)

$ErrorActionPreference = 'Stop'

$windowsDir = $PSScriptRoot
$cargoToml = Get-Content (Join-Path $windowsDir 'Cargo.toml') -Raw
if ($cargoToml -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
    throw 'Cannot determine version from windows/Cargo.toml'
}
$version = $Matches[1]

. (Join-Path $windowsDir 'uninstall.ps1')
function Get-ReleaseRevision {
    $revision = & git -C $windowsDir rev-parse HEAD
    if ($LASTEXITCODE -ne 0 -or $revision -cnotmatch '^[a-f0-9]{40}$') { throw 'Cannot resolve HEAD' }
    $changes = & git --no-optional-locks -C $windowsDir status --porcelain --untracked-files=all
    if ($LASTEXITCODE -ne 0 -or $changes) { throw 'Release requires a clean checkout' }
    return $revision
}

if ($Release -and $SkipBuild) { throw 'A release requires a fresh build' }
$revision = if ($Release) { Get-ReleaseRevision } else { 'unverified' }

$isccCandidates = @(
    (Get-Command iscc -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source),
    (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
    'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
    'C:\Program Files\Inno Setup 6\ISCC.exe'
) | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) }

$iscc = $isccCandidates | Select-Object -First 1
if (-not $iscc) {
    throw 'Inno Setup 6 (ISCC.exe) not found. Install via: winget install -e --id JRSoftware.InnoSetup'
}

# ISCC.exe has a 0.0.0.0 file version. Ask the compiler engine itself,
# disabling output so the probe never creates an installer.
$probe = @'
[Setup]
AppName=Clipmini
AppVersion=1
CreateAppDir=no
Uninstallable=no
'@
$banner = ($probe | & $iscc /O- "/Fclipmini-probe-$([guid]::NewGuid())" - | Out-String)
if ($LASTEXITCODE -ne 0 -or $banner -notmatch 'Compiler engine version:\s+Inno Setup (\d+\.\d+\.\d+)' -or
    [version]$Matches[1] -lt [version]'6.7.3') {
    throw "Inno Setup 6.7.3 or newer is required. Check $iscc"
}

if (-not $OutputDir) {
    $OutputDir = Join-Path $windowsDir 'dist'
}
New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
$OutputDir = (Resolve-Path -LiteralPath $OutputDir).Path

$work = Join-Path $env:TEMP ('clipmini-installer-' + [guid]::NewGuid())
$stage = Join-Path $work 'app'
New-Item -ItemType Directory -Path $stage -Force | Out-Null
$utf8 = [Text.UTF8Encoding]::new($false)
try {
    $source = Join-Path $windowsDir 'target\release'
    if (-not $SkipBuild) {
        $buildArgs = @('build', '--release', '--locked', '--manifest-path', (Join-Path $windowsDir 'Cargo.toml'))
        if ($Release) {
            $buildArgs += @('--target', 'x86_64-pc-windows-msvc', '--target-dir', (Join-Path $work 'target'))
            $source = Join-Path $work 'target\x86_64-pc-windows-msvc\release'
        }
        & cargo @buildArgs
        if ($LASTEXITCODE -ne 0) { throw "Cargo build failed with exit code $LASTEXITCODE" }
    }
    & (Join-Path $windowsDir 'installer\stage.ps1') -Source $source -Stage $stage
    $files = [string[]]@(Get-Inventory $stage)
    $package = @{ revision = $revision; version = $version; files = $files }
    [IO.File]::WriteAllText((Join-Path $stage 'Clipmini-build.json'), ($package | ConvertTo-Json -Compress), $utf8)
    $inventory = [string[]]@(Get-Inventory $stage)
    $list = Join-Path $work 'clipmini-package.txt'
    [IO.File]::WriteAllLines($list, $inventory, [Text.UTF8Encoding]::new($true))

    $base = "Clipmini-$version-windows-x64"
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [IO.Compression.ZipFile]::Open((Join-Path $work "$base.zip"), 'Create')
    try {
        foreach ($line in $inventory) {
            $kind, $name = $line -split ' ', 2
            if ($kind -eq 'dir') { $null = $archive.CreateEntry("$name/") }
            else { $null = [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, (Join-Path $stage $name), $name) }
        }
    } finally {
        $archive.Dispose()
    }

    $iss = Join-Path $windowsDir 'installer\clipmini.iss'
    & $iscc "/DMyAppVersion=$version" "/DMyStageDir=$stage" "/DMyOutputDir=$work" "/DMyPackageList=$list" $iss
    if ($LASTEXITCODE -ne 0) { throw "ISCC.exe failed with exit code $LASTEXITCODE" }
    if (Compare-Object $inventory @(Get-Inventory $stage) -CaseSensitive) { throw 'Staged files changed during packaging' }
    if ($Release -and (Get-ReleaseRevision) -ne $revision) { throw 'Source revision changed during packaging' }

    $artifacts = foreach ($name in "$base.zip", "$base-setup.exe") {
        $path = Join-Path $work $name
        $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $path).Hash.ToLowerInvariant()
        @{ name = $name; size = (Get-Item -LiteralPath $path).Length; sha256 = $hash }
    }
    $receipt = @{ version = $version; revision = $revision; artifacts = $artifacts }
    [IO.File]::WriteAllText((Join-Path $work 'windows.json'), ($receipt | ConvertTo-Json -Depth 4), $utf8)
    foreach ($item in $artifacts) {
        Copy-Item -LiteralPath (Join-Path $work $item.name) -Destination $OutputDir -Force
        Write-Output "$($item.sha256)  $($item.name)"
    }
    Copy-Item -LiteralPath (Join-Path $work 'windows.json') -Destination $OutputDir -Force
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
