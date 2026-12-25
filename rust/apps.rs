use std::{
    collections::BTreeMap,
    env, fs,
    io::{Read, Seek, SeekFrom},
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::CloseHandle,
        System::{
            Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW},
            RemoteDesktop::ProcessIdToSessionId,
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};

use crate::{
    desktop::{self, WindowList},
    files::{self, Workspaces},
    tools::{ToolError, ToolResult, parse, within},
};

#[path = "apps_packaged.rs"]
mod packaged;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    allowed_executables: Vec<PathBuf>,
    aliases: BTreeMap<String, PathBuf>,
}

#[derive(Default)]
pub struct Apps {
    config: Config,
    cache: Mutex<BTreeMap<String, Installed>>,
}

#[derive(Clone)]
struct Installed {
    path: PathBuf,
    name: String,
    source: &'static str,
    modified: Option<SystemTime>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Args {
    app_id: Option<String>,
    executable: Option<PathBuf>,
    arguments: Vec<String>,
    working_directory: Option<PathBuf>,
    refresh: bool,
    focus_if_running: Option<bool>,
    wait_for_window: Option<bool>,
    window_title_contains: Option<String>,
    timeout_ms: Option<i32>,
    poll_interval_ms: Option<i32>,
}

impl Apps {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            cache: Mutex::default(),
        }
    }

    pub fn execute(&self, workspaces: &Workspaces, command: &str, input: Value) -> ToolResult {
        let start = Instant::now();
        let mut args: Args = parse(input)?;
        if command == "AppLaunchCommand" {
            let path = args
                .executable
                .as_deref()
                .ok_or_else(|| ToolError::invalid("executable is required"))?;
            let mut scope = None;
            let selected = if path.is_absolute() {
                if !self
                    .config
                    .allowed_executables
                    .iter()
                    .any(|allowed| allowed.is_absolute() && same_path(allowed, path))
                {
                    scope = Some(workspaces.check(path, false)?);
                }
                scope
                    .as_ref()
                    .map_or_else(|| path.to_path_buf(), |checked| checked.path.clone())
            } else if path.components().count() == 1 && self.allow_system_name(path) {
                system_directory()
                    .ok_or_else(|| {
                        ToolError::new(
                            "APP_EXECUTABLE_NOT_ALLOWED",
                            "Windows system directory is unavailable",
                        )
                    })?
                    .join(path)
            } else {
                return Err(ToolError::new(
                    "APP_EXECUTABLE_NOT_ALLOWED",
                    "Use an allowed absolute path or allowlisted Windows executable name",
                ));
            };
            let installed = inspect(selected, "explicit-path").ok_or_else(|| {
                ToolError::new(
                    "APP_EXECUTABLE_INVALID",
                    "Only regular GUI .exe applications can be launched",
                )
            })?;
            return launch(workspaces, &installed, &args, None);
        }

        let app_id = args
            .app_id
            .as_deref()
            .ok_or_else(|| ToolError::invalid("appId is required"))?;
        let id = normalize(app_id)?;
        let alias = command == "AppOpenCommand" && matches!(id.as_str(), "youtube" | "yt");
        let resolved_id = if alias { "chrome" } else { &id };
        if alias {
            args.arguments.insert(0, "https://www.youtube.com".into());
            args.window_title_contains
                .get_or_insert_with(|| "YouTube".into());
        }
        let (installed, cache_hit) = self.resolve(resolved_id, args.refresh);
        if installed.is_none()
            && !alias
            && let Some(application) = packaged::resolve(resolved_id)
        {
            if command == "AppResolveCommand" {
                return Ok(json!({"appId":app_id,"normalizedAppId":id,"resolved":true,
                    "executablePath":null,"processName":null,"source":"start-menu-package",
                    "applicationUserModelId":application.id,"displayName":application.name,
                    "cacheHit":false,"refreshed":args.refresh,"elapsedMs":start.elapsed().as_millis(),
                    "lastWriteTimeUtc":null}));
            }
            let launch_start = Instant::now();
            let (launch, focused) = launch_packaged(&application, &args)?;
            return Ok(
                json!({"appId":app_id,"normalizedAppId":id,"resolvedAppId":resolved_id,
                "aliasApplied":false,"action":if focused {"focused-existing"} else {"launched"},
                "focusedExisting":focused,"executablePath":null,"source":"start-menu-package",
                "applicationUserModelId":application.id,"cacheHit":false,"refreshed":args.refresh,
                "resolveElapsedMs":launch_start.duration_since(start).as_millis(),
                "launchElapsedMs":launch_start.elapsed().as_millis(),"totalElapsedMs":start.elapsed().as_millis(),
                "launch":launch}),
            );
        }
        if installed.is_none()
            && !alias
            && !resolved_id.contains('!')
            && let Some(running) = running_app(resolved_id)?
        {
            if command == "AppResolveCommand" {
                return Ok(json!({"appId":app_id,"normalizedAppId":id,"resolved":true,
                    "executablePath":running.path,"processName":running.name,"source":running.source,
                    "canLaunch":false,"cacheHit":false,"refreshed":args.refresh,
                    "elapsedMs":start.elapsed().as_millis(),"lastWriteTimeUtc":running.modified.map(iso_time)}));
            }
            return focus_running_app(app_id, &id, &running, &args, start);
        }
        let resolution_elapsed = start.elapsed().as_millis();
        if command == "AppResolveCommand" {
            return Ok(
                json!({"appId":app_id,"normalizedAppId":id,"resolved":installed.is_some(),
                "executablePath":installed.as_ref().map(|app| &app.path),
                "processName":installed.as_ref().map(|app| &app.name),
                "source":installed.as_ref().map(|app| app.source),"cacheHit":cache_hit,
                "refreshed":args.refresh,"elapsedMs":resolution_elapsed,
                "lastWriteTimeUtc":installed.and_then(|app| app.modified).map(iso_time)}),
            );
        }
        let installed = installed.ok_or_else(|| {
            ToolError::new(
                "APP_NOT_FOUND",
                "No installed GUI application matched appId",
            )
        })?;
        let existing = if args.arguments.is_empty() && args.focus_if_running.unwrap_or(true) {
            matching_windows_where(args.window_title_contains.as_deref(), |item| {
                item["processId"]
                    .as_u64()
                    .and_then(|id| process_image(id as u32))
                    .is_some_and(|path| same_path(&path, &installed.path))
            })?
            .into_iter()
            .next()
        } else {
            None
        };
        let action = if existing.is_some() {
            "focused-existing"
        } else {
            "launched"
        };
        let launch_start = Instant::now();
        let result = launch(workspaces, &installed, &args, existing)?;
        Ok(
            json!({"appId":app_id,"normalizedAppId":id,"resolvedAppId":resolved_id,"aliasApplied":alias,
            "action":action,"focusedExisting":action=="focused-existing","executablePath":installed.path,
            "source":installed.source,"cacheHit":cache_hit,"refreshed":args.refresh,"resolveElapsedMs":resolution_elapsed,
            "launchElapsedMs":launch_start.elapsed().as_millis(),"totalElapsedMs":start.elapsed().as_millis(),"launch":result}),
        )
    }

    fn allow_system_name(&self, name: &Path) -> bool {
        name.to_str().is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            matches!(name.as_str(), "notepad.exe" | "mspaint.exe" | "calc.exe")
                || self
                    .config
                    .allowed_executables
                    .iter()
                    .any(|path| !path.is_absolute() && same_path(path, Path::new(&name)))
        })
    }

    fn resolve(&self, id: &str, refresh: bool) -> (Option<Installed>, bool) {
        if !refresh
            && let Some(app) = self.cache.lock().unwrap().get(id).cloned()
            && inspect(app.path.clone(), app.source)
                .is_some_and(|current| current.modified == app.modified)
        {
            return (Some(app), true);
        }
        let installed = self.discover(id);
        let mut cache = self.cache.lock().unwrap();
        cache.remove(id);
        if let Some(app) = &installed {
            if cache.len() >= 256 {
                cache.pop_first();
            }
            cache.insert(id.to_owned(), app.clone());
        }
        (installed, false)
    }

    fn discover(&self, id: &str) -> Option<Installed> {
        if let Some((_, path)) = self
            .config
            .aliases
            .iter()
            .find(|(key, _)| normalize(key).is_ok_and(|key| key == id))
            && let Some(app) = configured(path, "configured-alias")
        {
            return Some(app);
        }
        let names: Vec<_> = match id {
            "chrome" | "google chrome" => vec!["chrome.exe".to_owned()],
            "edge" | "microsoft edge" => vec!["msedge.exe".to_owned()],
            "vscode" | "visual studio code" | "code" => vec!["Code.exe".to_owned()],
            "paint" => vec!["mspaint.exe".to_owned()],
            "calculator" => vec!["calc.exe".to_owned()],
            "terminal" | "windows terminal" => {
                vec!["WindowsTerminal.exe".to_owned(), "wt.exe".to_owned()]
            }
            name => vec![format!("{name}.exe")],
        };
        for name in &names {
            for allowed in &self.config.allowed_executables {
                if allowed
                    .file_name()
                    .is_some_and(|file| file.eq_ignore_ascii_case(name))
                    && let Some(app) = configured(allowed, "launch-allowlist")
                {
                    return Some(app);
                }
            }
            for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
                if let Some(path) = registered(hive, name)
                    && let Some(app) = inspect(path, "app-paths")
                {
                    return Some(app);
                }
            }
            if let Some(path) = system_directory()
                && let Some(app) = inspect(path.join(name), "system-directory")
            {
                return Some(app);
            }
        }
        for key in [
            "ProgramW6432",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "LOCALAPPDATA",
        ] {
            if let Some(base) = env::var_os(key) {
                let subdirs: &[&str] = match id {
                    "chrome" | "google chrome" => &["Google/Chrome/Application"],
                    "edge" | "microsoft edge" => &["Microsoft/Edge/Application"],
                    "firefox" => &["Mozilla Firefox"],
                    "vscode" | "visual studio code" | "code" => {
                        &["Microsoft VS Code", "Programs/Microsoft VS Code"]
                    }
                    "obsidian" => &["Obsidian", "Programs/Obsidian"],
                    "postman" => &["Postman", "Programs/Postman"],
                    _ => &[],
                };
                for subdir in subdirs {
                    for name in &names {
                        if let Some(app) =
                            inspect(Path::new(&base).join(subdir).join(name), "common-location")
                        {
                            return Some(app);
                        }
                    }
                }
            }
        }
        None
    }
}

