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

# Keep the installed script self-contained. Both PowerShell entry points use
# the same path checks, process selection and Win32 delete-handle semantics.
function Initialize-ClipminiNative {
    if ('ClipminiFiles' -as [type]) { return }
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

public static class ClipminiFiles {
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern uint GetFinalPathNameByHandle(SafeFileHandle file, StringBuilder result, int length, uint flags);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern SafeFileHandle CreateFile(string path, uint access, uint share, IntPtr sa,
                                            uint disposition, uint flags, IntPtr templateFile);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool SetFileInformationByHandle(SafeFileHandle file, int infoClass,
                                                   ref int delete, int length);

    public static string PhysicalDirectory(string path) {
        // Normalize drive aliases and short names even when a child does not exist yet.
        using (var dir = CreateFile(path, 0, 7, IntPtr.Zero, 3, 0x02200000, IntPtr.Zero)) {
            if (dir.IsInvalid) throw new Win32Exception();
            var result = new StringBuilder(32768);
            uint length = GetFinalPathNameByHandle(dir, result, result.Capacity, 0);
            if (length == 0 || length >= result.Capacity) throw new Win32Exception();
            if (length < 7 || result[5] != ':') throw new ArgumentException("Expected a local directory");
            return result.ToString(4, (int)length - 4);
        }
    }

    public static SafeFileHandle OpenForDelete(string path, bool instanceLock, out bool created) {
        // DELETE, no sharing, OPEN_ALWAYS only for the lock. Never follow a link.
        var file = CreateFile(path, 0x10000, 0, IntPtr.Zero, instanceLock ? 4u : 3u,
                              0x02200000, IntPtr.Zero); // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
        int error = Marshal.GetLastWin32Error();
        if (file.IsInvalid) throw new Win32Exception(error, "Cannot reserve " + path);
        created = instanceLock && error != 183; // ERROR_ALREADY_EXISTS
        return file;
    }

    public static void Delete(SafeFileHandle file) {
        int delete = 1;
        if (!SetFileInformationByHandle(file, 4, ref delete, sizeof(int))) // FileDispositionInfo
            throw new Win32Exception();
    }
}
'@
}

