# Run with Windows PowerShell. All fixtures and removals stay inside the test directory.
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '..\uninstall.ps1')
. (Join-Path $PSScriptRoot 'stage.ps1') -Source . -Stage .
$root = Join-Path ([IO.Path]::GetTempPath()) ('clipmini-inventory-' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $root | Out-Null
function Assert-Rejected([scriptblock]$Operation, [string]$Reason = '.') {
    try { & $Operation } catch {
        if ($_.Exception.Message -notmatch $Reason) { throw }
        return
    }
    throw 'Expected the installation check to reject this directory.'
}

function Test-PathAndDataGuards([string]$Fixture) {
    # Substitute the OS boundary only. Real file handles target the temporary tree.
    function Get-KnownLocalAppData { $Fixture }
    function Get-ItemPropertyValue { $recovery.Path }
    function Remove-ItemProperty { $recovery.Cleared = $true }
    $dataDir = Join-Path $Fixture 'Clipmini'
    $recovery = @{ Path = $dataDir; Cleared = $false }
    $original = $env:LOCALAPPDATA
    try {
        $env:LOCALAPPDATA = Join-Path $Fixture 'redirected'
        Assert-Rejected { Get-LocalRoot } "LOCALAPPDATA"
        Assert-Rejected { Remove-ClipminiData }
        $env:LOCALAPPDATA = "$Fixture\.\"
        if ((Get-LocalRoot) -ne $Fixture) { throw 'Incorrect Known Folder' }
        Assert-SeparateDirectories "$Fixture\Clipmini-tools" $dataDir
        foreach ($unsafe in $Fixture, $dataDir, "$Fixture\other\..\CLIPMINI\bin") {
            Assert-Rejected { Assert-SeparateDirectories $unsafe $dataDir }
        }
        [IO.Directory]::CreateDirectory("$dataDir\updates") | Out-Null
        $link = Join-Path $Fixture 'link'
        New-Item -ItemType Junction -Path $link -Target $dataDir | Out-Null
        try {
            Assert-Rejected { Assert-SeparateDirectories "$link\missing\app" $dataDir }
            Assert-Rejected { Assert-SeparateDirectories "$Fixture\app" $link }
        } finally { [IO.Directory]::Delete($link) }

        $names = 'history.db','history.db-wal','history.db-shm','history.key','settings.json',
                 '.prune-pending','.recovery-pending','Clipmini.ico'
        foreach ($name in $names) { [IO.File]::WriteAllText("$dataDir\$name", $name) }
        foreach ($extraName in 'unknown.txt','.clipmini-install-v2','a.exe','x.dll','updates\extra') {
            $unexpected = Join-Path $dataDir $extraName
            [IO.File]::WriteAllText($unexpected, 'keep')
            Assert-Rejected { Remove-ClipminiData }
            if ((Test-Path -LiteralPath "$dataDir\.instance.lock") -or
                [IO.File]::ReadAllText($unexpected) -ne 'keep') { throw "Changed mixed folder: $extraName" }
            [IO.File]::Delete($unexpected)
        }

        $updates = "$dataDir\updates"
        [IO.Directory]::Delete($updates)
        [IO.Directory]::CreateDirectory("$Fixture\empty") | Out-Null
        New-Item -ItemType Junction -Path $updates -Target "$Fixture\empty" | Out-Null
        try { Assert-Rejected { Remove-ClipminiData } 'Unsafe data entry' }
        finally { [IO.Directory]::Delete($updates) }
        [IO.Directory]::Delete("$Fixture\empty")
        [IO.Directory]::CreateDirectory($updates) | Out-Null

        $names += '.instance.lock'
        [IO.File]::WriteAllText("$dataDir\.instance.lock", '.instance.lock')
        foreach ($locked in '.instance.lock', 'settings.json', 'history.db-wal') {
            $handle = [IO.File]::Open("$dataDir\$locked", 'Open', 'ReadWrite', 'None')
            try { Assert-Rejected { Remove-ClipminiData } }
            finally { $handle.Dispose() }
            foreach ($name in $names) {
                if ([IO.File]::ReadAllText("$dataDir\$name") -ne $name) { throw "Partial removal: $name" }
            }
        }
        $settings = Get-Item -LiteralPath "$dataDir\settings.json"
        $settings.IsReadOnly = $true
        try { Assert-Rejected { Remove-ClipminiData } }
        finally { $settings.IsReadOnly = $false }
        if ($recovery.Cleared -or ![IO.Directory]::Exists("$dataDir\updates")) { throw 'Partial cleanup' }
        foreach ($name in $names) {
            if ([IO.File]::ReadAllText("$dataDir\$name") -ne $name) { throw "Changed $name" }
        }
        Remove-ClipminiData
        if ((Test-Path -LiteralPath $dataDir) -or !$recovery.Cleared) { throw 'Incomplete cleanup' }
        $recovery.Cleared = $false
        $recovery.Path = Join-Path $Fixture 'elsewhere'
        [IO.Directory]::CreateDirectory($dataDir) | Out-Null
        Remove-ClipminiData
        if ($recovery.Cleared -or (Test-Path -LiteralPath $dataDir)) { throw 'Wrong recovery path handling' }
    } finally { $env:LOCALAPPDATA = $original }
}

function Test-SessionGuard([string]$Fixture) {
    $target = Join-Path $Fixture 'clipmini.exe'
    $session = [Diagnostics.Process]::GetCurrentProcess().SessionId
    $current = [pscustomobject]@{ Path=$target; SessionId=$session; HasExited=$false; Killed=$false }
    $current | Add-Member ScriptMethod Kill { $this.Killed = $true }
    $current | Add-Member ScriptMethod WaitForExit { $true }
    $remote = [pscustomobject]@{ Id=42; Path="$Fixture\portable\clipmini.exe"; SessionId=$session+1; HasExited=$false }
    function Get-Process { $current; $remote }
    function Get-CimInstance { $remote }
    function Invoke-CimMethod { @{ Sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value } }
    Assert-Rejected { Stop-InstalledClipmini $target } 'Windows session'
    function Invoke-CimMethod { @{ Sid = 'S-1-5-19' } }
    $remote.Path = $target
    Assert-Rejected { Stop-InstalledClipmini $target } 'Windows session'
    if ($current.Killed) { throw 'Stopped a process before checking all sessions' }
    $remote.HasExited = $true
    Stop-InstalledClipmini $target
    if (!$current.Killed) { throw 'Did not stop matching local process' }
    $current.Killed = $false
    $elevated = [pscustomobject]@{ Id=99; Path=$null; SessionId=$session; HasExited=$false }
    function Get-Process { $current; $elevated }
    Assert-Rejected { Stop-InstalledClipmini $target } 'elevated'
    if ($current.Killed) { throw 'Stopped a process before checking elevated same-session process' }
    $elevated.HasExited = $true
    Stop-InstalledClipmini $target
    if (!$current.Killed) { throw 'Did not stop matching local process after exited null-path entry' }
}

# Minimal PE image containing a single import descriptor followed by a null descriptor.
function Write-TestPe([string]$Path, [int]$Magic, [string]$Import) {
    $bytes = [byte[]]::new(1024)
    $optional = 0x98
    $directory = if ($Magic -eq 0x10b) { 96 } else { 112 }
    $section = $optional + $directory + 128
    $values = @{
        0 = 0x5a4d; 0x3c = 0x80; 0x80 = 0x4550; 0x86 = 1; 0x94 = $directory + 128
        $optional = $Magic; ($optional + $directory - 4) = 16
        ($optional + $directory + 8) = 0x1000; ($optional + $directory + 12) = 40
        ($section + 12) = 0x1000; ($section + 16) = 512; ($section + 20) = 512
        0x20c = 0x1040
    }
    foreach ($offset in $values.Keys) { [BitConverter]::GetBytes([int]$values[$offset]).CopyTo($bytes, $offset) }
    [Text.Encoding]::ASCII.GetBytes($Import).CopyTo($bytes, 0x240)
    [IO.File]::WriteAllBytes($Path, $bytes)
}

function Test-Imports([string]$Fixture) {
    $main = Join-Path $Fixture 'clipmini.exe'
    $dll = Join-Path $Fixture 'lib\test.dll'
    [IO.Directory]::CreateDirectory("$Fixture\lib") | Out-Null
    Write-TestPe $main 0x20b 'kernel32.dll'
    Write-TestPe $dll 0x10b 'MSVCP140.dll'
    Assert-Rejected { Assert-PackageImports $Fixture } 'test.dll imports MSVCP140.dll'
    Write-TestPe "$Fixture\msvcp140.dll" 0x20b 'kernel32.dll'
    Assert-PackageImports $Fixture
    foreach ($dependency in 'MSVCP140','vcruntime140_1','CONCRT140','vcomp140','VCCORLIB140') {
        Write-TestPe $main 0x20b "$dependency.dll"
        Assert-Rejected { Assert-PackageImports $Fixture } "clipmini.exe imports $dependency.dll"
    }
    [IO.File]::WriteAllText($main, 'invalid')
    Assert-Rejected { Assert-PackageImports $Fixture }
}

function Test-InnoUpgrade([string]$Fixture) {
    $iscc = @(
        (Get-Command iscc.exe -ErrorAction SilentlyContinue).Source
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
    ) | Where-Object { $_ -and [IO.File]::Exists($_) } | Select-Object -First 1
    if (!$iscc) { Write-Warning 'Skipping Inno upgrade test (ISCC.exe unavailable)'; return }

    $stage = "$Fixture\stage"
    $stage2 = "$Fixture\stage2"
    $app = "$Fixture\app"
    [IO.Directory]::CreateDirectory("$stage\olddir") | Out-Null
    [IO.File]::WriteAllText("$stage\clipmini.exe", 'fixture')
    [IO.File]::WriteAllText("$stage\obsolete.txt", 'old-file')
    [IO.File]::WriteAllText("$stage\olddir\nested.txt", 'old-nested')
    $list = "$Fixture\clipmini-package.txt"
    [IO.File]::WriteAllLines($list, [string[]]@(Get-Inventory $stage))

    [IO.Directory]::CreateDirectory($stage2) | Out-Null
    [IO.File]::WriteAllText("$stage2\clipmini.exe", 'fixture-v2')
    [IO.Directory]::CreateDirectory("$Fixture\v2") | Out-Null
    $list2 = "$Fixture\v2\clipmini-package.txt"
    [IO.File]::WriteAllLines($list2, [string[]]@(Get-Inventory $stage2))

    # Use a unique uninstall registration and omit shortcuts and sign-in entries.
    $iss = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'clipmini.iss'))
    $id = [guid]::NewGuid().ToString()
    $iss = $iss.Replace('8D7E4E5A-3B4C-4F1D-9A2E-7C6B5D4E3F2A', $id)
    $iss = $iss.Replace('[Setup]', "[Setup]`r`nSourceDir=$PSScriptRoot")
    $iss = $iss.Substring(0, $iss.IndexOf('[Icons]')) + $iss.Substring($iss.IndexOf('[UninstallDelete]'))
    [IO.File]::WriteAllText("$Fixture\test.iss", $iss, [Text.Encoding]::UTF8)
    & $iscc /Q /Fsetup "/O$Fixture" "/DMyStageDir=$stage" "/DMyPackageList=$list" "$Fixture\test.iss"
    if ($LASTEXITCODE) { throw 'Inno test compilation failed' }
    & $iscc /Q /Fsetup2 "/O$Fixture" "/DMyStageDir=$stage2" "/DMyPackageList=$list2" "$Fixture\test.iss"
    if ($LASTEXITCODE) { throw 'Inno test v2 compilation failed' }

    $silent = '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART'
    $legacy = "$app\.clipmini-install-v1"
    $marker = "$app\.clipmini-install-v2"
    try {
        foreach ($step in 'install', 'upgrade v1', 'upgrade v2') {
            $run = Start-Process "$Fixture\setup.exe" "$silent /DIR=`"$app`"" -WindowStyle Hidden -Wait -PassThru
            if ($run.ExitCode -or [IO.File]::Exists($legacy) -or ![IO.File]::Exists($marker)) {
                throw "Inno $step failed (exit $($run.ExitCode))"
            }
            # Both generations inventory the same package and generated uninstaller.
            if ($step -eq 'install') { [IO.File]::Move($marker, $legacy) }
        }
        # Upgrade to a release that removes obsolete.txt and olddir\nested.txt.
        $run = Start-Process "$Fixture\setup2.exe" "$silent /DIR=`"$app`"" -WindowStyle Hidden -Wait -PassThru
        if ($run.ExitCode -or [IO.File]::Exists("$app\obsolete.txt") -or (Test-Path -LiteralPath "$app\olddir") -or ![IO.File]::Exists($marker)) {
            throw "Inno upgrade removing obsolete files failed (exit $($run.ExitCode))"
        }
        # Simulate a ZIP update adding a file and subdirectory tracked in .clipmini-install-v2
        # but absent from unins000.dat. Uninstall must remove both and the app directory.
        [IO.Directory]::CreateDirectory("$app\zip-added") | Out-Null
        [IO.File]::WriteAllText("$app\zip-added\extra.dll", 'zip-added')
        $updatedInventory = [string[]]@(Get-Inventory $app)
        [IO.File]::WriteAllLines($marker, $updatedInventory, [Text.UTF8Encoding]::new($false))
        $run = Start-Process "$app\unins000.exe" $silent -WindowStyle Hidden -Wait -PassThru
        if ($run.ExitCode -or (Test-Path -LiteralPath $app)) { throw 'Inno uninstall failed' }
    } finally {
        $key = "Software\Microsoft\Windows\CurrentVersion\Uninstall\{$id}}_is1"
        [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKey($key, $false)
    }
}

function Test-TrustedScript {
    $iss = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'clipmini.iss'))
    if ($iss -notmatch '(?m)^AppId=(\{\{[^\r\n]+)') { throw 'Cannot locate AppId' }
    $keyName = $Matches[1].Replace('{{', '{') + '_is1'
    if ($keyName -cne '{8D7E4E5A-3B4C-4F1D-9A2E-7C6B5D4E3F2A}}_is1' -or
        !$iss.Contains("InnoKey = UninstallBase + '$keyName'") -or !$iss.Contains("Protection = 'UninstallerProtected'")) {
        throw 'Uninstaller registration differs from the updater contract'
    }
    $script = [IO.File]::ReadAllText((Join-Path $PSScriptRoot '..\uninstall.ps1')).Replace("`r`n", "`n")
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        foreach ($eol in "`n", "`r`n") {
            $bytes = [Text.Encoding]::UTF8.GetBytes($script.Replace("`n", $eol))
            $digest = [BitConverter]::ToString($sha.ComputeHash($bytes)).Replace('-', '').ToLowerInvariant()
            if (!$iss.Contains($digest)) { throw "Missing trusted uninstall.ps1 digest: $digest" }
        }
    } finally { $sha.Dispose() }
}

try {
    Test-PathAndDataGuards $root
    Test-SessionGuard $root
    Test-Imports (Join-Path $root 'pe')
    Remove-Item -LiteralPath (Join-Path $root 'pe') -Recurse -Force
    Test-TrustedScript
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
    Test-InnoUpgrade $root
} finally {
    if (Test-Path -LiteralPath $root) { Remove-Item -LiteralPath $root -Force -Recurse }
}