fn process_image(pid: u32) -> Option<PathBuf> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buffer = vec![0u16; 32_768];
    let mut length = buffer.len() as u32;
    let result = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    };
    let _ = unsafe { CloseHandle(process) };
    result.ok()?;
    Some(PathBuf::from(std::ffi::OsString::from_wide(
        &buffer[..length as usize],
    )))
}

fn session(pid: u32) -> Option<u32> {
    let mut id = 0;
    unsafe { ProcessIdToSessionId(pid, &mut id) }.ok()?;
    Some(id)
}

fn running_app(name: &str) -> ToolResult<Option<Installed>> {
    let Some(current) = session(std::process::id()).filter(|session| *session != 0) else {
        return Ok(None);
    };
    let mut found: Option<Installed> = None;
    for (pid, image) in desktop::processes()? {
        if !normalize(&image).is_ok_and(|image| image == name) || session(pid) != Some(current) {
            continue;
        }
        let Some(path) = process_image(pid) else {
            continue;
        };
        let Some(app) = inspect(path, "running-application") else {
            continue;
        };
        if !normalize(&app.name).is_ok_and(|image| image == name) {
            continue;
        }
        if found
            .as_ref()
            .is_some_and(|previous| !same_path(&previous.path, &app.path))
        {
            return Err(ToolError::new(
                "APP_AMBIGUOUS",
                "The running application name matches multiple executable paths",
            ));
        }
        found = Some(app);
    }
    Ok(found)
}

