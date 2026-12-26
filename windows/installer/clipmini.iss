; Clipmini Windows Installer Script (Inno Setup 6)
; Invoked via windows/build-installer.ps1 with /DMyAppVersion=... /DMyStageDir=... /DMyOutputDir=...

#ifndef MyAppVersion
  #define MyAppVersion "0.5.14"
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
CloseApplications=yes
CloseApplicationsFilter=clipmini.exe
RestartApplications=no
ShowLanguageDialog=no
LanguageDetectionMethod=uilanguage

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "zh"; MessagesFile: "ChineseSimplified.isl"

[CustomMessages]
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
Filename: "{app}\clipmini.exe"; WorkingDir: "{app}"; Description: "{cm:LaunchProgram,Clipmini}"; Flags: nowait postinstall skipifsilent

[Code]
function GetWindowThreadProcessId(hWnd: HWND; var ProcessId: DWORD): DWORD;
external 'GetWindowThreadProcessId@user32.dll stdcall';
function OpenProcess(DesiredAccess: DWORD; InheritHandle: BOOL; ProcessId: DWORD): THandle;
external 'OpenProcess@kernel32.dll stdcall';
function TerminateProcess(Process: THandle; ExitCode: DWORD): BOOL;
external 'TerminateProcess@kernel32.dll stdcall';
function WaitForSingleObject(Handle: THandle; Milliseconds: DWORD): DWORD;
external 'WaitForSingleObject@kernel32.dll stdcall';
function CloseHandle(Handle: THandle): BOOL;
external 'CloseHandle@kernel32.dll stdcall';

const
  PROCESS_TERMINATE = $0001;
  SYNCHRONIZE = $00100000;

procedure StopRunningClipmini;
var
  Wnd: HWND;
  ProcessId: DWORD;
  Process: THandle;
begin
  // Clipmini owns a hidden top-level single-instance window for its lifetime.
  Wnd := FindWindowByClassName('Clipmini.SingleInstance');
  if Wnd = 0 then
    Exit;
  ProcessId := 0;
  if GetWindowThreadProcessId(Wnd, ProcessId) = 0 then
    Exit;
  if ProcessId = 0 then
    Exit;
  Process := OpenProcess(PROCESS_TERMINATE or SYNCHRONIZE, False, ProcessId);
  if Process = 0 then
    Exit;
  TerminateProcess(Process, 0);
  WaitForSingleObject(Process, 5000);
  CloseHandle(Process);
end;

function FileAttributes(PathName: String): DWORD;
external 'GetFileAttributesW@kernel32.dll stdcall';

const
  Marker = '.clipmini-install-v2';
  LegacyMarker = '.clipmini-install-v1';
  LegacyScript = 'uninstall.ps1';

var
  PackageLines: TArrayOfString;
  RetireLegacyScript: Boolean;
  InstalledDirs: TArrayOfString;

// The source installer shipped this file with either LF or CRLF line endings.
function IsLegacyScript(const Digest: String): Boolean;
begin
  Result := (Digest = '1ef2d7f6b0dd8a3f4bd502549c9bcaf4028a8e749921ee7079d289c1e1bd06f3') or
            (Digest = '75c1103fea1e5bef34d697af541231f23cec132d2baa68bb7111563a0fa830e4');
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
        if (Entry.Attributes and $400) <> 0 then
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
            if Rel = LegacyScript then
            begin
              if not IsLegacyScript(Digest) then
                Exit;
              RetireLegacyScript := True;
              if SelectedMarker = '' then
                Continue;
            end;
          end;
          if Previous.IndexOf(Line) < 0 then
            Exit;
          Found := Found + 1;
        end;
      end;
    until not FindNext(Entry);
    Result := True;
  finally
    FindClose(Entry);
  end;
end;

function CheckDestination(const Root: String; Upgrading: Boolean): Boolean;
var
  Previous, Allowed: TStringList;
  Lines: TArrayOfString;
  SelectedMarker: String;
  I, Found: Integer;
