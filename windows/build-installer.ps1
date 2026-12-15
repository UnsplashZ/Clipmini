[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [string]$OutputDir
)

$ErrorActionPreference = 'Stop'

$windowsDir = $PSScriptRoot
$cargoToml = Get-Content (Join-Path $windowsDir 'Cargo.toml') -Raw
if ($cargoToml -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
    throw 'Cannot determine version from windows/Cargo.toml'
}
$version = $Matches[1]

if (-not $SkipBuild) {
    Push-Location $windowsDir
    try {
        & cargo build --release --locked
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release --locked failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

$source = Join-Path $windowsDir 'target\release'
$exe = Join-Path $source 'clipmini.exe'
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
    throw "Missing release executable: $exe"
}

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

if (-not $OutputDir) {
    $OutputDir = Join-Path $windowsDir 'dist'
}
New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
$OutputDir = (Resolve-Path -LiteralPath $OutputDir).Path

$stage = Join-Path $env:TEMP ('clipmini-installer-stage-' + [guid]::NewGuid())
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
    Copy-Item -LiteralPath (Join-Path $windowsDir 'assets\Clipmini.ico') -Destination $stage -Force

    if (-not (Test-Path -LiteralPath (Join-Path $stage 'clipmini.exe') -PathType Leaf)) {
        throw 'Staged directory is missing clipmini.exe'
    }

    $iss = Join-Path $windowsDir 'installer\clipmini.iss'
    & $iscc "/DMyAppVersion=$version" "/DMyStageDir=$stage" "/DMyOutputDir=$OutputDir" $iss
    if ($LASTEXITCODE -ne 0) {
        throw "ISCC.exe failed with exit code $LASTEXITCODE"
    }

    $setupExe = Join-Path $OutputDir "Clipmini-$version-windows-x64-setup.exe"
    if (-not (Test-Path -LiteralPath $setupExe -PathType Leaf)) {
        throw "Expected installer output missing: $setupExe"
    }
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $setupExe).Hash.ToLowerInvariant()
    Write-Output "$hash  $setupExe"
} finally {
    if (Test-Path -LiteralPath $stage) {
        Remove-Item -LiteralPath $stage -Recurse -Force
    }
}