fn focus_running_app(
    app_id: &str,
    id: &str,
    app: &Installed,
    args: &Args,
    start: Instant,
) -> ToolResult {
    if !args.focus_if_running.unwrap_or(true)
        || !args.arguments.is_empty()
        || args.working_directory.is_some()
    {
        return Err(ToolError::new(
            "APP_EXECUTABLE_NOT_ALLOWED",
            "A process match authorizes focusing an existing window only",
        ));
    }
    let matches_path = |pid| process_image(pid).is_some_and(|path| same_path(&path, &app.path));
    let mut window = matching_windows_where(args.window_title_contains.as_deref(), |item| {
        item["processId"].as_u64().is_some_and(|pid| matches_path(pid as u32))
    })?.into_iter().next().ok_or_else(|| {
        ToolError::new("APP_WINDOW_NOT_FOUND", "The application is running without a visible window; open its tray panel or configure an authorized launcher")
    })?;
    let window_handle = desktop::handle(window["windowHandle"].as_str().unwrap_or_default())?;
    let pid = desktop::pid(window_handle);
    if window["processId"] != pid || !matches_path(pid) {
        return Err(ToolError::new(
            "WINDOW_GUARD_MISMATCH",
            "Application window changed",
        ));
    }
    let resolved = start.elapsed();
    desktop::focus(window_handle)?;
    window["isForeground"] = json!(true);
    let launch = json!({"executablePath":app.path,"processName":app.name,"processId":pid,
        "started":false,"startedAt":null,"hasExited":null,"exitCode":null,"waitForWindow":false,
        "windowFound":true,"windowWaitTimedOut":false,"windowWaitErrorCode":null,
        "windowWaitErrorMessage":null,"waitedMs":0,"pollCount":0,"window":window});
    let total = start.elapsed();
    Ok(
        json!({"appId":app_id,"normalizedAppId":id,"resolvedAppId":id,"aliasApplied":false,
        "action":"focused-existing","focusedExisting":true,"executablePath":app.path,"source":app.source,
        "cacheHit":false,"refreshed":args.refresh,"resolveElapsedMs":resolved.as_millis(),
        "launchElapsedMs":total.saturating_sub(resolved).as_millis(),"totalElapsedMs":total.as_millis(),"launch":launch}),
    )
}