begin
  Result := False;
  RetireLegacyScript := False;
  if not DirExists(Root) then
  begin
    Result := Upgrading and not FileExists(RemoveBackslashUnlessRoot(Root));
    Exit;
  end;
  if (FileAttributes(RemoveBackslashUnlessRoot(Root)) and $400) <> 0 then
    Exit;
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
      if ((FileAttributes(Root + SelectedMarker) and $400) <> 0) or
         not LoadStringsFromFile(Root + SelectedMarker, Lines) then
        Exit;
      if not FileExists(Root + 'clipmini.exe') or not FileExists(Root + 'unins000.exe') or
         not FileExists(Root + 'unins000.dat') then
        Exit;
      for I := 0 to GetArrayLength(Lines) - 1 do
      begin
        Previous.Add(Lines[I]);
        if not Upgrading then
          Allowed.Add(PackagePath(Lines[I]));
      end;
    end else if not Upgrading then
      Exit;
    if Upgrading then
    begin
      for I := 0 to GetArrayLength(PackageLines) - 1 do
      begin
        Allowed.Add(PackagePath(PackageLines[I]));
        // After uninstall, only a subset of the package may remain.
        if SelectedMarker = '' then
          Previous.Add(PackageLines[I]);
      end;
      if SelectedMarker <> Marker then
        Allowed.Add(LegacyScript);
      if SelectedMarker <> '' then
      begin
        Allowed.Add('unins000.exe');
        Allowed.Add('unins000.dat');
      end;
    end;
    Found := 0;
    if CheckTree(Root, '', SelectedMarker, Previous, Allowed, Found) then
      Result := (SelectedMarker = '') or (Found = Previous.Count);
  finally
    Previous.Free;
    Allowed.Free;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := CustomMessage('UnsafeFolder');
  ExtractTemporaryFile('clipmini-package.txt');
  if not LoadStringsFromFile(ExpandConstant('{tmp}\clipmini-package.txt'), PackageLines) then
    Exit;
  if not CheckDestination(AddBackslash(ExpandConstant('{app}')), True) then
    Exit;
  StopRunningClipmini;
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  Result := CheckDestination(AddBackslash(ExpandConstant('{app}')), False);
  if Result then
    StopRunningClipmini
  else
    SuppressibleMsgBox(CustomMessage('UnsafeFolder'), mbError, MB_OK, IDOK);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Root, Uninstaller: String;
  Count: Integer;
begin
  if CurStep <> ssDone then
    Exit;
  Root := AddBackslash(ExpandConstant('{app}'));
  Uninstaller := ExpandConstant('{uninstallexe}');
  if CompareText(Uninstaller, Root + 'unins000.exe') <> 0 then
    RaiseException(CustomMessage('UnsafeFolder'));
  Count := GetArrayLength(PackageLines);
  SetArrayLength(PackageLines, Count + 2);
  PackageLines[Count] := LowerCase(GetSHA256OfFile(Uninstaller)) + ' unins000.exe';
  PackageLines[Count + 1] := LowerCase(GetSHA256OfFile(Root + 'unins000.dat')) + ' unins000.dat';
  if not SaveStringsToUTF8FileWithoutBOM(Root + Marker, PackageLines, False) then
    RaiseException(CustomMessage('UnsafeFolder'));
  if RetireLegacyScript and FileExists(Root + LegacyScript) then
  begin
    if ((FileAttributes(Root + LegacyScript) and $400) <> 0) or
       not IsLegacyScript(LowerCase(GetSHA256OfFile(Root + LegacyScript))) or
       not DeleteFile(Root + LegacyScript) then
      RaiseException(CustomMessage('UnsafeFolder'));
  end;
  if FileExists(Root + LegacyMarker) and not DeleteFile(Root + LegacyMarker) then
    RaiseException(CustomMessage('UnsafeFolder'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: string;
  I: Integer;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    for I := 0 to GetArrayLength(InstalledDirs) - 1 do
      RemoveDir(InstalledDirs[I]);
    RemoveDir(ExpandConstant('{app}'));
    DataDir := ExpandConstant('{localappdata}\Clipmini');
    if DirExists(DataDir) and (not UninstallSilent) then
    begin
      if MsgBox(FmtMessage(CustomMessage('RemoveUserDataPrompt'), [DataDir]),
        mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      begin
        DelTree(DataDir, True, True, True);
      end;
    end;
  end;
end;
