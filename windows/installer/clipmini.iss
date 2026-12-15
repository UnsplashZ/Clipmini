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
function StopRunningClipmini(const TargetExe: string): Boolean;
var
  EscapedExe: string;
  Params: string;
  ResultCode: Integer;
begin
  EscapedExe := TargetExe;
  StringChangeEx(EscapedExe, '''', '''''', True);
  Params := '-NoProfile -NonInteractive -WindowStyle Hidden -Command "' +
    '$target = ''' + EscapedExe + '''; ' +
    'Get-Process -Name clipmini -ErrorAction SilentlyContinue | ' +
    'Where-Object { $_.Path -eq $target } | ' +
    'ForEach-Object { if (-not $_.HasExited) { $_.Kill(); [void]$_.WaitForExit(5000) } }"';
  Result := Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    Params, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0);
end;

procedure WriteInstallManifest(const AppDir: string);
var
  EscapedDir: string;
  Params: string;
  ResultCode: Integer;
begin
  EscapedDir := AppDir;
  StringChangeEx(EscapedDir, '''', '''''', True);
  Params := '-NoProfile -NonInteractive -WindowStyle Hidden -Command "' +
    '$root = ''' + EscapedDir + '''; ' +
    '$lines = @(Get-ChildItem -LiteralPath $root -Recurse -Force | ForEach-Object { ' +
    '  if ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) { return }; ' +
    '  $name = $_.FullName.Substring($root.Length + 1).Replace(''\'', ''/''); ' +
    '  if ($_.PSIsContainer) { ''dir '' + $name } ' +
    '  elseif ($name -ne ''.clipmini-install-v1'') { ' +
    '    $h = (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLowerInvariant(); ' +
    '    $h + '' '' + $name ' +
    '  } ' +
    '} | Sort-Object); ' +
    '[IO.File]::WriteAllText((Join-Path $root ''.clipmini-install-v1''), ($lines -join [char]10), [Text.UTF8Encoding]::new($false))"';
  Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    Params, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningClipmini(ExpandConstant('{app}\clipmini.exe'));
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  StopRunningClipmini(ExpandConstant('{app}\clipmini.exe'));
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
