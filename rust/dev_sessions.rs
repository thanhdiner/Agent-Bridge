use std::path::{Component, Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    files::{self, Workspaces},
    powershell::Sessions,
    tools::{ToolError, ToolResult, parse, within},
};

const RUN: &str = r#"
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$plan = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__PLAN__')) | ConvertFrom-Json
$children = [Collections.Generic.List[object]]::new()
$http = $null
try {
    foreach ($item in $plan.commands) {
        $stdout = [IO.Path]::Combine($plan.sessionDirectory,$item.name+'.stdout.log')
        $stderr = [IO.Path]::Combine($plan.sessionDirectory,$item.name+'.stderr.log')
        $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes([string]$item.command))
        $options = @{
          FilePath=[IO.Path]::Combine($PSHOME,'pwsh.exe'); WindowStyle='Hidden'; WorkingDirectory=$item.workingDirectory
          ArgumentList=@('-NoLogo','-NoProfile','-NonInteractive','-EncodedCommand',$encoded)
          RedirectStandardOutput=$stdout; RedirectStandardError=$stderr; PassThru=$true
        }
        $process = Start-Process @options
        $children.Add(@{process=$process; name=$item.name; processId=$process.Id;
            workingDirectory=$item.workingDirectory; stdoutPath=$stdout; stderrPath=$stderr})
    }
    $plan.PSObject.Properties.Remove('commands')
    $plan | Add-Member -NotePropertyName startedAt -NotePropertyValue ([DateTimeOffset]::UtcNow.ToString('o'))
    $plan | Add-Member -NotePropertyName children -NotePropertyValue @($children | ForEach-Object {
        @{name=$_.name; processId=$_.processId; workingDirectory=$_.workingDirectory;
          stdoutPath=$_.stdoutPath; stderrPath=$_.stderrPath}
    })
    $metadata = ($plan | ConvertTo-Json -Compress -Depth 10)
    $stream = [IO.FileStream]::new([IO.Path]::Combine($plan.sessionDirectory,'session.json'),[IO.FileMode]::CreateNew)
    $writer = [IO.StreamWriter]::new($stream,[Text.UTF8Encoding]::new($false))
    try { $writer.WriteLine($metadata) } finally { $writer.Dispose() }
    $metadata
    $handler = [Net.Http.HttpClientHandler]::new()
    $handler.AllowAutoRedirect = $false
    $handler.UseProxy = $false
    $http = [Net.Http.HttpClient]::new($handler)
    $http.Timeout = [TimeSpan]::FromSeconds(2)
    $nextBeat = [DateTime]::UtcNow
    do {
        $total = 0L
        $running = $false
        $states = @($children | ForEach-Object {
            $entry = $_
            foreach ($file in @($entry.stdoutPath,$entry.stderrPath)) {
                if ([IO.File]::Exists($file)) { $total += ([IO.FileInfo]::new($file)).Length }
            }
            $active = !$entry.process.HasExited
            if ($active) { $running = $true }
            @{name=$entry.name; processId=$entry.processId; running=$active;
              exitCode=if($active){$null}else{$entry.process.ExitCode}}
        })
        if ($total -gt 33554432) { throw 'Dev session log size exceeded 32 MiB.' }
        if (!$running -or [DateTime]::UtcNow -ge $nextBeat) {
            $reports = @($plan.healthChecks | Where-Object { $_ } | ForEach-Object {
                $check = $_
                if ($check.url) {
                    try {
                        $response=$http.GetAsync([string]$check.url,[Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
                        try { @{name=$check.name;type='http';target=$check.url;healthy=$response.IsSuccessStatusCode;
                            statusCode=[int]$response.StatusCode;error=$null} }
                        finally { $response.Dispose() }
                    } catch { @{name=$check.name;type='http';target=$check.url;healthy=$false;statusCode=$null;error=$_.Exception.Message} }
                } else {
                    $client = [Net.Sockets.TcpClient]::new()
                    try {
                        $task = $client.ConnectAsync([string]$check.host,[int]$check.port)
                        $healthy = $task.Wait(2000) -and $client.Connected
                        @{name=$check.name;type='tcp';target=($check.host+':'+$check.port);healthy=$healthy;statusCode=$null}
                    } catch { @{name=$check.name;type='tcp';target=($check.host+':'+$check.port);healthy=$false;error=$_.Exception.Message} }
                    finally { $client.Dispose() }
                }
            })
            @{type='heartbeat';timestamp=[DateTimeOffset]::UtcNow.ToString('o');children=$states;
              ready=!(($reports | Where-Object { !$_.healthy }) | Select-Object -First 1);healthChecks=$reports} |
              ConvertTo-Json -Compress -Depth 8
            $nextBeat = [DateTime]::UtcNow.AddSeconds(2)
        }
        if ($running) { Start-Sleep -Milliseconds 250 }
    } while ($running)
    if ($states | Where-Object { $_.exitCode -ne 0 }) { exit 1 }
} finally {
    if ($null -ne $http) { $http.Dispose() }
    foreach ($entry in $children) {
        try { if (!$entry.process.HasExited) { $entry.process.Kill($true) } }
        finally { $entry.process.Dispose() }
    }
}
"#;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    action: String,
    path: Option<PathBuf>,
    config_relative_path: Option<PathBuf>,
    profile_name: Option<String>,
    session_id: Option<String>,
    stdout_offset: Option<u64>,
    stderr_offset: Option<u64>,
    max_output_bytes: Option<i32>,
    timeout_seconds: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    commands: Vec<Child>,
    #[serde(default)]
    health_checks: Vec<Health>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Child {
    name: String,
    command: String,
    working_directory: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Health {
    name: Option<String>,
    url: Option<String>,
    port: Option<u16>,
    host: Option<String>,
}

pub async fn execute(workspaces: &Workspaces, shell: &Sessions, input: Value) -> ToolResult {
    let args: Args = parse(input)?;
    let action = args.action.trim().to_ascii_lowercase();
    if matches!(action.as_str(), "status" | "stop") {
        let id = args
            .session_id
            .as_deref()
            .ok_or_else(|| ToolError::invalid("sessionId is required"))?;
        if action == "stop" {
            return shell
                .execute(
                    workspaces,
                    "PowerShellCancelCommand",
                    json!({"sessionId":id}),
                )
                .await;
        }
        let cap = within(
            args.max_output_bytes.unwrap_or(262_144),
            4,
            262_144,
            "maxOutputBytes",
        )?;
        return shell.execute(workspaces,"PowerShellStatusCommand",json!({"sessionId":id,
            "stdoutOffset":args.stdout_offset.unwrap_or_default(),"stderrOffset":args.stderr_offset.unwrap_or_default(),
            "maxOutputBytes":cap})).await;
    }
    if !matches!(action.as_str(), "init" | "start") {
        return Err(ToolError::invalid(
            "action must be init, start, status, or stop",
        ));
    }
    let root = workspaces.check(
        args.path
            .as_deref()
            .ok_or_else(|| ToolError::invalid("path is required"))?,
        true,
    )?;
    let _root = files::pin_directory(&root.path).map_err(ToolError::io)?;
    let rel = args
        .config_relative_path
        .as_deref()
        .unwrap_or(Path::new(".agentbridge/dev-sessions.json"));
    if !relative(rel) || rel.as_os_str().is_empty() || rel == Path::new(".") {
        return Err(ToolError::invalid("Invalid configRelativePath"));
    }
    let path = root.path.join(rel);
    let config = workspaces.check(&path, action == "init")?;
    if action == "init" {
        if files::metadata(&config.path)?.is_some() {
            return Ok(json!({"data":{"created":false,"path":path,"reason":"already_exists"}}));
        }
        let content = serde_json::to_vec_pretty(&json!({"profiles":{"default":{"commands":[{"name":"app","command":"npm run dev","workingDirectory":"."}],
            "healthChecks":[{"name":"app","url":"http://localhost:3000"}]}}})).unwrap();
        workspaces.execute(
            "CreateDirectoryCommand",
            json!({"path":path.parent(),"recursive":true}),
        )?;
        let fresh = workspaces.check(&path, true)?;
        match files::save_bytes(&fresh.path, &content, None) {
            Ok(()) => return Ok(json!({"data":{"created":true,"path":path}})),
            Err(error) if error.code() == "FILE_ALREADY_EXISTS" => {
                return Ok(json!({"data":{"created":false,"path":path,"reason":"already_exists"}}));
            }
            Err(error) => return Err(error),
        }
    }
    let timeout = within(
        args.timeout_seconds.unwrap_or(900),
        30,
        900,
        "timeoutSeconds",
    )?;
    let profile = args.profile_name.as_deref().unwrap_or("default");
    if !identifier(profile) {
        return Err(ToolError::invalid("Invalid profileName"));
    }
    let bytes = files::read_bounded_file(&config.path, 128 * 1024)?;
    let document: Value = serde_json::from_str(files::utf8(&bytes)?)
        .map_err(|_| ToolError::invalid("Dev session config has invalid JSON"))?;
    let plan: Profile = parse(document["profiles"][profile].clone())?;
    if plan.commands.is_empty() || plan.commands.len() > 12 || plan.health_checks.len() > 20 {
        return Err(ToolError::invalid(
            "A profile requires 1 to 12 commands and at most 20 health checks",
        ));
    }
    let mut names = std::collections::BTreeSet::new();
    let mut commands = Vec::new();
    for command in plan.commands {
        if !identifier(&command.name)
            || !names.insert(command.name.to_ascii_lowercase())
            || command.command.trim().is_empty()
            || command.command.contains('\0')
            || command.command.encode_utf16().count() > 4096
        {
            return Err(ToolError::invalid(
                "Each command requires a unique file-safe name and 1 to 4096 script characters",
            ));
        }
        let directory = command
            .working_directory
            .as_deref()
            .unwrap_or(Path::new("."));
        if !relative(directory) {
            return Err(ToolError::invalid(
                "A command working directory escapes the repository",
            ));
        }
        let cwd = workspaces.check(&root.path.join(directory), true)?;
        files::pin_directory(&cwd.path).map_err(ToolError::io)?;
        commands.push(
            json!({"name":command.name,"command":command.command,"workingDirectory":cwd.path}),
        );
    }
    let checks = plan
        .health_checks
        .into_iter()
        .map(health)
        .collect::<ToolResult<Vec<_>>>()?;
    let session_key = uuid::Uuid::new_v4().simple().to_string();
    let session_folder = root
        .path
        .join(".agentbridge")
        .join("sessions")
        .join(&session_key);
    for command in &commands {
        let name = command["name"].as_str().unwrap();
        workspaces.check(&session_folder.join(format!("{name}.stdout.log")), true)?;
    }
    let encoded = STANDARD.encode(
        json!({"commands":commands,"healthChecks":checks,"root":root.path,
        "profile":profile,"sessionKey":session_key,"sessionDirectory":session_folder})
        .to_string(),
    );
    let script = RUN.replace("__PLAN__", &encoded);
    if script.len() > 65_536 {
        return Err(ToolError::invalid(
            "Dev session commands exceed the combined launch limit",
        ));
    }
    crate::powershell::deny_elevated()?;
    workspaces.execute(
        "CreateDirectoryCommand",
        json!({"path":session_folder,"recursive":true}),
    )?;
    let mut session = shell
        .execute(
            workspaces,
            "PowerShellStartCommand",
            json!({"workingDirectory":root.path,"script":script,
        "timeoutSeconds":timeout,"maxOutputBytes":1_048_576}),
        )
        .await?;
    session["sessionKey"] = json!(session_key);
    session["sessionDirectory"] = json!(session_folder);
    Ok(session)
}

fn relative(path: &Path) -> bool {
    path.components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'_' | b'-'))
}

fn loopback(name: &str) -> bool {
    name.eq_ignore_ascii_case("localhost")
        || name
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn health(check: Health) -> ToolResult {
    let name = check
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("unnamed");
    if name.len() > 100 || name.chars().any(char::is_control) {
        return Err(ToolError::invalid("Invalid health check name"));
    }
    if let Some(value) = check.url {
        let url = url::Url::parse(&value)
            .ok()
            .filter(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some_and(loopback)
                    && url.username().is_empty()
                    && url.password().is_none()
            })
            .ok_or_else(|| {
                ToolError::invalid(
                    "A dev health check must use a local HTTP(S) URL without credentials",
                )
            })?;
        return Ok(json!({"name":name,"url":url.to_string()}));
    }
    let host = check
        .host
        .as_deref()
        .unwrap_or("127.0.0.1")
        .trim_matches(['[', ']']);
    let port = check
        .port
        .filter(|port| *port > 0)
        .ok_or_else(|| ToolError::invalid("A dev health check requires a URL or TCP port"))?;
    if !loopback(host) {
        return Err(ToolError::invalid(
            "A dev health check must use a local TCP address",
        ));
    }
    Ok(json!({"name":name,"host":host,"port":port}))
}