fn launch_packaged(app: &packaged::Application, args: &Args) -> ToolResult<(Value, bool)> {
    if !args.arguments.is_empty() || args.working_directory.is_some() {
        return Err(ToolError::invalid(
            "Start Menu package activation does not accept arguments or a working directory",
        ));
    }
    let timeout = within(args.timeout_ms.unwrap_or(15_000), 1, 300_000, "timeoutMs")? as u64;
    let interval = within(
        args.poll_interval_ms.unwrap_or(100),
        25,
        5_000,
        "pollIntervalMs",
    )? as u64;
    let wait = args.wait_for_window.unwrap_or(true);
    let title = args.window_title_contains.as_deref();
    let find = || {
        Ok::<_, ToolError>(
            matching_windows_where(title, |entry| {
                entry["processId"]
                    .as_u64()
                    .is_some_and(|pid| packaged::process_matches(pid as u32, &app.id))
            })?
            .into_iter()
            .next(),
        )
    };
    desktop::shell::require_input_desktop(&[])?;
    let existing = if args.focus_if_running.unwrap_or(true) {
        find()?
    } else {
        None
    };
    let started = SystemTime::now();
    let start = Instant::now();
    let mut polls = 0;
    let (process, window, focused) = if let Some(mut entry) = existing {
        let hwnd = desktop::handle(entry["windowHandle"].as_str().unwrap_or_default())?;
        let pid = desktop::pid(hwnd);
        desktop::shell::require_input_desktop(&[hwnd])?;
        if entry["processId"] != pid || !packaged::process_matches(pid, &app.id) {
            return Err(ToolError::new(
                "WINDOW_GUARD_MISMATCH",
                "Application window changed",
            ));
        }
        desktop::focus(hwnd)?;
        entry["isForeground"] = json!(true);
        (pid, Some(entry), true)
    } else {
        let pid = packaged::activate(app)?;
        let deadline = start + Duration::from_millis(timeout);
        let window = if wait {
            loop {
                polls += 1;
                let entry = find()?;
                if entry.is_some() || Instant::now() >= deadline {
                    break entry;
                }
                std::thread::sleep(
                    Duration::from_millis(interval)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
        } else {
            None
        };
        (pid, window, false)
    };
    let timed_out = wait && window.is_none();
    Ok((
        json!({"executablePath":null,"processName":window.as_ref().and_then(|w| w["processName"].as_str()),
        "processId":process,"started":!focused,"startedAt":iso_time(started),"hasExited":null,"exitCode":null,
        "waitForWindow":wait,"windowFound":window.is_some(),"windowWaitTimedOut":timed_out,
        "windowWaitErrorCode":timed_out.then_some("WINDOW_WAIT_TIMEOUT"),
        "windowWaitErrorMessage":timed_out.then_some("No matching application window appeared before the timeout"),
        "waitedMs":start.elapsed().as_millis(),"pollCount":polls,"window":window}),
        focused,
    ))
}

fn launch(
    workspaces: &Workspaces,
    app: &Installed,
    args: &Args,
    existing: Option<Value>,
) -> ToolResult {
    if args.arguments.len() > 64
        || args
            .arguments
            .iter()
            .any(|arg| arg.contains('\0') || arg.encode_utf16().count() > 4096)
        || args
            .arguments
            .iter()
            .map(|arg| arg.encode_utf16().count())
            .sum::<usize>()
            > 32_768
    {
        return Err(ToolError::invalid("Application argument limits exceeded"));
    }
    let timeout = within(args.timeout_ms.unwrap_or(15_000), 1, 300_000, "timeoutMs")? as u64;
    let interval = within(
        args.poll_interval_ms.unwrap_or(100),
        25,
        5_000,
        "pollIntervalMs",
    )? as u64;
    let wait = args.wait_for_window.unwrap_or(true);
    if let Some(mut entry) = existing {
        let id = entry["windowHandle"].as_str().unwrap_or_default();
        let hwnd = desktop::handle(id)?;
        if desktop::pid(hwnd) != entry["processId"].as_u64().unwrap_or_default() as u32 {
            return Err(ToolError::new(
                "WINDOW_GUARD_MISMATCH",
                "Application window changed",
            ));
        }
        desktop::focus(hwnd)?;
        entry["isForeground"] = json!(true);
        return Ok(
            json!({"executablePath":app.path,"processName":app.name,"processId":entry["processId"],
            "started":false,"startedAt":iso_time(SystemTime::now()),"hasExited":false,"exitCode":null,
            "waitForWindow":wait,"windowFound":true,"windowWaitTimedOut":false,"waitedMs":0,"pollCount":0,"window":entry}),
        );
    }
    let checked = args
        .working_directory
        .as_deref()
        .map(|path| workspaces.check(path, false))
        .transpose()?;
    let directory = checked
        .as_ref()
        .map_or(app.path.parent().unwrap(), |value| value.path.as_path());
    let _directory = files::pin_directory(directory).map_err(ToolError::io)?;
    let image = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&app.path)
        .map_err(ToolError::io)?;
    if !gui_image(image) {
        return Err(ToolError::new(
            "APP_EXECUTABLE_INVALID",
            "Executable is not a Windows GUI application",
        ));
    }
    let baseline = if wait {
        matching_windows(&app.name, None, args.window_title_contains.as_deref())?
    } else {
        Vec::new()
    };
    let mut command = Command::new(&app.path);
    command
        .current_dir(directory)
        .args(&args.arguments)
        .env_clear()
        .env("__COMPAT_LAYER", "RunAsInvoker")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in [
        "SystemRoot",
        "SystemDrive",
        "WINDIR",
        "TEMP",
        "TMP",
        "PATH",
        "PATHEXT",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
        "APPDATA",
        "LOCALAPPDATA",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "USERNAME",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
    ] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    let started = SystemTime::now();
    let mut child = command
        .spawn()
        .map_err(|err| ToolError::new("APP_LAUNCH_FAILED", err.to_string()))?;
    let pid = child.id();
    let start = Instant::now();
    let deadline = start + Duration::from_millis(timeout);
    let mut polls = 0;
    let window = if wait {
        loop {
            polls += 1;
            let status = child.try_wait().map_err(ToolError::io)?;
            let found =
                matching_windows(&app.name, Some(pid), args.window_title_contains.as_deref())?
                    .into_iter()
                    .find(|entry| {
                        entry["processId"] == pid
                            || !baseline
                                .iter()
                                .any(|old| old["windowHandle"] == entry["windowHandle"])
                            || (status.is_some() && entry["isForeground"] == true)
                    });
            if found.is_some() || Instant::now() >= deadline {
                break found;
            }
            std::thread::sleep(
                Duration::from_millis(interval)
                    .min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    } else {
        None
    };
    let status = child.try_wait().map_err(ToolError::io)?;
    let timed_out = wait && window.is_none();
    Ok(
        json!({"executablePath":app.path,"processName":app.name,"processId":pid,"started":true,
        "startedAt":iso_time(started),"hasExited":status.is_some(),"exitCode":status.and_then(|status|status.code()),
        "waitForWindow":wait,"windowFound":window.is_some(),"windowWaitTimedOut":timed_out,
        "windowWaitErrorCode":timed_out.then_some("WINDOW_WAIT_TIMEOUT"),
        "windowWaitErrorMessage":timed_out.then_some("No matching application window appeared before the timeout"),
        "waitedMs":start.elapsed().as_millis(),"pollCount":polls,"window":window}),
    )
}

fn matching_windows(name: &str, pid: Option<u32>, title: Option<&str>) -> ToolResult<Vec<Value>> {
    matching_windows_where(title, |item| {
        pid.is_some_and(|pid| item["processId"] == pid)
            || item["processName"]
                .as_str()
                .is_some_and(|value| value.eq_ignore_ascii_case(name))
    })
}

fn matching_windows_where(
    title: Option<&str>,
    matches: impl Fn(&Value) -> bool,
) -> ToolResult<Vec<Value>> {
    let listed = desktop::window_list(WindowList {
        include_invisible: false,
        include_untitled: false,
        max_windows: Some(1000),
        ..Default::default()
    })?;
    let title = title.map(str::to_lowercase);
    Ok(listed["windows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| {
            title.as_ref().is_none_or(|title| {
                item["title"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(title)
            }) && matches(item)
        })
        .cloned()
        .collect())
}

fn normalize(input: &str) -> ToolResult<String> {
    if input.encode_utf16().count() > 128
        || input.chars().any(char::is_control)
        || input.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
    {
        return Err(ToolError::invalid("appId must be a short application name"));
    }
    let id = input
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let id = id.strip_suffix(".exe").unwrap_or(&id);
    if id.is_empty() || id == "." || id == ".." {
        return Err(ToolError::invalid("appId is required"));
    }
    Ok(id.to_owned())
}

fn configured(path: &Path, source: &'static str) -> Option<Installed> {
    if path.is_absolute() {
        inspect(path.to_path_buf(), source)
    } else if path.components().count() == 1 {
        inspect(system_directory()?.join(path), source)
    } else {
        None
    }
}

fn inspect(path: PathBuf, source: &'static str) -> Option<Installed> {
    use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
    };
    if !path.is_absolute()
        || !matches!(path.components().next(),Some(std::path::Component::Prefix(prefix)) if matches!(prefix.kind(),std::path::Prefix::Disk(_)))
    {
        return None;
    }
    let file = path.file_name()?.to_str()?;
    if !path.extension()?.eq_ignore_ascii_case("exe") {
        return None;
    }
    if [
        "cmd.exe",
        "powershell.exe",
        "pwsh.exe",
        "wscript.exe",
        "cscript.exe",
        "mshta.exe",
        "rundll32.exe",
        "regsvr32.exe",
        "msiexec.exe",
        "installutil.exe",
        "regasm.exe",
        "regsvcs.exe",
        "wmic.exe",
        "wsl.exe",
        "bash.exe",
        "python.exe",
        "pythonw.exe",
        "node.exe",
        "java.exe",
        "javaw.exe",
        "ruby.exe",
        "perl.exe",
    ]
    .iter()
    .any(|name| file.eq_ignore_ascii_case(name))
    {
        return None;
    }
    let name = path.file_stem()?.to_str()?.to_owned();
    let meta = files::metadata(&path).ok().flatten()?;
    if !meta.is_file() || meta.file_attributes() & 0x400 != 0 {
        return None;
    }
    let plain = path.canonicalize().ok()?;
    if !plain
        .to_str()?
        .strip_prefix(r"\\?\")
        .is_some_and(|plain| same_path(Path::new(plain), &path))
    {
        return None;
    }
    let image = fs::File::open(&path).ok()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(image.as_raw_handle()), &mut info) }.ok()?;
    let system = system_directory()
        .is_some_and(|root| path.parent().is_some_and(|parent| same_path(parent, &root)));
    if (!system && info.nNumberOfLinks != 1) || !gui_image(image) {
        return None;
    }
    Some(Installed {
        path,
        name,
        source,
        modified: meta.modified().ok(),
    })
}

fn gui_image(mut file: fs::File) -> bool {
    let mut dos = [0; 64];
    if file.read_exact(&mut dos).is_err() || &dos[..2] != b"MZ" {
        return false;
    }
    let offset = u32::from_le_bytes(dos[60..64].try_into().unwrap()) as u64;
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return false;
    }
    let mut header = [0; 94];
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    &header[..4] == b"PE\0\0"
        && matches!(u16::from_le_bytes([header[24], header[25]]), 0x10b | 0x20b)
        && u16::from_le_bytes([header[92], header[93]]) == 2
}

fn registered(hive: HKEY, file: &str) -> Option<PathBuf> {
    let name: Vec<_> = format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{file}")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut value = vec![0u16; 32_768];
    let mut bytes = (value.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            hive,
            PCWSTR(name.as_ptr()),
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if status.is_err() {
        return None;
    }
    let value = desktop::wide(&value[..(bytes as usize / 2).min(value.len())]);
    Some(PathBuf::from(value.trim().trim_matches('"')))
}

fn system_directory() -> Option<PathBuf> {
    let mut path = [0u16; 1024];
    let count = unsafe { GetSystemDirectoryW(Some(&mut path)) } as usize;
    (count > 0 && count < path.len())
        .then(|| PathBuf::from(String::from_utf16_lossy(&path[..count])))
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

fn iso_time(time: SystemTime) -> String {
    DateTime::<Utc>::from(time).to_rfc3339()
}
