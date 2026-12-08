use std::{
    collections::BTreeSet,
    env,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::{Instant, timeout_at},
};

use crate::{
    external::{executable, managed_command},
    files::{self, Workspaces},
    powershell,
    tools::{ToolError, ToolResult, parse, within},
};

const KINDS: [&str; 6] = ["dotnet", "node", "rust", "php", "python", "go"];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    path: PathBuf,
    project_type: Option<String>,
    steps: Option<Vec<String>>,
    configuration: Option<String>,
    timeout_seconds: Option<i32>,
    max_output_bytes: Option<i32>,
}

struct Plan {
    toolchain: String,
    executable: PathBuf,
    args: Vec<String>,
}

#[derive(Default)]
struct Budget {
    bytes: usize,
    wire: usize,
}

impl Budget {
    fn new(bytes: usize) -> Self {
        Self {
            bytes,
            wire: 5 * 1024 * 1024,
        }
    }
}

pub async fn execute(workspaces: &Workspaces, input: Value) -> ToolResult {
    let args: Args = parse(input)?;
    let config = args.configuration.as_deref().unwrap_or("Debug");
    let configuration = if config.eq_ignore_ascii_case("Debug") {
        "Debug"
    } else if config.eq_ignore_ascii_case("Release") {
        "Release"
    } else {
        return Err(ToolError::invalid("configuration must be Debug or Release"));
    };
    let seconds = within(
        args.timeout_seconds.unwrap_or(300),
        1,
        900,
        "timeoutSeconds",
    )? as u64;
    let cap = within(
        args.max_output_bytes.unwrap_or(1_048_576),
        1024,
        4_194_304,
        "maxOutputBytes",
    )? as usize;
    let steps: Vec<_> = args
        .steps
        .unwrap_or_else(|| vec!["build".into(), "test".into()])
        .into_iter()
        .map(|step| step.trim().to_ascii_lowercase())
        .collect();
    let unique: BTreeSet<_> = steps.iter().map(String::as_str).collect();
    if steps.is_empty()
        || steps.len() != unique.len()
        || unique
            .iter()
            .any(|step| !matches!(*step, "build" | "test" | "lint" | "typecheck"))
    {
        return Err(ToolError::invalid(
            "steps must contain unique values from build, test, lint, and typecheck",
        ));
    }
    let checked = workspaces.check(&args.path, true)?;
    let _directory = files::pin_directory(&checked.path).map_err(ToolError::io)?;
    powershell::deny_elevated()?;
    let target = dotnet_target(&checked.path)?;
    let requested = args
        .project_type
        .as_deref()
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    if requested != "auto" && !KINDS.contains(&requested.as_str()) {
        return Err(ToolError::invalid(
            "projectType must be auto, dotnet, node, rust, php, python, or go",
        ));
    }
    let project = KINDS
        .iter()
        .copied()
        .find(|kind| {
            (requested == "auto" || requested == *kind)
                && match *kind {
                    "dotnet" => target.is_some(),
                    "node" => has(&checked.path, "package.json"),
                    "rust" => has(&checked.path, "Cargo.toml"),
                    "php" => ["composer.json", "artisan"]
                        .iter()
                        .any(|marker| has(&checked.path, marker)),
                    "python" => [
                        "pyproject.toml",
                        "setup.py",
                        "requirements.txt",
                        "pytest.ini",
                    ]
                    .iter()
                    .any(|marker| has(&checked.path, marker)),
                    _ => has(&checked.path, "go.mod"),
                }
        })
        .ok_or_else(|| {
            ToolError::new(
                "PROJECT_TYPE_NOT_DETECTED",
                "No supported project marker was found",
            )
        })?;
    let manifest = if project == "node" {
        manifest(&checked.path, "package.json")?
    } else {
        Value::Null
    };
    let composer = if project == "php" && has(&checked.path, "composer.json") {
        self::manifest(&checked.path, "composer.json")?
    } else {
        Value::Null
    };
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut budget = Budget::new(cap);
    let mut results = Vec::new();
    let mut failed = false;
    let mut executable_used = None;
    let mut built = false;
    for step in &steps {
        let plan = plan(
            project,
            step,
            &checked.path,
            target.as_deref(),
            configuration,
            built,
            &manifest,
            &composer,
        )?;
        let Some(plan) = plan else {
            results.push(skip(step, project, "step_not_configured"));
            continue;
        };
        if failed || Instant::now() >= deadline {
            results.push(skip(
                step,
                &plan.toolchain,
                if Instant::now() >= deadline {
                    "verification_timeout"
                } else {
                    "previous_step_failed"
                },
            ));
            continue;
        }
        executable_used.get_or_insert_with(|| plan.toolchain.clone());
        let result = run(&checked.path, step, plan, deadline, &mut budget).await?;
        failed = result["success"] != true;
        built |= step == "build" && !failed;
        results.push(result);
    }
    let timed_out = results.iter().any(|step| step["timedOut"] == true);
    let truncated = results.iter().any(|step| step["truncated"] == true);
    Ok(
        json!({"workingDirectory":checked.path,"detectedProjectType":project,
        "detectedToolchain":executable_used.as_deref().unwrap_or(project),"requestedSteps":steps,
        "steps":results,"success":!failed&&!timed_out,"timedOut":timed_out,"truncated":truncated,"bytesReturned":cap-budget.bytes}),
    )
}

