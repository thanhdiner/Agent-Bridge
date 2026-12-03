use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::{FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Storage::FileSystem::SYNCHRONIZE,
        System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, QueryFullProcessImageNameW,
            TerminateProcess, WaitForSingleObject,
        },
    },
    core::PWSTR,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    process_id: Option<u32>,
    process_name: Option<String>,
    expected_process_name: Option<String>,
    all_matches: Option<bool>,
    force: Option<bool>,
    entire_process_tree: Option<bool>,
    timeout_ms: Option<i32>,
}

struct Owned(HANDLE);
impl Drop for Owned {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct Entry {
    name: String,
    parent: u32,
}

struct Target {
    handle: Owned,
    id: u32,
    name: String,
    started: u64,
}
impl Target {
    fn open(id: u32, snapshot: &BTreeMap<u32, Entry>, terminate: bool) -> ToolResult<Self> {
        let entry = snapshot
            .get(&id)
            .ok_or_else(|| ToolError::new("PROCESS_NOT_FOUND", "No process with that ID"))?;
        protect(id, &entry.name, snapshot)?;
        let mut access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_ACCESS_RIGHTS(SYNCHRONIZE.0);
        if terminate {
            access |= PROCESS_TERMINATE;
        }
        let handle = Owned(
            unsafe { OpenProcess(access, false, id) }
                .map_err(|error| os("PROCESS_ACCESS_DENIED", error))?,
        );
        let mut image = vec![0u16; 32_768];
        let mut size = image.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                handle.0,
                PROCESS_NAME_WIN32,
                PWSTR(image.as_mut_ptr()),
                &mut size,
            )
        }
        .map_err(|error| os("PROCESS_ACCESS_DENIED", error))?;
        let path = String::from_utf16_lossy(&image[..size as usize]);
        let name = std::path::Path::new(&path)
            .file_name()
            .map(|name| normalize(&name.to_string_lossy()))
            .ok_or_else(|| {
                ToolError::new(
                    "PROCESS_NOT_FOUND",
                    "Process executable name is unavailable",
                )
            })?;
        if name != entry.name {
            return Err(ToolError::new(
                "PROCESS_NAME_MISMATCH",
                "Process identity changed",
            ));
        }
        protect(id, &name, snapshot)?;
        let (mut created, mut exited, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) }
            .map_err(|error| os("PROCESS_ACCESS_DENIED", error))?;
        let started = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        Ok(Self {
            handle,
            id,
            name,
            started,
        })
    }
    fn exited(&self, wait: u32) -> ToolResult<bool> {
        match unsafe { WaitForSingleObject(self.handle.0, wait) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(ToolError::new(
                "PROCESS_WAIT_FAILED",
                "Could not observe process exit",
            )),
        }
    }
    fn terminate(&self) -> ToolResult<bool> {
        if self.exited(0)? {
            return Ok(false);
        }
        if let Err(error) = unsafe { TerminateProcess(self.handle.0, 1) } {
            if self.exited(0).unwrap_or(false) {
                return Ok(false);
            }
            return Err(os("PROCESS_KILL_FAILED", error));
        }
        Ok(true)
    }
}

