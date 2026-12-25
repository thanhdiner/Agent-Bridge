#define Payload GetEnv("FRIEND_PAYLOAD")
[Setup]
AppId={{E4B2830C-E8D8-4ADB-8E5D-6E0A36BC1CF0}
AppName=AgentBridge - ChatGPT Web + Muse
AppVersion=0.1.1-rc.4-selfhost.2
AppPublisher=AgentBridge
DefaultDirName={localappdata}\AgentBridge-Rust\App
DisableDirPage=yes
UsePreviousAppDir=no
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
OutputDir={#Payload}
OutputBaseFilename=AgentBridge-ChatGPT-Muse-0.1.1-rc.4-selfhost.2-Setup-x64
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
SetupIconFile=..\..\src\AgentBridge.Desktop\Assets\agentbridge.ico
UninstallDisplayIcon={app}\agentbridge.exe
CloseApplications=no
RestartApplications=no
InfoBeforeFile=..\..\docs\ChatGPT-Muse-VI.txt
[Files]
Source: "{#Payload}\agentbridge.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\vcruntime140.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\docs\ChatGPT-Muse-VI.txt"; DestDir: "{app}"
[Icons]
Name: "{userprograms}\AgentBridge\Thiết lập ChatGPT và Muse"; Filename: "{app}\agentbridge.exe"; Parameters: "setup"; WorkingDir: "{app}"
Name: "{userprograms}\AgentBridge\AgentBridge"; Filename: "{app}\agentbridge.exe"; Parameters: "gui"; WorkingDir: "{app}"
Name: "{userprograms}\AgentBridge\Hướng dẫn"; Filename: "{app}\ChatGPT-Muse-VI.txt"
[Run]
Filename: "{app}\agentbridge.exe"; Parameters: "setup"; WorkingDir: "{app}"; Description: "Mở thiết lập ngrok và OAuth PIN"; Flags: nowait postinstall skipifsilent
[Code]
function PrepareToInstall(var NeedsRestart: Boolean): String;
var Root: String;
begin
  Root := ExpandConstant('{localappdata}\AgentBridge-Rust');
  Result := '';
  if DirExists(Root + '\App') or DirExists(Root + '\setup') or
     DirExists(Root + '\SharedGateway') or FileExists(Root + '\shared-host.json') or
     FileExists(Root + '\shared-gateway.dat') or FileExists(Root + '\config.json') then
    Result := 'Máy đã có AgentBridge hoặc dữ liệu cấu hình. Dừng để tránh cài đè. Giữ nguyên dữ liệu và kiểm tra bản hiện có.';
end;
