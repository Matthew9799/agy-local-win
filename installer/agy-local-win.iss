[Setup]
AppId={{8F9C2B3D-4E51-4A10-B7E2-119A6C442001}
AppName=Antigravity Local
AppVersion=2.3.0
AppPublisher=Antigravity Local
DefaultDirName={localappdata}\Programs\AgyLocal
DefaultGroupName=Antigravity Local
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
OutputDir=..\dist
OutputBaseFilename=agy-local-win-setup-x64
SetupIconFile=..\static\app.ico
UninstallDisplayIcon={app}\agy-local-win.exe

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a &Desktop shortcut"; GroupDescription: "Additional shortcuts:"

[Dirs]
; Reserve dedicated data, engine, download staging, and protected model directories
Name: "{localappdata}\AgyLocal"; Flags: uninsneveruninstall
Name: "{localappdata}\AgyLocal\models"; Flags: uninsneveruninstall
Name: "{localappdata}\AgyLocal\downloads"; Flags: uninsneveruninstall
Name: "{localappdata}\AgyLocal\engines"; Flags: uninsneveruninstall
Name: "{localappdata}\AgyLocal\engines\rocm-deps"; Flags: uninsneveruninstall
Name: "{localappdata}\AgyLocal\logs"; Flags: uninsneveruninstall
Name: "{localappdata}\AgyLocal\shared"; Flags: uninsneveruninstall
Name: "{localappdata}\AgyLocal\shared_skills"; Flags: uninsneveruninstall

[Files]
Source: "..\target\x86_64-pc-windows-msvc\release\agy-local-win.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-PROPRIETARY.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\Antigravity Local"; Filename: "{app}\agy-local-win.exe"
Name: "{group}\Antigravity Local (Headless Server)"; Filename: "{app}\agy-local-win.exe"; Parameters: "serve --port 8090"
Name: "{group}\Uninstall Antigravity Local"; Filename: "{uninstallexe}"
Name: "{autodesktop}\Antigravity Local"; Filename: "{app}\agy-local-win.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\agy-local-win.exe"; Description: "Launch Antigravity Local"; Flags: nowait postinstall skipifsilent
