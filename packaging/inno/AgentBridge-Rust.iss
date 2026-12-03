#define AppVersion GetEnv("AGENTBRIDGE_RUST_VERSION")
#define AgentExecutable GetEnv("AGENTBRIDGE_RUST_EXE")
#define OutputDirectory GetEnv("AGENTBRIDGE_RUST_OUTPUT")
#define IconFile "..\..\src\AgentBridge.Desktop\Assets\agentbridge.ico"

[Setup]
AppId={{E4B2830C-E8D8-4ADB-8E5D-6E0A36BC1CF0}
AppName=AgentBridge Rust
AppVersion={#AppVersion}
AppPublisher=AgentBridge
AppPublisherURL=https://github.com/thanhdiner/Agent-Bridge
AppSupportURL=https://github.com/thanhdiner/Agent-Bridge/issues
DefaultDirName={localappdata}\AgentBridge-Rust\App
DefaultGroupName=AgentBridge Rust
AllowNoIcons=yes
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
OutputDir={#OutputDirectory}
OutputBaseFilename=AgentBridge-Rust-Setup-win-x64
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
SetupIconFile={#IconFile}
UninstallDisplayIcon={app}\agentbridge.exe
CloseApplications=yes
CloseApplicationsFilter=agentbridge.exe
RestartApplications=no

[Files]
Source: "{#AgentExecutable}"; DestDir: "{app}"; DestName: "agentbridge.exe"; Flags: ignoreversion

[Tasks]
Name: "autostart"; Description: "Start AgentBridge Rust when I sign in to Windows"; Flags: unchecked

[Icons]
Name: "{group}\AgentBridge Rust"; Filename: "{app}\agentbridge.exe"; Parameters: "gui"; WorkingDir: "{app}"
Name: "{userstartup}\AgentBridge Rust"; Filename: "{app}\agentbridge.exe"; Parameters: "gui --hidden"; WorkingDir: "{app}"; Tasks: autostart

[Run]
Filename: "{app}\agentbridge.exe"; Parameters: "gui"; WorkingDir: "{app}"; Description: "Open AgentBridge Rust"; Flags: nowait postinstall skipifsilent
