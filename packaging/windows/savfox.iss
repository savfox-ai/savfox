[Setup]
AppId={{C20A6DBA-3741-44E4-B4BB-F11D97320992}
AppName=Savfox Desktop
AppVersion={#AppVersion}
AppPublisher=Savfox
AppPublisherURL=https://github.com/savfox-ai/savfox
VersionInfoVersion={#FileVersion}
DefaultDirName={autopf}\Savfox Desktop
DefaultGroupName=Savfox Desktop
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile=..\..\assets\savfox.ico
UninstallDisplayIcon={app}\savfox-desktop.exe
RestartApplications=no
CloseApplications=no
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Files]
Source: "service.ps1"; DestDir: "{app}"; Check: IsAdminInstallMode; Flags: ignoreversion
Source: "{#Stage}\savfox-desktop.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Stage}\savfox-gateway.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Stage}\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Stage}\scope.txt"; DestDir: "{app}"; DestName: "savfox-all-users"; Check: IsAdminInstallMode; Flags: ignoreversion
Source: "{#Stage}\scope.txt"; DestDir: "{app}"; DestName: "savfox-current-user"; Check: not IsAdminInstallMode; Flags: ignoreversion

[InstallDelete]
Type: files; Name: "{app}\savfox-current-user"; Check: IsAdminInstallMode
Type: files; Name: "{app}\savfox-all-users"; Check: not IsAdminInstallMode

[Icons]
Name: "{group}\Savfox Desktop"; Filename: "{app}\savfox-desktop.exe"; WorkingDir: "{app}"

[Code]
var
  ResumeNeeded: Boolean;

function ServiceAction(Action: String): Boolean;
var
  Script: String;
  Code: Integer;
begin
  Result := True;
  if CompareText(ExpandConstant('{app}'), ExpandConstant('{commonpf64}\Savfox Desktop')) <> 0 then Exit;
  Script := ExpandConstant('{app}\service.ps1');
  if not FileExists(Script) then Exit;
  Result := Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + Script + '" ' + Action,
    ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if not IsAdminInstallMode then Exit;
  ResumeNeeded := True;
  if not ServiceAction('Suspend') then Result := 'Could not stop Savfox Gateway.';
end;

procedure DeinitializeSetup();
begin
  if ResumeNeeded then
    if not ServiceAction('Resume') then
      MsgBox('Could not restart Savfox Gateway. Check the Windows service log.', mbError, MB_OK);
end;

function InitializeUninstall(): Boolean;
begin
  Result := True;
  if IsAdminInstallMode then Result := ServiceAction('Remove');
end;
