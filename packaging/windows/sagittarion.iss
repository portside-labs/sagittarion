; The Windows installer, built by the Release workflow with Inno Setup 6:
;   iscc /DVersion=1.0.0 /DSourceDir=<folder with Sagittarion.exe> /DOutputDir=<out> packaging\windows\sagittarion.iss
; Installs for the current user by default (no administrator rights needed), or for everyone if chosen.

#ifndef Version
  #define Version "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\..\target\release"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

[Setup]
AppId={{5B7C3B0E-2E61-4C7A-9F3D-6C1E0A9B8D21}
AppName=Sagittarion
AppVersion={#Version}
AppVerName=Sagittarion {#Version}
AppPublisher=Portside Labs LLC
AppPublisherURL=https://portsidelabs.io/sagittarion
AppSupportURL=https://github.com/portside-labs/sagittarion/issues
AppUpdatesURL=https://github.com/portside-labs/sagittarion/releases
DefaultDirName={autopf}\Sagittarion
DefaultGroupName=Sagittarion
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
LicenseFile=..\..\LICENSE
SetupIconFile=..\..\app\assets\icon.ico
UninstallDisplayIcon={app}\Sagittarion.exe
OutputDir={#OutputDir}
OutputBaseFilename=Sagittarion-{#Version}-x64-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\Sagittarion.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\app\assets\icon.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\Sagittarion"; Filename: "{app}\Sagittarion.exe"; IconFilename: "{app}\icon.ico"
Name: "{autodesktop}\Sagittarion"; Filename: "{app}\Sagittarion.exe"; IconFilename: "{app}\icon.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\Sagittarion.exe"; Description: "{cm:LaunchProgram,Sagittarion}"; Flags: nowait postinstall skipifsilent
