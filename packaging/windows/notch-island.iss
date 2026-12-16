; Notch Island installer for Windows, built with Inno Setup 6.
;   ISCC /DAppVersion=1.2.3 /DSourceExe=<notch-island.exe> /DLicenseFile=<LICENSE> /DOutputDir=<folder> notch-island.iss
;
; It installs for the current user only (no administrator prompt), adds a Start menu entry, an
; uninstaller under Settings > Apps, and by default starts the app when you sign in. That uses the
; same registry value as the app's own "Start with Windows" switch, so the two stay in step.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceExe
  #define SourceExe "..\..\target\release\notch-island.exe"
#endif
#ifndef LicenseFile
  #define LicenseFile "..\..\LICENSE"
#endif
#ifndef IconFile
  #define IconFile "..\..\assets\icon.ico"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

#define AppExe "notch-island.exe"
#define RunKey "Software\Microsoft\Windows\CurrentVersion\Run"
#define RunValue "NotchIsland"

[Setup]
; Never change the AppId: it is how an update finds the copy it replaces.
AppId={{7C80492E-A588-40B9-A08E-DFD3F25AB3C5}
AppName=Notch Island
AppVersion={#AppVersion}
AppPublisher=Sala-Lander
AppPublisherURL=https://github.com/santbohara/SmartNotch
AppSupportURL=https://github.com/santbohara/SmartNotch/issues
DefaultDirName={autopf}\Notch Island
DisableProgramGroupPage=yes
DisableDirPage=auto
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
LicenseFile={#LicenseFile}
SetupIconFile={#IconFile}
OutputDir={#OutputDir}
OutputBaseFilename=notch-island-{#AppVersion}-windows-x64-setup
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName=Notch Island
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
; The app is stopped by the code below, so Setup does not need to offer to close it.
CloseApplications=no
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "autostart"; Description: "Start Notch Island when I sign in to Windows"; GroupDescription: "Startup:"
Name: "desktopicon"; Description: "Create a &desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; DestName: "{#AppExe}"; Flags: ignoreversion
Source: "{#LicenseFile}"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Notch Island"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\Notch Island"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "{#RunKey}"; ValueType: string; ValueName: "{#RunValue}"; ValueData: """{app}\{#AppExe}"""; Tasks: autostart

[Run]
Filename: "{app}\{#AppExe}"; Description: "Start Notch Island now"; Flags: nowait postinstall skipifsilent

[Code]
// Closes every running copy: first politely (the app quits on WM_CLOSE), then by force.
procedure StopApp;
var
  rc: Integer;
  taskkill: String;
begin
  taskkill := ExpandConstant('{sys}\taskkill.exe');
  Exec(taskkill, '/im {#AppExe}', '', SW_HIDE, ewWaitUntilTerminated, rc);
  Sleep(1500);
  Exec(taskkill, '/f /im {#AppExe}', '', SW_HIDE, ewWaitUntilTerminated, rc);
  Sleep(300);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopApp;
  Result := '';
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  // An update where "start at sign-in" is now unticked must also remove the old entry.
  if (CurStep = ssPostInstall) and not WizardIsTaskSelected('autostart') then
    RegDeleteValue(HKEY_CURRENT_USER, '{#RunKey}', '{#RunValue}');
end;

function InitializeUninstall: Boolean;
begin
  StopApp;
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep <> usPostUninstall then
    exit;
  // Also covers the entry the app writes itself when "Start with Windows" is switched on.
  RegDeleteValue(HKEY_CURRENT_USER, '{#RunKey}', '{#RunValue}');
  if not UninstallSilent then
    if MsgBox('Also delete your Notch Island settings and saved data?' + #13#10 +
              'Choose No to keep them for a later reinstall.', mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      DelTree(ExpandConstant('{userappdata}\NotchIsland'), True, True, True);
end;
