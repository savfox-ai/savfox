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
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Files]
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
