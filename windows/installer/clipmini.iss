#if Ver < 0x06070300
  #error Inno Setup 6.7.3 or newer is required
#endif
#dim Engine[2]
#expr GetVersionNumbers(CompilerPath + "Setup.e32", Engine[0], Engine[1])

; Clipmini Windows Installer Script (Inno Setup 6)
; Invoked via windows/build-installer.ps1 with /DMyAppVersion=... /DMyStageDir=... /DMyOutputDir=...

#ifndef MyAppVersion
  #define MyAppVersion "0.5.17"
#endif
#ifndef MyStageDir
  #define MyStageDir "..\target\installer-stage"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\dist"
#endif

#ifndef MyPackageList
  #error Build using windows/build-installer.ps1
#endif

[Setup]
AppId={{8D7E4E5A-3B4C-4F1D-9A2E-7C6B5D4E3F2A}}
AppName=Clipmini
AppVersion={#MyAppVersion}
AppVerName=Clipmini {#MyAppVersion}
AppPublisher=UnsplashZ
AppPublisherURL=https://github.com/UnsplashZ/Clipmini
AppSupportURL=https://github.com/UnsplashZ/Clipmini/issues
AppUpdatesURL=https://github.com/UnsplashZ/Clipmini/releases
DefaultDirName={localappdata}\Programs\Clipmini
DisableDirPage=no
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.22000
SetupIconFile=..\assets\Clipmini.ico
UninstallDisplayIcon={app}\Clipmini.ico
UninstallDisplayName=Clipmini
WizardStyle=modern
Compression=lzma2/ultra64
SolidCompression=yes
OutputDir={#MyOutputDir}
OutputBaseFilename=Clipmini-{#MyAppVersion}-windows-x64-setup
CloseApplications=no
RestartApplications=no
ShowLanguageDialog=no
LanguageDetectionMethod=uilanguage

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "zh"; MessagesFile: "ChineseSimplified.isl"

[CustomMessages]
en.CloseSessions=Close Clipmini in all Windows sessions and retry.
zh.CloseSessions=请退出所有 Windows 会话中的 Clipmini 后重试。
en.DataRetained=Could not safely remove all data. Check the following directory:
zh.DataRetained=无法安全清除全部数据，请检查以下目录：
en.UnsafeFolder=Cannot verify the files in this folder. Keep the original folder and choose an empty dedicated folder, or move it aside manually.
en.AdditionalIcons=Additional shortcuts:
en.CreateDesktopIcon=Create a &desktop shortcut
en.LaunchAtSignIn=Launch Clipmini when signing in to &Windows
en.LaunchProgram=Launch %1
en.RemoveUserDataPrompt=Also delete your local encrypted clipboard history and settings (%1)?%n%nChoose No if you plan to reinstall Clipmini later.

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "autostart"; Description: "{cm:LaunchAtSignIn}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#MyPackageList}"; Flags: dontcopy
Source: "{#MyStageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\Clipmini"; Filename: "{app}\clipmini.exe"; WorkingDir: "{app}"; IconFilename: "{app}\Clipmini.ico"
Name: "{autodesktop}\Clipmini"; Filename: "{app}\clipmini.exe"; WorkingDir: "{app}"; IconFilename: "{app}\Clipmini.ico"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Clipmini"; ValueData: """{app}\clipmini.exe"" --autostart"; Flags: uninsdeletevalue; Tasks: autostart
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "Clipmini"; Flags: dontcreatekey uninsdeletevalue

[UninstallDelete]
Type: files; Name: "{app}\.clipmini-install-v2"
Type: dirifempty; Name: "{app}"

[Run]
Filename: "{app}\clipmini.exe"; WorkingDir: "{app}"; Description: "{cm:LaunchProgram,Clipmini}"; Flags: nowait postinstall skipifsilent; Check: CanLaunchPostInstall

[Code]
const
  Marker = '.clipmini-install-v2';
  LegacyMarker = '.clipmini-install-v1';
  LegacyScript = 'uninstall.ps1';
  UninstallBase = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\';
  PsKey = UninstallBase + 'Clipmini';
  // This is a literal Pascal string. The historical AppId leaves two closing braces.
  InnoKey = UninstallBase + '{8D7E4E5A-3B4C-4F1D-9A2E-7C6B5D4E3F2A}}_is1';
  Protection = 'UninstallerProtected';
  ReparsePoint = $400;
  ReadOnlyAttr = 1;
  DirectoryAttr = $10;
  INVALID_HANDLE_VALUE = $FFFFFFFF;
  InvalidAttributes = $FFFFFFFF;

type
  TInstallKind = (Fresh, InnoUpgrade, PsTakeover);

var
  PackageLines, PreviousLines, InstalledDirs, InstalledFiles, InstalledDigests: TArrayOfString;
  InstallKind: TInstallKind;
  VerifiedLegacyMarker: Boolean;
  FinalizationSucceeded: Boolean;
  ProblemPath: String;

function FileAttributes(PathName: String): DWORD;
external 'GetFileAttributesW@kernel32.dll stdcall';
function OpenFileHandle(Path: String; Access, Share: DWORD; Security: THandle;
  Disposition, Flags: DWORD; Template: THandle): THandle;
external 'CreateFileW@kernel32.dll stdcall';
function FinalPath(Handle: THandle; Buffer: String; Size, Flags: DWORD): DWORD;
external 'GetFinalPathNameByHandleW@kernel32.dll stdcall';
function MoveFileEx(OldPath, NewPath: String; Flags: DWORD): BOOL;
external 'MoveFileExW@kernel32.dll stdcall';
function CloseHandle(Handle: THandle): BOOL;
external 'CloseHandle@kernel32.dll stdcall';

// Resolve drive aliases and short names before appending the missing suffix.
function PhysicalDirectory(const Path: String; var Canonical: String): Boolean;
var
  Handle: THandle;
  Buffer: String;
  N: DWORD;
begin
  Result := False;
  Handle := OpenFileHandle(Path, 0, 7, 0, 3, $02200000, 0);
  if Handle = INVALID_HANDLE_VALUE then Exit;
  try
    SetLength(Buffer, 32768);
    N := FinalPath(Handle, Buffer, Length(Buffer), 0);
    if (N < 7) or (N >= Length(Buffer)) or (Buffer[6] <> ':') then Exit;
    Canonical := Copy(Buffer, 5, N - 4);
    Result := True;
  finally
    CloseHandle(Handle);
  end;
end;

function SafeDirectory(Path: String; var Canonical: String): Boolean;
var
  Parent, Leaf: String;
  Attr, N, ErrorCode: DWORD;
begin
  Result := False;
  if (Length(Path) < 3) or (Copy(Path, 2, 2) <> ':\') then Exit;
  Path := RemoveBackslashUnlessRoot(ExpandFileName(Path));
  if not PhysicalDirectory(Copy(Path, 1, 3), Canonical) then Exit;
  Delete(Path, 1, 3);
  while Path <> '' do
  begin
    N := Pos('\', Path);
    if N = 0 then N := Length(Path) + 1;
    Leaf := Copy(Path, 1, N - 1);
    Delete(Path, 1, N);
    if (Leaf = '') or (Pos(':', Leaf) > 0) or (Leaf[Length(Leaf)] = '.') or
       (Leaf[Length(Leaf)] = ' ') then Exit;
    Parent := AddBackslash(Canonical) + Leaf;
    Attr := FileAttributes(Parent);
    ErrorCode := DLLGetLastError;
    if Attr = InvalidAttributes then
    begin
      if (ErrorCode <> 2) and (ErrorCode <> 3) then Exit;
      Canonical := Parent;
    end else begin
      if (Attr and (ReparsePoint or DirectoryAttr)) <> DirectoryAttr then Exit;
      if not PhysicalDirectory(Parent, Canonical) then Exit;
    end;
  end;
  Result := True;
end;

function DataDirectory: String;
begin
  Result := ExpandConstant('{localappdata}\Clipmini');
end;

function SeparateDirectories(const Path: String): Boolean;
var
  App, Data: String;
begin
  Result := False;
  if not SafeDirectory(Path, App) or not SafeDirectory(DataDirectory, Data) then Exit;
  App := LowerCase(AddBackslash(App));
  Data := LowerCase(AddBackslash(Data));
  Result := (Pos(App, Data) <> 1) and (Pos(Data, App) <> 1);
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  if CurPageID = wpSelectDir then
  begin
    Result := SeparateDirectories(WizardDirValue);
    if not Result then
      SuppressibleMsgBox(CustomMessage('UnsafeFolder') + #13#10 + WizardDirValue, mbError, MB_OK, IDOK);
  end;
end;

function CurrentPid: DWORD;
external 'GetCurrentProcessId@kernel32.dll stdcall';
function OpenProcess(DesiredAccess: DWORD; InheritHandle: BOOL; ProcessId: DWORD): THandle;
external 'OpenProcess@kernel32.dll stdcall';
function QueryImage(Process: THandle; Flags: DWORD; Name: String; var Size: DWORD): BOOL;
external 'QueryFullProcessImageNameW@kernel32.dll stdcall';
function ProcessIdToSessionId(Pid: DWORD; var Session: DWORD): BOOL;
external 'ProcessIdToSessionId@kernel32.dll stdcall';
function TerminateProcess(Process: THandle; ExitCode: DWORD): BOOL;
external 'TerminateProcess@kernel32.dll stdcall';
function WaitForSingleObject(Handle: THandle; Milliseconds: DWORD): DWORD;
external 'WaitForSingleObject@kernel32.dll stdcall';

function StopRunningClipmini(const Root: String): Boolean;
var
  Locator, Service, SelfProcess, Processes, Instance, Owner: Variant;
  Session, OtherSession, Pid, Size: DWORD;
  I, Count: Integer;
  Image, Sid: String;
  Handles: array of THandle;
  CheckHandle: THandle;
  Alive: Boolean;
begin
  Result := False;
  // WMI sees other sessions, including old releases without an instance lock.
  // Retain verified handles so PID reuse cannot redirect termination.
  Count := 0;
  try
    try
      Locator := CreateOleObject('WbemScripting.SWbemLocator');
      Service := Locator.ConnectServer('.', 'root\cimv2');
      SelfProcess := Service.Get('Win32_Process.Handle="' + IntToStr(CurrentPid) + '"');
      Session := SelfProcess.SessionId;
      Owner := SelfProcess.ExecMethod_('GetOwnerSid');
      if Owner.ReturnValue <> 0 then Exit;
      Sid := Owner.Sid;
      Processes := Service.ExecQuery('SELECT * FROM Win32_Process WHERE Name="clipmini.exe"');
      SetArrayLength(Handles, Processes.Count);
      for I := 0 to GetArrayLength(Handles) - 1 do
      begin
        Instance := Processes.ItemIndex(I);
        if Instance.SessionId <> Session then
        begin
          Owner := Instance.ExecMethod_('GetOwnerSid');
          if (Owner.ReturnValue <> 0) or (Owner.Sid = Sid) then Exit;
          if not VarIsNull(Instance.ExecutablePath) and
            (CompareText(Instance.ExecutablePath, Root + 'clipmini.exe') = 0) then Exit;
          Continue;
        end;
        if VarIsNull(Instance.ExecutablePath) then
        begin
          Pid := Instance.ProcessId;
          CheckHandle := OpenProcess($100000, False, Pid); // SYNCHRONIZE
          if CheckHandle <> 0 then
          begin
            Alive := WaitForSingleObject(CheckHandle, 0) <> 0;
            CloseHandle(CheckHandle);
            if Alive then Exit;
            Continue;
          end;
          if DLLGetLastError <> 87 then Exit; // ERROR_INVALID_PARAMETER means PID already exited
          Continue;
        end;
        if CompareText(Instance.ExecutablePath, Root + 'clipmini.exe') <> 0 then Continue;
        Pid := Instance.ProcessId;
        Handles[Count] := OpenProcess($101001, False, Pid); // SYNCHRONIZE | QUERY_LIMITED | TERMINATE
        if Handles[Count] = 0 then Exit;
        Count := Count + 1;
        Size := 32768;
        SetLength(Image, Size);
        if not ProcessIdToSessionId(Pid, OtherSession) then Exit;
        if OtherSession <> Session then Exit;
        if not QueryImage(Handles[Count - 1], 0, Image, Size) then Exit;
        if (CompareText(Copy(Image, 1, Size), Root + 'clipmini.exe') <> 0) then Exit;
      end;
      for I := 0 to Count - 1 do
        if WaitForSingleObject(Handles[I], 0) <> 0 then
        begin
          if not TerminateProcess(Handles[I], 0) then Exit;
          if WaitForSingleObject(Handles[I], 5000) <> 0 then Exit;
        end;
      Result := True;
    except
      Log(GetExceptionMessage);
      Result := False;
    end;
  finally
    for I := 0 to Count - 1 do CloseHandle(Handles[I]);
  end;
end;

function IsLegacyScript(const Digest: String): Boolean;
begin
  // v1, original v2, protected v2 and v0.5.17 hardened v2, each with LF and CRLF checkouts.
  Result := (Digest = '1ef2d7f6b0dd8a3f4bd502549c9bcaf4028a8e749921ee7079d289c1e1bd06f3') or
            (Digest = '75c1103fea1e5bef34d697af541231f23cec132d2baa68bb7111563a0fa830e4') or
            (Digest = '29f1222c16a7a662bbb90dcd645463b6bf9095254ac681774592e87919e87402') or
            (Digest = '34a8ce22f42974c2d94259d1bf716bd55d0e361f2038fc868a8f54b6c608bda8') or
            (Digest = '3aff34738305657a53b148b593589930c2746b36188f8e09cef1b6a701d97696') or
            (Digest = 'cb5eeca4baf47578988b89e3877d5af2db56cc680601ae34a12fee68d338d0a5') or
            (Digest = '1349991ac96068625037b75dcb3c13686461beae953f6a4248378efea35fd7ec') or
            (Digest = '3cd0a6b7321988269972a2d3bcb7490627384acd7b686c5bc5cf98fd701ea69d');
end;

function PackagePath(const Line: String): String;
begin
  Result := Copy(Line, Pos(' ', Line) + 1, Length(Line));
end;

// Enumerate only for comparison. Never add an on-disk discovery to the new marker.
function CheckTree(const Root, Prefix, SelectedMarker: String;
  Previous, Allowed: TStringList; var Found: Integer): Boolean;
var
  Entry: TFindRec;
  Rel, FullPath, Line, Digest: String;
begin
  Result := False;
  if not FindFirst(Root + Prefix + '*', Entry) then
    Exit;
  try
    repeat
      if (Entry.Name <> '.') and (Entry.Name <> '..') then
      begin
        ProblemPath := Root + Prefix + Entry.Name;
        if (Entry.Attributes and (ReparsePoint or ReadOnlyAttr)) <> 0 then
          Exit;
        Rel := Prefix + Entry.Name;
        if Rel <> SelectedMarker then
        begin
          FullPath := Root + Rel;
          StringChangeEx(Rel, '\', '/', True);
          if Allowed.IndexOf(Rel) < 0 then
            Exit;
          if (Entry.Attributes and $10) <> 0 then
          begin
            if Rel = LegacyScript then
              Exit;
            Line := 'dir ' + Rel;
            if not CheckTree(Root, Prefix + Entry.Name + '\', SelectedMarker, Previous, Allowed, Found) then
              Exit;
            // Inno only removes directories it created. Remember reused
            // package directories in child-first order for empty-only removal.
            if IsUninstaller then
            begin
              SetArrayLength(InstalledDirs, GetArrayLength(InstalledDirs) + 1);
              InstalledDirs[GetArrayLength(InstalledDirs) - 1] := FullPath;
            end;
            if Previous.IndexOf(Line) < 0 then
              Exit;
          end else begin
            // Inno holds its own uninstall log open exclusively. Its path was
            // checked against the inventory above. Upgrades still hash it.
            if IsUninstaller and (Rel = 'unins000.dat') then
            begin
              Found := Found + 1;
              Continue;
            end;
            Digest := LowerCase(GetSHA256OfFile(FullPath));
            Line := Digest + ' ' + Rel;
            if (CompareText(Rel, LegacyScript) = 0) and not IsLegacyScript(Digest) then Exit;
            if Previous.IndexOf(Line) < 0 then
              Exit;
            // ZIP updates may add files that unins000.dat does not track.
            if IsUninstaller and (Pos('unins000.', LowerCase(Rel)) <> 1) then
            begin
              SetArrayLength(InstalledFiles, GetArrayLength(InstalledFiles) + 1);
              InstalledFiles[GetArrayLength(InstalledFiles) - 1] := FullPath;
              SetArrayLength(InstalledDigests, GetArrayLength(InstalledDigests) + 1);
              InstalledDigests[GetArrayLength(InstalledDigests) - 1] := Digest;
            end;
          end;
          Found := Found + 1;
        end;
      end;
    until not FindNext(Entry);
    Result := True;
  finally
    FindClose(Entry);
  end;
end;

function SafeFile(const Path: String): Boolean;
begin
  ProblemPath := Path;
  Result := (FileAttributes(Path) and (DirectoryAttr or ReadOnlyAttr or ReparsePoint)) = 0;
end;

function SupportedUninstaller(const Path: String): Boolean;
var
  MS, LS: Cardinal;
begin
  // The generated uninstaller uses the engine's file version, not AppVersion.
  Result := SafeFile(Path) and GetVersionNumbers(Path, MS, LS) and
    ((MS < {#Engine[0]}) or ((MS = {#Engine[0]}) and (LS <= {#Engine[1]})));
end;

function MatchingPsRegistration(const Root: String): Boolean;
var
  Location, Cmd, Script, Canonical, App: String;
  N: Integer;
begin
  Result := False;
  if not RegQueryStringValue(HKCU, PsKey, 'InstallLocation', Location) or
     not RegQueryStringValue(HKCU, PsKey, 'UninstallString', Cmd) or
     not SafeDirectory(Location, Canonical) or not SafeDirectory(Root, App) or
     (CompareText(Canonical, App) <> 0) then Exit;
  N := Pos(' -file "', LowerCase(Cmd));
  if N = 0 then Exit;
  Delete(Cmd, 1, N + 7);
  N := Pos('"', Cmd);
  if N = 0 then Exit;
  Script := Copy(Cmd, 1, N - 1);
  Delete(Cmd, 1, N);
  if (Trim(Cmd) <> '') and (CompareText(Trim(Cmd), '-KeepData') <> 0) then Exit;
  Result := (CompareText(ExtractFileName(Script), LegacyScript) = 0) and
    SafeDirectory(ExtractFileDir(Script), Canonical) and (CompareText(Canonical, App) = 0);
end;

function CheckDestination(const Root: String; Upgrading: Boolean): Boolean;
var
  Previous, Allowed: TStringList;
  Lines: TArrayOfString;
  SelectedMarker: String;
  I, Found: Integer;
begin
  Result := False;
  ProblemPath := Root;
  InstallKind := Fresh;
  VerifiedLegacyMarker := False;
  SetArrayLength(PreviousLines, 0);
  if IsUninstaller then
  begin
    SetArrayLength(InstalledDirs, 0);
    SetArrayLength(InstalledFiles, 0);
    SetArrayLength(InstalledDigests, 0);
  end;
  if not SeparateDirectories(Root) then Exit;
  if not DirExists(Root) then
  begin
    Result := Upgrading and not FileExists(RemoveBackslashUnlessRoot(Root));
    Exit;
  end;
  Previous := TStringList.Create;
  Allowed := TStringList.Create;
  try
    SelectedMarker := '';
    if FileExists(Root + Marker) then
      SelectedMarker := Marker
    else if Upgrading and FileExists(Root + LegacyMarker) then
      SelectedMarker := LegacyMarker;
    if SelectedMarker <> '' then
    begin
      if not SafeFile(Root + SelectedMarker) or
         not LoadStringsFromFile(Root + SelectedMarker, Lines) or
         not SafeFile(Root + 'clipmini.exe') then Exit;
      if Upgrading and FileExists(Root + LegacyScript) then
      begin
        // The tree check also rejects any unins000.* or unknown leftover.
        InstallKind := PsTakeover;
        Allowed.Add(LegacyScript);
        if not MatchingPsRegistration(Root) then Exit;
      end else begin
        InstallKind := InnoUpgrade;
        if not FileExists(Root + 'unins000.exe') or not FileExists(Root + 'unins000.dat') then Exit;
        if Upgrading and not SupportedUninstaller(Root + 'unins000.exe') then Exit;
        Allowed.Add('unins000.exe');
        Allowed.Add('unins000.dat');
      end;
      SetArrayLength(PreviousLines, GetArrayLength(Lines));
      for I := 0 to GetArrayLength(Lines) - 1 do
      begin
        PreviousLines[I] := Lines[I];
        Previous.Add(Lines[I]);
        // Allow verified entries from the previous install (including unins000.msg
        // when listed and files removed in the new release) during both upgrade and uninstall.
        // PsTakeover still rejects any leftover unins000.* entries.
        if not ((InstallKind = PsTakeover) and (Pos('unins000.', LowerCase(PackagePath(Lines[I]))) = 1)) then
          Allowed.Add(PackagePath(Lines[I]));
      end;
    end else if not Upgrading then Exit;
    if Upgrading then
      for I := 0 to GetArrayLength(PackageLines) - 1 do
      begin
        Allowed.Add(PackagePath(PackageLines[I]));
        // After uninstall, only a matching subset of the package may remain.
        if SelectedMarker = '' then Previous.Add(PackageLines[I]);
      end;
    Found := 0;
    if CheckTree(Root, '', SelectedMarker, Previous, Allowed, Found) then
      Result := (SelectedMarker = '') or (Found = Previous.Count);
    VerifiedLegacyMarker := Result and (SelectedMarker = LegacyMarker);
  finally
    Previous.Free;
    Allowed.Free;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Root, CanonicalRoot: String;
begin
  Root := AddBackslash(ExpandConstant('{app}'));
  Result := CustomMessage('UnsafeFolder') + #13#10 + Root;
  if GetArrayLength(PackageLines) = 0 then
  begin
    ExtractTemporaryFile('clipmini-package.txt');
    if not LoadStringsFromFile(ExpandConstant('{tmp}\clipmini-package.txt'), PackageLines) then Exit;
  end;
  if not SafeDirectory(Root, CanonicalRoot) then Exit;
  CanonicalRoot := AddBackslash(CanonicalRoot);
  if not CheckDestination(CanonicalRoot, True) then
  begin
    Result := CustomMessage('UnsafeFolder') + #13#10 + ProblemPath;
    Exit;
  end;
  Result := CustomMessage('CloseSessions');
  if StopRunningClipmini(CanonicalRoot) then Result := '';
end;

function InitializeUninstall(): Boolean;
var
  Root, CanonicalRoot: String;
begin
  Root := AddBackslash(ExpandConstant('{app}'));
  ProblemPath := Root;
  Result := SafeDirectory(Root, CanonicalRoot);
  if Result then
  begin
    CanonicalRoot := AddBackslash(CanonicalRoot);
    Result := CheckDestination(CanonicalRoot, False);
  end;
  if not Result then
    SuppressibleMsgBox(CustomMessage('UnsafeFolder') + #13#10 + ProblemPath, mbError, MB_OK, IDOK)
  else begin
    Result := StopRunningClipmini(CanonicalRoot);
    if not Result then SuppressibleMsgBox(CustomMessage('CloseSessions'), mbError, MB_OK, IDOK);
  end;
end;

function FinalizeInstallation(const Root: String): Boolean;
var
  Path, Tmp, Uninstaller, Rel, Digest: String;
  I, J, Count, DirCount: Integer;
  Value: Cardinal;
  NewPaths: TStringList;
  ObsoleteDirs: TArrayOfString;
begin
  Result := False;
  ProblemPath := Root;
  if not SeparateDirectories(Root) then Exit;
  if InstallKind = PsTakeover then
  begin
    Path := Root + LegacyScript;
    if not MatchingPsRegistration(Root) or not SafeFile(Path) or
       not IsLegacyScript(LowerCase(GetSHA256OfFile(Path))) or not DeleteFile(Path) then Exit;
    if not RegDeleteKeyIncludingSubkeys(HKCU, PsKey) then Exit;
  end;
  Count := GetArrayLength(PackageLines);
  NewPaths := TStringList.Create;
  try
    for I := 0 to Count - 1 do
    begin
      Path := PackagePath(PackageLines[I]);
      NewPaths.Add(Path);
      StringChangeEx(Path, '/', '\', True);
      Path := Root + Path;
      ProblemPath := Path;
      if Copy(PackageLines[I], 1, 4) = 'dir ' then
      begin
        if not DirExists(Path) or ((FileAttributes(Path) and ReparsePoint) <> 0) then Exit;
      end else if not SafeFile(Path) or
        (LowerCase(GetSHA256OfFile(Path)) <> Copy(PackageLines[I], 1, 64)) then Exit;
    end;
    NewPaths.Add('unins000.exe');
    NewPaths.Add('unins000.dat');
    NewPaths.Add('unins000.msg');
    // Remove verified obsolete files/dirs from Previous \ PackageLines.
    DirCount := 0;
    for I := 0 to GetArrayLength(PreviousLines) - 1 do
    begin
      Rel := PackagePath(PreviousLines[I]);
      if (InstallKind = PsTakeover) and (CompareText(Rel, LegacyScript) = 0) then Continue;
      if NewPaths.IndexOf(Rel) >= 0 then Continue;
      Path := Rel;
      StringChangeEx(Path, '/', '\', True);
      Path := Root + Path;
      ProblemPath := Path;
      if Copy(PreviousLines[I], 1, 4) = 'dir ' then
      begin
        SetArrayLength(ObsoleteDirs, DirCount + 1);
        ObsoleteDirs[DirCount] := Path;
        DirCount := DirCount + 1;
      end else if FileExists(Path) then
      begin
        Digest := Copy(PreviousLines[I], 1, 64);
        if not SafeFile(Path) or (LowerCase(GetSHA256OfFile(Path)) <> Digest) or
           not DeleteFile(Path) then Exit;
      end;
    end;
    // Remove obsolete directories deepest-first (longest path first).
    for I := 0 to DirCount - 2 do
      for J := I + 1 to DirCount - 1 do
        if Length(ObsoleteDirs[J]) > Length(ObsoleteDirs[I]) then
        begin
          Tmp := ObsoleteDirs[I];
          ObsoleteDirs[I] := ObsoleteDirs[J];
          ObsoleteDirs[J] := Tmp;
        end;
    for I := 0 to DirCount - 1 do
    begin
      Path := ObsoleteDirs[I];
      ProblemPath := Path;
      if DirExists(Path) then
      begin
        if (FileAttributes(Path) and ReparsePoint) <> 0 then Exit;
        if not RemoveDir(Path) then Exit;
      end;
    end;
  finally
    NewPaths.Free;
  end;
  Uninstaller := ExpandConstant('{uninstallexe}');
  if (CompareText(Uninstaller, Root + 'unins000.exe') <> 0) or
     not SafeFile(Uninstaller) or not SafeFile(Root + 'unins000.dat') then Exit;
  if FileExists(Root + 'unins000.msg') then
  begin
    if not SafeFile(Root + 'unins000.msg') then Exit;
    SetArrayLength(PackageLines, Count + 3);
    PackageLines[Count] := LowerCase(GetSHA256OfFile(Uninstaller)) + ' unins000.exe';
    PackageLines[Count + 1] := LowerCase(GetSHA256OfFile(Root + 'unins000.dat')) + ' unins000.dat';
    PackageLines[Count + 2] := LowerCase(GetSHA256OfFile(Root + 'unins000.msg')) + ' unins000.msg';
  end else begin
    SetArrayLength(PackageLines, Count + 2);
    PackageLines[Count] := LowerCase(GetSHA256OfFile(Uninstaller)) + ' unins000.exe';
    PackageLines[Count + 1] := LowerCase(GetSHA256OfFile(Root + 'unins000.dat')) + ' unins000.dat';
  end;
  ProblemPath := Root + Marker;
  Tmp := ProblemPath + '.tmp';
  if FileAttributes(Tmp) <> InvalidAttributes then Exit;
  if not SaveStringsToUTF8FileWithoutBOM(Tmp, PackageLines, False) then
  begin
    DeleteFile(Tmp);
    Exit;
  end;
  if not MoveFileEx(Tmp, ProblemPath, 9) then
  begin
    DeleteFile(Tmp);
    Exit; // REPLACE_EXISTING | WRITE_THROUGH
  end;
  if VerifiedLegacyMarker then
  begin
    Path := Root + LegacyMarker;
    if not SafeFile(Path) or not DeleteFile(Path) then Exit;
  end;
  ProblemPath := InnoKey;
  Result := RegKeyExists(HKCU, InnoKey) and
    RegWriteDWordValue(HKCU, InnoKey, Protection, 1) and
    RegQueryDWordValue(HKCU, InnoKey, Protection, Value) and (Value = 1);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep <> ssPostInstall then Exit;
  try
    FinalizationSucceeded := FinalizeInstallation(AddBackslash(ExpandConstant('{app}')));
  except
    Log(GetExceptionMessage);
    FinalizationSucceeded := False;
  end;
  if not FinalizationSucceeded then
    SuppressibleMsgBox(CustomMessage('UnsafeFolder') + #13#10 + ProblemPath, mbError, MB_OK, IDOK);
end;

function CanLaunchPostInstall: Boolean;
begin
  Result := FinalizationSucceeded;
end;

function GetCustomSetupExitCode: Integer;
begin
  if FinalizationSucceeded then Result := 0 else Result := 1;
end;

function SetFileInformationByHandle(Handle: THandle; InfoClass: DWORD;
  var Delete: DWORD; Size: DWORD): BOOL;
external 'SetFileInformationByHandle@kernel32.dll stdcall';

function DeleteReserved(Handle: THandle): Boolean;
var
  Flag: DWORD;
begin
  Flag := 1;
  Result := SetFileInformationByHandle(Handle, 4, Flag, 4); // FileDispositionInfo
end;

function KnownDataFile(const Name: String): Boolean;
begin
  Result := (Name = 'history.db') or (Name = 'history.db-wal') or
    (Name = 'history.db-shm') or (Name = 'history.key') or
    (Name = 'settings.json') or (Name = '.recovery-pending') or
    (Name = '.prune-pending') or (Name = 'Clipmini.ico');
end;

function ContainsOnly(const Root, Allowed: String): Boolean;
var
  Entry: TFindRec;
begin
  Result := False;
  if not FindFirst(Root + '*', Entry) then Exit;
  try
    repeat
      if (Entry.Name <> '.') and (Entry.Name <> '..') and (Entry.Name <> Allowed) then Exit;
    until not FindNext(Entry);
    Result := True;
  finally
    FindClose(Entry);
  end;
end;

const
  LockName = '.instance.lock';
  DeleteAccess = $10000;
  OpenFlags = $02200000; // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
  RecoveryKey = 'Software\Clipmini';

function RemoveClipminiData: Boolean;
var
  Data, Root, Pending, Canonical: String;
  Entry: TFindRec;
  Lock: THandle;
  Created: Boolean;
  Files: array of THandle;
  Count, I: Integer;
begin
  Result := False;
  if not SafeDirectory(DataDirectory, Data) or not DirExists(Data) then Exit;
  Root := AddBackslash(Data);
  Count := 0;
  Lock := OpenFileHandle(Root + LockName, DeleteAccess, 0, 0, 4, OpenFlags, 0);
  Created := DLLGetLastError <> 183; // OPEN_ALWAYS, ERROR_ALREADY_EXISTS
  if Lock = INVALID_HANDLE_VALUE then Exit;
  try
    if not FindFirst(Root + '*', Entry) then Exit;
    try
      repeat
        if (Entry.Name = '.') or (Entry.Name = '..') then Continue;
        if (Entry.Attributes and (ReparsePoint or ReadOnlyAttr)) <> 0 then Exit;
        if (Entry.Attributes and DirectoryAttr) <> 0 then
        begin
          if (Entry.Name <> 'updates') or not ContainsOnly(Root + 'updates\', '') then Exit;
        end else begin
          if Entry.Name = LockName then Continue;
          if not KnownDataFile(Entry.Name) then Exit;
        end;
        SetArrayLength(Files, Count + 1);
        Files[Count] := OpenFileHandle(Root + Entry.Name, DeleteAccess, 0, 0, 3, OpenFlags, 0);
        if Files[Count] = INVALID_HANDLE_VALUE then Exit;
        Count := Count + 1;
      until not FindNext(Entry);
    finally
      FindClose(Entry);
    end;
    // No disposition is set until every DELETE handle, including updates, is held.
    for I := 0 to Count - 1 do
    begin
      if not DeleteReserved(Files[I]) then Exit;
      CloseHandle(Files[I]);
      Files[I] := 0;
    end;
    if not ContainsOnly(Root, LockName) or not DeleteReserved(Lock) then Exit;
    Created := False;
  finally
    for I := 0 to Count - 1 do
      if Files[I] <> 0 then CloseHandle(Files[I]);
    if Created then DeleteReserved(Lock);
    CloseHandle(Lock);
  end;
  Result := RemoveDir(Data);
  if Result and RegQueryStringValue(HKCU, RecoveryKey, 'RecoveryPending', Pending) and
     SafeDirectory(Pending, Canonical) and (CompareText(Canonical, Data) = 0) then
    Result := RegDeleteValue(HKCU, RecoveryKey, 'RecoveryPending');
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  I: Integer;
begin
  if CurUninstallStep <> usPostUninstall then Exit;
  RegDeleteValue(HKCU, InnoKey, Protection);
  for I := 0 to GetArrayLength(InstalledFiles) - 1 do
    if FileExists(InstalledFiles[I]) and SafeFile(InstalledFiles[I]) and
       (LowerCase(GetSHA256OfFile(InstalledFiles[I])) = InstalledDigests[I]) then
      DeleteFile(InstalledFiles[I]);
  for I := 0 to GetArrayLength(InstalledDirs) - 1 do RemoveDir(InstalledDirs[I]);
  RemoveDir(ExpandConstant('{app}'));
  if not UninstallSilent and DirExists(DataDirectory) and
     (MsgBox(FmtMessage(CustomMessage('RemoveUserDataPrompt'), [DataDirectory]),
        mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES) then
    if not RemoveClipminiData then
      MsgBox(CustomMessage('DataRetained') + #13#10 + DataDirectory, mbError, MB_OK);
end;
