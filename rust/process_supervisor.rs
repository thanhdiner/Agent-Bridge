use std::path::PathBuf;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    desktop,
    files::Workspaces,
    powershell::Sessions,
    tools::{ToolError, ToolResult, parse, within},
};

const INSPECT: &str = r#"
$ErrorActionPreference = 'Stop'
$q = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__ARGUMENTS__')) | ConvertFrom-Json
$sessionId = (Get-Process -Id $PID).SessionId
$all = @(Get-CimInstance -ClassName Win32_Process -Filter "SessionId = $sessionId" | Select-Object -First 12000)
$byId = @{}
$matched = [Collections.Generic.HashSet[int]]::new()
foreach ($item in $all) {
    $id = [int]$item.ProcessId
    $byId[$id] = $item
    $cmd = ([string]$item.CommandLine).Replace('/','\')
    $image = ([string]$item.ExecutablePath).Replace('/','\')
    $matchesRoot = $cmd.Contains($q.root,[StringComparison]::OrdinalIgnoreCase) -or
        $image.StartsWith(($q.root.TrimEnd('\')+'\'),[StringComparison]::OrdinalIgnoreCase)
    $matchesName = !$q.name -or ([string]$item.Name).Contains($q.name,[StringComparison]::OrdinalIgnoreCase) -or
        $cmd.Contains($q.name,[StringComparison]::OrdinalIgnoreCase)
    if ($matchesRoot -and $matchesName) { [void]$matched.Add($id) }
}
$queue = [Collections.Generic.Queue[int]]::new()
foreach ($id in $matched) { $queue.Enqueue($id) }
$children = @{}
foreach ($item in $all) {
    $parent = [int]$item.ParentProcessId
    if (!$children.ContainsKey($parent)) { $children[$parent] = [Collections.Generic.List[int]]::new() }
    $children[$parent].Add([int]$item.ProcessId)
}
while ($queue.Count) {
    $parent = $queue.Dequeue()
    foreach ($child in $children[$parent]) {
        if ($byId[$child].CreationDate -lt $byId[$parent].CreationDate) { continue }
        if ($matched.Add($child)) { $queue.Enqueue($child) }
    }
}
$selected = [Collections.Generic.HashSet[int]]::new($matched)
foreach ($id in $matched) {
    $cursor = $id
    for ($i=0; $i -lt 64; $i++) {
        $parent = [int]$byId[$cursor].ParentProcessId
        if (!$byId.ContainsKey($parent) -or $byId[$parent].CreationDate -gt $byId[$cursor].CreationDate -or $parent -eq $cursor) { break }
        [void]$selected.Add($parent)
        $cursor = $parent
    }
}
$ports = @{}
if ($q.ports) {
    try {
        foreach ($entry in @(Get-NetTCPConnection -State Listen -ErrorAction Stop)) {
            $id=[int]$entry.OwningProcess
            if (!$selected.Contains($id)) { continue }
            if (!$ports.ContainsKey($id)) { $ports[$id]=[Collections.Generic.List[object]]::new() }
            if ($ports[$id].Count -lt 32) {
                $ports[$id].Add(@{address=[string]$entry.LocalAddress; port=[int]$entry.LocalPort})
            }
        }
    } catch {}
}
$outputs = @($selected | Sort-Object | Select-Object -First $q.limit | ForEach-Object {
    $id=[int]$_
    $item=$byId[$id]
    $depth=0
    $top=$id
    while ($depth -lt 64) {
        $parent=[int]$byId[$top].ParentProcessId
        if (!$selected.Contains($parent) -or $parent -eq $top -or $byId[$parent].CreationDate -gt $byId[$top].CreationDate) { break }
        $top=$parent
        ++$depth
    }
    $commandLine = $null
    if ($matched.Contains($id)) {
        $raw = [string]$item.CommandLine
        if ($raw -notmatch '(?i)(password|token|secret|authorization|api[-_]?key|bearer|credential|://[^\/\s]+@)') {
            $commandLine = $raw.Substring(0,[Math]::Min(1024,$raw.Length))
        }
    }
    @{
        processId=$id; parentProcessId=[int]$item.ParentProcessId; processName=[string]$item.Name
        rootProcessId=$top; depth=$depth; executablePath=[string]$item.ExecutablePath; commandLine=$commandLine
        creationDate=if ($item.CreationDate) { $item.CreationDate.ToUniversalTime().ToString('o') } else { $null }
        listeningPorts=if ($ports.ContainsKey($id)) { @($ports[$id].ToArray()) } else { @() }
    }
})
@{count=$outputs.Count; truncated=($selected.Count -gt $outputs.Count); rootFilter=$q.root; nameFilter=$q.name; processes=$outputs} |
    ConvertTo-Json -Compress -Depth 8
"#;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Args {
    action: Option<String>,
    path: Option<PathBuf>,
    root_path: Option<PathBuf>,
    name_contains: Option<String>,
    include_ports: Option<bool>,
    max_results: Option<i32>,
    process_id: Option<u32>,
    expected_process_name: Option<String>,
}

pub async fn execute(workspaces: &Workspaces, shell: &Sessions, input: Value) -> ToolResult {
    let args: Args = parse(input.clone())?;
    let action = args
        .action
        .as_deref()
        .unwrap_or("inspect")
        .trim()
        .to_ascii_lowercase();
    if action == "kill" {
        if !args.process_id.is_some_and(|pid| pid > 0)
            || !args
                .expected_process_name
                .as_deref()
                .is_some_and(|name| !name.trim().is_empty())
        {
            return Err(ToolError::invalid(
                "A positive processId and expectedProcessName are required",
            ));
        }
        return tokio::task::spawn_blocking(move || desktop::kill_process(input))
            .await
            .map_err(|_| {
                ToolError::new(
                    "INTERNAL_ERROR",
                    "Process termination worker stopped unexpectedly",
                )
            })?;
    }
    if action != "inspect" {
        return Err(ToolError::invalid("action must be inspect or kill"));
    }
    let path = args
        .path
        .as_deref()
        .ok_or_else(|| ToolError::invalid("path is required"))?;
    let root = workspaces.check(args.root_path.as_deref().unwrap_or(path), false)?;
    let _root = crate::files::pin_directory(&root.path).map_err(ToolError::io)?;
    let name = args.name_contains.as_deref().unwrap_or_default();
    if name.len() > 260 || name.chars().any(char::is_control) {
        return Err(ToolError::invalid("Invalid nameContains"));
    }
    let cap = within(args.max_results.unwrap_or(300), 1, 1000, "maxResults")?;
    let encoded = STANDARD.encode(
        json!({"root":root.path.to_string_lossy().replace('/',"\\"),
        "name":name,"ports":args.include_ports.unwrap_or(true),"limit":cap})
        .to_string(),
    );
    let script = INSPECT.replace("__ARGUMENTS__", &encoded);
    let mut execution=shell.execute(workspaces,"PowerShellExecuteCommand",json!({
        "workingDirectory":path,"script":script,"timeoutSeconds":120,"maxOutputBytes":4_194_304
    })).await?;
    let data = execution["stdout"]
        .as_str()
        .into_iter()
        .flat_map(str::lines)
        .rev()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .ok_or_else(|| {
            ToolError::new(
                "PROCESS_INSPECTION_FAILED",
                "Windows returned no complete process report",
            )
        })?;
    execution["stdout"] = json!("");
    Ok(json!({"execution":execution,"data":data}))
}