pub async fn build_extension(
    workspaces: &Workspaces,
    path: &Path,
    script: &str,
    seconds: u64,
) -> ToolResult {
    let checked = workspaces.check(path, true)?;
    let _directory = files::pin_directory(&checked.path).map_err(ToolError::io)?;
    powershell::deny_elevated()?;
    let package = manifest(&checked.path, "package.json")?;
    if !package["scripts"][script].is_string() {
        return Err(ToolError::new(
            "PROJECT_SCRIPT_NOT_FOUND",
            "The requested package script does not exist",
        ));
    }
    let plan = node_plan(&checked.path, &package, script)?;
    run(
        &checked.path,
        script,
        plan,
        Instant::now() + Duration::from_secs(seconds),
        &mut Budget::new(1_048_576),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
fn plan(
    kind: &str,
    step: &str,
    root: &Path,
    target: Option<&str>,
    config: &str,
    built: bool,
    node: &Value,
    composer: &Value,
) -> ToolResult<Option<Plan>> {
    match kind {
        "rust" => {
            let mut args = vec![
                match step {
                    "typecheck" => "check",
                    "lint" => "clippy",
                    other => other,
                },
                "--locked",
            ];
            if step == "lint" {
                args.extend(["--all-targets", "--all-features", "--", "-D", "warnings"]);
            } else if config == "Release" {
                args.push("--release");
            }
            required("cargo", "cargo.exe", &args).map(Some)
        }
        "dotnet" => {
            let target = target.unwrap();
            let args = match step {
                "lint" => vec!["format", target, "--verify-no-changes", "--no-restore"],
                "test" if built => vec![
                    "test",
                    target,
                    "--nologo",
                    "--configuration",
                    config,
                    "--no-build",
                ],
                "test" => vec!["test", target, "--nologo", "--configuration", config],
                "typecheck" => vec![
                    "build",
                    target,
                    "--nologo",
                    "--configuration",
                    config,
                    "--no-restore",
                ],
                _ => vec!["build", target, "--nologo", "--configuration", config],
            };
            required("dotnet", "dotnet.exe", &args).map(Some)
        }
        "node" => {
            let script = if step == "typecheck" && !node["scripts"]["typecheck"].is_string() {
                "type-check"
            } else {
                step
            };
            if node["scripts"][script].is_string() {
                node_plan(root, node, script).map(Some)
            } else {
                Ok(None)
            }
        }
        "go" => {
            let args: &[&str] = match step {
                "build" => &["build", "./..."],
                "test" => &["test", "./..."],
                "typecheck" => &["test", "-run", "^$", "./..."],
                _ => &["vet", "./..."],
            };
            required("go", "go.exe", args).map(Some)
        }
        "python" => {
            let args: &[&str] = match step {
                "build" if has(root, "pyproject.toml") || has(root, "setup.py") => {
                    &["-m", "build", "--no-isolation"]
                }
                "build" => return Ok(None),
                "test" => &["-m", "pytest"],
                "lint" => &["-m", "ruff", "check", "."],
                _ => &["-m", "mypy", "."],
            };
            let virtual_env = root.join(".venv/Scripts/python.exe");
            if files::metadata(&virtual_env)
                .ok()
                .flatten()
                .is_some_and(|m| m.is_file())
                && virtual_env.canonicalize().is_ok_and(|actual| {
                    root.canonicalize()
                        .is_ok_and(|base| actual.starts_with(base))
                })
            {
                Ok(Some(Plan {
                    toolchain: "python".into(),
                    executable: virtual_env,
                    args: owned(args),
                }))
            } else {
                required("python", "python.exe", args).map(Some)
            }
        }
        _ => {
            if step == "test" && has(root, "artisan") {
                return required(
                    "php-artisan",
                    "php.exe",
                    &["artisan", "test", "--no-interaction"],
                )
                .map(Some);
            }
            for (operation, tool, file, args) in [
                (
                    "test",
                    "phpunit",
                    "vendor/phpunit/phpunit/phpunit",
                    &["vendor/phpunit/phpunit/phpunit"][..],
                ),
                (
                    "lint",
                    "laravel-pint",
                    "vendor/laravel/pint/builds/pint",
                    &["vendor/laravel/pint/builds/pint", "--test"][..],
                ),
                (
                    "typecheck",
                    "phpstan",
                    "vendor/phpstan/phpstan/phpstan",
                    &["vendor/phpstan/phpstan/phpstan", "analyse", "--no-progress"][..],
                ),
            ] {
                if step == operation && has(root, file) {
                    return required(tool, "php.exe", args).map(Some);
                }
            }
            if composer["scripts"][step].is_string() {
                if let Some(php) = executable(Path::new("php.exe")) {
                    for path in env::var_os("PATH")
                        .iter()
                        .flat_map(|path| env::split_paths(path))
                        .filter(|path| path.is_absolute())
                    {
                        let phar = path.join("composer.phar");
                        if phar.is_file() {
                            return Ok(Some(Plan {
                                toolchain: "composer".into(),
                                executable: php,
                                args: vec![
                                    phar.to_string_lossy().into_owned(),
                                    "run-script".into(),
                                    "--no-interaction".into(),
                                    step.into(),
                                ],
                            }));
                        }
                    }
                }
                return Err(unavailable("Composer"));
            }
            if has(root, "package.json") {
                let package = manifest(root, "package.json")?;
                if package["scripts"][step].is_string() {
                    return node_plan(root, &package, step).map(Some);
                }
            }
            Ok(None)
        }
    }
}

fn node_plan(root: &Path, package: &Value, script: &str) -> ToolResult<Plan> {
    let explicit = package["packageManager"]
        .as_str()
        .and_then(|value| value.split_once('@'))
        .map(|(name, _)| name);
    let manager = explicit
        .filter(|name| matches!(*name, "npm" | "pnpm" | "yarn" | "bun"))
        .unwrap_or_else(|| {
            if has(root, "pnpm-lock.yaml") {
                "pnpm"
            } else if has(root, "yarn.lock") {
                "yarn"
            } else if has(root, "bun.lock") || has(root, "bun.lockb") {
                "bun"
            } else {
                "npm"
            }
        });
    if let Some(exe) = executable(Path::new(&format!("{manager}.exe"))) {
        return Ok(Plan {
            toolchain: manager.into(),
            executable: exe,
            args: owned(&["run", script]),
        });
    }
    let node = executable(Path::new("node.exe"))
        .or_else(|| crate::external::installed_dependency("node"))
        .ok_or_else(|| unavailable("Node.js"))?;
    let node_dir = node.parent().unwrap();
    let paths: &[&str] = match manager {
        "npm" => &["npm/bin/npm-cli.js"],
        "pnpm" => &["pnpm/bin/pnpm.cjs", "corepack/dist/pnpm.js"],
        "yarn" => &["yarn/bin/yarn.js", "corepack/dist/yarn.js"],
        _ => &[],
    };
    let entry = paths
        .iter()
        .map(|path| node_dir.join("node_modules").join(path))
        .chain(env::var_os("APPDATA").into_iter().flat_map(|base| {
            paths
                .iter()
                .map(move |path| Path::new(&base).join("npm/node_modules").join(path))
        }))
        .find(|path| path.is_file())
        .ok_or_else(|| unavailable(manager))?;
    Ok(Plan {
        toolchain: manager.into(),
        executable: node,
        args: vec![
            entry.to_string_lossy().into_owned(),
            "run".into(),
            script.into(),
        ],
    })
}

fn required(toolchain: &str, exe: &str, args: &[&str]) -> ToolResult<Plan> {
    let executable = executable(Path::new(exe)).ok_or_else(|| unavailable(toolchain))?;
    Ok(Plan {
        toolchain: toolchain.into(),
        executable,
        args: owned(args),
    })
}
fn unavailable(name: &str) -> ToolError {
    ToolError::new(
        "PROJECT_TOOLCHAIN_NOT_AVAILABLE",
        format!("{name} is not installed"),
    )
}
fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|value| (*value).to_owned()).collect()
}
fn has(root: &Path, name: &str) -> bool {
    files::metadata(&root.join(name))
        .ok()
        .flatten()
        .is_some_and(|meta| meta.is_file())
}
fn manifest(root: &Path, name: &str) -> ToolResult<Value> {
    let bytes = files::read_file(&root.join(name))?;
    if bytes.len() > 1_048_576 {
        return Err(ToolError::invalid("Project manifest exceeds 1 MiB"));
    }
    serde_json::from_str(files::utf8(&bytes)?)
        .map_err(|_| ToolError::invalid(format!("{name} has invalid JSON")))
}
fn dotnet_target(root: &Path) -> ToolResult<Option<String>> {
    let mut markers = Vec::new();
    for item in std::fs::read_dir(root).map_err(ToolError::io)?.take(20_000) {
        let item = item.map_err(ToolError::io)?;
        let path = item.path();
        let Some(ext) = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        let priority = match ext.as_str() {
            "sln" | "slnx" => 0,
            "csproj" | "fsproj" | "vbproj" => 1,
            _ => continue,
        };
        let Some(name) = item.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.chars().any(char::is_control)
            && files::metadata(&path)
                .ok()
                .flatten()
                .is_some_and(|meta| meta.is_file())
        {
            markers.push((priority, format!("./{name}")));
        }
    }
    markers.sort_unstable();
    Ok(markers.into_iter().next().map(|(_, name)| name))
}
fn skip(step: &str, tool: &str, reason: &str) -> Value {
    json!({"name":step,"toolchain":tool,"displayCommand":"","executed":false,"success":false,"skipped":true,
        "skipReason":reason,"exitCode":null,"durationMs":0,"output":"","truncated":false,"timedOut":reason=="verification_timeout"})
}