pub(super) fn execute(command: &str, input: Value) -> ToolResult {
    let args: Args = parse(input)?;
    let wait = within(args.timeout_ms.unwrap_or(5_000), 1, 300_000, "timeoutMs")? as u32;
    let start = Instant::now();
    let deadline = start + Duration::from_millis(u64::from(wait));
    let snapshot = catalog()?;
    if command == "ProcessKillCommand" {
        let id = args
            .process_id
            .filter(|id| *id > 0)
            .ok_or_else(|| ToolError::invalid("processId must be positive"))?;
        let target = Target::open(id, &snapshot, true)?;
        guard_name(&target, args.expected_process_name.as_deref())?;
        let entire = args.entire_process_tree.unwrap_or(true);
        let targets = tree(&target, &snapshot, entire)?;
        let requested = kill(&target, &targets)?;
        let exited = await_exit(&target, &targets, deadline)?;
        return Ok(
            json!({"processId":id,"processName":target.name,"entireProcessTree":entire,
            "killRequested":requested,"exited":exited,"timeoutMs":wait,"elapsedMs":start.elapsed().as_millis()}),
        );
    }
    let force = args.force.unwrap_or(false);
    let entire = args.entire_process_tree.unwrap_or(false);
    if entire && !force {
        return Err(ToolError::invalid("entireProcessTree requires force=true"));
    }
    let filter = args.process_name.as_deref().map(normalize);
    if args.process_id == Some(0)
        || filter.as_deref() == Some("")
        || (args.process_id.is_none() && filter.is_none())
    {
        return Err(ToolError::invalid("Specify a processId or processName"));
    }
    let ids: Vec<_> = if let Some(id) = args.process_id {
        vec![id]
    } else {
        snapshot
            .iter()
            .filter(|(_, entry)| filter.as_ref() == Some(&entry.name))
            .map(|(id, _)| *id)
            .take(65)
            .collect()
    };
    if ids.is_empty() {
        return Err(ToolError::new("PROCESS_NOT_FOUND", "No process matched"));
    }
    if ids.len() > 64 || (ids.len() > 1 && !args.all_matches.unwrap_or(false)) {
        return Err(ToolError::new(
            "APP_CLOSE_AMBIGUOUS",
            "Select an exact PID or explicitly use allMatches for up to 64 processes",
        ));
    }
    let targets: Vec<_> = ids
        .into_iter()
        .map(|id| {
            let target = Target::open(id, &snapshot, force)?;
            guard_name(&target, filter.as_deref())?;
            let children = tree(&target, &snapshot, entire)?;
            Ok((target, children, false, false))
        })
        .collect::<ToolResult<_>>()?;
    let mut targets = targets;
    for (target, _, graceful, _) in &mut targets {
        for window in windows()? {
            if pid(window) == target.id
                && !target.exited(0)?
                && unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok()
            {
                *graceful = true;
            }
        }
    }
    let graceful_deadline = if force {
        start + Duration::from_millis(u64::from(wait) / 2)
    } else {
        deadline
    };
    for (target, _, graceful, _) in &targets {
        if *graceful {
            let _ = target.exited(remaining(graceful_deadline))?;
        }
    }
    if force {
        for (target, children, _, requested) in &mut targets {
            if !target.exited(0)?
                || children
                    .iter()
                    .any(|child| !child.exited(0).unwrap_or(true))
            {
                *requested = kill(target, children)?;
            }
        }
    }
    let items=targets.iter().map(|(target,children,graceful,requested)|{
        let closed=if *graceful || *requested {await_exit(target,children,deadline)?}else{target.exited(0)?};
        let timed_out=!closed && (*graceful || *requested);
        Ok(json!({"processId":target.id,"processName":target.name,"gracefulCloseRequested":graceful,
            "forceKillRequested":requested,"closed":closed,"timedOut":timed_out,
            "errorCode":if closed {None}else if timed_out {Some("PROCESS_WAIT_TIMEOUT")}else{Some("APP_WINDOW_NOT_FOUND")},
            "errorMessage":if closed {None}else if timed_out {Some("The process did not exit before timeout")}else{Some("No application window accepted a close request")}}))
    }).collect::<ToolResult<Vec<_>>>()?;
    Ok(
        json!({"matchedCount":items.len(),"closeRequestedCount":items.iter().filter(|item|item["gracefulCloseRequested"]==true||item["forceKillRequested"]==true).count(),
        "closedCount":items.iter().filter(|item|item["closed"]==true).count(),"force":force,
        "entireProcessTree":entire,"timeoutMs":wait,"elapsedMs":start.elapsed().as_millis(),"processes":items}),
    )
}