function Get-SafeDirectory([string]$Path) {
    if ($Path -notmatch '^[A-Za-z]:[\\/]' -or $Path.Substring(2).Contains(':')) {
        throw "Expected an absolute local path: $Path"
    }
    Initialize-ClipminiNative
    $full = [IO.Path]::GetFullPath($Path)
    $current = [IO.Path]::GetPathRoot($full)
    $parts = $full.Substring($current.Length).Split('\', [StringSplitOptions]::RemoveEmptyEntries)
    $current = [ClipminiFiles]::PhysicalDirectory($current)
    foreach ($part in $parts) {
        if ($part.EndsWith('.') -or $part.EndsWith(' ')) { throw "Ambiguous path: $Path" }
        $current = [IO.Path]::Combine($current, $part)
        try { $attributes = [IO.File]::GetAttributes($current) }
        catch [IO.FileNotFoundException], [IO.DirectoryNotFoundException] { continue }
        if (($attributes -band [IO.FileAttributes]::ReparsePoint) -or
            !($attributes -band [IO.FileAttributes]::Directory)) { throw "Unsafe directory: $current" }
        $current = [ClipminiFiles]::PhysicalDirectory($current)
    }
    return $current
}

function Get-KnownLocalAppData {
    [Environment]::GetFolderPath('LocalApplicationData')
}

function Get-LocalRoot {
    $known = Get-SafeDirectory (Get-KnownLocalAppData)
    if ($env:LOCALAPPDATA -and !(Get-SafeDirectory $env:LOCALAPPDATA).Equals($known, [StringComparison]::OrdinalIgnoreCase)) {
        throw "LOCALAPPDATA differs from the Windows Known Folder: $known"
    }
    return $known
}

function Assert-SeparateDirectories([string]$Installation, [string]$Data) {
    $appPath = (Get-SafeDirectory $Installation).TrimEnd('\') + '\'
    $dataPath = (Get-SafeDirectory $Data).TrimEnd('\') + '\'
    if ($appPath.StartsWith($dataPath, [StringComparison]::OrdinalIgnoreCase) -or
        $dataPath.StartsWith($appPath, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Installation and data folders must be separate: $appPath and $dataPath"
    }
}

function Stop-InstalledClipmini([string]$InstalledExe) {
    $session = [Diagnostics.Process]::GetCurrentProcess().SessionId
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    # Finish the entire cross-session check before touching any local instance.
    $local = foreach ($process in Get-Process -Name clipmini -ErrorAction SilentlyContinue) {
        if ($process.HasExited) { continue }
        if ($process.SessionId -ne $session) {
            $instance = Get-CimInstance Win32_Process -Filter "ProcessId=$($process.Id)"
            if (!$instance) {
                if ($process.HasExited) { continue }
                throw "Cannot verify Clipmini process $($process.Id)"
            }
            $owner = Invoke-CimMethod -InputObject $instance -MethodName GetOwnerSid
            if (!$owner.Sid -or $owner.Sid -eq $sid -or $process.Path -eq $InstalledExe) {
                throw "Close Clipmini in Windows session $($process.SessionId) before continuing."
            }
        } elseif ($null -eq $process.Path) {
            if ($process.HasExited) { continue }
            throw "Close running or elevated Clipmini (PID $($process.Id)) before continuing."
        } elseif ($process.Path -eq $InstalledExe) {
            $process
        }
    }
    foreach ($process in $local) {
        if (!$process.HasExited) {
            $process.Kill()
            if (!$process.WaitForExit(5000)) { throw "Cannot stop $InstalledExe" }
        }
    }
}

function Remove-ClipminiData {
    $data = Get-SafeDirectory (Join-Path (Get-LocalRoot) 'Clipmini')
    if (![IO.Directory]::Exists($data)) { return }
    $allowed = @('history.db', 'history.db-wal', 'history.db-shm', 'history.key',
                 'settings.json', '.recovery-pending', '.prune-pending', 'Clipmini.ico')
    $lockPath = Join-Path $data '.instance.lock'
    $created = $false
    $lock = [ClipminiFiles]::OpenForDelete($lockPath, $true, [ref]$created)
    $files = [Collections.Generic.List[Microsoft.Win32.SafeHandles.SafeFileHandle]]::new()
    try {
        $unused = $false
        foreach ($entry in Get-ChildItem -LiteralPath $data -Force) {
            if ($entry.Attributes -band ([IO.FileAttributes]::ReparsePoint -bor [IO.FileAttributes]::ReadOnly)) {
                throw "Unsafe data entry: $entry"
            }
            if ($entry.PSIsContainer) {
                if ($entry.Name -cne 'updates' -or [IO.Directory]::GetFileSystemEntries($entry.FullName).Length) {
                    throw "Unexpected data directory: $entry"
                }
            } elseif ($entry.Name -ceq '.instance.lock') {
                continue
            } elseif ($entry.Name -cnotin $allowed) {
                throw "Unexpected data file: $entry"
            }
            $files.Add([ClipminiFiles]::OpenForDelete($entry.FullName, $false, [ref]$unused))
        }
        # All handles are reserved before deleting even the first file.
        foreach ($file in $files) {
            [ClipminiFiles]::Delete($file)
            $file.Dispose()
        }
        if ([IO.Directory]::GetFileSystemEntries($data).Length -ne 1) { throw "Directory changed: $data" }
        [ClipminiFiles]::Delete($lock)
        $created = $false
    } finally {
        foreach ($file in $files) { $file.Dispose() }
        try {
            if ($created) { [ClipminiFiles]::Delete($lock) }
        } finally { $lock.Dispose() }
    }
    [IO.Directory]::Delete($data)
    Clear-MatchingRecoveryPending $data
}

function Clear-MatchingRecoveryPending([string]$Data) {
    $key = 'HKCU:\Software\Clipmini'
    $pending = Get-ItemPropertyValue -LiteralPath $key -Name RecoveryPending -ErrorAction SilentlyContinue
    if ($pending -isnot [string]) { return }
    try { $canonical = Get-SafeDirectory $pending } catch { return }
    if ($canonical.Equals($Data, [StringComparison]::OrdinalIgnoreCase)) {
        Remove-ItemProperty -LiteralPath $key -Name RecoveryPending
    }
}

function Remove-StartMenuShortcut {
    $programsPath = [Environment]::GetFolderPath('Programs')
    if (-not $programsPath) { return }
    $programs = Get-SafeDirectory $programsPath
    if (-not [IO.Directory]::Exists($programs)) { return }
    $shortcut = Join-Path $programs 'Clipmini.lnk'
    try { $attributes = [IO.File]::GetAttributes($shortcut) }
    catch [IO.FileNotFoundException], [IO.DirectoryNotFoundException] { return }
    if ($attributes -band ([IO.FileAttributes]::ReparsePoint -bor [IO.FileAttributes]::Directory)) {
        throw "Unsafe shortcut: $shortcut"
    }
    [IO.File]::Delete($shortcut)
}

if ($MyInvocation.InvocationName -eq '.') { return }

$localRoot = Get-LocalRoot
$destination = Join-Path $localRoot 'Programs\Clipmini'
Assert-SeparateDirectories $destination (Join-Path $localRoot 'Clipmini')
if (Test-Path -LiteralPath $destination) { Assert-InstallDirectory $destination }
Stop-InstalledClipmini (Join-Path $destination 'clipmini.exe')

if (Test-Path -LiteralPath $destination) {
    $temp = [IO.Path]::GetTempPath()
    Set-Location -LiteralPath $temp
    [Environment]::CurrentDirectory = $temp
    Remove-Installation $destination
}
Remove-StartMenuShortcut
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
if ((Test-Path $runKey) -and ((Get-Item $runKey).Property -contains 'Clipmini')) {
    Remove-ItemProperty -Path $runKey -Name 'Clipmini' -Force
    if ((Get-Item $runKey).Property -contains 'Clipmini') { throw 'Cannot clear startup entry' }
}
$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Clipmini'
if (Test-Path -LiteralPath $key) { Remove-Item -LiteralPath $key -Force }
if (-not $KeepData) { Remove-ClipminiData }
'Clipmini was removed.'
