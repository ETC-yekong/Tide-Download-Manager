; Inno Setup script for Tide (Windows x64).
;
;   iscc packaging\windows\tide.iss
;
; Per-user install: no elevation, everything lands in
; %LOCALAPPDATA%\Programs\Tide and HKCU. Binaries are taken from
; ..\..\target\release (build them first with scripts\build-release.sh) or from
; the directory given on the command line:
;
;   iscc /DBinDir="C:\build\tide" packaging\windows\tide.iss
;
; Requires Inno Setup 6.3 or newer (for ArchitecturesAllowed=x64compatible).

#define AppName        "Tide"
#define AppVersion     "0.4.0"
#define AppPublisher   "Tide contributors"
#define AppURL         "https://example.invalid/tide"
#define AppExeName     "tide-gui.exe"
#define DaemonName     "tided.exe"
#define HostName       "com.tide.dm"
#define HostFileName   "com.tide.dm"

#ifndef BinDir
  #define BinDir "..\..\target\release"
#endif

[Setup]
AppId={{6E2F0C71-2B4A-4C8E-9F6D-1A3B5C7D9E01}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}
AppUpdatesURL={#AppURL}
VersionInfoVersion={#AppVersion}
DefaultDirName={localappdata}\Programs\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; Per-user only: never ask for admin, never write to Program Files or HKLM.
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\..\target\windows
OutputBaseFilename=Tide-{#AppVersion}-windows-x64-setup
SetupIconFile=compiler:SetupClassicIcon.ico
UninstallDisplayIcon={app}\{#AppExeName}
UninstallDisplayName={#AppName} {#AppVersion}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
AllowNoIcons=yes
; The daemon is a normal user process; nothing here needs elevation.
UsePreviousAppDir=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "autostart"; Description: "Start the Tide daemon when I sign in"; GroupDescription: "Startup:"; Flags: checkedonce
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "browserhost"; Description: "Register the browser extension host (needs an extension ID)"; GroupDescription: "Browser integration:"; Flags: checkedonce

[Files]
Source: "{#BinDir}\tided.exe";     DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\tide.exe";      DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\tide-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\tide-gui.exe";  DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\docs\INSTALL.md";   DestDir: "{app}\docs"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\docs\LINUX.md";     DestDir: "{app}\docs"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Check: HasGui
Name: "{group}\{cm:UninstallProgram,{#AppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon; Check: HasGui

[Registry]
; Autostart for the current user only; removed again on uninstall.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; \
    ValueType: string; ValueName: "{#AppName}"; ValueData: """{app}\{#DaemonName}"""; \
    Flags: uninsdeletevalue; Tasks: autostart

[Run]
; 1. Register the native-messaging host when an extension ID was supplied.
;    `tide-host install` writes the manifests; the registry indirection lives
;    in install.ps1 for the no-Inno path, so keep both in sync (see
;    native-messaging-layout.txt).
Filename: "{app}\tide-host.exe"; \
    Parameters: "install --browser all --extension-id ""{code:GetExtensionId}"""; \
    StatusMsg: "Registering the browser extension host..."; \
    Flags: runhidden waituntilterminated; \
    Check: HasExtensionId and WizardIsTaskSelected('browserhost')

; 2. Offer to start the GUI.
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#AppName}}"; \
    Flags: nowait postinstall skipifsilent; Check: HasGui

[UninstallRun]
; Unhooking the browser must happen before the binaries disappear.
Filename: "{app}\tide-host.exe"; Parameters: "uninstall --browser all"; \
    Flags: runhidden waituntilterminated; \
    RunOnceId: "TideUnregisterHost"

[UninstallDelete]
Type: files; Name: "{app}\docs\INSTALL.md"
Type: files; Name: "{app}\docs\LINUX.md"
Type: dirifempty; Name: "{app}\docs"
Type: dirifempty; Name: "{app}"

[Code]
var
  ExtensionPage: TInputQueryWizardPage;

procedure InitializeWizard;
begin
  ExtensionPage := CreateInputQueryPage(wpSelectTasks,
    'Browser extension',
    'Connect the Tide browser extension',
    'Paste the extension ID shown on chrome://extensions (Chrome, Edge, Brave) ' +
    'or in about:addons for Firefox. Leave the field empty to skip browser ' +
    'integration and wire it up later with tide-host.');
  ExtensionPage.Add('Extension ID:', False);
end;

function GetExtensionId(Param: String): String;
begin
  Result := Trim(ExtensionPage.Values[0]);
end;

function HasExtensionId: Boolean;
begin
  Result := Trim(ExtensionPage.Values[0]) <> '';
end;

function HasGui: Boolean;
begin
  Result := FileExists(ExpandConstant('{app}\tide-gui.exe'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    { Belt and braces: even if tide-host.exe could not run, drop the registry
      indirections that point browsers at our host. }
    RegDeleteKeyIfExists(HKCU, 'Software\Google\Chrome\NativeMessagingHosts\{#HostFileName}');
    RegDeleteKeyIfExists(HKCU, 'Software\Chromium\NativeMessagingHosts\{#HostFileName}');
    RegDeleteKeyIfExists(HKCU, 'Software\Microsoft\Edge\NativeMessagingHosts\{#HostFileName}');
    RegDeleteKeyIfExists(HKCU, 'Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\{#HostFileName}');
    RegDeleteKeyIfExists(HKCU, 'Software\Mozilla\NativeMessagingHosts\{#HostFileName}');
  end;
end;