async fn run(
    root: &Path,
    name: &str,
    plan: Plan,
    deadline: Instant,
    budget: &mut Budget,
) -> ToolResult {
    let mut command = Command::new(&plan.executable);
    command
        .env_clear()
        .args(&plan.args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in [
        "SystemRoot",
        "SystemDrive",
        "WINDIR",
        "ComSpec",
        "PATH",
        "PATHEXT",
        "TEMP",
        "TMP",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramData",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "USERNAME",
    ] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env("CI", "true")
        .env("NO_COLOR", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("CARGO_INCREMENTAL", "0")
        .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("PYTHONUTF8", "1");
    let start = Instant::now();
    let mut child = managed_command(command)
        .spawn()
        .map_err(|error| ToolError::new("PROJECT_START_FAILED", error.to_string()))?;
    let stdout = child.stdout().take().expect("piped project stdout");
    let stderr = child.stderr().take().expect("piped project stderr");
    let mut out = Vec::new();
    let mut err = Vec::new();
    let cap = budget.bytes;
    let outcome = timeout_at(deadline, async {
        tokio::join!(
            child.wait(),
            drain(stdout, &mut out, cap),
            drain(stderr, &mut err, cap)
        )
    })
    .await;
    let (code, success, timed_out, over) = match outcome {
        Ok((status, out, err)) => {
            let status = status.map_err(ToolError::io)?;
            (
                status.code(),
                status.success(),
                false,
                out.map_err(ToolError::io)? || err.map_err(ToolError::io)?,
            )
        }
        Err(_) => (None, false, true, true),
    };
    drop(child);
    let stdout = String::from_utf8_lossy(&out);
    let stderr = String::from_utf8_lossy(&err);
    let end = files::json_text_prefix(&stdout, budget.bytes, &mut budget.wire);
    budget.bytes -= end;
    let end_err = files::json_text_prefix(&stderr, budget.bytes, &mut budget.wire);
    budget.bytes -= end_err;
    let mut output = String::with_capacity(end + end_err);
    output.push_str(&stdout[..end]);
    output.push_str(&stderr[..end_err]);
    Ok(
        json!({"name":name,"toolchain":plan.toolchain,"displayCommand":format!("{} {}",plan.toolchain,plan.args.join(" ")),
        "executed":true,"success":success,"skipped":false,"skipReason":null,"exitCode":code,"durationMs":start.elapsed().as_millis(),
        "output":output,"truncated":over||end<stdout.len()||end_err<stderr.len(),"timedOut":timed_out}),
    )
}

async fn drain(
    mut read: impl AsyncRead + Unpin,
    bytes: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<bool> {
    let mut buffer = vec![0; 8192];
    let mut truncated = false;
    loop {
        let count = read.read(&mut buffer).await?;
        if count == 0 {
            return Ok(truncated);
        }
        let kept = count.min(cap - bytes.len());
        bytes.extend_from_slice(&buffer[..kept]);
        truncated |= kept < count;
    }
}
