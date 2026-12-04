; Installer of the dev container preview of Zed for Windows.
;
; Compiled by the `dev_container_preview_build` workflow, which passes:
;   /DAppVersion=<version> /DSourceDir=<folder of the files> /DOutputDir=<folder of the installer>

#ifndef AppVersion
  #define AppVersion "dev"
#endif
#ifndef SourceDir
  #define SourceDir "."
#endif
#ifndef OutputDir
  #define OutputDir "."
#endif

#define AppName "Zed Dev Container Preview"

[Setup]
AppId={{8F2B6D1C-5E0A-4C57-9B1E-3D7A2C4F6E90}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
DefaultDirName={localappdata}\Programs\{#AppName}
DisableProgramGroupPage=yes
; Installed for the current user, like Zed itself, so no administrator rights are needed.
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=ZedDevContainerPreviewSetup-x64
SetupIconFile=..\..\crates\zed\resources\windows\app-icon-dev.ico
UninstallDisplayIcon={app}\zed.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\zed.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\zed-remote-server-linux-x86_64.gz"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\start-zed.cmd"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\dev-containers.md"; DestDir: "{app}"; Flags: ignoreversion

; The shortcuts start Zed through `start-zed.cmd`, which tells it where the
; remote server of this build is, without setting a variable that an
; installed Zed would read as well.
[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\start-zed.cmd"; WorkingDir: "{app}"; IconFilename: "{app}\zed.exe"; Flags: runminimized
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\start-zed.cmd"; WorkingDir: "{app}"; IconFilename: "{app}\zed.exe"; Flags: runminimized; Tasks: desktopicon

[Run]
Filename: "{app}\start-zed.cmd"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent runminimized