fn catalog() -> ToolResult<BTreeMap<u32, Entry>> {
    let snapshot = Owned(
        unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
            .map_err(|e| os("PROCESS_QUERY_FAILED", e))?,
    );
    let mut data = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe { Process32FirstW(snapshot.0, &mut data) }.map_err(|e| os("PROCESS_QUERY_FAILED", e))?;
    let mut entries = BTreeMap::new();
    loop {
        entries.insert(
            data.th32ProcessID,
            Entry {
                name: normalize(&wide(&data.szExeFile)),
                parent: data.th32ParentProcessID,
            },
        );
        if unsafe { Process32NextW(snapshot.0, &mut data) }.is_err() {
            break;
        }
    }
    Ok(entries)
}

fn protect(id: u32, name: &str, snapshot: &BTreeMap<u32, Entry>) -> ToolResult<()> {
    let mut ancestor = std::process::id();
    let mut visited = BTreeSet::new();
    while ancestor != 0 && visited.insert(ancestor) {
        if ancestor == id {
            return Err(protected());
        }
        ancestor = snapshot.get(&ancestor).map_or(0, |entry| entry.parent);
    }
    if id <= 4
        || matches!(
            name,
            "system"
                | "registry"
                | "smss"
                | "csrss"
                | "wininit"
                | "services"
                | "lsass"
                | "winlogon"
                | "svchost"
                | "fontdrvhost"
                | "dwm"
                | "agentbridge"
                | "agentbridge.desktop"
                | "localmcp.gateway"
                | "localmcp.agent.windows"
                | "codex"
                | "ngrok"
                | "msmpeng"
                | "nissrv"
                | "securityhealthservice"
                | "securityhealthsystray"
                | "mssense"
        )
    {
        return Err(protected());
    }
    let mut own = 0;
    let mut other = 0;
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut own) }.is_err()
        || unsafe { ProcessIdToSessionId(id, &mut other) }.is_err()
        || own != other
        || own == 0
    {
        return Err(protected());
    }
    Ok(())
}

fn protected() -> ToolError {
    ToolError::new(
        "PROCESS_KILL_PROTECTED",
        "The process is protected or outside this interactive session",
    )
}

fn tree(root: &Target, snapshot: &BTreeMap<u32, Entry>, entire: bool) -> ToolResult<Vec<Target>> {
    if !entire {
        return Ok(Vec::new());
    }
    let mut ids = vec![(root.id, root.started)];
    let mut visited = BTreeSet::from([root.id]);
    let mut targets = Vec::new();
    let mut index = 0;
    while let Some(&(parent, started)) = ids.get(index) {
        index += 1;
        for (&id, _) in snapshot.iter().filter(|(_, entry)| entry.parent == parent) {
            if !visited.insert(id) {
                continue;
            }
            let target = Target::open(id, snapshot, true)?;
            if target.started < started {
                continue;
            }
            if targets.len() >= 255 {
                return Err(ToolError::new(
                    "COMMAND_CAPACITY_EXCEEDED",
                    "Process tree exceeds 256 entries",
                ));
            }
            ids.push((target.id, target.started));
            targets.push(target);
        }
    }
    Ok(targets)
}

fn guard_name(target: &Target, expected: Option<&str>) -> ToolResult<()> {
    if expected.is_some_and(|name| normalize(name) != target.name) {
        return Err(ToolError::new(
            "PROCESS_NAME_MISMATCH",
            "Process name does not match the requested guard",
        ));
    }
    Ok(())
}
fn kill(root: &Target, children: &[Target]) -> ToolResult<bool> {
    let mut requested = root.terminate()?;
    for target in children.iter().rev() {
        requested |= target.terminate()?;
    }
    Ok(requested)
}
fn await_exit(root: &Target, children: &[Target], deadline: Instant) -> ToolResult<bool> {
    let mut exited = root.exited(remaining(deadline))?;
    for target in children {
        exited &= target.exited(remaining(deadline))?;
    }
    Ok(exited)
}
fn remaining(deadline: Instant) -> u32 {
    deadline
        .saturating_duration_since(Instant::now())
        .as_millis() as u32
}
fn normalize(name: &str) -> String {
    let name = name.trim().to_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}
