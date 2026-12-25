use std::{
    collections::BTreeMap,
    env,
    fs::File,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use chrono::{DateTime, Utc};
use process_wrap::tokio::{ChildWrapper, CommandWrap, CreationFlags, JobObject, KillOnDrop};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{OwnedSemaphorePermit, Semaphore, watch},
};
use uuid::Uuid;
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE},
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    System::Threading::{CREATE_NEW_CONSOLE, GetCurrentProcess, OpenProcessToken},
};

use crate::{
    external::{executable, managed_command},
    files::{self, Workspaces},
    tools::{ToolError, ToolResult, parse, within},
};

const MAX_SESSIONS: usize = 32;
const MAX_CONCURRENT: usize = 4;
const RETENTION: Duration = Duration::from_secs(15 * 60);
const COMMAND: &str = r#"
$utf8 = [Text.UTF8Encoding]::new($false)
[Console]::InputEncoding = $utf8
[Console]::OutputEncoding = $utf8
$OutputEncoding = $utf8
& ([ScriptBlock]::Create([Console]::In.ReadToEnd()))
if ($?) { exit 0 }
if ($LASTEXITCODE -is [int] -and $LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
exit 1
"#;
const VISIBLE_RUNNER: &str = r#"
param([string]$ScriptPath,[string]$LogPath)
try { Start-Transcript -LiteralPath $LogPath -ErrorAction Stop | Out-Null }
catch { [Console]::Error.WriteLine('The visible session transcript could not be started.'); exit 1 }
$status = 0
try {
    & $ScriptPath
    if (!$?) { $status = if ($LASTEXITCODE -is [int] -and $LASTEXITCODE -ne 0) { $LASTEXITCODE } else { 1 } }
} catch {
    $status = 1
    Write-Error -ErrorRecord $_
} finally { Stop-Transcript -ErrorAction SilentlyContinue | Out-Null }
exit $status
"#;

pub struct Sessions {
    sessions: Mutex<BTreeMap<Uuid, Arc<Session>>>,
    running: Arc<Semaphore>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            sessions: Mutex::default(),
            running: Arc::new(Semaphore::new(MAX_CONCURRENT)),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartArgs {
    working_directory: PathBuf,
    script: String,
    timeout_seconds: Option<i32>,
    max_output_bytes: Option<i32>,
    elevated: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionArgs {
    session_id: String,
    stdout_offset: Option<u64>,
    stderr_offset: Option<u64>,
    max_output_bytes: Option<i32>,
}

struct Running {
    child: Box<dyn ChildWrapper>,
    workdir: PathBuf,
    script: String,
    timeout: Duration,
    limit: usize,
    _directory: File,
    _permit: OwnedSemaphorePermit,
}

struct Session {
    id: Uuid,
    started: DateTime<Utc>,
    start: Instant,
    limit: usize,
    status: Mutex<State>,
    cancel: watch::Sender<bool>,
    done: watch::Sender<bool>,
}

#[derive(Default)]
struct State {
    streams: [Vec<u8>; 2],
    terminal: Option<Terminal>,
    truncated: bool,
}

struct Terminal {
    name: &'static str,
    completed: DateTime<Utc>,
    expiry: Instant,
    exit_code: Option<i32>,
    output_incomplete: bool,
}

impl Sessions {
    #[cfg(feature = "dev-execution")]
    pub(crate) fn completion(&self, id: &str) -> Option<watch::Receiver<bool>> {
        let id = Uuid::parse_str(id).ok()?;
        self.sessions
            .lock()
            .unwrap()
            .get(&id)
            .map(|s| s.done.subscribe())
    }

    pub async fn execute(&self, workspaces: &Workspaces, command: &str, args: Value) -> ToolResult {
        match command {
            "PowerShellExecuteVisibleCommand" => {
                self.execute_visible(workspaces, parse(args)?).await
            }
            "PowerShellExecuteCommand" => {
                let run = self.launch(workspaces, parse(args)?)?;
                let workdir = run.workdir.clone();
                let session = Arc::new(Session::new(run.limit));
                run.execute(&session).await;
                Ok(session.execution_result(&workdir))
            }
            "PowerShellStartCommand" => {
                let run = self.launch(workspaces, parse(args)?)?;
                let session = Arc::new(Session::new(run.limit));
                let id = session.id;
                let started = session.started;
                let mut registry = self.sessions.lock().unwrap();
                registry.retain(|_, session| !session.expired());
                if registry.len() >= MAX_SESSIONS
                    && let Some(oldest) = registry
                        .values()
                        .filter(|entry| *entry.done.borrow())
                        .min_by_key(|entry| entry.start)
                        .map(|entry| entry.id)
                {
                    registry.remove(&oldest);
                }
                registry.insert(id, session.clone());
                tokio::spawn(async move {
                    run.execute(&session).await;
                });
                Ok(
                    json!({"sessionId":id.to_string(),"state":"running","startedAt":started.to_rfc3339()}),
                )
            }
            "PowerShellStatusCommand" | "PowerShellCancelCommand" => {
                let args: SessionArgs = parse(args)?;
                let id = Uuid::parse_str(&args.session_id)
                    .map_err(|_| ToolError::invalid("sessionId must be a UUID"))?;
                let session = self
                    .sessions
                    .lock()
                    .unwrap()
                    .get(&id)
                    .cloned()
                    .filter(|session| !session.expired())
                    .ok_or_else(|| {
                        ToolError::new(
                            "SESSION_NOT_FOUND",
                            "PowerShell session is unavailable on this device",
                        )
                    })?;
                let cap = within(
                    args.max_output_bytes.unwrap_or(65_536),
                    1,
                    262_144,
                    "maxOutputBytes",
                )? as usize;
                if command == "PowerShellCancelCommand" {
                    let mut done = session.done.subscribe();
                    session.cancel.send_replace(true);
                    let _ = done.wait_for(|finished| *finished).await;
                }
                session.result(
                    args.stdout_offset.unwrap_or_default(),
                    args.stderr_offset.unwrap_or_default(),
                    cap,
                )
            }
            _ => unreachable!("registered PowerShell command"),
        }
    }

    async fn execute_visible(&self, workspaces: &Workspaces, args: StartArgs) -> ToolResult {
        if args.elevated.unwrap_or(false) {
            return Err(ToolError::new(
                "ELEVATION_NOT_SUPPORTED",
                "Visible PowerShell under Rust runs as the signed-in user",
            ));
        }
        let (seconds, cap) = validate_start(&args)?;
        let checked = workspaces.check(&args.working_directory, true)?;
        let _directory = files::pin_directory(&checked.path).map_err(ToolError::io)?;
        deny_elevated()?;
        let executable = powershell_path(&checked.path)?;
        let _permit = self.running.clone().try_acquire_owned().map_err(|_| {
            ToolError::new(
                "COMMAND_CAPACITY_EXCEEDED",
                "All PowerShell execution slots are in use",
            )
        })?;
        let temp = tempfile::tempdir().map_err(ToolError::io)?;
        let script = temp.path().join("script.ps1");
        let runner = temp.path().join("runner.ps1");
        let log = temp.path().join("output.log");
        std::fs::write(&script, args.script).map_err(ToolError::io)?;
        std::fs::write(&runner, VISIBLE_RUNNER).map_err(ToolError::io)?;
        let mut command = environment(executable, &checked.path);
        command
            .args(["-NoLogo", "-NoProfile", "-File"])
            .arg(&runner)
            .arg(&script)
            .arg(&log);
        let mut wrap = CommandWrap::from(command);
        wrap.wrap(CreationFlags(CREATE_NEW_CONSOLE))
            .wrap(KillOnDrop)
            .wrap(JobObject);
        let start = Instant::now();
        let mut child = wrap
            .spawn()
            .map_err(|error| ToolError::new("POWERSHELL_START_FAILED", error.to_string()))?;
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let deadline = tokio::time::sleep(Duration::from_secs(seconds));
        tokio::pin!(deadline);
        let (exit, timed_out, oversize) = loop {
            tokio::select! {
                result=child.wait()=>break (result.map_err(ToolError::io)?.code(),false,false),
                _=&mut deadline=>break (None,true,false),
                _=interval.tick()=>{
                    if log.metadata().is_ok_and(|meta|meta.len()>16*1024*1024) {break (None,false,true);}
                }
            }
        };
        drop(child);
        let mut bytes = Vec::new();
        use std::io::Read;
        match std::fs::File::open(&log) {
            Ok(file) => {
                file.take((cap + 1) as u64)
                    .read_to_end(&mut bytes)
                    .map_err(ToolError::io)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(ToolError::io(error)),
        }
        let text = String::from_utf8_lossy(&bytes);
        let end = files::json_text_prefix(&text, cap, &mut (6 * 1024 * 1024));
        Ok(
            json!({"workingDirectory":checked.path,"success":exit==Some(0)&&!timed_out&&!oversize,
            "exitCode":exit,"stdout":&text[..end],"stderr":if oversize{"Visible transcript limit reached"}else{""},
            "durationMs":start.elapsed().as_millis(),"timedOut":timed_out,
            "truncated":oversize||end<text.len(),"bytesReturned":end}),
        )
    }

    fn launch(&self, workspaces: &Workspaces, args: StartArgs) -> ToolResult<Running> {
        let (timeout, limit) = validate_start(&args)?;
        let checked = workspaces.check(&args.working_directory, true)?;
        let directory = files::pin_directory(&checked.path).map_err(ToolError::io)?;
        deny_elevated()?;
        let executable = powershell_path(&checked.path)?;
        let permit = self.running.clone().try_acquire_owned().map_err(|_| {
            ToolError::new(
                "COMMAND_CAPACITY_EXCEEDED",
                "All PowerShell execution slots are in use",
            )
        })?;
        let mut command = environment(executable, &checked.path);
        command
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                COMMAND,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = managed_command(command)
            .spawn()
            .map_err(|error| ToolError::new("POWERSHELL_START_FAILED", error.to_string()))?;
        Ok(Running {
            child,
            workdir: checked.path.clone(),
            script: args.script,
            timeout: Duration::from_secs(timeout),
            limit,
            _directory: directory,
            _permit: permit,
        })
    }
}

fn validate_start(args: &StartArgs) -> ToolResult<(u64, usize)> {
    let timeout = within(
        args.timeout_seconds.unwrap_or(120),
        1,
        900,
        "timeoutSeconds",
    )? as u64;
    let limit = within(
        args.max_output_bytes.unwrap_or(1_048_576),
        1024,
        4_194_304,
        "maxOutputBytes",
    )? as usize;
    if args.script.trim().is_empty()
        || args.script.encode_utf16().count() > 65_536
        || args.script.contains('\0')
    {
        return Err(ToolError::invalid(
            "script must be non-empty, contain no NUL and be at most 65536 UTF-16 code units",
        ));
    }
    Ok((timeout, limit))
}

fn environment(executable: PathBuf, workdir: &Path) -> Command {
    let mut command = Command::new(executable);
    command.current_dir(workdir).env_clear();
    for key in [
        "SystemRoot",
        "SystemDrive",
        "WINDIR",
        "ComSpec",
        "PATHEXT",
        "TEMP",
        "TMP",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramData",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "USERPROFILE",
        "USERNAME",
        "HOMEDRIVE",
        "HOMEPATH",
        "COMPUTERNAME",
    ] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    if let Some(paths) = env::var_os("PATH") {
        let paths = env::split_paths(&paths).filter(|path| path.is_absolute());
        if let Ok(paths) = env::join_paths(paths) {
            command.env("PATH", paths);
        }
    }
    command.env("POWERSHELL_TELEMETRY_OPTOUT", "1");
    command
}

impl Running {
    async fn execute(mut self, session: &Session) {
        let mut input = self.child.stdin().take().expect("piped PowerShell input");
        let stdout = self.child.stdout().take().expect("piped PowerShell output");
        let stderr = self
            .child
            .stderr()
            .take()
            .expect("piped PowerShell error stream");
        let mut cancel = session.cancel.subscribe();
        let outcome = tokio::select! {
            result = async {
                tokio::join!(
                    self.child.wait(), session.drain(stdout, 0), session.drain(stderr, 1),
                    async move {
                        let _ = input.write_all(self.script.as_bytes()).await;
                        let _ = input.shutdown().await;
                    },
                )
            } => {
                let status = result.0.ok();
                let state = if status.as_ref().is_some_and(|status| status.success()) { "completed" } else { "failed" };
                (state, status.and_then(|status| status.code()), result.1.is_err() || result.2.is_err())
            }
            _ = tokio::time::sleep(self.timeout) => ("timedOut", None, true),
            _ = cancel.wait_for(|requested| *requested) => ("cancelled", None, true),
        };
        // The job object also terminates descendants that still hold an inherited pipe.
        drop(self.child);
        session.status.lock().unwrap().terminal = Some(Terminal {
            name: outcome.0,
            completed: SystemTime::now().into(),
            expiry: Instant::now() + RETENTION,
            exit_code: outcome.1,
            output_incomplete: outcome.2,
        });
        session.done.send_replace(true);
    }
}

impl Session {
    fn new(limit: usize) -> Self {
        Self {
            id: Uuid::new_v4(),
            started: SystemTime::now().into(),
            start: Instant::now(),
            limit,
            status: Mutex::default(),
            cancel: watch::channel(false).0,
            done: watch::channel(false).0,
        }
    }

    fn expired(&self) -> bool {
        self.status
            .lock()
            .unwrap()
            .terminal
            .as_ref()
            .is_some_and(|state| Instant::now() > state.expiry)
    }

    async fn drain(&self, mut pipe: impl AsyncRead + Unpin, index: usize) -> std::io::Result<()> {
        let mut chunk = vec![0; 8192];
        loop {
            let count = pipe.read(&mut chunk).await?;
            if count == 0 {
                return Ok(());
            }
            let mut state = self.status.lock().unwrap();
            let used = state.streams[0].len() + state.streams[1].len();
            let keep = count.min(self.limit - used);
            state.streams[index].extend_from_slice(&chunk[..keep]);
            state.truncated |= keep < count;
        }
    }

    fn result(&self, stdout_offset: u64, stderr_offset: u64, cap: usize) -> ToolResult {
        let state = self.status.lock().unwrap();
        let terminal = state.terminal.as_ref();
        let (stdout, next_out) = output_page(&state.streams[0], stdout_offset, cap)?;
        let (stderr, next_err) = output_page(
            &state.streams[1],
            stderr_offset,
            cap.saturating_sub(stdout.len()),
        )?;
        let invalid = state.streams.iter().any(|stream| {
            std::str::from_utf8(stream)
                .err()
                .is_some_and(|error| error.error_len().is_some() || terminal.is_some())
        });
        Ok(
            json!({"sessionId":self.id.to_string(),"state":terminal.map_or("running", |state| state.name),
            "startedAt":self.started.to_rfc3339(),"completedAt":terminal.map(|state| state.completed.to_rfc3339()),
            "exitCode":terminal.and_then(|state| state.exit_code),"stdout":stdout,"stderr":stderr,
            "nextStdoutOffset":next_out,"nextStderrOffset":next_err,"truncated":state.truncated,
            "invalidUtf8":invalid,"outputIncomplete":terminal.is_some_and(|state| state.output_incomplete)}),
        )
    }

    fn execution_result(&self, working_directory: &Path) -> Value {
        let state = self.status.lock().unwrap();
        let terminal = state.terminal.as_ref().expect("execution has finished");
        let mut encoded = 8 * 1024 * 1024;
        let out = String::from_utf8_lossy(&state.streams[0]);
        let err = String::from_utf8_lossy(&state.streams[1]);
        let out_end = files::json_text_prefix(&out, self.limit, &mut encoded);
        let err_end = files::json_text_prefix(&err, self.limit - out_end, &mut encoded);
        json!({"workingDirectory":working_directory,"success":terminal.name=="completed",
            "exitCode":terminal.exit_code,"stdout":&out[..out_end],"stderr":&err[..err_end],
            "durationMs":self.start.elapsed().as_millis(),"timedOut":terminal.name=="timedOut",
            "truncated":state.truncated || out_end<out.len() || err_end<err.len(),
            "bytesReturned":out_end+err_end})
    }
}

fn output_page(bytes: &[u8], offset: u64, cap: usize) -> ToolResult<(String, usize)> {
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    if start > bytes.len() || bytes.get(start).is_some_and(|byte| byte & 0xc0 == 0x80) {
        return Err(ToolError::invalid(
            "Output offset is not a valid byte boundary",
        ));
    }
    let bytes = &bytes[start..];
    let mut end = bytes.len().min(cap);
    while bytes.get(end).is_some_and(|byte| byte & 0xc0 == 0x80) && end > 0 {
        end -= 1;
    }
    if let Err(error) = std::str::from_utf8(&bytes[..end])
        && error.error_len().is_none()
    {
        end = error.valid_up_to();
    }
    Ok((
        String::from_utf8_lossy(&bytes[..end]).into_owned(),
        start + end,
    ))
}

fn powershell_path(workspace: &Path) -> ToolResult<PathBuf> {
    let installed = env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .and_then(|base| executable(&base.join("PowerShell/7/pwsh.exe")));
    let path = installed
        .or_else(|| executable(Path::new("pwsh.exe")))
        .or_else(|| crate::external::installed_dependency("powershell"))
        .ok_or_else(|| {
            ToolError::new(
                "POWERSHELL_NOT_AVAILABLE",
                "PowerShell 7 (pwsh.exe) is not installed",
            )
        })?;
    let workspace = workspace.canonicalize().map_err(ToolError::io)?;
    let path = path.canonicalize().map_err(ToolError::io)?;
    let matches_workdir = |candidate: &Path| {
        candidate
            .to_string_lossy()
            .eq_ignore_ascii_case(&workspace.to_string_lossy())
    };
    // At a drive root, executables installed below it still come from absolute PATH entries.
    let installed_in_workdir = if workspace.parent().is_none() {
        path.parent().is_some_and(matches_workdir)
    } else {
        path.ancestors().any(matches_workdir)
    };
    if installed_in_workdir {
        return Err(ToolError::new(
            "ACCESS_DENIED",
            "PowerShell must be installed outside the command working directory",
        ));
    }
    Ok(path)
}

#[cfg(test)]
mod working_directory_tests {
    use super::*;

    #[test]
    fn installed_powershell_can_run_from_its_volume_root() {
        let Some(executable) = env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .and_then(|root| executable(&root.join("PowerShell/7/pwsh.exe")))
            .or_else(|| executable(Path::new("pwsh.exe")))
            .and_then(|path| path.canonicalize().ok())
        else {
            return;
        };
        let parent = executable.parent().unwrap();
        let drive = parent.ancestors().last().unwrap();
        if parent == drive {
            return;
        }
        assert_eq!(powershell_path(drive).unwrap(), executable);
        assert_eq!(powershell_path(parent).unwrap_err().code(), "ACCESS_DENIED");
    }
}

pub(crate) fn deny_elevated() -> ToolResult<()> {
    let mut token = HANDLE::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0;
    let result = unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).and_then(|()| {
            let result = GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            );
            let _ = CloseHandle(token);
            result
        })
    };
    if result.is_err() || elevation.TokenIsElevated != 0 {
        return Err(ToolError::new(
            "ACCESS_DENIED",
            "PowerShell execution requires a non-elevated Windows agent",
        ));
    }
    Ok(())
}
