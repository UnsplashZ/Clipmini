; Clipmini Windows Installer Script (Inno Setup 6)
; Invoked via windows/build-installer.ps1 with /DMyAppVersion=... /DMyStageDir=... /DMyOutputDir=...

#ifndef MyAppVersion
  #define MyAppVersion "0.5.6"
#endif
#ifndef MyStageDir
  #define MyStageDir "..\target\installer-stage"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\dist"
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
DisableDirPage=yes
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
en.AdditionalIcons=Additional shortcuts:
en.CreateDesktopIcon=Create a &desktop shortcut
en.LaunchAtSignIn=Launch Clipmini when signing in to &Windows
en.LaunchProgram=Launch %1
en.RemoveUserDataPrompt=Also delete your local encrypted clipboard history and settings (%1)?%n%nChoose No if you plan to reinstall Clipmini later.

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "autostart"; Description: "{cm:LaunchAtSignIn}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#MyStageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\Clipmini"; Filename: "{app}\clipmini.exe"; WorkingDir: "{app}"; IconFilename: "{app}\Clipmini.ico"
Name: "{autodesktop}\Clipmini"; Filename: "{app}\clipmini.exe"; WorkingDir: "{app}"; IconFilename: "{app}\Clipmini.ico"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Clipmini"; ValueData: """{app}\clipmini.exe"" --autostart"; Flags: uninsdeletevalue; Tasks: autostart
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "Clipmini"; Flags: dontcreatekey uninsdeletevalue

[UninstallDelete]
Type: files; Name: "{app}\.clipmini-install-v1"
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

procedure CollectInventory(const Root, RelDir: String; Lines: TStringList);
var
  Pattern, FullPath, Name, Rel, SlashRel: String;
  FindRec: TFindRec;
begin
  Pattern := AddBackslash(Root);
  if RelDir <> '' then
    Pattern := Pattern + RelDir + '\';
  Pattern := Pattern + '*';
  if not FindFirst(Pattern, FindRec) then
    Exit;
  try
    repeat
      Name := FindRec.Name;
      if (Name <> '.') and (Name <> '..') and
         ((FindRec.Attributes and $400) = 0) then
      begin
        if RelDir = '' then
          Rel := Name
        else
          Rel := RelDir + '\' + Name;
        SlashRel := Rel;
        StringChangeEx(SlashRel, '\', '/', True);
        if (FindRec.Attributes and $10) <> 0 then
        begin
          Lines.Add('dir ' + SlashRel);
          CollectInventory(Root, Rel, Lines);
        end
        else if SlashRel <> '.clipmini-install-v1' then
        begin
          FullPath := AddBackslash(Root) + Rel;
          Lines.Add(LowerCase(GetSHA256OfFile(FullPath)) + ' ' + SlashRel);
        end;
      end;
    until not FindNext(FindRec);
  finally
    FindClose(FindRec);
  end;
end;

procedure WriteInstallManifest(const AppDir: String);
var
  Lines: TStringList;
  Output: TArrayOfString;
  I: Integer;
  Marker: String;
begin
  Lines := TStringList.Create;
  try
    CollectInventory(AppDir, '', Lines);
    Lines.Sort;
    SetArrayLength(Output, Lines.Count);
    for I := 0 to Lines.Count - 1 do
      Output[I] := Lines[I];
    Marker := AddBackslash(AppDir) + '.clipmini-install-v1';
    if not SaveStringsToUTF8FileWithoutBOM(Marker, Output, False) then
      Log('Cannot write ' + Marker);
  finally
    Lines.Free;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningClipmini;
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  StopRunningClipmini;
  Result := True;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssDone then
  begin
    WriteInstallManifest(ExpandConstant('{app}'));
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: string;
begin
  if CurUninstallStep = usPostUninstall then
  begin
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
