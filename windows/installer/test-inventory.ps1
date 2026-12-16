# Run with Windows PowerShell. All fixtures and removals stay inside the test directory.
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '..\uninstall.ps1')
$root = Join-Path ([IO.Path]::GetTempPath()) ('clipmini-inventory-' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $root | Out-Null
function Assert-Rejected([scriptblock]$Operation) {
    try { & $Operation } catch { return }
    throw 'Expected the installation check to reject this directory.'
}

try {
    $newFiles = @('clipmini.exe', 'Clipmini.ico', 'uninstall.ps1', 'en-US', 'en-US/resources.pri')
    Assert-InstallDirectory $root $newFiles
    New-Item -ItemType Directory -Path (Join-Path $root 'en-US') | Out-Null
    foreach ($name in $newFiles) {
        if ($name -ne 'en-US') { [IO.File]::WriteAllText((Join-Path $root $name), $name) }
    }
    $legacy = Join-Path $root '.clipmini-install-v1'
    $marker = Join-Path $root '.clipmini-install-v2'
    $extra = Join-Path $root 'personal.txt'
    Assert-Rejected { Assert-InstallDirectory $root $newFiles }
    [IO.File]::WriteAllLines($legacy, [string[]]@(Get-Inventory $root))
    Assert-InstallDirectory $root $newFiles
    Assert-Rejected { Assert-InstallDirectory $root }
    [IO.File]::WriteAllText($extra, 'keep')
    [IO.File]::WriteAllLines($legacy, [string[]]@(Get-Inventory $root))
    Assert-Rejected { Assert-InstallDirectory $root $newFiles }
    Assert-Rejected { Remove-Installation $root }
    if ([IO.File]::ReadAllText($extra) -ne 'keep') { throw 'Lost legacy data' }
    Remove-Item -LiteralPath $extra, $legacy
    [IO.File]::WriteAllLines($marker, [string[]]@(Get-Inventory $root))
    Assert-InstallDirectory $root $newFiles
    [IO.File]::WriteAllText($extra, 'keep')
    Assert-Rejected { Remove-Installation $root }
    Remove-Item -LiteralPath $extra
    [IO.File]::WriteAllText((Join-Path $root 'clipmini.exe'), 'different')
    Assert-Rejected { Assert-InstallDirectory $root $newFiles }
    [IO.File]::WriteAllText((Join-Path $root 'clipmini.exe'), 'clipmini.exe')
    Remove-Installation $root
    if (Test-Path -LiteralPath $root) { throw 'Installation directory still exists' }
} finally {
    if (Test-Path -LiteralPath $root) { Remove-Item -LiteralPath $root -Force -Recurse }
}
