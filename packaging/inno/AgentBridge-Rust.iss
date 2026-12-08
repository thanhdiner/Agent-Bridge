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
SetupLogging=yes

[Files]
Source: "{#AgentExecutable}"; DestDir: "{app}"; DestName: "agentbridge.exe"; Flags: ignoreversion
Source: "..\..\scripts\installer\install-external-mcp.ps1"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\scripts\installer\rust-shared-external.json"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\scripts\installer\rust-browser-pack.json"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\scripts\installer\rust-browser-pack-lock.json"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\docs\AUTH0-SETUP-VI.md"; DestDir: "{app}\docs"; Flags: ignoreversion

[Tasks]
Name: "autostart"; Description: "Start AgentBridge Rust when I sign in to Windows"; Flags: unchecked
Name: "fullpack"; Description: "Full Pack (recommended, up to 181 tools)"; GroupDescription: "Tool pack"; Flags: exclusive
Name: "corepack"; Description: "Core (skip dependency downloads)"; GroupDescription: "Tool pack"; Flags: exclusive unchecked

[Icons]
Name: "{group}\AgentBridge Rust"; Filename: "{app}\agentbridge.exe"; Parameters: "gui"; WorkingDir: "{app}"
Name: "{group}\AgentBridge Self-host Setup"; Filename: "{app}\agentbridge.exe"; Parameters: "setup"; WorkingDir: "{app}"
Name: "{userstartup}\AgentBridge Rust"; Filename: "{app}\agentbridge.exe"; Parameters: "gui --hidden"; WorkingDir: "{app}"; Tasks: autostart

[Run]
Filename: "{app}\agentbridge.exe"; Parameters: "setup"; WorkingDir: "{app}"; Description: "Open the AgentBridge self-host Setup Wizard"; Flags: nowait postinstall skipifsilent; Check: ShowFirstRunWizard
Filename: "{app}\agentbridge.exe"; Parameters: "gui"; WorkingDir: "{app}"; Description: "Open AgentBridge Rust"; Flags: nowait postinstall skipifsilent; Check: not ShowFirstRunWizard

[Code]
var
  ExternalMcpSetupFailed: Boolean;

procedure PackOutput(const Line: String; const Error, FirstLine: Boolean);
begin
  Log(Line);
  if not Error and (Pos('AgentBridge: ', Line) = 1) then
    WizardForm.StatusLabel.Caption := Copy(Line, 14, Length(Line));
end;

function UpdateReadyMemo(Space, NewLine, MemoUserInfoInfo, MemoDirInfo, MemoTypeInfo,
  MemoComponentsInfo, MemoGroupInfo, MemoTasksInfo: String): String;
begin
  Result := MemoDirInfo + NewLine + NewLine + MemoTasksInfo;
  if WizardIsTaskSelected('fullpack') then
    Result := Result + NewLine + NewLine +
      'Full Pack downloads about 50 MiB for the browser tools on a new profile.' + NewLine +
      'Allow up to 450 MiB if a browser, Git and PowerShell 7 also need to be downloaded.';
end;

function ShowFirstRunWizard: Boolean;
begin
  Result := not FileExists(ExpandConstant('{localappdata}\AgentBridge-Rust\shared-gateway.dat'))
    and not FileExists(ExpandConstant('{localappdata}\AgentBridge-Rust\shared-host.json'));
end;

function GetCustomSetupExitCode: Integer;
begin
  Result := 0;
  if ExternalMcpSetupFailed and WizardSilent then
    Result := 10;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ScriptPath: String;
  ResultCode: Integer;
  Completed: Boolean;
begin
  if (CurStep <> ssPostInstall) or not WizardIsTaskSelected('fullpack') then
    Exit;

  ScriptPath := ExpandConstant('{app}\install-external-mcp.ps1');
  WizardForm.StatusLabel.Caption := 'Installing external MCP tools...';
  repeat
    ResultCode := -1;
    Completed := False;
    try
      Completed := ExecAndLogOutput(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
        '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + ScriptPath + '" -RustShared',
        ExpandConstant('{app}'), SW_SHOWNORMAL, ewWaitUntilTerminated, ResultCode, @PackOutput);
    except
      Log(GetExceptionMessage);
    end;
    ExternalMcpSetupFailed := not Completed or (ResultCode <> 0);
    if not ExternalMcpSetupFailed then
      Exit;
    Log(Format('External MCP setup did not complete (code %d).', [ResultCode]));
    if WizardSilent then
      Exit;
  until MsgBox('External MCP setup could not finish. Choose Retry to try again, or Cancel to finish installing AgentBridge.' + #13#10#13#10 +
    'Setup log: ' + ExpandConstant('{log}'),
    mbError, MB_RETRYCANCEL) = IDCANCEL;
end;
